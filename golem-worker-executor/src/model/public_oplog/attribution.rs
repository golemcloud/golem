// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::*;
use crate::services::oplog::retention::OplogRetention;
use crate::services::oplog::{OplogReadError, OplogReadSource, UnreadableOplog};
use golem_common::model::oplog::OplogEnrichmentEntry;

#[derive(Clone)]
struct OplogStartAttributionSource {
    parent_start_index: Option<OplogIndex>,
    observational_owner: Option<OplogIndex>,
    function_name: HostFunctionName,
    request: Option<golem_common::model::oplog::OplogPayload<HostRequest>>,
}

impl OplogStartAttributionSource {
    fn from_entry(entry: &OplogEntry) -> Option<Self> {
        match entry {
            OplogEntry::Start {
                parent_start_index,
                observational_owner,
                function_name,
                request,
                ..
            } => Some(Self {
                parent_start_index: *parent_start_index,
                observational_owner: *observational_owner,
                function_name: function_name.clone(),
                request: request.clone(),
            }),
            _ => None,
        }
    }

    fn parent(&self) -> Option<OplogIndex> {
        self.observational_owner.or(self.parent_start_index)
    }
}

/// Decides whether a read may read an entry that it did not load itself: a `Start` entry that
/// owns an entry of the read, or an entry that the public form of an entry of the read refers to.
pub trait OwnerStartAccess: Send {
    /// Returns an error, which fails the read, when the reader may not read the entry at `index`.
    /// The read fails with [`WorkerExecutorError::Unknown`] that holds the text of the error. The
    /// attribution checks only a `Start` that the oplog keeps, because it does not read a `Start`
    /// below the retained start. The public form of an entry checks each entry that holds a result
    /// that it refers to, and the `Start` of an RPC call whose result it refers to, before it
    /// reads that entry.
    fn check(
        &mut self,
        index: OplogIndex,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send;
}

/// The access of a reader that may read every entry of the oplog.
pub(crate) struct UnrestrictedOwnerStarts;

impl OwnerStartAccess for UnrestrictedOwnerStarts {
    async fn check(&mut self, _index: OplogIndex) -> Result<(), String> {
        Ok(())
    }
}

/// The attribution of each of `entries`, which a guest passes to enrich them. The entries stand in
/// for the oplog at their indexes, so the attribution reads only the owning `Start` entries
/// outside `entries` from the oplog, after `access` allows each of them. The attribution reads
/// the retention of the oplog, and reads no `Start` below the retained start.
pub(crate) async fn enrichment_attributions(
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    entries: &[(u64, OplogEnrichmentEntry)],
    access: &mut impl OwnerStartAccess,
) -> Result<Vec<PublicOplogEntryAttribution>, WorkerExecutorError> {
    let retention = oplog_service.retention(owned_agent_id, agent_mode).await?;
    let mut resolver =
        PublicOplogAttributionResolver::new(oplog_service, owned_agent_id, agent_mode, retention);
    for (index, entry) in entries {
        if let OplogEnrichmentEntry::Other(entry) = entry {
            resolver.cache_entry(OplogIndex::from_u64(*index), entry);
        }
    }
    let mut attributions = Vec::with_capacity(entries.len());
    for (index, entry) in entries {
        attributions.push(match entry {
            OplogEnrichmentEntry::CreateProjection { .. } => PublicOplogEntryAttribution::agent(),
            OplogEnrichmentEntry::Other(entry) => {
                resolver
                    .attribution_for_entry(OplogIndex::from_u64(*index), entry, access)
                    .await?
            }
        });
    }
    Ok(attributions)
}

enum AttributionPathNode {
    Inherit(OplogIndex),
    Entity(OplogIndex, PublicEntityInvocation),
    Agent(OplogIndex),
}

/// Resolves the attribution of oplog entries from their `Start` entries. It reads only the
/// `Start` entries that the oplog keeps ([`OplogRetention::retains`]):
///
/// - An entry whose entity parent `Start` is below the retained start has the agent attribution,
///   because the oplog does not keep the context of that entity.
/// - A chain of `Start` entries that reaches below the retained start ends there, as a chain ends
///   at a `Start` without a parent. An entity `Start` at or after the start whose ancestor is
///   below it keeps its entity attribution, without the ancestors below the start.
///
/// The agent attribution keeps such a page readable: an expired error makes the page fail, and a
/// separate public attribution for an entity that the oplog does not keep changes the public API.
pub(super) struct PublicOplogAttributionResolver<'a> {
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &'a OwnedAgentId,
    agent_mode: AgentMode,
    retention: OplogRetention,
    starts: HashMap<OplogIndex, Option<OplogStartAttributionSource>>,
    resolved: HashMap<OplogIndex, Option<PublicEntityInvocationContext>>,
}

impl<'a> PublicOplogAttributionResolver<'a> {
    pub(super) fn new(
        oplog_service: Arc<dyn OplogService>,
        owned_agent_id: &'a OwnedAgentId,
        agent_mode: AgentMode,
        retention: OplogRetention,
    ) -> Self {
        Self {
            oplog_service,
            owned_agent_id,
            agent_mode,
            retention,
            starts: HashMap::new(),
            resolved: HashMap::new(),
        }
    }

    pub(super) fn cache_entry(&mut self, index: OplogIndex, entry: &OplogEntry) {
        self.starts
            .insert(index, OplogStartAttributionSource::from_entry(entry));
    }

    /// The attribution of `entry`. It reads the `Start` entries that own the entry and that the
    /// resolver did not load yet, after `access` allows each of them.
    pub(super) async fn attribution_for_entry(
        &mut self,
        index: OplogIndex,
        entry: &OplogEntry,
        access: &mut impl OwnerStartAccess,
    ) -> Result<PublicOplogEntryAttribution, WorkerExecutorError> {
        if let Some(start_index) = entry.entity_parent_start_index() {
            if start_index >= index {
                return Err(WorkerExecutorError::unknown(format!(
                    "oplog entry {index} has non-causal entity parent Start index {start_index}"
                )));
            }
            if !self.retention.retains(start_index) {
                return Ok(PublicOplogEntryAttribution::agent());
            }
            let source = self.load_start(start_index, access).await?.ok_or_else(|| {
                WorkerExecutorError::unknown(format!(
                    "oplog entry {index} entity parent index {start_index} does not reference a Start"
                ))
            })?;
            if source.function_name != HostFunctionName::GolemEntityInvoke {
                return Err(WorkerExecutorError::unknown(format!(
                    "oplog entry {index} entity parent Start {start_index} is not an entity invocation"
                )));
            }
            return self
                .entity_context_for_start(start_index, access)
                .await?
                .map(PublicOplogEntryAttribution::entity)
                .ok_or_else(|| {
                    WorkerExecutorError::unknown(format!(
                        "oplog entry {index} entity parent Start {start_index} has no entity attribution"
                    ))
                });
        }

        let owner_start_index = match entry {
            OplogEntry::Start { .. } => Some(index),
            OplogEntry::ToolAttachmentRead { observation, .. } => match observation.observation {
                golem_common::base_model::durable_stream::StreamConsumerObservation::Host => None,
                golem_common::base_model::durable_stream::StreamConsumerObservation::Guest {
                    parent_start_index,
                    ..
                } => parent_start_index,
            },
            OplogEntry::End { start_index, .. }
            | OplogEntry::Cancelled { start_index, .. }
            | OplogEntry::CompletionDiscarded { start_index, .. }
            | OplogEntry::CompletionDelivered { start_index, .. }
            | OplogEntry::FilesystemOrderingPoint {
                anchor: start_index,
                ..
            } => Some(*start_index),
            OplogEntry::HostStreamFrame {
                parent_start_index, ..
            }
            | OplogEntry::Log {
                parent_start_index: Some(parent_start_index),
                ..
            } => Some(*parent_start_index),
            OplogEntry::Error {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::AgentInvocationFailed {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::CreateResource {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::DropResource {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::SetRetryPolicy {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::RemoveRetryPolicy {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::CardEventQueued {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::CardInstalled {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::CardInstallFailed {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::CardRevoked {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::CardExpired {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::CardDerived {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::CardTransferStarted {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::CardTransferred {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::CardRevokedCascade {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::CardTransferConfirmed {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::StreamRegistered {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::StreamItems {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::StreamTerminal {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::StreamSession {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::ToolAttachmentControl {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::SpanClosed {
                entity_parent_start_index,
                ..
            } => *entity_parent_start_index,
            OplogEntry::BeginRemoteTransaction {
                original_begin_index: begin_index,
                ..
            } => Some(*begin_index),
            OplogEntry::PreCommitRemoteTransaction { begin_index, .. }
            | OplogEntry::PreRollbackRemoteTransaction { begin_index, .. }
            | OplogEntry::CommittedRemoteTransaction { begin_index, .. }
            | OplogEntry::RolledBackRemoteTransaction { begin_index, .. } => Some(*begin_index),
            OplogEntry::Create { .. }
            | OplogEntry::AgentInvocationStarted { .. }
            | OplogEntry::AgentInvocationReturned { .. }
            | OplogEntry::AgentInvocationFinished { .. }
            | OplogEntry::AgentInvocationSettled { .. }
            | OplogEntry::Suspend { .. }
            | OplogEntry::RecoverySucceeded { .. }
            | OplogEntry::Interrupted { .. }
            | OplogEntry::Exited { .. }
            | OplogEntry::PendingAgentInvocation { .. }
            | OplogEntry::PendingUpdate { .. }
            | OplogEntry::SuccessfulUpdate { .. }
            | OplogEntry::FailedUpdate { .. }
            | OplogEntry::GrowMemory { .. }
            | OplogEntry::MemorySizeReconciled { .. }
            | OplogEntry::Log {
                parent_start_index: None,
                ..
            }
            | OplogEntry::Restart { .. }
            | OplogEntry::Resumed { .. }
            | OplogEntry::ActivatePlugin { .. }
            | OplogEntry::DeactivatePlugin { .. }
            | OplogEntry::Revert { .. }
            | OplogEntry::SimulatedCrash { .. }
            | OplogEntry::ResumeRequested { .. }
            | OplogEntry::CancelPendingInvocation { .. }
            | OplogEntry::Snapshot { .. }
            | OplogEntry::SnapshotConfirmed { .. }
            | OplogEntry::PeriodicSnapshotRejections { .. }
            | OplogEntry::SecretStandInCreated { .. }
            | OplogEntry::RpcWaiterRegistered { .. }
            | OplogEntry::RpcWaitersWoken { .. }
            | OplogEntry::OplogProcessorCheckpoint { .. } => None,
        };

        match owner_start_index {
            Some(start_index) => self
                .entity_context_for_start(start_index, access)
                .await
                .map(|context| {
                    context.map_or_else(
                        PublicOplogEntryAttribution::agent,
                        PublicOplogEntryAttribution::entity,
                    )
                }),
            None => Ok(PublicOplogEntryAttribution::agent()),
        }
    }

    async fn entity_context_for_start(
        &mut self,
        start_index: OplogIndex,
        access: &mut impl OwnerStartAccess,
    ) -> Result<Option<PublicEntityInvocationContext>, WorkerExecutorError> {
        let mut path = Vec::new();
        let mut visited = HashSet::new();
        let mut current = start_index;
        let mut context = loop {
            if let Some(resolved) = self.resolved.get(&current) {
                break resolved.clone();
            }
            if !visited.insert(current) {
                return Err(WorkerExecutorError::unknown(format!(
                    "cyclic oplog Start attribution at index {current}"
                )));
            }

            let Some(source) = self.load_start(current, access).await? else {
                break None;
            };
            if source.function_name == HostFunctionName::GolemToolInvocationRejected {
                path.push(AttributionPathNode::Agent(current));
                break None;
            }
            if source.function_name == HostFunctionName::GolemEntityInvoke {
                let invocation = self.load_public_entity_invocation(current, &source).await?;
                let parent = source.parent();
                path.push(AttributionPathNode::Entity(current, invocation));
                match parent {
                    Some(parent) => current = parent,
                    None => break None,
                }
            } else {
                let parent = source.parent();
                path.push(AttributionPathNode::Inherit(current));
                match parent {
                    Some(parent) => current = parent,
                    None => break None,
                }
            }
        };

        for node in path.into_iter().rev() {
            let index = match node {
                AttributionPathNode::Inherit(index) => index,
                AttributionPathNode::Agent(index) => {
                    context = None;
                    index
                }
                AttributionPathNode::Entity(index, invocation) => {
                    let ancestors = context
                        .as_ref()
                        .map(|parent| {
                            let mut ancestors = parent.ancestors.clone();
                            ancestors.push(parent.invocation.clone());
                            ancestors
                        })
                        .unwrap_or_default();
                    context = Some(PublicEntityInvocationContext {
                        invocation,
                        ancestors,
                    });
                    index
                }
            };
            self.resolved.insert(index, context.clone());
        }

        Ok(context)
    }

    async fn load_start(
        &mut self,
        index: OplogIndex,
        access: &mut impl OwnerStartAccess,
    ) -> Result<Option<OplogStartAttributionSource>, WorkerExecutorError> {
        if !self.retention.retains(index) {
            return Ok(None);
        }
        if let Some(start) = self.starts.get(&index) {
            return Ok(start.clone());
        }
        access
            .check(index)
            .await
            .map_err(WorkerExecutorError::unknown)?;

        let entry = self
            .oplog_service
            .read_exact(self.owned_agent_id, self.agent_mode, index, 1)
            .await?
            .remove(&index);
        let start = entry
            .as_ref()
            .and_then(OplogStartAttributionSource::from_entry);
        self.starts.insert(index, start.clone());
        Ok(start)
    }

    async fn load_public_entity_invocation(
        &self,
        start_index: OplogIndex,
        source: &OplogStartAttributionSource,
    ) -> Result<PublicEntityInvocation, PublicEntryError> {
        let request_payload = source
            .request
            .clone()
            .ok_or_else(|| format!("entity invocation Start {start_index} has no request"))?;
        let request: HostRequest = self
            .oplog_service
            .download_payload(self.owned_agent_id, self.agent_mode, request_payload)
            .await
            .map_err(|error| {
                PublicEntryError::unreadable(self.owned_agent_id, start_index, error)
            })?;
        let request = match request {
            HostRequest::EntityInvocation(request) => request,
            actual => {
                return Err(format!(
                    "entity invocation Start {start_index} has unexpected request {actual:?}"
                )
                .into());
            }
        };
        // A decoder error can include values from the stored payload, so the error names only the
        // entry.
        let metadata = desert_rust::deserialize::<EntityInvocationRequest>(&request.metadata)
            .map_err(|_| {
                UnreadableOplog::new(
                    &self.owned_agent_id.agent_id,
                    OplogReadError::corruption(
                        OplogReadSource::Other("public oplog entry"),
                        format!(
                            "failed to decode the entity invocation metadata at oplog index {start_index}"
                        ),
                    ),
                )
            })?;

        Ok(public_entity_invocation(start_index, metadata))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::oplog::tests::{
        default_execution_status, default_last_known_status, make_agent_metadata,
    };
    use crate::services::oplog::{CommitLevel, PrimaryOplogService};
    use crate::services::worker::session_index_tests::UnusedComponentService;
    use crate::storage::indexed::memory::InMemoryIndexedStorage;
    use futures::StreamExt;
    use golem_common::model::account::AccountId;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::oplog::DurableFunctionType;
    use golem_common::model::{RetryConfig, Timestamp};
    use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
    use test_r::test;
    use uuid::Uuid;

    #[test]
    async fn an_undecodable_entity_request_fails_the_attribution_as_unreadable_at_its_start() {
        let service: Arc<dyn OplogService> = Arc::new(
            PrimaryOplogService::new(
                Arc::new(InMemoryIndexedStorage::new()),
                Arc::new(InMemoryBlobStorage::new()),
                1,
                1,
                100,
                32,
                RetryConfig::default(),
            )
            .await,
        );
        let agent_id = crate::test_agent_id("public-oplog-attribution-unreadable");
        let environment_id = EnvironmentId::new();
        let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
        let oplog = service
            .open(
                &mut service.lock_lifecycle(&agent_id).await,
                &owned_agent_id,
                AgentMode::Durable,
                None,
                make_agent_metadata(agent_id, AccountId::new(), environment_id),
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                None,
            )
            .await
            .unwrap();
        futures::stream::iter(1..=4)
            .for_each(|size| {
                let oplog = &oplog;
                async move {
                    oplog.add(OplogEntry::grow_memory(size)).await.unwrap();
                }
            })
            .await;
        let start_index = oplog
            .add(OplogEntry::Start {
                timestamp: Timestamp::now_utc(),
                parent_start_index: None,
                function_name: HostFunctionName::GolemEntityInvoke,
                invocation_id: None,
                observational_owner: None,
                request: Some(OplogPayload::SerializedInline {
                    bytes: vec![255, 7, 7],
                    cached: None,
                }),
                durable_function_type: DurableFunctionType::WriteRemote,
                span_started: None,
                denial: None,
            })
            .await
            .unwrap();
        oplog.commit(CommitLevel::Always).await.unwrap();

        let error = get_public_oplog_entry(
            Arc::new(UnusedComponentService),
            service,
            &owned_agent_id,
            AgentMode::Durable,
            ComponentId(Uuid::from_u128(0xc1)),
            OwnerKind::ComponentAgent,
            None,
            start_index,
            Some(ComponentRevision::INITIAL),
            ClaimVisibility::Hidden,
            super::super::RemoteOplogStart {
                last_index: start_index,
                create_revision: ComponentRevision::INITIAL,
                status: async { panic!("the exact read already has a revision") },
            },
        )
        .await
        .expect_err("an undecodable entity request must fail the read");

        let WorkerExecutorError::OplogFailed {
            agent_id: failed,
            failure: golem_service_base::error::worker_executor::OplogFailure::Failed { details },
        } = &error
        else {
            panic!("expected an unreadable oplog, got {error:?}");
        };
        assert_eq!(*failed, agent_id);
        assert!(
            details.contains(&format!("at oplog index {start_index}:")),
            "{details}"
        );
        assert!(
            details.contains("unknown serialization version: 255"),
            "{details}"
        );
    }
}

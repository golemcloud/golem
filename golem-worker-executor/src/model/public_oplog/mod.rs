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

pub mod wit;

#[cfg(test)]
mod tests;

use crate::services::component::ComponentService;
use crate::services::oplog::OplogService;
use crate::services::oplog::OplogServiceOps;
use async_trait::async_trait;
use golem_common::model::agent::{AgentMode, AgentTypeName, OwnerKind, ParsedAgentId};
use golem_common::model::component::{ComponentRevision, InstalledPlugin};
use golem_common::model::entity::{
    AgentEntity, EntityCallMode, EntityInvocationDescriptor, EntityInvocationRequest,
};
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::lucene::Query;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::public_oplog_entry::{
    ActivatePluginParams, AgentInvocationFinishedParams, AgentInvocationStartedParams,
    BeginRemoteTransactionParams, CancelPendingInvocationParams, CancelledParams,
    CardDerivedParams, CardEventQueuedParams, CardExpiredParams, CardInstallFailedParams,
    CardInstalledParams, CardRevokedCascadeParams, CardRevokedParams, CardTransferConfirmedParams,
    CardTransferStartedParams, CardTransferredParams, CommittedRemoteTransactionParams,
    CompletionDeliveredParams, CompletionDiscardedParams, CreateParams, CreateResourceParams,
    DeactivatePluginParams, DropResourceParams, EndParams, ErrorParams, ExitedParams,
    FailedUpdateParams, GrowMemoryParams, HostStreamFrameParams, InterruptedParams, JumpParams,
    LogParams, OplogProcessorCheckpointParams, PendingAgentInvocationParams, PendingUpdateParams,
    PreCommitRemoteTransactionParams, PreRollbackRemoteTransactionParams, RecoverySucceededParams,
    RemoveRetryPolicyParams, RestartParams, ResumedParams, RevertParams,
    RolledBackRemoteTransactionParams, SetRetryPolicyParams, SnapshotConfirmedParams,
    SnapshotParams, StartParams, StreamCancelParams, StreamEndParams, StreamItemsParams,
    StreamRegisteredParams, StreamSessionParams, SuccessfulUpdateParams, SuspendParams,
};
use golem_common::model::oplog::public_oplog_entry::{
    PublicSpanAttributes, PublicSpanFinished, PublicSpanKind, PublicSpanLink, PublicSpanOutcome,
    PublicSpanStarted,
};
use golem_common::model::oplog::types::encode_span_data;
use golem_common::model::oplog::{
    AgentInitializationParameters, AgentInvocationOutputParameters,
    AgentMethodInvocationParameters, ExternalToolInvocationParameters,
    ExternalToolResultParameters, FallibleResultParameters, HostRequest, HostRequestGolemRpcInvoke,
    HostRequestGolemRpcScheduledInvocation, HostResponse, HostResponseEntityInvocation,
    JsonSnapshotData, LoadSnapshotParameters, ManualUpdateParameters, MultipartPartData,
    MultipartSnapshotData, MultipartSnapshotPart, OmittedOplogEntry, OplogEntry, OplogIndex,
    PluginInstallationDescription, ProcessOplogEntriesParameters,
    ProcessOplogEntriesResultParameters, PublicAgentEntity, PublicAgentEntityKind,
    PublicAgentInvocation, PublicAgentInvocationResult, PublicAttribute, PublicEntityCallMode,
    PublicEntityInvocation, PublicEntityInvocationContext, PublicEntityInvocationOperation,
    PublicExternalToolResult, PublicFailedSnapshotAssistedUpdateDetails, PublicOplogEntry,
    PublicOplogEntryAttribution, PublicOplogEntryWithIndex, PublicOplogPageEntry,
    PublicSnapshotAssistedUpdateDetails, PublicSnapshotData, PublicToolInvocationOperation,
    PublicTypedAgentConfigEntry, PublicUpdateDescription, RawSnapshotData,
    SaveSnapshotResultParameters, SnapshotAssistedAutomaticUpdateParameters,
    SnapshotBasedUpdateParameters, UpdateDescription,
};
use golem_common::model::oplog::{
    SpanAttributes, SpanFinished, SpanKind, SpanOutcome, SpanStarted,
};
use golem_common::model::{
    AgentId, AgentInvocation, AgentInvocationPayload, AgentInvocationResult, Empty, OwnedAgentId,
    Timestamp,
};
use golem_common::schema::agent::FieldSource;
use golem_common::schema::graph::reachable_defs;
use golem_common::schema::{
    InputSchema, IntoTypedSchemaValue, NamedFieldType, OutputSchema, SchemaGraph, SchemaType,
    SchemaValue, TypedSchemaValue,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub struct PublicOplogChunk<E = PublicOplogEntryWithIndex> {
    pub entries: Vec<E>,
    pub next_oplog_index: OplogIndex,
    pub current_component_revision: ComponentRevision,
    pub first_index_in_chunk: OplogIndex,
    pub last_index: OplogIndex,
}

/// The limits of an oplog page that the executor returns to a remote reader.
#[derive(Clone, Copy, Debug)]
pub struct PublicOplogPageLimits {
    /// The maximum number of oplog entries that the page reads.
    pub count: usize,
    /// The maximum protobuf-encoded size of the entries of the page. A page always holds at
    /// least one entry.
    pub max_bytes: usize,
    /// The page replaces an entry whose protobuf-encoded size is larger than this with an
    /// `OmittedOplogEntry`.
    pub max_entry_bytes: usize,
}

/// Collects the entries of an oplog chunk in the form that its reader gets.
trait ChunkBuilder {
    type Entry;

    /// Returns the form of `entry` that the chunk holds, or `None` if the entry does not fit in
    /// the chunk. `component_revision` is the revision that `entry` was decoded with.
    fn admit(
        &mut self,
        entry: PublicOplogEntryWithIndex,
        component_revision: ComponentRevision,
    ) -> Result<Option<Self::Entry>, String>;
}

/// The chunk of a reader in the executor process, which gets every entry in full.
struct InProcessChunk;

impl ChunkBuilder for InProcessChunk {
    type Entry = PublicOplogEntryWithIndex;

    fn admit(
        &mut self,
        entry: PublicOplogEntryWithIndex,
        _component_revision: ComponentRevision,
    ) -> Result<Option<Self::Entry>, String> {
        Ok(Some(entry))
    }
}

/// An oplog page for a remote reader, in its protobuf form.
struct RemotePage {
    limits: PublicOplogPageLimits,
    used_bytes: usize,
    admitted: usize,
}

impl RemotePage {
    fn new(limits: PublicOplogPageLimits) -> Self {
        Self {
            limits,
            used_bytes: 0,
            admitted: 0,
        }
    }
}

impl ChunkBuilder for RemotePage {
    type Entry = golem_api_grpc::proto::golem::worker::OplogPageEntry;

    /// Replaces an entry that is larger than `max_entry_bytes` with an `OmittedOplogEntry`. The
    /// first entry of a page always fits in the byte budget, so that a reader makes progress past
    /// an entry that is larger than the budget.
    fn admit(
        &mut self,
        entry: PublicOplogEntryWithIndex,
        component_revision: ComponentRevision,
    ) -> Result<Option<Self::Entry>, String> {
        let omitted = OmittedOplogEntry {
            oplog_index: entry.oplog_index,
            attribution: entry.attribution.clone(),
            timestamp: entry.entry.timestamp(),
            entry_type: entry.entry.entry_type().to_string(),
            size: 0,
            component_revision,
        };
        let full: golem_api_grpc::proto::golem::worker::OplogEntryWithIndex = entry.try_into()?;
        let full_size = prost::Message::encoded_len(&full);
        let page_entry = if full_size > self.limits.max_entry_bytes {
            PublicOplogPageEntry::Omitted(OmittedOplogEntry {
                size: full_size as u64,
                ..omitted
            })
            .try_into()?
        } else {
            golem_api_grpc::proto::golem::worker::OplogPageEntry {
                entry: Some(
                    golem_api_grpc::proto::golem::worker::oplog_page_entry::Entry::Included(full),
                ),
            }
        };

        let size = prost::Message::encoded_len(&page_entry);
        if self.admitted > 0 && self.used_bytes.saturating_add(size) > self.limits.max_bytes {
            return Ok(None);
        }
        self.used_bytes = self.used_bytes.saturating_add(size);
        self.admitted += 1;
        Ok(Some(page_entry))
    }
}

fn public_attributes(attributes: golem_common::model::oplog::AttributeMap) -> Vec<PublicAttribute> {
    attributes
        .0
        .into_iter()
        .map(|(key, value)| PublicAttribute {
            key,
            value: value.into(),
        })
        .collect()
}

fn public_span_started(span: SpanStarted) -> PublicSpanStarted {
    PublicSpanStarted {
        span_id: span.span_id,
        trace_id: span.trace_id,
        trace_states: span.trace_states,
        parent_span_id: span.parent_span_id,
        links: span
            .links
            .into_iter()
            .map(|link| PublicSpanLink {
                trace_id: link.trace_id,
                span_id: link.span_id,
                trace_states: link.trace_states,
            })
            .collect(),
        started_at: span.started_at,
        attributes: public_attributes(span.attributes),
        kind: match span.kind {
            SpanKind::Internal => PublicSpanKind::Internal,
            SpanKind::Client => PublicSpanKind::Client,
            SpanKind::Server => PublicSpanKind::Server,
        },
    }
}

fn public_span_finished(span: SpanFinished) -> PublicSpanFinished {
    PublicSpanFinished {
        span_id: span.span_id,
        finished_at: span.finished_at,
        outcome: match span.outcome {
            SpanOutcome::Completed => PublicSpanOutcome::Completed,
            SpanOutcome::Failed => PublicSpanOutcome::Failed,
            SpanOutcome::Cancelled => PublicSpanOutcome::Cancelled,
            SpanOutcome::Abandoned => PublicSpanOutcome::Abandoned,
            SpanOutcome::Denied => PublicSpanOutcome::Denied,
        },
    }
}

fn public_span_attributes(span: SpanAttributes) -> PublicSpanAttributes {
    PublicSpanAttributes {
        span_id: span.span_id,
        attributes: public_attributes(span.attributes),
    }
}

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

enum AttributionPathNode {
    Inherit(OplogIndex),
    Entity(OplogIndex, PublicEntityInvocation),
    Agent(OplogIndex),
}

struct PublicOplogAttributionResolver<'a> {
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &'a OwnedAgentId,
    agent_mode: AgentMode,
    starts: HashMap<OplogIndex, Option<OplogStartAttributionSource>>,
    resolved: HashMap<OplogIndex, Option<PublicEntityInvocationContext>>,
}

impl<'a> PublicOplogAttributionResolver<'a> {
    fn new(
        oplog_service: Arc<dyn OplogService>,
        owned_agent_id: &'a OwnedAgentId,
        agent_mode: AgentMode,
    ) -> Self {
        Self {
            oplog_service,
            owned_agent_id,
            agent_mode,
            starts: HashMap::new(),
            resolved: HashMap::new(),
        }
    }

    fn cache_entry(&mut self, index: OplogIndex, entry: &OplogEntry) {
        self.starts
            .insert(index, OplogStartAttributionSource::from_entry(entry));
    }

    async fn attribution_for_entry(
        &mut self,
        index: OplogIndex,
        entry: &OplogEntry,
    ) -> Result<PublicOplogEntryAttribution, String> {
        if let Some(start_index) = entry.entity_parent_start_index() {
            if start_index >= index {
                return Err(format!(
                    "oplog entry {index} has non-causal entity parent Start index {start_index}"
                ));
            }
            let source = self.load_start(start_index).await?.ok_or_else(|| {
                format!(
                    "oplog entry {index} entity parent index {start_index} does not reference a Start"
                )
            })?;
            if source.function_name != HostFunctionName::GolemEntityInvoke {
                return Err(format!(
                    "oplog entry {index} entity parent Start {start_index} is not an entity invocation"
                ));
            }
            return self
                .entity_context_for_start(start_index)
                .await?
                .map(PublicOplogEntryAttribution::entity)
                .ok_or_else(|| {
                    format!(
                        "oplog entry {index} entity parent Start {start_index} has no entity attribution"
                    )
                });
        }

        let owner_start_index = match entry {
            OplogEntry::Start { .. } => Some(index),
            OplogEntry::ToolAttachmentRead { observation, .. } => match observation.observation {
                golem_common::base_model::durable_stream::StreamConsumerObservation::Host => None,
                golem_common::base_model::durable_stream::StreamConsumerObservation::Guest {
                    parent_start_index,
                } => parent_start_index,
            },
            OplogEntry::End { start_index, .. }
            | OplogEntry::Cancelled { start_index, .. }
            | OplogEntry::CompletionDiscarded { start_index, .. }
            | OplogEntry::CompletionDelivered { start_index, .. } => Some(*start_index),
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
            | OplogEntry::Jump {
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
            | OplogEntry::StreamEnd {
                entity_parent_start_index,
                ..
            }
            | OplogEntry::StreamCancel {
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
            | OplogEntry::AgentInvocationFinished { .. }
            | OplogEntry::Suspend { .. }
            | OplogEntry::RecoverySucceeded { .. }
            | OplogEntry::Interrupted { .. }
            | OplogEntry::Exited { .. }
            | OplogEntry::PendingAgentInvocation { .. }
            | OplogEntry::PendingUpdate { .. }
            | OplogEntry::SuccessfulUpdate { .. }
            | OplogEntry::FailedUpdate { .. }
            | OplogEntry::GrowMemory { .. }
            | OplogEntry::Log {
                parent_start_index: None,
                ..
            }
            | OplogEntry::Restart { .. }
            | OplogEntry::Resumed { .. }
            | OplogEntry::ActivatePlugin { .. }
            | OplogEntry::DeactivatePlugin { .. }
            | OplogEntry::Revert { .. }
            | OplogEntry::CancelPendingInvocation { .. }
            | OplogEntry::Snapshot { .. }
            | OplogEntry::SnapshotConfirmed { .. }
            | OplogEntry::OplogProcessorCheckpoint { .. } => None,
        };

        match owner_start_index {
            Some(start_index) => self
                .entity_context_for_start(start_index)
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
    ) -> Result<Option<PublicEntityInvocationContext>, String> {
        let mut path = Vec::new();
        let mut visited = HashSet::new();
        let mut current = start_index;
        let mut context = loop {
            if let Some(resolved) = self.resolved.get(&current) {
                break resolved.clone();
            }
            if !visited.insert(current) {
                return Err(format!("cyclic oplog Start attribution at index {current}"));
            }

            let Some(source) = self.load_start(current).await? else {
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
    ) -> Result<Option<OplogStartAttributionSource>, String> {
        if let Some(start) = self.starts.get(&index) {
            return Ok(start.clone());
        }

        let entry = self
            .oplog_service
            .read_exact(self.owned_agent_id, self.agent_mode, index, 1)
            .await
            .map_err(|error| error.to_string())?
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
    ) -> Result<PublicEntityInvocation, String> {
        let request_payload = source
            .request
            .clone()
            .ok_or_else(|| format!("entity invocation Start {start_index} has no request"))?;
        let request: HostRequest = self
            .oplog_service
            .download_payload(self.owned_agent_id, self.agent_mode, request_payload)
            .await?;
        let request = match request {
            HostRequest::EntityInvocation(request) => request,
            actual => {
                return Err(format!(
                    "entity invocation Start {start_index} has unexpected request {actual:?}"
                ));
            }
        };
        let metadata = desert_rust::deserialize::<EntityInvocationRequest>(&request.metadata)
            .map_err(|error| {
                format!("failed to decode entity invocation Start {start_index}: {error}")
            })?;

        Ok(public_entity_invocation(start_index, metadata))
    }
}

fn public_entity_invocation(
    start_index: OplogIndex,
    request: EntityInvocationRequest,
) -> PublicEntityInvocation {
    let entity = PublicAgentEntity {
        kind: match &request.entity {
            AgentEntity::Tool(_) => PublicAgentEntityKind::Tool,
            AgentEntity::ToolMiddleware(_) => PublicAgentEntityKind::ToolMiddleware,
        },
        name: request.entity.name().to_string(),
    };
    let call_mode = match request.call_mode {
        EntityCallMode::Synchronous => PublicEntityCallMode::Synchronous,
        EntityCallMode::Asynchronous => PublicEntityCallMode::Asynchronous,
        EntityCallMode::FireAndForget => PublicEntityCallMode::FireAndForget,
    };
    let operation = Some(match request.operation {
        EntityInvocationDescriptor::Tool(tool) => {
            PublicEntityInvocationOperation::Tool(PublicToolInvocationOperation {
                command_path: tool.command_path,
                has_stdin: tool.has_stdin,
                has_stdout: tool.has_stdout,
                declares_stdout: tool.declares_stdout,
                has_stderr: tool.has_stderr,
                declares_stderr: tool.declares_stderr,
            })
        }
    });
    PublicEntityInvocation {
        entity,
        start_index,
        call_mode,
        operation,
    }
}

pub async fn get_public_oplog_chunk(
    components: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    agent_type_name: Option<&AgentTypeName>,
    initial_component_revision: ComponentRevision,
    initial_oplog_index: OplogIndex,
    count: usize,
) -> Result<PublicOplogChunk, String> {
    let (chunk, _) = read_public_oplog_chunk(
        components,
        oplog_service,
        owned_agent_id,
        agent_mode,
        agent_type_name,
        initial_component_revision,
        initial_oplog_index,
        count,
        None,
        &mut InProcessChunk,
    )
    .await?;
    Ok(chunk)
}

/// Reads an oplog page for a remote reader. The page omits entries that are larger than
/// `limits.max_entry_bytes`, and ends early when the next entry does not fit in
/// `limits.max_bytes`.
pub async fn get_public_oplog_page(
    components: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    agent_type_name: Option<&AgentTypeName>,
    initial_component_revision: ComponentRevision,
    initial_oplog_index: OplogIndex,
    limits: PublicOplogPageLimits,
) -> Result<PublicOplogChunk<golem_api_grpc::proto::golem::worker::OplogPageEntry>, String> {
    let (chunk, _) = read_public_oplog_chunk(
        components,
        oplog_service,
        owned_agent_id,
        agent_mode,
        agent_type_name,
        initial_component_revision,
        initial_oplog_index,
        limits.count,
        None,
        &mut RemotePage::new(limits),
    )
    .await?;
    Ok(chunk)
}

/// Reads one oplog entry in full. `component_revision` is the revision to decode the entry with,
/// as an oplog page reports it for an omitted entry; without it, the oplog is scanned up to the
/// entry to find the revision.
pub async fn get_public_oplog_entry(
    components: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    agent_type_name: Option<&AgentTypeName>,
    oplog_index: OplogIndex,
    component_revision: Option<ComponentRevision>,
) -> Result<PublicOplogEntryWithIndex, WorkerExecutorError> {
    let last_index = oplog_service
        .get_last_index(owned_agent_id, agent_mode)
        .await?;
    if oplog_index < OplogIndex::INITIAL || oplog_index > last_index {
        return Err(WorkerExecutorError::invalid_request(format!(
            "agent {owned_agent_id} has no oplog entry at index {oplog_index}"
        )));
    }
    let component_revision = match component_revision {
        Some(component_revision) => component_revision,
        None => {
            find_component_revision_at(
                oplog_service.clone(),
                owned_agent_id,
                agent_mode,
                oplog_index,
            )
            .await?
        }
    };
    let chunk = get_public_oplog_chunk(
        components,
        oplog_service,
        owned_agent_id,
        agent_mode,
        agent_type_name,
        component_revision,
        oplog_index,
        1,
    )
    .await
    .map_err(WorkerExecutorError::unknown)?;
    chunk.entries.into_iter().next().ok_or_else(|| {
        WorkerExecutorError::unknown(format!(
            "agent {owned_agent_id} has no oplog entry at index {oplog_index}"
        ))
    })
}

/// Reads up to `count` oplog entries from `initial_oplog_index` and adds the entries that match
/// `filter` to the chunk, in the form that `builder` selects. The chunk ends early at the first
/// matching entry that does not fit; the cursor of the chunk then points to that entry, and the
/// returned flag is `true`.
#[allow(clippy::too_many_arguments)]
async fn read_public_oplog_chunk<B: ChunkBuilder>(
    components: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    agent_type_name: Option<&AgentTypeName>,
    initial_component_revision: ComponentRevision,
    initial_oplog_index: OplogIndex,
    count: usize,
    filter: Option<&Query>,
    builder: &mut B,
) -> Result<(PublicOplogChunk<B::Entry>, bool), String> {
    let initial_oplog_index = initial_oplog_index.max(OplogIndex::INITIAL);
    let last_index = oplog_service
        .get_last_index(owned_agent_id, agent_mode)
        .await
        .map_err(|error| error.to_string())?;
    let available = if initial_oplog_index <= last_index {
        last_index.as_u64() - initial_oplog_index.as_u64() + 1
    } else {
        0
    };
    let raw_entries = oplog_service
        .read_exact(
            owned_agent_id,
            agent_mode,
            initial_oplog_index,
            (count as u64).min(available),
        )
        .await
        .map_err(|error| error.to_string())?;

    let mut entries = Vec::new();
    let mut current_component_revision = initial_component_revision;
    let mut next_oplog_index = initial_oplog_index;
    let mut first_index_in_chunk = None;
    let mut page_full = false;

    let mut attribution_resolver =
        PublicOplogAttributionResolver::new(oplog_service.clone(), owned_agent_id, agent_mode);
    for (index, raw_entry) in &raw_entries {
        attribution_resolver.cache_entry(*index, raw_entry);
    }

    for (index, raw_entry) in raw_entries {
        let entry_component_revision = raw_entry
            .specifies_component_revision()
            .unwrap_or(current_component_revision);

        let attribution = attribution_resolver
            .attribution_for_entry(index, &raw_entry)
            .await?;
        let entry = PublicOplogEntry::from_oplog_entry(
            index,
            raw_entry,
            oplog_service.clone(),
            components.clone(),
            owned_agent_id,
            agent_mode,
            agent_type_name,
            entry_component_revision,
        )
        .await?;
        if filter.is_none_or(|query| entry.matches(query)) {
            let entry = PublicOplogEntryWithIndex {
                oplog_index: index,
                attribution,
                entry,
            };
            match builder.admit(entry, entry_component_revision)? {
                Some(chunk_entry) => entries.push(chunk_entry),
                None => {
                    page_full = true;
                    break;
                }
            }
        }

        if first_index_in_chunk.is_none() {
            first_index_in_chunk = Some(index);
        }
        current_component_revision = entry_component_revision;
        next_oplog_index = index.next();
    }

    Ok((
        PublicOplogChunk {
            entries,
            next_oplog_index,
            current_component_revision,
            first_index_in_chunk: first_index_in_chunk.unwrap_or(initial_oplog_index),
            last_index,
        },
        page_full,
    ))
}

pub struct PublicOplogSearchResult<E = PublicOplogEntryWithIndex> {
    pub entries: Vec<E>,
    pub next_oplog_index: OplogIndex,
    pub current_component_revision: ComponentRevision,
    pub last_index: OplogIndex,
    pub scanned_through_index: Option<OplogIndex>,
    pub scan_limit_reached: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PublicOplogSearchQuery<'a> {
    pub text: Option<&'a str>,
    pub from: Option<Timestamp>,
    pub to: Option<Timestamp>,
}

pub async fn search_public_oplog(
    component_service: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    agent_type_name: Option<&AgentTypeName>,
    initial_component_revision: ComponentRevision,
    initial_oplog_index: OplogIndex,
    count: usize,
    scan_limit: usize,
    query: PublicOplogSearchQuery<'_>,
) -> Result<PublicOplogSearchResult, String> {
    search_public_oplog_with(
        component_service,
        oplog_service,
        owned_agent_id,
        agent_mode,
        agent_type_name,
        initial_component_revision,
        initial_oplog_index,
        count,
        scan_limit,
        query,
        InProcessChunk,
    )
    .await
}

/// Searches the oplog for a remote reader. The result is an oplog page with the limits of
/// `get_public_oplog_page`; only the matching entries count against the limits.
pub async fn search_public_oplog_page(
    component_service: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    agent_type_name: Option<&AgentTypeName>,
    initial_component_revision: ComponentRevision,
    initial_oplog_index: OplogIndex,
    limits: PublicOplogPageLimits,
    scan_limit: usize,
    query: PublicOplogSearchQuery<'_>,
) -> Result<PublicOplogSearchResult<golem_api_grpc::proto::golem::worker::OplogPageEntry>, String> {
    search_public_oplog_with(
        component_service,
        oplog_service,
        owned_agent_id,
        agent_mode,
        agent_type_name,
        initial_component_revision,
        initial_oplog_index,
        limits.count,
        scan_limit,
        query,
        RemotePage::new(limits),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn search_public_oplog_with<B: ChunkBuilder>(
    component_service: Arc<dyn ComponentService>,
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    agent_type_name: Option<&AgentTypeName>,
    initial_component_revision: ComponentRevision,
    initial_oplog_index: OplogIndex,
    count: usize,
    scan_limit: usize,
    query: PublicOplogSearchQuery<'_>,
    mut builder: B,
) -> Result<PublicOplogSearchResult<B::Entry>, String> {
    let mut results = Vec::new();
    let mut current_index = initial_oplog_index.max(OplogIndex::INITIAL);
    let mut current_component_revision = initial_component_revision;
    let last_index = oplog_service
        .get_last_index(owned_agent_id, agent_mode)
        .await
        .map_err(|error| error.to_string())?;
    let parsed_query = query
        .text
        .filter(|text| !text.trim().is_empty())
        .map(Query::parse)
        .transpose()?;
    let mut scanned = 0usize;
    let mut scanned_through_index = None;
    let mut attribution_resolver =
        PublicOplogAttributionResolver::new(oplog_service.clone(), owned_agent_id, agent_mode);

    let mut page_full = false;
    'scan: while current_index <= last_index && results.len() < count && scanned < scan_limit {
        let available = last_index.as_u64() - current_index.as_u64() + 1;
        let chunk_size = 100
            .min(scan_limit.saturating_sub(scanned))
            .min(usize::try_from(available).unwrap_or(usize::MAX));
        let raw_entries = oplog_service
            .read_exact(owned_agent_id, agent_mode, current_index, chunk_size as u64)
            .await
            .map_err(|error| error.to_string())?;
        if raw_entries.is_empty() {
            break;
        }
        for (index, raw_entry) in &raw_entries {
            attribution_resolver.cache_entry(*index, raw_entry);
        }
        for (index, raw_entry) in raw_entries {
            let entry_component_revision = raw_entry
                .specifies_component_revision()
                .unwrap_or(current_component_revision);
            let timestamp = raw_entry.timestamp();
            if query.from.is_some_and(|from| timestamp < from)
                || query.to.is_some_and(|to| timestamp > to)
            {
                scanned = scanned.saturating_add(1);
                scanned_through_index = Some(index);
                current_index = index.next();
                current_component_revision = entry_component_revision;
                continue;
            }
            let attribution = attribution_resolver
                .attribution_for_entry(index, &raw_entry)
                .await?;
            let entry = PublicOplogEntry::from_oplog_entry(
                index,
                raw_entry,
                oplog_service.clone(),
                component_service.clone(),
                owned_agent_id,
                agent_mode,
                agent_type_name,
                entry_component_revision,
            )
            .await?;
            if parsed_query
                .as_ref()
                .is_none_or(|query| entry.matches(query))
            {
                let entry = PublicOplogEntryWithIndex {
                    oplog_index: index,
                    attribution,
                    entry,
                };
                match builder.admit(entry, entry_component_revision)? {
                    Some(entry) => results.push(entry),
                    None => {
                        page_full = true;
                        break 'scan;
                    }
                }
            }
            scanned = scanned.saturating_add(1);
            scanned_through_index = Some(index);
            current_index = index.next();
            current_component_revision = entry_component_revision;
            if results.len() >= count {
                break 'scan;
            }
        }
    }
    let scan_limit_reached = !page_full && scanned >= scan_limit && current_index <= last_index;

    Ok(PublicOplogSearchResult {
        entries: results,
        next_oplog_index: current_index,
        current_component_revision,
        last_index,
        scanned_through_index,
        scan_limit_reached,
    })
}

pub async fn find_component_revision_at(
    oplog_service: Arc<dyn OplogService>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    start: OplogIndex,
) -> Result<ComponentRevision, WorkerExecutorError> {
    let mut initial_component_revision = ComponentRevision::INITIAL;
    let last_oplog_index = oplog_service
        .get_last_index(owned_agent_id, agent_mode)
        .await?;
    const BATCH_SIZE: u64 = 256;
    let end = start.min(last_oplog_index.next());
    let mut current = OplogIndex::INITIAL;
    while current < end {
        let count = (end.as_u64() - current.as_u64()).min(BATCH_SIZE);
        let entries = oplog_service
            .read_exact(owned_agent_id, agent_mode, current, count)
            .await?;
        for entry in entries.into_values() {
            if let Some(revision) = entry.specifies_component_revision() {
                initial_component_revision = revision;
            }
        }
        current = OplogIndex::from_u64(current.as_u64() + count);
    }

    Ok(initial_component_revision)
}

#[async_trait]
pub trait PublicOplogEntryOps: Sized {
    async fn from_oplog_entry(
        oplog_index: OplogIndex,
        value: OplogEntry,
        oplog_service: Arc<dyn OplogService>,
        components: Arc<dyn ComponentService>,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        agent_type: Option<&AgentTypeName>,
        component_revision: ComponentRevision,
    ) -> Result<Self, String>;
}

fn host_response_to_public_value(response: HostResponse) -> Result<TypedSchemaValue, String> {
    match response {
        HostResponse::EntityInvocation(HostResponseEntityInvocation { result: Ok(value) }) => {
            Ok(value)
        }
        response => response
            .into_typed_schema_value()
            .map_err(|error| error.to_string()),
    }
}

#[async_trait]
impl PublicOplogEntryOps for PublicOplogEntry {
    async fn from_oplog_entry(
        oplog_index: OplogIndex,
        value: OplogEntry,
        oplog_service: Arc<dyn OplogService>,
        components: Arc<dyn ComponentService>,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        agent_type_name: Option<&AgentTypeName>,
        component_revision: ComponentRevision,
    ) -> Result<Self, String> {
        let owner_kind = if OwnerKind::is_reserved_instance_name(&owned_agent_id.agent_id.agent_id)
        {
            OwnerKind::EphemeralExternalTool
        } else {
            OwnerKind::ComponentAgent
        };
        match value {
            OplogEntry::Create {
                timestamp,
                parameters,
            } => {
                let golem_common::model::oplog::CreateParameters {
                    agent_id,
                    owner_kind,
                    agent_mode,
                    component_revision,
                    env,
                    environment_id,
                    created_by,
                    parent,
                    component_size,
                    initial_total_linear_memory_size,
                    initial_active_plugins,
                    local_agent_config,
                    original_phantom_id,
                    instance_id,
                } = *parameters;
                let metadata = components
                    .get_metadata(
                        owned_agent_id.agent_id.component_id,
                        Some(component_revision),
                    )
                    .await
                    .map_err(|err| err.to_string())?;

                let initial_plugins = metadata
                    .metadata
                    .owner_plugins(owner_kind, agent_type_name)
                    .unwrap_or_default()
                    .iter()
                    .filter(|&p| initial_active_plugins.contains(&p.environment_plugin_grant_id))
                    .cloned()
                    .map(make_plugin_installation_description)
                    .collect();

                let local_agent_config = local_agent_config
                    .into_iter()
                    .map(|lac| {
                        let typed =
                            lac.enrich_with_type(&metadata.metadata, owner_kind, agent_type_name)?;
                        Ok::<_, String>(PublicTypedAgentConfigEntry {
                            path: typed.path,
                            value: typed.value,
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;

                Ok(PublicOplogEntry::Create(CreateParams {
                    timestamp,
                    agent_id,
                    owner_kind,
                    agent_mode,
                    component_revision,
                    env: env.into_iter().collect(),
                    environment_id,
                    created_by,
                    parent,
                    component_size,
                    initial_total_linear_memory_size,
                    initial_active_plugins: initial_plugins,
                    local_agent_config,
                    original_phantom_id,
                    instance_id,
                }))
            }
            OplogEntry::Start {
                timestamp,
                parent_start_index,
                function_name,
                invocation_id,
                observational_owner,
                request,
                durable_function_type,
                span_started,
                denial,
            } => {
                let request_value = if let Some(request_payload) = request {
                    let host_request: HostRequest = oplog_service
                        .download_payload(owned_agent_id, agent_mode, request_payload)
                        .await?;

                    let request_value = match host_request {
                        HostRequest::EntityInvocation(request) => request.input,
                        HostRequest::McpToolCall(request) => request.input,
                        HostRequest::GolemRpcInvoke(inner) => HostRequest::GolemRpcInvoke(
                            enrich_golem_rpc_invoke(components, inner).await,
                        )
                        .into_typed_schema_value()
                        .map_err(|error| error.to_string())?,
                        HostRequest::GolemRpcScheduledInvocation(inner) => {
                            HostRequest::GolemRpcScheduledInvocation(
                                enrich_golem_rpc_scheduled_invocation(components, inner).await,
                            )
                            .into_typed_schema_value()
                            .map_err(|error| error.to_string())?
                        }
                        other => other
                            .into_typed_schema_value()
                            .map_err(|error| error.to_string())?,
                    };
                    Some(request_value)
                } else {
                    None
                };

                Ok(PublicOplogEntry::Start(StartParams {
                    timestamp,
                    parent_start_index,
                    function_name: function_name.to_string(),
                    invocation_id,
                    observational_owner,
                    request: request_value,
                    durable_function_type: durable_function_type.into(),
                    span_started: span_started.map(|span| public_span_started(*span)),
                    denial,
                }))
            }
            OplogEntry::End {
                timestamp,
                start_index,
                response,
                forced_commit,
                span_finished,
                span_attributes,
            } => {
                let response_value = if let Some(response_payload) = response {
                    let host_response: HostResponse = oplog_service
                        .download_payload(owned_agent_id, agent_mode, response_payload)
                        .await?;
                    Some(host_response_to_public_value(host_response)?)
                } else {
                    None
                };

                Ok(PublicOplogEntry::End(EndParams {
                    timestamp,
                    start_index,
                    response: response_value,
                    forced_commit,
                    span_finished: span_finished.map(public_span_finished),
                    span_attributes: span_attributes.map(public_span_attributes),
                }))
            }
            OplogEntry::Cancelled {
                timestamp,
                start_index,
                partial,
                span_finished,
            } => {
                let partial_value = if let Some(partial_payload) = partial {
                    let host_response: HostResponse = oplog_service
                        .download_payload(owned_agent_id, agent_mode, partial_payload)
                        .await?;
                    Some(host_response_to_public_value(host_response)?)
                } else {
                    None
                };

                Ok(PublicOplogEntry::Cancelled(CancelledParams {
                    timestamp,
                    start_index,
                    partial: partial_value,
                    span_finished: span_finished.map(public_span_finished),
                }))
            }
            OplogEntry::CompletionDiscarded {
                timestamp,
                start_index,
            } => Ok(PublicOplogEntry::CompletionDiscarded(
                CompletionDiscardedParams {
                    timestamp,
                    start_index,
                },
            )),
            OplogEntry::CompletionDelivered {
                timestamp,
                start_index,
            } => Ok(PublicOplogEntry::CompletionDelivered(
                CompletionDeliveredParams {
                    timestamp,
                    start_index,
                },
            )),
            OplogEntry::AgentInvocationStarted {
                timestamp,
                idempotency_key,
                payload,
                trace_id,
                trace_states,
                invocation_context,
                wallet_pin,
            } => {
                let invocation_payload: AgentInvocationPayload = oplog_service
                    .download_payload(owned_agent_id, agent_mode, payload)
                    .await?;

                let invocation_context_stack = InvocationContextStack::from_oplog_data(
                    trace_id,
                    trace_states,
                    invocation_context,
                );
                let invocation = AgentInvocation::from_parts(
                    idempotency_key,
                    invocation_payload,
                    invocation_context_stack,
                );
                let public_invocation = agent_invocation_to_public(
                    components.clone(),
                    owned_agent_id,
                    component_revision,
                    invocation,
                )
                .await?;

                Ok(PublicOplogEntry::AgentInvocationStarted(
                    AgentInvocationStartedParams {
                        timestamp,
                        invocation: public_invocation,
                        wallet_pin: golem_common::model::card::PublicInvocationWalletPin {
                            wallet_token: wallet_pin.wallet_token,
                            scope_card_id: wallet_pin.scope_card_id,
                        },
                    },
                ))
            }
            OplogEntry::AgentInvocationFinished {
                timestamp,
                result,
                method_name,
                consumed_fuel,
                component_revision: entry_component_revision,
            } => {
                let invocation_result: AgentInvocationResult = oplog_service
                    .download_payload(owned_agent_id, agent_mode, result)
                    .await?;

                let public_result = agent_invocation_result_to_public(
                    components.clone(),
                    owned_agent_id,
                    component_revision,
                    method_name.clone(),
                    invocation_result,
                )
                .await?;

                Ok(PublicOplogEntry::AgentInvocationFinished(
                    AgentInvocationFinishedParams {
                        timestamp,
                        result: public_result,
                        method_name,
                        consumed_fuel,
                        component_revision: entry_component_revision,
                    },
                ))
            }
            OplogEntry::Suspend { timestamp } => {
                Ok(PublicOplogEntry::Suspend(SuspendParams { timestamp }))
            }
            OplogEntry::Error {
                timestamp,
                kind,
                error,
                retry_from,
                retry_policy_state,
                ..
            } => Ok(PublicOplogEntry::Error(ErrorParams {
                timestamp,
                kind,
                error: error.to_string(""),
                retry_from,
                retry_policy_state: retry_policy_state.map(Into::into),
            })),
            OplogEntry::RecoverySucceeded { timestamp } => Ok(PublicOplogEntry::RecoverySucceeded(
                RecoverySucceededParams { timestamp },
            )),
            OplogEntry::Jump {
                timestamp, jump, ..
            } => Ok(PublicOplogEntry::Jump(JumpParams { timestamp, jump })),
            OplogEntry::Interrupted { timestamp } => {
                Ok(PublicOplogEntry::Interrupted(InterruptedParams {
                    timestamp,
                }))
            }
            OplogEntry::Exited { timestamp } => {
                Ok(PublicOplogEntry::Exited(ExitedParams { timestamp }))
            }
            OplogEntry::PendingAgentInvocation {
                timestamp,
                idempotency_key,
                payload,
                trace_id,
                trace_states,
                invocation_context,
            } => {
                let invocation_payload: AgentInvocationPayload = oplog_service
                    .download_payload(owned_agent_id, agent_mode, payload)
                    .await?;

                let invocation_context_stack = InvocationContextStack::from_oplog_data(
                    trace_id,
                    trace_states,
                    invocation_context,
                );
                let invocation = AgentInvocation::from_parts(
                    idempotency_key,
                    invocation_payload,
                    invocation_context_stack,
                );
                let public_invocation = agent_invocation_to_public(
                    components.clone(),
                    owned_agent_id,
                    component_revision,
                    invocation,
                )
                .await?;

                Ok(PublicOplogEntry::PendingAgentInvocation(
                    PendingAgentInvocationParams {
                        timestamp,
                        invocation: public_invocation,
                    },
                ))
            }
            OplogEntry::PendingUpdate {
                timestamp,
                description,
                update_attempt_index,
            } => {
                let target_revision = *description.target_revision();
                let public_description = match description {
                    UpdateDescription::Automatic { .. } => {
                        PublicUpdateDescription::Automatic(Empty {})
                    }
                    UpdateDescription::SnapshotAssistedAutomatic { .. } => {
                        PublicUpdateDescription::SnapshotAssistedAutomatic(
                            SnapshotAssistedAutomaticUpdateParameters {},
                        )
                    }
                    UpdateDescription::SnapshotBased {
                        payload,
                        mime_type,
                        filesystem_snapshot,
                        ..
                    } => {
                        let bytes = oplog_service
                            .download_payload(owned_agent_id, agent_mode, payload)
                            .await?;
                        PublicUpdateDescription::SnapshotBased(SnapshotBasedUpdateParameters {
                            payload: bytes,
                            mime_type,
                            filesystem_snapshot: filesystem_snapshot.map(String::from),
                        })
                    }
                };
                Ok(PublicOplogEntry::PendingUpdate(PendingUpdateParams {
                    timestamp,
                    target_revision,
                    description: public_description,
                    update_attempt_index: update_attempt_index.unwrap_or(oplog_index),
                }))
            }
            OplogEntry::SuccessfulUpdate {
                timestamp,
                target_revision,
                new_component_size,
                new_total_linear_memory_size: _,
                new_active_plugins,
                snapshot_assisted_details,
            } => {
                let metadata = components
                    .get_metadata(owned_agent_id.agent_id.component_id, Some(target_revision))
                    .await
                    .map_err(|err| err.to_string())?;

                let new_plugins = agent_type_name
                    .and_then(|t| metadata.metadata.agent_type_plugins(t))
                    .unwrap_or_default()
                    .iter()
                    .filter(|&p| new_active_plugins.contains(&p.environment_plugin_grant_id))
                    .cloned()
                    .map(make_plugin_installation_description)
                    .collect();

                Ok(PublicOplogEntry::SuccessfulUpdate(SuccessfulUpdateParams {
                    timestamp,
                    target_revision,
                    new_component_size,
                    new_active_plugins: new_plugins,
                    snapshot_assisted_details: snapshot_assisted_details.map(|details| {
                        PublicSnapshotAssistedUpdateDetails {
                            pending_update_index: details.pending_update_index,
                            source_component_revision: details.source_component_revision,
                            source_revision_start_index: details.source_revision_start_index,
                            snapshot_index: details.snapshot_index,
                        }
                    }),
                }))
            }
            OplogEntry::FailedUpdate {
                timestamp,
                target_revision,
                details,
                snapshot_assisted_details,
                update_attempt_index,
                snapshot_fault: _,
            } => Ok(PublicOplogEntry::FailedUpdate(FailedUpdateParams {
                timestamp,
                target_revision,
                details,
                update_attempt_index,
                snapshot_assisted_details: snapshot_assisted_details.map(|details| {
                    PublicFailedSnapshotAssistedUpdateDetails {
                        pending_update_index: details.pending_update_index,
                        source_component_revision: details.source_component_revision,
                        source_revision_start_index: details.source_revision_start_index,
                        snapshot_index: details.snapshot_index,
                    }
                }),
            })),
            OplogEntry::GrowMemory { timestamp, delta } => {
                Ok(PublicOplogEntry::GrowMemory(GrowMemoryParams {
                    timestamp,
                    delta,
                }))
            }
            OplogEntry::CreateResource {
                timestamp,
                id,
                resource_type_id,
                ..
            } => Ok(PublicOplogEntry::CreateResource(CreateResourceParams {
                timestamp,
                id,
                name: resource_type_id.name,
                owner: resource_type_id.owner,
            })),
            OplogEntry::DropResource {
                timestamp,
                id,
                resource_type_id,
                ..
            } => Ok(PublicOplogEntry::DropResource(DropResourceParams {
                timestamp,
                id,
                name: resource_type_id.name,
                owner: resource_type_id.owner,
            })),

            OplogEntry::Log {
                timestamp,
                level,
                context,
                message,
                trace_context,
                ..
            } => Ok(PublicOplogEntry::Log(LogParams {
                timestamp,
                level,
                context,
                message,
                trace_context,
            })),
            OplogEntry::Restart { timestamp } => {
                Ok(PublicOplogEntry::Restart(RestartParams { timestamp }))
            }
            OplogEntry::Resumed { timestamp } => {
                Ok(PublicOplogEntry::Resumed(ResumedParams { timestamp }))
            }
            OplogEntry::ActivatePlugin {
                timestamp,
                plugin_grant_id,
            } => {
                let metadata = components
                    .get_metadata(
                        owned_agent_id.agent_id.component_id,
                        Some(component_revision),
                    )
                    .await
                    .map_err(|err| err.to_string())?;

                let plugin_installation = metadata
                    .metadata
                    .owner_plugins(owner_kind, agent_type_name)
                    .and_then(|plugins| {
                        plugins
                            .iter()
                            .find(|p| p.environment_plugin_grant_id == plugin_grant_id)
                    })
                    .cloned()
                    .ok_or("plugin not found in metadata".to_string())?;

                let desc = make_plugin_installation_description(plugin_installation);
                Ok(PublicOplogEntry::ActivatePlugin(ActivatePluginParams {
                    timestamp,
                    plugin: desc,
                }))
            }
            OplogEntry::DeactivatePlugin {
                timestamp,
                plugin_grant_id,
            } => {
                let metadata = components
                    .get_metadata(
                        owned_agent_id.agent_id.component_id,
                        Some(component_revision),
                    )
                    .await
                    .map_err(|err| err.to_string())?;

                let plugin_installation = metadata
                    .metadata
                    .owner_plugins(owner_kind, agent_type_name)
                    .and_then(|plugins| {
                        plugins
                            .iter()
                            .find(|p| p.environment_plugin_grant_id == plugin_grant_id)
                    })
                    .cloned()
                    .ok_or("plugin not found in metadata".to_string())?;

                let desc = make_plugin_installation_description(plugin_installation);
                Ok(PublicOplogEntry::DeactivatePlugin(DeactivatePluginParams {
                    timestamp,
                    plugin: desc,
                }))
            }
            OplogEntry::Revert {
                timestamp,
                dropped_region,
            } => Ok(PublicOplogEntry::Revert(RevertParams {
                timestamp,
                dropped_region,
            })),
            OplogEntry::CancelPendingInvocation {
                timestamp,
                idempotency_key,
            } => Ok(PublicOplogEntry::CancelPendingInvocation(
                CancelPendingInvocationParams {
                    timestamp,
                    idempotency_key,
                },
            )),
            OplogEntry::BeginRemoteTransaction {
                timestamp,
                transaction_id,
                ..
            } => Ok(PublicOplogEntry::BeginRemoteTransaction(
                BeginRemoteTransactionParams {
                    timestamp,
                    transaction_id,
                },
            )),
            OplogEntry::PreCommitRemoteTransaction {
                timestamp,
                begin_index,
            } => Ok(PublicOplogEntry::PreCommitRemoteTransaction(
                PreCommitRemoteTransactionParams {
                    timestamp,
                    begin_index,
                },
            )),
            OplogEntry::PreRollbackRemoteTransaction {
                timestamp,
                begin_index,
            } => Ok(PublicOplogEntry::PreRollbackRemoteTransaction(
                PreRollbackRemoteTransactionParams {
                    timestamp,
                    begin_index,
                },
            )),
            OplogEntry::CommittedRemoteTransaction {
                timestamp,
                begin_index,
            } => Ok(PublicOplogEntry::CommittedRemoteTransaction(
                CommittedRemoteTransactionParams {
                    timestamp,
                    begin_index,
                },
            )),
            OplogEntry::RolledBackRemoteTransaction {
                timestamp,
                begin_index,
            } => Ok(PublicOplogEntry::RolledBackRemoteTransaction(
                RolledBackRemoteTransactionParams {
                    timestamp,
                    begin_index,
                },
            )),
            OplogEntry::Snapshot {
                timestamp,
                data,
                mime_type,
                filesystem_snapshot,
                ..
            } => {
                let bytes: Vec<u8> = oplog_service
                    .download_payload(owned_agent_id, agent_mode, data)
                    .await?;

                let snapshot_data = raw_snapshot_to_public(RawSnapshotData {
                    data: bytes,
                    mime_type,
                });

                Ok(PublicOplogEntry::Snapshot(SnapshotParams {
                    timestamp,
                    data: snapshot_data,
                    filesystem_snapshot: filesystem_snapshot.map(String::from),
                }))
            }
            OplogEntry::SnapshotConfirmed {
                timestamp,
                filesystem_snapshot,
            } => Ok(PublicOplogEntry::SnapshotConfirmed(
                SnapshotConfirmedParams {
                    timestamp,
                    filesystem_snapshot: filesystem_snapshot.into(),
                },
            )),
            OplogEntry::OplogProcessorCheckpoint {
                timestamp,
                plugin_grant_id,
                target_agent_id,
                confirmed_up_to,
                sending_up_to,
                last_batch_start,
            } => {
                let metadata = components
                    .get_metadata(
                        owned_agent_id.agent_id.component_id,
                        Some(component_revision),
                    )
                    .await
                    .map_err(|err| err.to_string())?;

                let plugin_installation = metadata
                    .metadata
                    .owner_plugins(owner_kind, agent_type_name)
                    .and_then(|plugins| {
                        plugins
                            .iter()
                            .find(|p| p.environment_plugin_grant_id == plugin_grant_id)
                    })
                    .cloned()
                    .ok_or("plugin not found in metadata".to_string())?;

                let desc = make_plugin_installation_description(plugin_installation);
                Ok(PublicOplogEntry::OplogProcessorCheckpoint(
                    OplogProcessorCheckpointParams {
                        timestamp,
                        plugin: desc,
                        target_agent_id,
                        confirmed_up_to,
                        sending_up_to,
                        last_batch_start,
                    },
                ))
            }
            OplogEntry::SetRetryPolicy {
                timestamp, policy, ..
            } => Ok(PublicOplogEntry::SetRetryPolicy(SetRetryPolicyParams {
                timestamp,
                policy: (*policy).into(),
            })),
            OplogEntry::RemoveRetryPolicy {
                timestamp, name, ..
            } => Ok(PublicOplogEntry::RemoveRetryPolicy(
                RemoveRetryPolicyParams { timestamp, name },
            )),
            OplogEntry::CardRevoked {
                timestamp,
                queued_event_index,
                card_id,
                wallet_generation,
                ..
            } => Ok(PublicOplogEntry::CardRevoked(CardRevokedParams {
                timestamp,
                queued_event_index,
                card_id,
                wallet_generation,
            })),
            OplogEntry::CardExpired {
                timestamp,
                card_id,
                wallet_generation,
                ..
            } => Ok(PublicOplogEntry::CardExpired(CardExpiredParams {
                timestamp,
                card_id,
                wallet_generation,
            })),
            OplogEntry::HostStreamFrame {
                timestamp,
                parent_start_index,
                kind,
                payload,
            } => {
                let host_request: HostRequest = oplog_service
                    .download_payload(owned_agent_id, agent_mode, payload)
                    .await?;

                Ok(PublicOplogEntry::HostStreamFrame(HostStreamFrameParams {
                    timestamp,
                    parent_start_index,
                    kind,
                    payload: host_request
                        .into_typed_schema_value()
                        .map_err(|e| e.to_string())?,
                }))
            }
            OplogEntry::StreamRegistered {
                timestamp, record, ..
            } => {
                let record = oplog_service
                    .download_payload(owned_agent_id, agent_mode, record)
                    .await?;
                Ok(PublicOplogEntry::StreamRegistered(StreamRegisteredParams {
                    timestamp,
                    record: record
                        .into_typed_schema_value()
                        .map_err(|e| e.to_string())?,
                }))
            }
            OplogEntry::ToolAttachmentControl {
                timestamp,
                attachment,
                transition,
                ..
            } => Ok(PublicOplogEntry::ToolAttachmentControl(
                golem_common::model::oplog::public_oplog_entry::ToolAttachmentControlParams {
                    timestamp,
                    attachment: attachment
                        .into_typed_schema_value()
                        .map_err(|error| error.to_string())?,
                    transition: transition
                        .into_typed_schema_value()
                        .map_err(|error| error.to_string())?,
                },
            )),
            OplogEntry::ToolAttachmentRead {
                timestamp,
                observation,
                payload,
                ..
            } => {
                let payload = match payload {
                    Some(payload) => Some(
                        oplog_service
                            .download_payload(owned_agent_id, agent_mode, payload)
                            .await?,
                    ),
                    None => None,
                };
                Ok(PublicOplogEntry::ToolAttachmentRead(
                    golem_common::model::oplog::public_oplog_entry::ToolAttachmentReadParams {
                        timestamp,
                        observation: (*observation)
                            .into_typed_schema_value()
                            .map_err(|error| error.to_string())?,
                        payload,
                    },
                ))
            }
            OplogEntry::StreamItems {
                timestamp, record, ..
            } => {
                let record = oplog_service
                    .download_payload(owned_agent_id, agent_mode, record)
                    .await?;
                Ok(PublicOplogEntry::StreamItems(StreamItemsParams {
                    timestamp,
                    record: record
                        .into_typed_schema_value()
                        .map_err(|e| e.to_string())?,
                }))
            }
            OplogEntry::StreamEnd {
                timestamp, record, ..
            } => {
                let record = oplog_service
                    .download_payload(owned_agent_id, agent_mode, record)
                    .await?;
                Ok(PublicOplogEntry::StreamEnd(StreamEndParams {
                    timestamp,
                    record: record
                        .into_typed_schema_value()
                        .map_err(|e| e.to_string())?,
                }))
            }
            OplogEntry::StreamCancel {
                timestamp, record, ..
            } => {
                let record = oplog_service
                    .download_payload(owned_agent_id, agent_mode, record)
                    .await?;
                Ok(PublicOplogEntry::StreamCancel(StreamCancelParams {
                    timestamp,
                    record: record
                        .into_typed_schema_value()
                        .map_err(|e| e.to_string())?,
                }))
            }
            OplogEntry::StreamSession {
                timestamp, record, ..
            } => {
                let record = oplog_service
                    .download_payload(owned_agent_id, agent_mode, record)
                    .await?;
                Ok(PublicOplogEntry::StreamSession(StreamSessionParams {
                    timestamp,
                    record: record
                        .into_typed_schema_value()
                        .map_err(|e| e.to_string())?,
                }))
            }
            OplogEntry::CardEventQueued {
                timestamp, event, ..
            } => Ok(PublicOplogEntry::CardEventQueued(CardEventQueuedParams {
                timestamp,
                event: (*event).into(),
            })),
            OplogEntry::CardInstalled {
                timestamp,
                queued_event_index,
                card,
                wallet_generation,
                ..
            } => Ok(PublicOplogEntry::CardInstalled(CardInstalledParams {
                timestamp,
                queued_event_index,
                card_id: card.card_id(),
                wallet_generation,
            })),
            OplogEntry::CardInstallFailed {
                timestamp,
                queued_event_index,
                card_id,
                reason,
                ..
            } => Ok(PublicOplogEntry::CardInstallFailed(
                CardInstallFailedParams {
                    timestamp,
                    queued_event_index,
                    card_id,
                    reason,
                },
            )),
            OplogEntry::CardDerived {
                timestamp,
                card,
                wallet_generation,
                ..
            } => Ok(PublicOplogEntry::CardDerived(CardDerivedParams {
                timestamp,
                card_id: card.card_id(),
                parent_ids: card.parent_ids().to_vec(),
                wallet_generation,
            })),
            OplogEntry::CardTransferStarted {
                timestamp,
                transfer_id,
                card_id,
                target_holder,
                source_wallet_generation,
                ..
            } => Ok(PublicOplogEntry::CardTransferStarted(
                CardTransferStartedParams {
                    timestamp,
                    transfer_id,
                    card_id,
                    target_holder,
                    source_wallet_generation,
                },
            )),
            OplogEntry::CardTransferred {
                timestamp,
                transfer_id,
                source_card_id,
                installed_card_id,
                target_holder,
                target_wallet_generation,
                ..
            } => Ok(PublicOplogEntry::CardTransferred(CardTransferredParams {
                timestamp,
                transfer_id,
                source_card_id,
                installed_card_id,
                target_holder,
                target_wallet_generation,
            })),
            OplogEntry::CardRevokedCascade {
                timestamp,
                revoked_card_ids,
                local_wallet_generation,
                ..
            } => Ok(PublicOplogEntry::CardRevokedCascade(
                CardRevokedCascadeParams {
                    timestamp,
                    revoked_card_ids,
                    local_wallet_generation,
                },
            )),
            OplogEntry::CardTransferConfirmed {
                timestamp,
                transfer_id,
                source_card_id,
                installed_card_id,
                target_holder,
                ..
            } => Ok(PublicOplogEntry::CardTransferConfirmed(
                CardTransferConfirmedParams {
                    timestamp,
                    transfer_id,
                    source_card_id,
                    installed_card_id,
                    target_holder,
                },
            )),
        }
    }
}

fn raw_snapshot_to_public(snapshot: RawSnapshotData) -> PublicSnapshotData {
    if snapshot.mime_type == "application/json" {
        match serde_json::from_slice(&snapshot.data) {
            Ok(json_value) => PublicSnapshotData::Json(JsonSnapshotData { data: json_value }),
            Err(_) => PublicSnapshotData::Raw(snapshot),
        }
    } else if snapshot.mime_type.starts_with("multipart/mixed") {
        parse_multipart_snapshot(snapshot)
    } else {
        PublicSnapshotData::Raw(snapshot)
    }
}

fn parse_multipart_snapshot(snapshot: RawSnapshotData) -> PublicSnapshotData {
    use golem_common::base_model::oplog::multipart::{extract_boundary, parse_multipart_mixed};

    let boundary = match extract_boundary(&snapshot.mime_type) {
        Some(b) => b.to_string(),
        None => return PublicSnapshotData::Raw(snapshot),
    };

    let parsed = match parse_multipart_mixed(&boundary, &snapshot.data) {
        Some(parts) => parts,
        None => return PublicSnapshotData::Raw(snapshot),
    };

    let parts = parsed
        .iter()
        .map(|p| {
            let name = p.name.clone().unwrap_or_default();
            let content_type = p.content_type.clone().unwrap_or_default();
            let data = if content_type == "application/json" {
                match serde_json::from_slice(p.body) {
                    Ok(json_value) => {
                        MultipartPartData::Json(JsonSnapshotData { data: json_value })
                    }
                    Err(_) => MultipartPartData::Raw(RawSnapshotData {
                        data: p.body.to_vec(),
                        mime_type: content_type.clone(),
                    }),
                }
            } else {
                MultipartPartData::Raw(RawSnapshotData {
                    data: p.body.to_vec(),
                    mime_type: content_type.clone(),
                })
            };
            MultipartSnapshotPart {
                name,
                content_type,
                data,
            }
        })
        .collect();

    PublicSnapshotData::Multipart(MultipartSnapshotData {
        mime_type: snapshot.mime_type,
        parts,
    })
}

async fn try_resolve_agent_id(
    component_service: Arc<dyn ComponentService>,
    agent_id: &AgentId,
) -> Option<ParsedAgentId> {
    if let Ok(component) = component_service
        .get_metadata(agent_id.component_id, None)
        .await
    {
        ParsedAgentId::parse(&agent_id.agent_id, &component.metadata).ok()
    } else {
        None
    }
}

async fn enrich_golem_rpc_invoke(
    components: Arc<dyn ComponentService>,
    mut payload: HostRequestGolemRpcInvoke,
) -> HostRequestGolemRpcInvoke {
    let agent_id = try_resolve_agent_id(components, &payload.remote_agent_id).await;
    payload.remote_agent_type = agent_id
        .as_ref()
        .map(|agent_id| agent_id.agent_type.clone());
    payload.remote_agent_parameters = agent_id.map(|agent_id| agent_id.parameters);
    payload
}

async fn enrich_golem_rpc_scheduled_invocation(
    components: Arc<dyn ComponentService>,
    mut payload: HostRequestGolemRpcScheduledInvocation,
) -> HostRequestGolemRpcScheduledInvocation {
    let agent_id = try_resolve_agent_id(components, &payload.remote_agent_id).await;
    payload.remote_agent_type = agent_id
        .as_ref()
        .map(|agent_id| agent_id.agent_type.clone());
    payload.remote_agent_parameters = agent_id.map(|agent_id| agent_id.parameters);
    payload
}

fn resolve_agent_type_from_worker_name<'a>(
    metadata: &'a golem_common::model::component_metadata::ComponentMetadata,
    worker_name: &str,
) -> Option<&'a golem_common::schema::agent::AgentTypeSchema> {
    ParsedAgentId::parse_agent_type_name(worker_name)
        .ok()
        .and_then(|type_name| metadata.find_agent_type_by_name_ref(&type_name))
}

/// A schema-native empty value (`()`), used as the best-effort fallback when
/// the driving schema cannot be resolved from the component metadata. Mirrors
/// the previous `DataValue::Tuple(empty)` fallback in the legacy renderer.
fn empty_typed_schema_value() -> TypedSchemaValue {
    TypedSchemaValue::new(
        SchemaGraph::anonymous(SchemaType::tuple(Vec::new())),
        SchemaValue::Tuple {
            elements: Vec::new(),
        },
    )
}

/// Build the self-contained graph of a public typed value: `root` together with
/// the named definitions it reaches in the agent type's definition registry.
/// Agent schemas refer to named types (records, variants, ...) through
/// `SchemaType::Ref`, so a graph without these definitions cannot be rendered.
fn self_contained_graph(registry: &SchemaGraph, root: SchemaType) -> SchemaGraph {
    SchemaGraph {
        defs: reachable_defs(registry, &root),
        root,
    }
}

/// Pair a schema-native invocation **input** value (a parameter record, see
/// [`crate::worker::invocation::lower_invocation`]) with the record schema
/// derived from the agent's declared [`InputSchema`]. `registry` is the agent
/// type's definition registry that the input schema's references resolve in.
///
/// The recorded value is caller-only: auto-injected fields (e.g. the principal)
/// travel out of band and are not part of it, so they are excluded from the
/// derived record schema to keep the schema and value arities aligned.
fn input_value_to_typed_schema_value(
    registry: &SchemaGraph,
    input_schema: &InputSchema,
    value: SchemaValue,
) -> Result<TypedSchemaValue, String> {
    let fields = input_schema
        .fields()
        .iter()
        .filter(|field| matches!(field.source, FieldSource::UserSupplied))
        .map(|field| NamedFieldType {
            name: field.name.clone(),
            body: field.schema.clone(),
            metadata: field.metadata.clone(),
        })
        .collect();
    Ok(TypedSchemaValue::new(
        self_contained_graph(registry, SchemaType::record(fields)),
        value,
    ))
}

/// Pair a schema-native invocation **output** value with the schema derived
/// from the agent method's declared [`OutputSchema`]. `registry` is the agent
/// type's definition registry that the output schema's references resolve in.
/// A `unit` output is represented by the canonical empty tuple (see
/// [`crate::worker::invocation::decode_invoke_output`]).
fn output_value_to_typed_schema_value(
    registry: &SchemaGraph,
    output_schema: &OutputSchema,
    value: SchemaValue,
) -> Result<TypedSchemaValue, String> {
    let root = match output_schema.schema() {
        Some(ty) => ty.clone(),
        None => SchemaType::tuple(Vec::new()),
    };
    Ok(TypedSchemaValue::new(
        self_contained_graph(registry, root),
        value,
    ))
}

async fn agent_invocation_to_public(
    components: Arc<dyn ComponentService>,
    owned_agent_id: &OwnedAgentId,
    component_revision: ComponentRevision,
    invocation: AgentInvocation,
) -> Result<PublicAgentInvocation, String> {
    match invocation {
        AgentInvocation::AgentInitialization {
            idempotency_key,
            input,
            invocation_context,
            ..
        } => {
            let metadata = components
                .get_metadata(
                    owned_agent_id.agent_id.component_id,
                    Some(component_revision),
                )
                .await
                .map_err(|err| err.to_string())?;

            let agent_type = resolve_agent_type_from_worker_name(
                &metadata.metadata,
                &owned_agent_id.agent_id.agent_id,
            );

            let constructor_parameters = match agent_type {
                Some(agent_type) => input_value_to_typed_schema_value(
                    &agent_type.schema,
                    &agent_type.constructor.input_schema,
                    input,
                )
                .unwrap_or_else(|_| empty_typed_schema_value()),
                None => empty_typed_schema_value(),
            };

            let span_data = invocation_context.to_oplog_data();

            Ok(PublicAgentInvocation::AgentInitialization(
                AgentInitializationParameters {
                    idempotency_key,
                    constructor_parameters,
                    trace_id: invocation_context.trace_id.clone(),
                    trace_states: invocation_context.trace_states.clone(),
                    invocation_context: encode_span_data(&span_data),
                },
            ))
        }
        AgentInvocation::AgentMethod {
            idempotency_key,
            method_name,
            input,
            invocation_context,
            ..
        } => {
            let metadata = components
                .get_metadata(
                    owned_agent_id.agent_id.component_id,
                    Some(component_revision),
                )
                .await
                .map_err(|err| err.to_string())?;

            let agent_type = resolve_agent_type_from_worker_name(
                &metadata.metadata,
                &owned_agent_id.agent_id.agent_id,
            );

            let method = agent_type.and_then(|at| {
                at.methods
                    .iter()
                    .find(|m| m.name == method_name)
                    .map(|m| (at, m))
            });

            let function_input = match method {
                Some((agent_type, method)) => input_value_to_typed_schema_value(
                    &agent_type.schema,
                    &method.input_schema,
                    input,
                )
                .unwrap_or_else(|_| empty_typed_schema_value()),
                None => empty_typed_schema_value(),
            };

            let span_data = invocation_context.to_oplog_data();

            Ok(PublicAgentInvocation::AgentMethodInvocation(
                AgentMethodInvocationParameters {
                    idempotency_key,
                    method_name,
                    function_input,
                    trace_id: invocation_context.trace_id.clone(),
                    trace_states: invocation_context.trace_states.clone(),
                    invocation_context: encode_span_data(&span_data),
                },
            ))
        }
        AgentInvocation::ExternalTool {
            idempotency_key,
            tool_name,
            command_path,
            input,
            invocation_context,
            ..
        } => {
            let span_data = invocation_context.to_oplog_data();
            Ok(PublicAgentInvocation::ExternalTool(
                ExternalToolInvocationParameters {
                    idempotency_key,
                    tool_name: tool_name.into_inner(),
                    command_path,
                    input: *input,
                    trace_id: invocation_context.trace_id.clone(),
                    trace_states: invocation_context.trace_states.clone(),
                    invocation_context: encode_span_data(&span_data),
                },
            ))
        }
        AgentInvocation::ManualUpdate { target_revision } => Ok(
            PublicAgentInvocation::ManualUpdate(ManualUpdateParameters { target_revision }),
        ),
        AgentInvocation::SaveSnapshot { .. } => Ok(PublicAgentInvocation::SaveSnapshot(Empty {})),
        AgentInvocation::LoadSnapshot { snapshot, .. } => Ok(PublicAgentInvocation::LoadSnapshot(
            LoadSnapshotParameters {
                snapshot: raw_snapshot_to_public(snapshot),
            },
        )),
        AgentInvocation::ProcessOplogEntries {
            idempotency_key, ..
        } => Ok(PublicAgentInvocation::ProcessOplogEntries(
            ProcessOplogEntriesParameters { idempotency_key },
        )),
    }
}

async fn agent_invocation_result_to_public(
    components: Arc<dyn ComponentService>,
    owned_agent_id: &OwnedAgentId,
    component_revision: ComponentRevision,
    method_name: Option<String>,
    result: AgentInvocationResult,
) -> Result<PublicAgentInvocationResult, String> {
    match result {
        AgentInvocationResult::AgentInitialization => {
            let _ = components;
            let _ = owned_agent_id;
            let _ = component_revision;

            Ok(PublicAgentInvocationResult::AgentInitialization(
                AgentInvocationOutputParameters {
                    output: empty_typed_schema_value(),
                },
            ))
        }
        AgentInvocationResult::AgentMethod { output } => {
            // The persisted `method_name` lets us resolve the method's declared
            // output schema and pair it with the schema-native output value.
            let metadata = match &method_name {
                Some(_) => Some(
                    components
                        .get_metadata(
                            owned_agent_id.agent_id.component_id,
                            Some(component_revision),
                        )
                        .await
                        .map_err(|err| err.to_string())?,
                ),
                None => None,
            };

            let method =
                metadata
                    .as_ref()
                    .zip(method_name.as_ref())
                    .and_then(|(metadata, method_name)| {
                        resolve_agent_type_from_worker_name(
                            &metadata.metadata,
                            &owned_agent_id.agent_id.agent_id,
                        )
                        .and_then(|at| {
                            at.methods
                                .iter()
                                .find(|m| m.name == *method_name)
                                .map(|m| (at, m))
                        })
                    });

            let output = match method {
                Some((agent_type, method)) => output_value_to_typed_schema_value(
                    &agent_type.schema,
                    &method.output_schema,
                    output,
                )
                .unwrap_or_else(|_| empty_typed_schema_value()),
                None => empty_typed_schema_value(),
            };

            Ok(PublicAgentInvocationResult::AgentMethod(
                AgentInvocationOutputParameters { output },
            ))
        }
        AgentInvocationResult::ExternalTool { result } => Ok(
            PublicAgentInvocationResult::ExternalTool(ExternalToolResultParameters {
                result: match result {
                    Ok(result) => PublicExternalToolResult::Success(result),
                    Err(error) => PublicExternalToolResult::Failure(error),
                },
            }),
        ),
        AgentInvocationResult::ManualUpdate => {
            Ok(PublicAgentInvocationResult::ManualUpdate(Empty {}))
        }
        AgentInvocationResult::LoadSnapshot { error } => Ok(
            PublicAgentInvocationResult::LoadSnapshot(FallibleResultParameters { error }),
        ),
        AgentInvocationResult::SaveSnapshot { snapshot } => Ok(
            PublicAgentInvocationResult::SaveSnapshot(SaveSnapshotResultParameters {
                snapshot: raw_snapshot_to_public(snapshot),
            }),
        ),
        AgentInvocationResult::ProcessOplogEntries { error } => {
            Ok(PublicAgentInvocationResult::ProcessOplogEntries(
                ProcessOplogEntriesResultParameters { error },
            ))
        }
    }
}

fn make_plugin_installation_description(
    installation: InstalledPlugin,
) -> PluginInstallationDescription {
    PluginInstallationDescription {
        environment_plugin_grant_id: installation.environment_plugin_grant_id,
        plugin_priority: installation.priority,
        plugin_name: installation.plugin_name,
        plugin_version: installation.plugin_version,
        parameters: installation.parameters,
    }
}

#[cfg(test)]
mod conversion_tests {
    use super::*;
    use golem_common::schema::agent::{AutoInjectedKind, NamedField};
    use golem_common::schema::{SchemaTypeDef, TypeId};
    use test_r::test;

    /// An agent method (or constructor) input schema that mixes user-supplied
    /// fields with an auto-injected `principal` field. The value recorded in
    /// the oplog is caller-only (the principal travels out of band), so the
    /// typed value paired for the public oplog must describe exactly the
    /// user-supplied fields — its root record arity must match the value's.
    #[test]
    fn input_value_to_typed_schema_value_excludes_auto_injected_fields() {
        let input_schema = InputSchema::parameters([
            NamedField::user_supplied("count", SchemaType::u32()),
            NamedField::user_supplied("label", SchemaType::string()),
            NamedField::auto_injected(
                "principal",
                AutoInjectedKind::Principal,
                SchemaType::string(),
            ),
        ]);
        // Caller-only record as stored in the oplog (two user-supplied values).
        let value = SchemaValue::Record {
            fields: vec![SchemaValue::U32(7), SchemaValue::String("hi".to_string())],
        };

        let typed = input_value_to_typed_schema_value(&SchemaGraph::empty(), &input_schema, value)
            .expect("pairing caller-only value with method schema must succeed");

        let SchemaType::Record { fields, .. } = typed.root_type() else {
            panic!("expected record root, got {:?}", typed.root_type());
        };
        let SchemaValue::Record { fields: values } = typed.value() else {
            panic!("expected record value, got {:?}", typed.value());
        };
        assert_eq!(
            fields.len(),
            values.len(),
            "root record schema arity must match the caller-only value arity"
        );
        let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, vec!["count", "label"]);
    }

    /// Agent schemas name their records and variants and refer to them through
    /// `SchemaType::Ref`. The public typed values must carry the referenced
    /// definitions, otherwise consumers cannot resolve field and case names.
    fn registry_with_item() -> (SchemaGraph, TypeId) {
        let item_id = TypeId::new("demo.Item");
        let registry = SchemaGraph {
            defs: vec![
                SchemaTypeDef {
                    id: item_id.clone(),
                    name: Some("Item".to_string()),
                    body: SchemaType::record(vec![NamedFieldType {
                        name: "sku".to_string(),
                        body: SchemaType::string(),
                        metadata: Default::default(),
                    }]),
                },
                SchemaTypeDef {
                    id: TypeId::new("demo.Unrelated"),
                    name: Some("Unrelated".to_string()),
                    body: SchemaType::u32(),
                },
            ],
            root: SchemaType::tuple(Vec::new()),
        };
        (registry, item_id)
    }

    #[test]
    fn input_value_to_typed_schema_value_carries_reachable_defs() {
        let (registry, item_id) = registry_with_item();
        let input_schema = InputSchema::parameters([NamedField::user_supplied(
            "items",
            SchemaType::list(SchemaType::ref_to(item_id.clone())),
        )]);
        let value = SchemaValue::Record {
            fields: vec![SchemaValue::List {
                elements: vec![SchemaValue::Record {
                    fields: vec![SchemaValue::String("SKU-1".to_string())],
                }],
            }],
        };

        let typed = input_value_to_typed_schema_value(&registry, &input_schema, value)
            .expect("pairing caller-only value with method schema must succeed");

        let ids: Vec<&str> = typed.graph().defs.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec![item_id.as_str()]);
        let rendered = golem_common::schema::render::value_to_cli_text_with_secret_metadata(
            typed.graph(),
            typed.root_type(),
            typed.value(),
        )
        .expect("named references must resolve in the self-contained graph");
        assert!(rendered.contains("sku"), "{rendered}");
    }

    #[test]
    fn output_value_to_typed_schema_value_carries_reachable_defs() {
        let (registry, item_id) = registry_with_item();
        let output_schema = OutputSchema::Single(Box::new(SchemaType::ref_to(item_id.clone())));
        let value = SchemaValue::Record {
            fields: vec![SchemaValue::String("SKU-1".to_string())],
        };

        let typed = output_value_to_typed_schema_value(&registry, &output_schema, value)
            .expect("pairing output value with method schema must succeed");

        let ids: Vec<&str> = typed.graph().defs.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec![item_id.as_str()]);
        assert!(typed.graph().lookup(&item_id).is_some());
    }
}

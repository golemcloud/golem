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

use super::{
    AGENT_OPERATION_PERMISSION_DENIED, AgentOperationDeps, AgentOwnerResolver, PermissionTargets,
    agent_operation_check, agent_operation_denial, live_denial, retained_access,
};
use crate::durable_host::DurabilityHost;
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::authorization::targets::oplog_target;
use crate::durable_host::call_coordinator::authorize_live_permissions_at_serialized_access;
use crate::durable_host::concurrent::{
    AccessClaimOptions, DeferredCallReplayOutcome, DurableCallSession, NotCancellable, OnDelivered,
    access_invocation_id,
};
use crate::durable_host::runtime_image::resources::PushResource;
use crate::model::public_oplog::OwnerStartAccess;
use crate::model::public_oplog::PublicOplogEntryOps;
use crate::model::public_oplog::{
    enrichment_owners, get_guest_oplog_chunk, guest_oplog_read_error, read_expected_requests,
    search_guest_oplog, unread_expected_requests,
};
use crate::preview2::golem_api_1_x;
use crate::preview2::golem_api_1_x::oplog::Host as OplogHost;
use crate::preview2::golem_api_1_x::oplog::HostGetOplog;
use crate::preview2::golem_api_1_x::oplog::HostGetOplogWithStore;
use crate::preview2::golem_api_1_x::oplog::HostSearchOplog;
use crate::preview2::golem_api_1_x::oplog::HostSearchOplogWithStore;
use crate::preview2::golem_api_1_x::oplog::HostWithStore as OplogHostWithStore;
use crate::preview2::golem_api_1_x::oplog::OplogReadError;
use crate::services::oplog::retention::OplogRetention;
use crate::services::worker::ResolvedAgentIdentity;
use crate::worker::status::{component_revision_at, latest_agent_status};
use crate::workerctx::WorkerCtx;
use anyhow::anyhow;
use golem_common::base_model::caller::ClaimVisibility;
use golem_common::model::AgentFingerprint;
use golem_common::model::AgentId;
use golem_common::model::InterruptKind;
use golem_common::model::OplogIndex;
use golem_common::model::OwnedAgentId;
use golem_common::model::agent::OwnerKind;
use golem_common::model::card::PermissionTarget;
use golem_common::model::component::ComponentRevision;
use golem_common::model::oplog::DeniablePair;
use golem_common::model::oplog::DurableFunctionType;
use golem_common::model::oplog::HostRequestGolemApiOplogEnrich;
use golem_common::model::oplog::HostRequestGolemApiOplogRead;
use golem_common::model::oplog::HostResponseGolemApiOplogChunk;
use golem_common::model::oplog::HostResponseGolemApiOplogEntries;
use golem_common::model::oplog::OplogEnrichmentEntry;
use golem_common::model::oplog::PluginInstallationDescription;
use golem_common::model::oplog::PublicOplogEntry;
use golem_common::model::oplog::PublicOplogEntryWithIndex;
use golem_common::model::oplog::host_functions::GolemApiEnrichOplogEntries;
use golem_common::model::oplog::host_functions::GolemApiGetOplogNext;
use golem_common::model::oplog::host_functions::GolemApiSearchOplogNext;
use golem_common::model::oplog::payload::HostPayloadPair;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::collections::BTreeSet;
use std::future::Future;
use std::ops::RangeInclusive;
use std::pin::Pin;
use std::sync::Arc;
use uuid::Uuid;
use wasmtime::component::{Accessor, HasSelf, Resource};
use wasmtime_wasi::IoView;

type InterruptSignal = Pin<Box<dyn Future<Output = InterruptKind> + Send>>;

/// What a guest oplog call takes from the Store when the guest calls it. The call reads in a
/// Store task, so sibling guest tasks progress while it reads; the owner lookup of its grant
/// check and its read race the agent's interrupt signal.
struct GuestOplogRead {
    resolver: AgentOwnerResolver,
    lookup_interrupt: InterruptSignal,
    interrupt: InterruptSignal,
}

impl GuestOplogRead {
    fn capture<Ctx: WorkerCtx>(ctx: &DurableWorkerCtx<Ctx>) -> Self {
        Self {
            resolver: AgentOwnerResolver::capture(ctx),
            lookup_interrupt: ctx.create_interrupt_signal(),
            interrupt: ctx.create_interrupt_signal(),
        }
    }
}

/// The grant targets of reading the oplog entries from `first` to `last` of each range from
/// the oplog of `owned_agent_id`, or the denial when the agent has no owner in the caller's
/// environment.
async fn oplog_read_targets(
    resolver: &AgentOwnerResolver,
    owned_agent_id: &OwnedAgentId,
    ranges: impl IntoIterator<Item = (OplogIndex, OplogIndex)>,
) -> Result<Result<Vec<PermissionTarget>, String>, WorkerExecutorError> {
    let denied = Err(AGENT_OPERATION_PERMISSION_DENIED.to_string());
    if owned_agent_id.environment_id != resolver.environment_id {
        return Ok(denied);
    }
    let Some(owner) = resolver.agent_owner(&owned_agent_id.agent_id).await? else {
        return Ok(denied);
    };
    Ok(ranges
        .into_iter()
        .map(|(first, last)| oplog_target(owner.clone(), Some(first.into()), Some(last.into())))
        .collect::<Result<Vec<_>, _>>()
        .or(denied))
}

/// The grant check of the `Start` of a batch of `page_size` entries from `start`. The owner of
/// the agent is looked up only when the call starts new work.
fn batch_targets(
    resolver: AgentOwnerResolver,
    owned_agent_id: OwnedAgentId,
    start: OplogIndex,
    page_size: usize,
    lookup_interrupt: InterruptSignal,
) -> PermissionTargets {
    PermissionTargets::deferred(async move {
        let Some(end) = (page_size as u64)
            .checked_sub(1)
            .and_then(|offset| start.as_u64().checked_add(offset))
            .map(OplogIndex::from_u64)
        else {
            return Ok(Err(AGENT_OPERATION_PERMISSION_DENIED.to_string()));
        };
        tokio::select! {
            kind = lookup_interrupt => Err(WorkerExecutorError::from(kind)),
            targets = oplog_read_targets(&resolver, &owned_agent_id, [(start, end)]) => targets,
        }
    })
}

/// The grant checks that a guest oplog call makes in its Store task, for the entries that it
/// reads outside the range that the `Start` of the call authorized.
struct GuestOplogAccess<'a, U: 'static, Ctx: WorkerCtx> {
    accessor: &'a Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    resolver: &'a AgentOwnerResolver,
    owned_agent_id: &'a OwnedAgentId,
    /// In snapshotting mode a durable call resolves as live and records nothing, also while the
    /// Store still replays. Such a call is not checked: no recorded decision exists for it, and
    /// replay must not decide one. The mode is read once, when the call starts its access.
    unchecked: bool,
}

impl<'a, U: Send + 'static, Ctx: WorkerCtx> GuestOplogAccess<'a, U, Ctx> {
    fn new(
        accessor: &'a Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
        resolver: &'a AgentOwnerResolver,
        owned_agent_id: &'a OwnedAgentId,
    ) -> Self {
        let unchecked = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            ctx.state.durability_is_suppressed() && !ctx.state.is_live()
        });
        Self {
            accessor,
            resolver,
            owned_agent_id,
            unchecked,
        }
    }

    fn deps(&self) -> &AgentOperationDeps {
        &self.resolver.deps
    }

    /// Whether the grant of the caller denies reading the entries at `indexes`.
    async fn entries_denied(&self, indexes: &[OplogIndex]) -> Result<bool, WorkerExecutorError> {
        let targets = oplog_read_targets(
            self.resolver,
            self.owned_agent_id,
            indexes.iter().map(|index| (*index, *index)),
        )
        .await?;
        self.denied(targets).await
    }

    /// Whether the grant of the caller denies `targets`, or a denial stands in their place.
    async fn denied(
        &self,
        targets: Result<Vec<PermissionTarget>, String>,
    ) -> Result<bool, WorkerExecutorError> {
        let Ok(targets) = targets else {
            return Ok(true);
        };
        if self.unchecked {
            return Ok(false);
        }
        Ok(authorize_live_permissions_at_serialized_access(
            self.accessor,
            self.accessor.getter(),
            &targets,
        )
        .await?
        .is_err())
    }
}

/// The access of a guest oplog read to the owning `Start` entries outside its batch: it checks
/// the grant of the caller for each of them before the read reads it. An error of the check fails
/// the read, and is kept in `failure` for the caller to raise.
struct GuestOwnerStarts<'a, U: 'static, Ctx: WorkerCtx> {
    access: &'a GuestOplogAccess<'a, U, Ctx>,
    failure: Option<WorkerExecutorError>,
}

impl<'a, U: 'static, Ctx: WorkerCtx> GuestOwnerStarts<'a, U, Ctx> {
    fn new(access: &'a GuestOplogAccess<'a, U, Ctx>) -> Self {
        Self {
            access,
            failure: None,
        }
    }

    /// `result`, or the error of a grant check that failed it.
    fn finish<T>(
        self,
        result: Result<T, String>,
    ) -> Result<Result<T, String>, WorkerExecutorError> {
        match self.failure {
            Some(failure) => Err(failure),
            None => Ok(result),
        }
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> OwnerStartAccess for GuestOwnerStarts<'_, U, Ctx> {
    async fn check(&mut self, index: OplogIndex) -> Result<(), String> {
        match self.access.entries_denied(&[index]).await {
            Ok(false) => Ok(()),
            Ok(true) => Err(AGENT_OPERATION_PERMISSION_DENIED.to_string()),
            Err(failure) => {
                let error = failure.to_string();
                self.failure = Some(failure);
                Err(error)
            }
        }
    }
}

/// The access of the public form of the entries that a guest passes to `enrich-oplog-entries`.
/// The grant check of the call covers the indexes of these entries. The public form fails as
/// expired at an entry below the retained start, without a grant check and without a read, also
/// at index 1, which the oplog lets a reader read alone. Any other entry that the public form
/// reads needs `access`.
struct EnrichedEntries<'a, A> {
    passed: BTreeSet<OplogIndex>,
    agent_id: &'a AgentId,
    retention: OplogRetention,
    access: &'a mut A,
}

impl<A: OwnerStartAccess> OwnerStartAccess for EnrichedEntries<'_, A> {
    async fn check(&mut self, index: OplogIndex) -> Result<(), String> {
        self.retention
            .check_agent_from(self.agent_id, index)
            .map_err(|error| WorkerExecutorError::from(error).to_string())?;
        if self.passed.contains(&index) {
            Ok(())
        } else {
            self.access.check(index).await
        }
    }
}

/// Reads the expected requests of the replay divergences in a guest batch of `count` indexes
/// from `start` that lie outside the batch, which the grant check of the batch does not cover.
/// Like `enrich-oplog-entries`, it checks the grant for each of these indexes first, and returns
/// `true` without reading them when the grant denies one. A divergence below the retained start
/// keeps an unknown expected request, without a grant check and without a read, as an owning
/// `Start` below the retained start does.
async fn guest_divergences_denied<U: Send + 'static, Ctx: WorkerCtx>(
    access: &GuestOplogAccess<'_, U, Ctx>,
    entries: &mut [PublicOplogEntryWithIndex],
    start: OplogIndex,
    count: usize,
) -> Result<bool, WorkerExecutorError> {
    let has_divergence = entries.iter().any(|entry| match &entry.entry {
        PublicOplogEntry::FailedUpdate(params) => params.divergence.is_some(),
        _ => false,
    });
    if !has_divergence {
        return Ok(false);
    }
    let owned_agent_id = access.owned_agent_id;
    let agent_mode = access
        .deps()
        .worker_service
        .resolve_agent_identity(owned_agent_id)
        .await?
        .ok_or_else(|| {
            WorkerExecutorError::unknown(format!("agent {owned_agent_id} does not exist"))
        })?
        .agent_mode;
    let oplog_service = access.deps().oplog_service.clone();
    let retention = oplog_service.retention(owned_agent_id, agent_mode).await?;
    let indexes = unread_expected_requests(entries, start, count, retention);
    if indexes.is_empty() {
        return Ok(false);
    }
    if access.entries_denied(&indexes).await? {
        return Ok(true);
    }
    read_expected_requests(
        entries,
        &indexes,
        &oplog_service,
        owned_agent_id,
        agent_mode,
    )
    .await;
    Ok(false)
}

/// What enriching a guest's entries reads, found before the guest's handles leave the entries:
/// the index of each entry, the divergence index of a failed update, and whether the entry
/// renders the `Create` pin of a standalone tool.
struct EnrichmentReads(Vec<(OplogIndex, Option<OplogIndex>, bool)>);

impl EnrichmentReads {
    fn new(entries: &[(u64, golem_api_1_x::oplog::OplogEntry)]) -> Self {
        Self(
            entries
                .iter()
                .map(|(index, entry)| {
                    let divergence = match entry {
                        golem_api_1_x::oplog::OplogEntry::FailedUpdate(params) => params
                            .divergence
                            .as_ref()
                            .map(|divergence| OplogIndex::from_u64(divergence.oplog_index)),
                        _ => None,
                    };
                    let pin = matches!(
                        entry,
                        golem_api_1_x::oplog::OplogEntry::Create(_)
                            | golem_api_1_x::oplog::OplogEntry::OplogProcessorCheckpoint(_)
                    );
                    (OplogIndex::from_u64(*index), divergence, pin)
                })
                .collect(),
        )
    }

    /// The indexes that enriching the entries of an owner of `owner_kind`, whose oplog has
    /// `retention`, reads. Only the enrichment of a standalone tool's entries reads its `Create`
    /// pin.
    fn of(&self, owner_kind: OwnerKind, retention: OplogRetention) -> Vec<OplogIndex> {
        self.0
            .iter()
            .flat_map(|(index, divergence, pin)| {
                std::iter::once(*index)
                    .chain(divergence.filter(|divergence| retention.retains(*divergence)))
                    .chain(
                        (*pin && owner_kind == OwnerKind::StandaloneTool)
                            .then_some(OplogIndex::INITIAL),
                    )
            })
            .collect()
    }
}

/// The indexes of the recorded `Start` entries that enrichment reads for the expected request of
/// a replay divergence: those that both `authorized`, the retention that the grant check of the
/// call named the divergences with, and `current`, the retention when the call reads, keep. The
/// retention record goes when the agent is deleted, so `current` can start before `authorized`;
/// that does not add a divergence that the grant check did not cover.
fn expected_request_window(
    authorized: OplogRetention,
    current: OplogRetention,
) -> RangeInclusive<OplogIndex> {
    authorized.start().max(current.start())..=OplogIndex::from_u64(u64::MAX)
}

/// The grant targets of enriching entries of the oplog of `owned_agent_id`, or the denial when
/// the agent does not exist in the caller's environment. `authorized` receives the retention that
/// named the divergence indexes of the targets.
async fn enrichment_targets(
    resolver: &AgentOwnerResolver,
    owned_agent_id: &OwnedAgentId,
    reads: &EnrichmentReads,
    authorized: &std::sync::Mutex<Option<(OplogRetention, AgentFingerprint)>>,
) -> Result<Result<Vec<PermissionTarget>, String>, WorkerExecutorError> {
    if owned_agent_id.environment_id != resolver.environment_id {
        return Ok(Err(AGENT_OPERATION_PERMISSION_DENIED.to_string()));
    }
    let Some(identity) = resolver
        .deps
        .worker_service
        .resolve_agent_identity(owned_agent_id)
        .await?
    else {
        return Ok(Err(AGENT_OPERATION_PERMISSION_DENIED.to_string()));
    };
    let retention = resolver
        .deps
        .oplog_service
        .retention(owned_agent_id, identity.agent_mode)
        .await?;
    *authorized.lock().unwrap() = Some((retention, identity.fingerprint));
    oplog_read_targets(
        resolver,
        owned_agent_id,
        reads
            .of(identity.create_parameters().owner_kind, retention)
            .into_iter()
            .map(|index| (index, index)),
    )
    .await
}

type SerializedOplogEntries = Vec<(u64, Vec<u8>)>;
type OplogEntryConversion = Result<Vec<(u64, OplogEnrichmentEntry)>, String>;

fn prepare_oplog_enrichment_entries<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    entries: Vec<(u64, golem_api_1_x::oplog::OplogEntry)>,
) -> (SerializedOplogEntries, OplogEntryConversion) {
    let indexes = entries.iter().map(|(index, _)| *index).collect::<Vec<_>>();
    let mut entries =
        crate::model::public_oplog::wit::reject_quota_handles_in_oplog_entries(entries, ctx)
            .and_then(|entries| {
                entries
                    .into_iter()
                    .map(|(index, entry)| {
                        let entry = OplogEnrichmentEntry::try_from(entry)?;
                        if let OplogEnrichmentEntry::Other(entry) = &entry {
                            entry.check_well_formed()?;
                        }
                        Ok((index, entry))
                    })
                    .collect::<Result<Vec<_>, _>>()
            });
    let request_entries = match &entries {
        Ok(entries) => entries
            .iter()
            .map(|(index, entry)| {
                golem_common::serialization::serialize(entry).map(|entry| (*index, entry))
            })
            .collect::<Result<Vec<_>, _>>(),
        Err(error) => Err(error.clone()),
    };
    match request_entries {
        Ok(request_entries) => (request_entries, entries),
        Err(error) => {
            entries = Err(error);
            (
                indexes
                    .into_iter()
                    .map(|index| (index, Vec::new()))
                    .collect(),
                entries,
            )
        }
    }
}

/// Guests that read an oplog never get the users' verified claims. The `golem:api/oplog` records
/// have no place for them, and a guest's own oplog keeps a copy of every chunk that it reads, so
/// claims in a chunk would reach every reader of that oplog without being asked for.
const GUEST_CLAIM_VISIBILITY: ClaimVisibility = ClaimVisibility::Hidden;

/// For now, guests that read an oplog get each plugin installation with its name and version, but
/// without its parameters, which can hold plain access values. A guest's own oplog keeps a copy of
/// every chunk that it reads, so each guest function removes them before the host records its
/// response, and a replay returns the same entries. A REST oplog read and `golem agent oplog` keep
/// the parameters. This is the same interim rule as the cleaning of a processor batch, and it ends
/// with it: once delivery needs the installation's permission to read the agent's oplog, and
/// access values in installation parameters are typed fields.
///
/// The match names every entry kind, so that a new kind needs a decision here.
fn without_installation_parameters(mut entry: PublicOplogEntry) -> PublicOplogEntry {
    fn clear(plugin: &mut PluginInstallationDescription) {
        plugin.parameters.clear();
    }
    fn clear_all(plugins: &mut BTreeSet<PluginInstallationDescription>) {
        *plugins = std::mem::take(plugins)
            .into_iter()
            .map(|mut plugin| {
                clear(&mut plugin);
                plugin
            })
            .collect();
    }
    match &mut entry {
        PublicOplogEntry::Create(params) => clear_all(&mut params.initial_active_plugins),
        PublicOplogEntry::SuccessfulUpdate(params) => clear_all(&mut params.new_active_plugins),
        PublicOplogEntry::ActivatePlugin(params) => clear(&mut params.plugin),
        PublicOplogEntry::DeactivatePlugin(params) => clear(&mut params.plugin),
        PublicOplogEntry::OplogProcessorCheckpoint(params) => clear(&mut params.plugin),
        PublicOplogEntry::AgentInvocationFailed(_)
        | PublicOplogEntry::AgentInvocationReturned(_)
        | PublicOplogEntry::AgentInvocationFinished(_)
        | PublicOplogEntry::AgentInvocationSettled(_)
        | PublicOplogEntry::AgentInvocationStarted(_)
        | PublicOplogEntry::BeginRemoteTransaction(_)
        | PublicOplogEntry::CancelPendingInvocation(_)
        | PublicOplogEntry::Cancelled(_)
        | PublicOplogEntry::SimulatedCrash(_)
        | PublicOplogEntry::ResumeRequested(_)
        | PublicOplogEntry::CardDerived(_)
        | PublicOplogEntry::CardEventQueued(_)
        | PublicOplogEntry::CardExpired(_)
        | PublicOplogEntry::CardInstallFailed(_)
        | PublicOplogEntry::CardInstalled(_)
        | PublicOplogEntry::CardRevoked(_)
        | PublicOplogEntry::CardRevokedCascade(_)
        | PublicOplogEntry::CardTransferConfirmed(_)
        | PublicOplogEntry::CardTransferStarted(_)
        | PublicOplogEntry::CardTransferred(_)
        | PublicOplogEntry::CommittedRemoteTransaction(_)
        | PublicOplogEntry::CompletionDelivered(_)
        | PublicOplogEntry::CompletionDiscarded(_)
        | PublicOplogEntry::InvocationCancelRequested(_)
        | PublicOplogEntry::InvocationCancelDelivered(_)
        | PublicOplogEntry::AwaitedRpc(_)
        | PublicOplogEntry::CreateResource(_)
        | PublicOplogEntry::DropResource(_)
        | PublicOplogEntry::End(_)
        | PublicOplogEntry::Error(_)
        | PublicOplogEntry::Exited(_)
        | PublicOplogEntry::FailedUpdate(_)
        | PublicOplogEntry::FilesystemOrderingPoint(_)
        | PublicOplogEntry::GrowMemory(_)
        | PublicOplogEntry::HostStreamFrame(_)
        | PublicOplogEntry::Interrupted(_)
        | PublicOplogEntry::Log(_)
        | PublicOplogEntry::MemorySizeReconciled(_)
        | PublicOplogEntry::PendingAgentInvocation(_)
        | PublicOplogEntry::PendingUpdate(_)
        | PublicOplogEntry::PreCommitRemoteTransaction(_)
        | PublicOplogEntry::PreRollbackRemoteTransaction(_)
        | PublicOplogEntry::RecoverySucceeded(_)
        | PublicOplogEntry::RemoveRetryPolicy(_)
        | PublicOplogEntry::Restart(_)
        | PublicOplogEntry::Resumed(_)
        | PublicOplogEntry::Revert(_)
        | PublicOplogEntry::RolledBackRemoteTransaction(_)
        | PublicOplogEntry::SecretStandInCreated(_)
        | PublicOplogEntry::WebhookCreated(_)
        | PublicOplogEntry::PromiseCreated(_)
        | PublicOplogEntry::WebhookClosed(_)
        | PublicOplogEntry::PromiseCompleted(_)
        | PublicOplogEntry::WebhookGate(_)
        | PublicOplogEntry::SetRetryPolicy(_)
        | PublicOplogEntry::Snapshot(_)
        | PublicOplogEntry::SnapshotConfirmed(_)
        | PublicOplogEntry::PeriodicSnapshotRejections(_)
        | PublicOplogEntry::SpanClosed(_)
        | PublicOplogEntry::RpcWaiterRegistered(_)
        | PublicOplogEntry::RpcWaitersWoken(_)
        | PublicOplogEntry::Start(_)
        | PublicOplogEntry::StreamItems(_)
        | PublicOplogEntry::StreamRegistered(_)
        | PublicOplogEntry::StreamSession(_)
        | PublicOplogEntry::StreamTerminal(_)
        | PublicOplogEntry::Suspend(_)
        | PublicOplogEntry::ToolAttachmentControl(_)
        | PublicOplogEntry::ToolAttachmentRead(_) => {}
    }
    entry
}

/// The error of a guest batch whose agent does not exist, or is another incarnation than the one
/// that the first batch of the read read. The guest gets it as `agent-not-found`. An enrichment
/// whose agent is another incarnation after its reads fails with this text.
const OPLOG_AGENT_NOT_FOUND: &str = "the agent of the oplog read was not found";

/// The lookup of the component revision at the start of a guest read without a previous batch:
/// the revision of the last revision switch before the start in the latest status of the agent,
/// also a switch in a region that a revert deleted, or else the revision of its `Create` entry. A
/// guest batch does not scan the entries before its start for the revision, because the grant
/// check of the batch covers only the indexes that the batch reads. The lookup reads the status
/// only for a read without a previous batch (`continued` is `None`).
async fn status_revision_lookup(
    deps: &AgentOperationDeps,
    identity: &ResolvedAgentIdentity,
    owned_agent_id: &OwnedAgentId,
    continued: Option<ComponentRevision>,
) -> Result<
    impl FnOnce(OplogIndex) -> std::future::Ready<Result<ComponentRevision, String>> + use<>,
    String,
> {
    let create_revision = identity.create_parameters().component_revision;
    let status = match continued {
        Some(_) => None,
        None => Some(
            latest_agent_status(
                deps,
                owned_agent_id,
                identity.fingerprint,
                identity.agent_mode,
            )
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| OPLOG_AGENT_NOT_FOUND.to_string())?,
        ),
    };
    Ok(move |start: OplogIndex| {
        std::future::ready(Ok(status.map_or(create_revision, |status| {
            component_revision_at(&status, create_revision, start)
        })))
    })
}

/// The agent identity of a guest oplog read. A batch after the first names the incarnation that
/// the first batch read (`fingerprint`), and fails as not found when the agent is another
/// incarnation: the agent was deleted and created again under the same ID.
async fn guest_read_identity<U: Send + 'static, Ctx: WorkerCtx>(
    access: &GuestOplogAccess<'_, U, Ctx>,
    fingerprint: Option<AgentFingerprint>,
) -> Result<ResolvedAgentIdentity, String> {
    let owned_agent_id = access.owned_agent_id;
    let identity = access
        .deps()
        .worker_service
        .resolve_agent_identity(owned_agent_id)
        .await
        .map_err(|err| err.to_string())?
        .ok_or_else(|| OPLOG_AGENT_NOT_FOUND.to_string())?;
    if fingerprint.is_some_and(|fingerprint| fingerprint != identity.fingerprint) {
        return Err(OPLOG_AGENT_NOT_FOUND.to_string());
    }
    if identity.create_parameters().owner_kind == OwnerKind::StandaloneTool
        && access
            .entries_denied(&[OplogIndex::INITIAL])
            .await
            .map_err(|error| error.to_string())?
    {
        return Err(AGENT_OPERATION_PERMISSION_DENIED.to_string());
    }
    Ok(identity)
}

/// The error of a live read of the oplog of the incarnation `fingerprint` of the agent when the
/// agent is no longer that incarnation after the read: `OPLOG_AGENT_NOT_FOUND`, or the error of
/// the lookup. `None` when the agent is still that incarnation.
async fn overtaken_read_error(
    deps: &AgentOperationDeps,
    owned_agent_id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
) -> Option<String> {
    match deps
        .worker_service
        .resolve_agent_identity(owned_agent_id)
        .await
    {
        Ok(Some(identity)) if identity.fingerprint == fingerprint => None,
        Ok(_) => Some(OPLOG_AGENT_NOT_FOUND.to_string()),
        Err(error) => Some(error.to_string()),
    }
}

/// The position of a guest oplog read whose next batch a call reads.
enum GuestOplogCursor {
    Get(GetOplogEntry),
    Search(SearchOplogEntry),
}

impl GuestOplogCursor {
    fn owned_agent_id(&self) -> &OwnedAgentId {
        match self {
            Self::Get(entry) => &entry.owned_agent_id,
            Self::Search(entry) => &entry.owned_agent_id,
        }
    }

    fn next_oplog_index(&self) -> OplogIndex {
        match self {
            Self::Get(entry) => entry.next_oplog_index,
            Self::Search(entry) => entry.next_oplog_index,
        }
    }

    fn page_size(&self) -> usize {
        match self {
            Self::Get(entry) => entry.page_size,
            Self::Search(entry) => entry.page_size,
        }
    }

    fn request(&self) -> HostRequestGolemApiOplogRead {
        match self {
            Self::Get(entry) => HostRequestGolemApiOplogRead {
                agent_id: entry.owned_agent_id.agent_id(),
                next_oplog_index: entry.next_oplog_index,
                query: None,
                page_size: entry.page_size,
                current_component_revision: entry.continued(),
            },
            Self::Search(entry) => HostRequestGolemApiOplogRead {
                agent_id: entry.owned_agent_id.agent_id(),
                next_oplog_index: entry.next_oplog_index,
                query: Some(entry.query.clone()),
                page_size: entry.page_size,
                current_component_revision: entry.continued(),
            },
        }
    }

    /// Reads the batch at the cursor. An error fails the call without a response.
    async fn read<U: Send + 'static, Ctx: WorkerCtx>(
        &self,
        access: &GuestOplogAccess<'_, U, Ctx>,
    ) -> Result<HostResponseGolemApiOplogChunk, WorkerExecutorError> {
        let start = self.next_oplog_index();
        let page_size = self.page_size();
        // The incarnation that the batch read: `None` when the batch failed before it resolved
        // and authorized the agent, so it read no oplog of an incarnation.
        let mut read_fingerprint = None;
        let identity = guest_read_identity(access, self.fingerprint()).await;
        let start_of_read = match identity {
            Err(error) => Err(error),
            Ok(identity) => {
                read_fingerprint = Some(identity.fingerprint);
                status_revision_lookup(
                    access.deps(),
                    &identity,
                    self.owned_agent_id(),
                    self.continued(),
                )
                .await
                .map(|revision_at| (identity, revision_at))
            }
        };
        let result = match start_of_read {
            Err(error) => Err(error),
            Ok((identity, revision_at)) => {
                let deps = access.deps();
                let parameters = identity.create_parameters();
                let mut owner_starts = GuestOwnerStarts::new(access);
                match self {
                    Self::Get(entry) => {
                        let result = get_guest_oplog_chunk(
                            deps.component_service.clone(),
                            deps.oplog_service.clone(),
                            &entry.owned_agent_id,
                            identity.agent_mode,
                            parameters.component_id,
                            parameters.owner_kind,
                            parameters.agent_type_name.as_ref(),
                            entry.next_oplog_index,
                            entry.continued(),
                            revision_at,
                            entry.page_size,
                            GUEST_CLAIM_VISIBILITY,
                            &mut owner_starts,
                        )
                        .await;
                        owner_starts.finish(result)?.map(|chunk| {
                            (
                                chunk.entries,
                                chunk.next_oplog_index,
                                chunk.current_component_revision,
                                None,
                            )
                        })
                    }
                    Self::Search(entry) => {
                        let result = search_guest_oplog(
                            deps.component_service.clone(),
                            deps.oplog_service.clone(),
                            &entry.owned_agent_id,
                            identity.agent_mode,
                            parameters.component_id,
                            parameters.owner_kind,
                            parameters.agent_type_name.as_ref(),
                            entry.next_oplog_index,
                            entry.last_oplog_index,
                            entry.page_size,
                            entry.continued(),
                            revision_at,
                            &entry.query,
                            deps.config.limits.scan_budget,
                            GUEST_CLAIM_VISIBILITY,
                            &mut owner_starts,
                        )
                        .await;
                        owner_starts.finish(result)?.map(|chunk| {
                            (
                                chunk.entries,
                                chunk.next_oplog_index,
                                chunk.current_component_revision,
                                Some(chunk.last_index),
                            )
                        })
                    }
                }
            }
        };
        // The batch fails with `agent-not-found` when the agent is no longer the incarnation that
        // it read after these reads, also when a read failed: the storage of an oplog does not
        // name the incarnation, so a batch that the deletion of the agent, and its creation again
        // under the same ID, overtook can read entries of the new incarnation, or fail on the
        // deleted oplog. Only a live batch reads the oplog, so replay restores the recorded
        // response instead.
        let mut result = result;
        let divergences_denied = match &mut result {
            Ok((entries, _, _, _)) => {
                guest_divergences_denied(access, entries, start, page_size).await
            }
            Err(_) => Ok(false),
        };
        if let Some(fingerprint) = read_fingerprint
            && let Some(error) =
                overtaken_read_error(access.deps(), self.owned_agent_id(), fingerprint).await
        {
            result = Err(error);
        } else if divergences_denied? {
            result = Err(AGENT_OPERATION_PERMISSION_DENIED.to_string());
        }
        Ok(match result {
            Ok((entries, next_oplog_index, current_component_revision, last_oplog_index))
                if next_oplog_index != start =>
            {
                let entries = entries
                    .into_iter()
                    .map(|entry| PublicOplogEntryWithIndex {
                        entry: without_installation_parameters(entry.entry),
                        ..entry
                    })
                    .collect::<Vec<_>>();
                HostResponseGolemApiOplogChunk {
                    result: serde_json::to_vec(&entries)
                        .map(Some)
                        .map_err(|error| error.to_string()),
                    next_oplog_index,
                    current_component_revision,
                    last_oplog_index,
                    fingerprint: read_fingerprint,
                }
            }
            Ok((_, next_oplog_index, current_component_revision, last_oplog_index)) => {
                HostResponseGolemApiOplogChunk {
                    result: Ok(None),
                    next_oplog_index,
                    current_component_revision,
                    last_oplog_index,
                    fingerprint: read_fingerprint,
                }
            }
            Err(error) => HostResponseGolemApiOplogChunk {
                result: Err(error),
                next_oplog_index: start,
                current_component_revision: self.current_component_revision(),
                last_oplog_index: self.last_oplog_index(),
                fingerprint: self.fingerprint(),
            },
        })
    }

    fn fingerprint(&self) -> Option<AgentFingerprint> {
        match self {
            Self::Get(entry) => entry.fingerprint,
            Self::Search(entry) => entry.fingerprint,
        }
    }

    fn continued(&self) -> Option<ComponentRevision> {
        match self {
            Self::Get(entry) => entry.continued(),
            Self::Search(entry) => entry.continued(),
        }
    }

    fn current_component_revision(&self) -> ComponentRevision {
        match self {
            Self::Get(entry) => entry.current_component_revision,
            Self::Search(entry) => entry.current_component_revision,
        }
    }

    fn last_oplog_index(&self) -> Option<OplogIndex> {
        match self {
            Self::Get(_) => None,
            Self::Search(entry) => entry.last_oplog_index,
        }
    }
}

/// Reads the batch at `cursor` in a Store task. The `Start` of the call authorizes the batch;
/// the owner lookup of that check and the read race the agent's interrupt signal. A replayed
/// call returns its recorded batch, and a call whose `Start` is recorded without a terminal
/// reads the batch again. `on_delivered` builds the hook that runs when the guest receives the
/// batch, live or at its recorded `CompletionDelivered` on replay; a batch that the guest
/// discards never runs it.
async fn read_guest_oplog_batch<U, Ctx, Pair>(
    accessor: &Accessor<U, HasSelf<DurableWorkerCtx<Ctx>>>,
    invocation_id: crate::durable_host::concurrent::InvocationIdSource,
    read: GuestOplogRead,
    cursor: GuestOplogCursor,
    on_delivered: impl FnOnce(&HostResponseGolemApiOplogChunk) -> OnDelivered,
) -> anyhow::Result<HostResponseGolemApiOplogChunk>
where
    U: Send + 'static,
    Ctx: WorkerCtx,
    Pair: HostPayloadPair<Req = HostRequestGolemApiOplogRead, Resp = HostResponseGolemApiOplogChunk>
        + DeniablePair
        + Sync,
{
    let (response, delivery) = retained_access(accessor, "oplog batch read", move |accessor| {
        Box::pin(async move {
            let GuestOplogRead {
                resolver,
                lookup_interrupt,
                interrupt,
            } = read;
            let targets = batch_targets(
                resolver.clone(),
                cursor.owned_agent_id().clone(),
                cursor.next_oplog_index(),
                cursor.page_size(),
                lookup_interrupt,
            );
            let (check, decision) = agent_operation_check(targets);
            let request = cursor.request();
            let mut handle = DurableCallSession::<Pair, NotCancellable>::start_access_with_options(
                accessor,
                accessor.getter(),
                DurableFunctionType::ReadRemote,
                AccessClaimOptions {
                    invocation_id,
                    permission_check: Some(check),
                    ..Default::default()
                },
                request.clone(),
            )
            .await?;
            let denial = live_denial(decision).await?;
            let access = GuestOplogAccess::new(accessor, &resolver, cursor.owned_agent_id());
            if !handle.is_live() {
                match handle
                    .replay_access_deferred(accessor, accessor.getter())
                    .await?
                {
                    DeferredCallReplayOutcome::Replayed(response, delivery) => {
                        return Ok((response, delivery));
                    }
                    DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                }
            }
            let response = match denial {
                Some(denial) => Pair::denied(&request, &denial),
                None => {
                    tokio::select! {
                        kind = interrupt => {
                            return Err(handle.trap(anyhow::Error::from(kind)));
                        }
                        response = cursor.read(&access) => {
                            response.map_err(|error| handle.trap(error))?
                        }
                    }
                }
            };
            Ok(handle
                .complete_access_deferred(accessor, accessor.getter(), response)
                .await?)
        })
    })
    .await?;
    delivery
        .deliver_at_accessor_terminal_with_delivered(accessor, on_delivered(&response))
        .await?;
    Ok(response)
}

/// The delivered hook of a batch read: it moves the reader past the batch when the guest
/// receives it, then releases the reader. The read holds the reader until then, so a sibling
/// read cannot start from a batch that the guest has not received; a discarded or torn delivery
/// releases the reader where it was, live and on replay.
fn advance_on_delivery<E: Send + 'static>(
    mut entry: tokio::sync::OwnedMutexGuard<E>,
    apply: fn(&mut E, &HostResponseGolemApiOplogChunk),
) -> impl FnOnce(&HostResponseGolemApiOplogChunk) -> OnDelivered {
    move |response| {
        let response = response.clone();
        Box::new(move |_| apply(&mut entry, &response))
    }
}

/// The batch of a guest oplog read as the guest gets it. A denied batch is `permission-denied`.
fn guest_oplog_batch<T>(
    result: Result<Option<Vec<u8>>, String>,
    project: impl Fn(PublicOplogEntryWithIndex) -> Result<T, String>,
) -> anyhow::Result<Result<Option<Vec<T>>, OplogReadError>> {
    match result {
        Ok(Some(entries)) => {
            let entries: Vec<PublicOplogEntryWithIndex> = serde_json::from_slice(&entries)
                .map_err(|error| anyhow!("invalid persisted public oplog chunk: {error}"))?;
            let entries = entries
                .into_iter()
                .map(project)
                .collect::<Result<Vec<_>, String>>()
                .map_err(|error| {
                    anyhow!("cannot project oplog entry to golem:api/oplog@1.5.0: {error}")
                })?;
            Ok(Ok(Some(entries)))
        }
        Ok(None) => Ok(Ok(None)),
        Err(error) if error == AGENT_OPERATION_PERMISSION_DENIED => {
            Ok(Err(OplogReadError::PermissionDenied))
        }
        Err(error) if error == OPLOG_AGENT_NOT_FOUND => Ok(Err(OplogReadError::AgentNotFound)),
        Err(error) => Ok(Err(OplogReadError::InternalError(error))),
    }
}

impl<Ctx: WorkerCtx> HostGetOplog for DurableWorkerCtx<Ctx> {
    async fn new(
        &mut self,
        agent_id: golem_api_1_x::oplog::AgentId,
        start: golem_api_1_x::oplog::OplogIndex,
    ) -> anyhow::Result<Resource<GetOplogReader>> {
        self.observe_function_call("golem::api::get-oplog", "new");

        let agent_id: AgentId = golem_component_host::agent::decode_agent_id(agent_id);
        let owned_agent_id = OwnedAgentId::new(self.owned_agent_id.environment_id(), &agent_id);

        // The oplog starts at index 1, and a read from 0 reads from 1. The resource starts at the
        // first index that it reads, so the grant check of a batch covers the indexes it reads.
        let start = OplogIndex::from_u64(start).max(OplogIndex::INITIAL);
        let entry = GetOplogEntry::new(owned_agent_id, start, self.component_revision(), 100);
        let resource = self
            .as_wasi_view()
            .table()
            .push_resource(GetOplogReader(Arc::new(tokio::sync::Mutex::new(entry))))?;
        Ok(resource)
    }

    async fn drop(&mut self, rep: Resource<GetOplogReader>) -> anyhow::Result<()> {
        self.observe_function_call("golem::api::get-oplog", "drop");
        self.as_wasi_view().table().delete(rep)?;
        Ok(())
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> HostGetOplogWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    /// Reads the next batch of the oplog. The batches of one reader are read one at a time, so
    /// two guest tasks reading with the same reader never read the same batch.
    async fn get_next(
        accessor: &Accessor<U, Self>,
        self_: Resource<GetOplogReader>,
    ) -> anyhow::Result<
        Result<Option<Vec<golem_api_1_x::oplog::AttributedPublicOplogEntry>>, OplogReadError>,
    > {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (reader, read) = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            ctx.observe_function_call("golem::api::get-oplog", "get-next");
            let reader = ctx.as_wasi_view().table().get(&self_)?.0.clone();
            Ok::<_, anyhow::Error>((reader, GuestOplogRead::capture(ctx)))
        })?;
        let entry = reader.lock_owned().await;
        let cursor = GuestOplogCursor::Get(entry.clone());
        let response = read_guest_oplog_batch::<_, _, GolemApiGetOplogNext>(
            accessor,
            invocation_id,
            read,
            cursor,
            advance_on_delivery(entry, GetOplogEntry::apply),
        )
        .await?;
        guest_oplog_batch(response.result, TryInto::try_into)
    }
}

/// A `get-oplog` resource. A batch read holds the position of the reader until the batch is
/// delivered, so the batches of one reader are read one at a time.
pub struct GetOplogReader(pub(crate) Arc<tokio::sync::Mutex<GetOplogEntry>>);

#[derive(Debug, Clone)]
pub struct GetOplogEntry {
    pub owned_agent_id: OwnedAgentId,
    pub next_oplog_index: OplogIndex,
    pub current_component_revision: ComponentRevision,
    pub page_size: usize,
    pub initialized: bool,
    /// The incarnation of the agent that the first batch read. A later batch of another
    /// incarnation fails as not found.
    pub fingerprint: Option<AgentFingerprint>,
}

impl GetOplogEntry {
    pub fn new(
        owned_agent_id: OwnedAgentId,
        initial_oplog_index: OplogIndex,
        initial_component_revision: ComponentRevision,
        page_size: usize,
    ) -> Self {
        Self {
            owned_agent_id,
            next_oplog_index: initial_oplog_index,
            current_component_revision: initial_component_revision,
            page_size,
            initialized: false,
            fingerprint: None,
        }
    }

    /// Moves the reader past the batch of `response`. A failed batch, such as a denied one, leaves
    /// the reader as it was, also when the response holds other position fields, so a later call
    /// reads the same batch again. Before the first successful batch, that call again finds the
    /// component revision at its start.
    pub fn apply(&mut self, response: &HostResponseGolemApiOplogChunk) {
        if response.result.is_err() {
            return;
        }
        self.next_oplog_index = response.next_oplog_index;
        self.current_component_revision = response.current_component_revision;
        self.fingerprint = response.fingerprint;
        self.initialized = true;
    }

    /// The component revision that the next chunk continues from. `None` for a new read, which
    /// finds the component revision at its cursor.
    pub fn continued(&self) -> Option<ComponentRevision> {
        self.initialized.then_some(self.current_component_revision)
    }
}

impl<Ctx: WorkerCtx> HostSearchOplog for DurableWorkerCtx<Ctx> {
    async fn new(
        &mut self,
        agent_id: golem_api_1_x::oplog::AgentId,
        text: String,
    ) -> anyhow::Result<Resource<SearchOplogReader>> {
        self.observe_function_call("golem::api::search-oplog", "new");

        let agent_id: AgentId = golem_component_host::agent::decode_agent_id(agent_id);
        let owned_agent_id = OwnedAgentId::new(self.owned_agent_id.environment_id(), &agent_id);

        let start = OplogIndex::INITIAL;
        let entry =
            SearchOplogEntry::new(owned_agent_id, start, self.component_revision(), 100, text);
        let resource = self
            .as_wasi_view()
            .table()
            .push_resource(SearchOplogReader(Arc::new(tokio::sync::Mutex::new(entry))))?;
        Ok(resource)
    }

    async fn drop(&mut self, rep: Resource<SearchOplogReader>) -> anyhow::Result<()> {
        self.observe_function_call("golem::api::search-oplog", "drop");
        self.as_wasi_view().table().delete(rep)?;
        Ok(())
    }
}

impl<U: Send + 'static, Ctx: WorkerCtx> HostSearchOplogWithStore<U>
    for HasSelf<DurableWorkerCtx<Ctx>>
{
    /// Reads the next batch of the search. The batches of one search are read one at a time, so
    /// two guest tasks reading with the same search never read the same batch.
    async fn get_next(
        accessor: &Accessor<U, Self>,
        self_: Resource<SearchOplogReader>,
    ) -> anyhow::Result<
        Result<
            Option<
                Vec<(
                    golem_api_1_x::oplog::OplogIndex,
                    golem_api_1_x::oplog::AttributedPublicOplogEntry,
                )>,
            >,
            OplogReadError,
        >,
    > {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let (reader, read) = with_import_access(accessor, |mut access| {
            let ctx = access.get();
            ctx.observe_function_call("golem::api::search-oplog", "get-next");
            let reader = ctx.as_wasi_view().table().get(&self_)?.0.clone();
            Ok::<_, anyhow::Error>((reader, GuestOplogRead::capture(ctx)))
        })?;
        let entry = reader.lock_owned().await;
        let cursor = GuestOplogCursor::Search(entry.clone());
        let response = read_guest_oplog_batch::<_, _, GolemApiSearchOplogNext>(
            accessor,
            invocation_id,
            read,
            cursor,
            advance_on_delivery(entry, SearchOplogEntry::apply),
        )
        .await?;
        guest_oplog_batch(response.result, |entry| {
            let index: golem_api_1_x::oplog::OplogIndex = entry.oplog_index.into();
            Ok((index, entry.try_into()?))
        })
    }
}

/// A `search-oplog` resource. A batch read holds the position of the search until the batch is
/// delivered, so the batches of one search are read one at a time.
pub struct SearchOplogReader(pub(crate) Arc<tokio::sync::Mutex<SearchOplogEntry>>);

#[derive(Debug, Clone)]
pub struct SearchOplogEntry {
    pub owned_agent_id: OwnedAgentId,
    pub next_oplog_index: OplogIndex,
    pub current_component_revision: ComponentRevision,
    /// The last entry that the search reads, fixed by its first page. Each page adds entries to
    /// the oplog of the caller, so a search of its own oplog that read up to the current end could
    /// fall behind the end on every page and never finish.
    pub last_oplog_index: Option<OplogIndex>,
    pub page_size: usize,
    pub query: String,
    pub initialized: bool,
    /// The incarnation of the agent that the first batch read. A later batch of another
    /// incarnation fails as not found.
    pub fingerprint: Option<AgentFingerprint>,
}

impl SearchOplogEntry {
    pub fn new(
        owned_agent_id: OwnedAgentId,
        initial_oplog_index: OplogIndex,
        initial_component_revision: ComponentRevision,
        page_size: usize,
        query: String,
    ) -> Self {
        Self {
            owned_agent_id,
            next_oplog_index: initial_oplog_index,
            current_component_revision: initial_component_revision,
            last_oplog_index: None,
            page_size,
            query,
            initialized: false,
            fingerprint: None,
        }
    }

    /// Moves the search to the position that the response of a batch gives. A batch that failed,
    /// or that the grant denied, leaves the search as it was, also when the response holds other
    /// position fields, so a later call reads the same batch again. Before the first successful
    /// batch, that call again finds the component revision at its start, and a new search stays
    /// new, so the next batch still starts it at the retained start.
    pub fn apply(&mut self, response: &HostResponseGolemApiOplogChunk) {
        if response.result.is_err() {
            return;
        }
        self.next_oplog_index = response.next_oplog_index;
        self.current_component_revision = response.current_component_revision;
        self.last_oplog_index = response.last_oplog_index;
        self.fingerprint = response.fingerprint;
        self.initialized = true;
    }

    /// The component revision that the next batch continues from. `None` for a new search, which
    /// starts at its cursor, or at the retained start when the cursor is below it.
    pub fn continued(&self) -> Option<ComponentRevision> {
        self.initialized.then_some(self.current_component_revision)
    }
}

/// Enriches the entries of the oplog of `access.owned_agent_id` after the grant check. An error
/// fails the call without a response.
/// Enriches `entries`. `authorized` is the retention that the grant check of the call named the
/// divergence indexes with, and the incarnation of the agent that it authorized; without a grant
/// check the retention at the read and the incarnation that the enrichment resolves stand in for
/// them. The enrichment fails as not found when the agent is another incarnation after its reads.
async fn enrich_entries<U: Send + 'static, Ctx: WorkerCtx>(
    access: &GuestOplogAccess<'_, U, Ctx>,
    entries: Vec<(u64, OplogEnrichmentEntry)>,
    component_revision: u64,
    authorized: Option<(OplogRetention, AgentFingerprint)>,
) -> Result<Result<Vec<u8>, String>, WorkerExecutorError> {
    let owned_agent_id = access.owned_agent_id;
    let deps = access.deps();
    let identity = deps
        .worker_service
        .resolve_agent_identity(owned_agent_id)
        .await
        .map_err(|err| err.to_string())
        .and_then(|identity| {
            identity.ok_or_else(|| format!("agent {owned_agent_id} does not exist"))
        });
    // The incarnation that the grant check authorized, or else the one that the enrichment
    // resolved.
    let fingerprint = authorized
        .map(|(_, fingerprint)| fingerprint)
        .or_else(|| identity.as_ref().ok().map(|identity| identity.fingerprint));
    let owners = match &identity {
        Ok(identity) => {
            let mut owner_starts = GuestOwnerStarts::new(access);
            let owners = enrichment_owners(
                deps.oplog_service.clone(),
                owned_agent_id,
                identity.agent_mode,
                &entries,
                &mut owner_starts,
            )
            .await
            .map_err(guest_oplog_read_error);
            owner_starts.finish(owners)?
        }
        Err(error) => Err(error.clone()),
    };
    let mut owner_starts = GuestOwnerStarts::new(access);
    let result = async {
        let identity = identity?;
        let owners = owners?;
        let mut current_revision = ComponentRevision::try_from(component_revision)?;
        let agent_mode = identity.agent_mode;
        let retention = deps
            .oplog_service
            .retention(owned_agent_id, agent_mode)
            .await
            .map_err(|error| error.to_string())?;
        let expected_request_window = expected_request_window(
            authorized.map_or(retention, |(authorized, _)| authorized),
            retention,
        );
        let mut access = EnrichedEntries {
            passed: entries
                .iter()
                .map(|(index, _)| OplogIndex::from_u64(*index))
                .collect(),
            agent_id: &owned_agent_id.agent_id,
            retention,
            access: &mut owner_starts,
        };
        let agent_type = &identity.create_parameters().agent_type_name;
        let pinned_plugins = identity
            .create_parameters()
            .standalone_tool
            .as_ref()
            .map(|tool| {
                tool.activation
                    .processor_plugins()
                    .cloned()
                    .collect::<Vec<_>>()
            });

        let mut result = Vec::with_capacity(entries.len());
        for ((index, entry), owner) in entries.into_iter().zip(owners) {
            if let Some(revision) = match &entry {
                OplogEnrichmentEntry::CreateProjection { parameters, .. } => {
                    Some(parameters.component_revision)
                }
                OplogEnrichmentEntry::Other(entry) => entry.specifies_component_revision(),
            } {
                current_revision = revision;
            }
            let oplog_index = OplogIndex::from_u64(index);
            let entry = PublicOplogEntry::from_enrichment_entry(
                oplog_index,
                entry,
                deps.oplog_service.clone(),
                deps.component_service.clone(),
                owned_agent_id,
                agent_mode,
                identity.create_parameters().component_id,
                identity.create_parameters().owner_kind,
                agent_type.as_ref(),
                current_revision,
                GUEST_CLAIM_VISIBILITY,
                pinned_plugins.as_deref(),
                Some(&expected_request_window),
                &mut access,
            )
            .await
            .map_err(|error| error.to_string())?;
            let entry = without_installation_parameters(owner.complete(entry));
            result.push(PublicOplogEntryWithIndex {
                oplog_index,
                attribution: owner.attribution,
                entry,
            });
        }
        serde_json::to_vec(&result).map_err(|error| error.to_string())
    }
    .await;
    let result = owner_starts.finish(result)?;
    // The storage of an oplog does not name the incarnation. When the agent was deleted, or
    // deleted and created again under the same ID, after the grant check, the reads can find
    // entries of another incarnation, such as a writer that a line would name, so the enrichment
    // fails as not found.
    Ok(match fingerprint {
        Some(fingerprint) => match overtaken_read_error(deps, owned_agent_id, fingerprint).await {
            Some(error) => Err(error),
            None => result,
        },
        None => result,
    })
}

/// Every function of `golem:api/oplog` runs in a Store task (see [`OplogHostWithStore`]).
impl<Ctx: WorkerCtx> OplogHost for DurableWorkerCtx<Ctx> {}

impl<U: Send + 'static, Ctx: WorkerCtx> OplogHostWithStore<U> for HasSelf<DurableWorkerCtx<Ctx>> {
    /// Enriches raw oplog entries in a Store task, so sibling guest tasks progress meanwhile. The
    /// `Start` of the call authorizes every index that the enrichment reads; the identity and
    /// owner lookups of that check and the enrichment race the agent's interrupt signal.
    async fn enrich_oplog_entries(
        accessor: &Accessor<U, Self>,
        environment_id: golem_api_1_x::host::EnvironmentId,
        agent_id: golem_api_1_x::oplog::AgentId,
        entries: Vec<(u64, golem_api_1_x::oplog::OplogEntry)>,
        component_revision: u64,
    ) -> anyhow::Result<Result<Vec<golem_api_1_x::oplog::AttributedPublicOplogEntry>, String>> {
        let invocation_id = access_invocation_id(accessor, accessor.getter())?;
        let environment_id = golem_common::model::environment::EnvironmentId::from(
            Uuid::from_u64_pair(environment_id.uuid.high_bits, environment_id.uuid.low_bits),
        );
        let agent_id: AgentId = golem_component_host::agent::decode_agent_id(agent_id);
        let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
        let reads = Arc::new(EnrichmentReads::new(&entries));
        let authorized = Arc::new(std::sync::Mutex::new(None));
        // A denied call records only the indexes of the entries.
        let denied_request = HostRequestGolemApiOplogEnrich {
            environment_id,
            agent_id,
            entries: entries
                .iter()
                .map(|(index, _)| (*index, Vec::new()))
                .collect(),
            component_revision,
        };
        // The handles of the guest leave the entries when the guest calls, whatever the call
        // decides.
        let (request_entries, prepared_entries, read) =
            with_import_access(accessor, |mut access| {
                let ctx = access.get();
                ctx.observe_function_call("golem::api::oplog", "enrich-oplog-entries");
                let (request_entries, prepared_entries) =
                    prepare_oplog_enrichment_entries(ctx, entries);
                (
                    request_entries,
                    prepared_entries,
                    GuestOplogRead::capture(ctx),
                )
            });
        let request = HostRequestGolemApiOplogEnrich {
            environment_id,
            agent_id,
            entries: request_entries,
            component_revision,
        };
        let (response, delivery) = retained_access(accessor, "oplog enrichment", move |accessor| {
            Box::pin(async move {
                let GuestOplogRead {
                    resolver,
                    lookup_interrupt,
                    mut interrupt,
                } = read;
                let targets = {
                    let resolver = resolver.clone();
                    let owned_agent_id = owned_agent_id.clone();
                    let reads = reads.clone();
                    let authorized = authorized.clone();
                    PermissionTargets::deferred(async move {
                        tokio::select! {
                            kind = lookup_interrupt => Err(WorkerExecutorError::from(kind)),
                            targets = enrichment_targets(&resolver, &owned_agent_id, &reads, &authorized) => targets,
                        }
                    })
                };
                let (check, decision) = agent_operation_check(targets);
                let start_denied_request = denied_request.clone();
                let mut handle = DurableCallSession::<GolemApiEnrichOplogEntries, NotCancellable>::start_access_with_options_and_builder(
                    accessor,
                    accessor.getter(),
                    DurableFunctionType::ReadRemote,
                    AccessClaimOptions {
                        invocation_id,
                        permission_check: Some(check),
                        ..Default::default()
                    },
                    move |context, _| {
                        Box::pin(async move {
                            Ok(if context.is_denied {
                                start_denied_request
                            } else {
                                request
                            })
                        })
                    },
                )
                .await?;
                let mut denial = live_denial(decision).await?;
                let access = GuestOplogAccess::new(accessor, &resolver, &owned_agent_id);
                if !handle.is_live() {
                    match handle
                        .replay_access_deferred(accessor, accessor.getter())
                        .await?
                    {
                        DeferredCallReplayOutcome::Replayed(response, delivery) => {
                            return Ok((response, delivery));
                        }
                        DeferredCallReplayOutcome::Incomplete(live) => handle = live,
                    }
                    // The recorded `Start` authorized the read set of the recorded request. The
                    // repair reads the entries of the current arguments, which an updated guest
                    // can change, so it authorizes their read set again.
                    let denied = tokio::select! {
                        kind = &mut interrupt => {
                            return Err(handle.trap(anyhow::Error::from(kind)));
                        }
                        denied = async {
                            access
                                .denied(
                                    enrichment_targets(&resolver, &owned_agent_id, &reads, &authorized)
                                        .await?,
                                )
                                .await
                        } => denied.map_err(|error| handle.trap(error))?,
                    };
                    denial = agent_operation_denial(denied);
                }
                let response = match (denial, prepared_entries) {
                    (Some(denial), _) => GolemApiEnrichOplogEntries::denied(&denied_request, &denial),
                    (None, Err(error)) => HostResponseGolemApiOplogEntries { result: Err(error) },
                    (None, Ok(entries)) => {
                        let result = tokio::select! {
                            kind = &mut interrupt => {
                                return Err(handle.trap(anyhow::Error::from(kind)));
                            }
                            result = enrich_entries(
                                &access,
                                entries,
                                component_revision,
                                *authorized.lock().unwrap(),
                            ) => {
                                result.map_err(|error| handle.trap(error))?
                            }
                        };
                        HostResponseGolemApiOplogEntries { result }
                    }
                };
                Ok(handle
                    .complete_access_deferred(accessor, accessor.getter(), response)
                    .await?)
            })
        })
        .await?;
        delivery.deliver_at_accessor_terminal(accessor).await?;
        match response.result {
            Ok(entries) => {
                let entries: Vec<PublicOplogEntryWithIndex> = serde_json::from_slice(&entries)
                    .map_err(|error| {
                        anyhow!("invalid persisted enriched public oplog entries: {error}")
                    })?;
                entries
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<Vec<_>, String>>()
                    .map(Ok)
                    .map_err(|error| {
                        anyhow!("cannot project oplog entry to golem:api/oplog@1.5.0: {error}")
                    })
            }
            Err(error) => Ok(Err(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::Timestamp;
    use golem_common::model::account::AccountId;
    use golem_common::model::agent::{AgentMode, OwnerKind};
    use golem_common::model::component::{PluginInstallationId, PluginPriority};
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::oplog::public_oplog_entry::{
        ActivatePluginParams, CreateParams, DeactivatePluginParams, GrowMemoryParams,
        OplogProcessorCheckpointParams, SuccessfulUpdateParams,
    };
    use std::collections::BTreeMap;
    use test_r::test;

    fn installation(
        grant: u128,
        name: &str,
        parameters: &BTreeMap<String, String>,
    ) -> PluginInstallationDescription {
        PluginInstallationDescription {
            installation_id: PluginInstallationId(Uuid::from_u128(grant)),
            installation_name: name.to_string(),
            plugin_priority: PluginPriority(0),
            plugin_name: name.to_string(),
            plugin_version: "1.0.0".to_string(),
            parameters: parameters.clone(),
        }
    }

    /// One public entry of each kind that holds a plugin installation, with `parameters` on every
    /// installation, and one entry that holds none.
    fn entries_with(parameters: &BTreeMap<String, String>) -> Vec<PublicOplogEntry> {
        let timestamp = Timestamp::from(1_000);
        let p = installation(0x91, "p", parameters);
        let q = installation(0x92, "q", parameters);
        vec![
            PublicOplogEntry::Create(CreateParams {
                timestamp,
                agent_id: AgentId::from_parts(7, 1),
                agent_type_name: None,
                owner_kind: OwnerKind::ComponentAgent,
                agent_mode: AgentMode::Durable,
                component_revision: ComponentRevision::INITIAL,
                env: BTreeMap::new(),
                created_by: AccountId(Uuid::from_u128(0xacc0)),
                environment_id: EnvironmentId(Uuid::from_u128(0xe0)),
                parent: None,
                component_size: 17,
                initial_total_linear_memory_size: 29,
                initial_active_plugins: BTreeSet::from([p.clone(), q.clone()]),
                local_agent_config: Vec::new(),
                instance_id: Uuid::from_u128(0x4),
                never_live: false,
                standalone_tool: None,
            }),
            PublicOplogEntry::SuccessfulUpdate(SuccessfulUpdateParams {
                timestamp,
                target_revision: ComponentRevision::new(2).unwrap(),
                new_component_size: 17,
                new_active_plugins: BTreeSet::from([p, q.clone()]),
                snapshot_assisted_details: None,
                bootstrap: None,
            }),
            PublicOplogEntry::ActivatePlugin(ActivatePluginParams {
                timestamp,
                plugin: q.clone(),
                requester: golem_common::base_model::caller::PublicCaller::new(
                    &golem_common::model::caller::Caller::anonymous(),
                    ClaimVisibility::Hidden,
                ),
            }),
            PublicOplogEntry::DeactivatePlugin(DeactivatePluginParams {
                timestamp,
                plugin: q.clone(),
                requester: golem_common::base_model::caller::PublicCaller::new(
                    &golem_common::model::caller::Caller::anonymous(),
                    ClaimVisibility::Hidden,
                ),
            }),
            PublicOplogEntry::OplogProcessorCheckpoint(OplogProcessorCheckpointParams {
                timestamp,
                plugin: q,
                source_component_revision: ComponentRevision::INITIAL,
                target_agent_id: AgentId::from_parts(7, 2),
                confirmed_up_to: OplogIndex::from_u64(3),
                sending_up_to: OplogIndex::from_u64(5),
                last_batch_start: OplogIndex::from_u64(4),
            }),
            PublicOplogEntry::GrowMemory(GrowMemoryParams {
                timestamp,
                delta: 100,
            }),
        ]
    }

    /// A guest that reads the oplog of agent X, for example processor P while it handles a batch
    /// of X's entries, gets each installation with its name and version but without its
    /// parameters. Nothing else in an entry changes, and the WIT record keeps an empty list.
    #[test]
    fn a_guest_oplog_read_gets_no_installation_parameters() {
        let parameters = BTreeMap::from([("mode".to_string(), "full".to_string())]);
        let with_parameters = entries_with(&parameters);
        let without_parameters = entries_with(&BTreeMap::new());
        assert_eq!(
            with_parameters
                .iter()
                .zip(&without_parameters)
                .filter(|(with, without)| with != without)
                .count(),
            5,
            "five entries hold installations with parameters"
        );

        let received = with_parameters
            .into_iter()
            .map(without_installation_parameters)
            .collect::<Vec<_>>();

        assert_eq!(received, without_parameters);
        for entry in received {
            let wit: golem_api_1_x::oplog::PublicOplogEntry = entry.try_into().unwrap();
            if let golem_api_1_x::oplog::PublicOplogEntry::OplogProcessorCheckpoint(params) = wit {
                assert_eq!(params.plugin.plugin_name, "q");
                assert_eq!(params.plugin.plugin_version, "1.0.0");
                assert!(params.plugin.parameters.is_empty());
            }
        }
    }

    fn failed_update(divergence_index: Option<u64>) -> golem_api_1_x::oplog::OplogEntry {
        use golem_api_1_x::oplog;
        golem_api_1_x::oplog::OplogEntry::FailedUpdate(oplog::FailedUpdateParameters {
            timestamp: crate::wasi_oplog::time::timestamp_to_instant(Timestamp::from(1_000)),
            target_revision: 2,
            details: None,
            snapshot_assisted_details: None,
            update_attempt_index: None,
            failure_class: oplog::UpdateFailureClass::Divergence,
            divergence: divergence_index.map(|oplog_index| oplog::ReplayDivergence {
                oplog_index,
                expected: oplog::ReplayStep::EndOfHistory,
                actual: oplog::ReplayStep::InvocationEnd,
                mismatched: vec![],
                replay_start: None,
            }),
        })
    }

    #[path = "retention/tests.rs"]
    mod retention;

    /// The enrichment of a failed update reads the recorded `Start` at the index of its
    /// divergence, which the guest supplies, so the oplog grant must cover that index too. A
    /// divergence below the retained start is expired: the enrichment does not read its `Start`,
    /// so the grant need not cover it.
    #[test]
    fn enrichment_authorizes_the_divergence_index_of_a_failed_update() {
        let indexes =
            EnrichmentReads::new(&[(9, failed_update(Some(1))), (10, failed_update(None))])
                .of(OwnerKind::ComponentAgent, OplogRetention::FULL);
        assert_eq!(indexes, [9, 1, 10].map(OplogIndex::from_u64).to_vec());

        let indexes =
            EnrichmentReads::new(&[(9, failed_update(Some(2))), (10, failed_update(Some(3)))]).of(
                OwnerKind::ComponentAgent,
                OplogRetention::at_boundary(OplogIndex::from_u64(3), ComponentRevision::INITIAL),
            );
        assert_eq!(indexes, [9, 10, 3].map(OplogIndex::from_u64).to_vec());
    }

    /// Enrichment reads the expected request of a divergence only when the retention that the
    /// grant check named the divergences with keeps it, also when the retention at the read
    /// starts before it, as after the agent was deleted and created again. It also reads none
    /// that the oplog no longer keeps at the read.
    #[test]
    fn enrichment_reads_no_expected_request_that_its_grant_check_omitted() {
        let at = |index| {
            OplogRetention::at_boundary(OplogIndex::from_u64(index), ComponentRevision::INITIAL)
        };
        for (authorized, current, start) in [
            (at(5), at(2), 5),
            (at(5), OplogRetention::FULL, 5),
            (at(2), at(5), 5),
            (OplogRetention::FULL, at(3), 3),
            (OplogRetention::FULL, OplogRetention::FULL, 1),
        ] {
            assert_eq!(
                expected_request_window(authorized, current),
                OplogIndex::from_u64(start)..=OplogIndex::from_u64(u64::MAX),
                "authorized {authorized:?}, current {current:?}"
            );
        }
    }

    #[test]
    fn enrichment_requires_authority_for_a_standalone_checkpoints_create_pin() {
        use golem_common::model::card::GrantSurface;
        use golem_common::model::card::owner::AgentOwnerPattern;

        let checkpoint = golem_common::model::oplog::OplogEntry::OplogProcessorCheckpoint {
            timestamp: Timestamp::from(2_000),
            installation_id: golem_common::model::component::PluginInstallationId::new(),
            source_component_revision: ComponentRevision::INITIAL,
            target_agent_id: AgentId::random_reserved(),
            confirmed_up_to: OplogIndex::from_u64(4),
            sending_up_to: OplogIndex::from_u64(4),
            last_batch_start: OplogIndex::from_u64(2),
            delivery: None,
        };
        for owner_kind in [
            OwnerKind::StandaloneTool,
            OwnerKind::ComponentAgent,
            OwnerKind::OplogProcessor,
        ] {
            let indexes = EnrichmentReads::new(&[(5, checkpoint.clone().try_into().unwrap())])
                .of(owner_kind, OplogRetention::FULL);
            for grant_start in [1, 5] {
                let owner = AgentOwnerPattern::AnyAgents;
                let grant = GrantSurface {
                    positive: vec![
                        oplog_target(owner.clone(), Some(grant_start), Some(5)).unwrap(),
                    ],
                    ..Default::default()
                };
                let granted = indexes.iter().all(|index| {
                    grant
                        .allows(
                            &oplog_target(
                                owner.clone(),
                                Some(index.as_u64()),
                                Some(index.as_u64()),
                            )
                            .unwrap(),
                        )
                        .unwrap()
                });
                assert_eq!(
                    granted,
                    grant_start == 1 || owner_kind != OwnerKind::StandaloneTool,
                    "{owner_kind:?}, grant {grant_start}..=5, read set {indexes:?}"
                );
            }
            assert_eq!(
                EnrichmentReads::new(&[(5, failed_update(None))])
                    .of(owner_kind, OplogRetention::FULL),
                vec![OplogIndex::from_u64(5)],
                "entries that do not render pins need no Create authority"
            );
        }
    }

    /// A reader finds the component revision at its start before its first batch, and uses the
    /// revision of the previous batch after it. A failed batch, such as one without the grant, is
    /// not a previous batch: it changes no field of the reader, also when the response holds other
    /// position fields. So a later call that the grant allows after a failed first batch finds the
    /// revision at the start again, not the revision of the reading agent.
    #[test]
    fn a_failed_batch_leaves_the_oplog_readers_as_they_were() {
        let owned_agent_id = OwnedAgentId::new(
            golem_common::model::environment::EnvironmentId(uuid::Uuid::from_u128(1)),
            &AgentId::from_parts(7, 1),
        );
        let start = OplogIndex::from_u64(201);
        let mut get = GetOplogEntry::new(
            owned_agent_id.clone(),
            start,
            ComponentRevision::new(5).unwrap(),
            100,
        );
        let mut search = SearchOplogEntry::new(
            owned_agent_id,
            start,
            ComponentRevision::new(5).unwrap(),
            100,
            "failed-update".to_string(),
        );
        let state = |get: &GetOplogEntry, search: &SearchOplogEntry| {
            (
                (
                    get.next_oplog_index,
                    get.current_component_revision,
                    get.fingerprint,
                    get.initialized,
                ),
                (
                    search.next_oplog_index,
                    search.current_component_revision,
                    search.last_oplog_index,
                    search.fingerprint,
                    search.initialized,
                ),
            )
        };
        let fail = |get: &mut GetOplogEntry, search: &mut SearchOplogEntry| {
            for error in [
                AGENT_OPERATION_PERMISSION_DENIED,
                OPLOG_AGENT_NOT_FOUND,
                "agent does not exist",
            ] {
                let failed = HostResponseGolemApiOplogChunk {
                    result: Err(error.to_string()),
                    next_oplog_index: OplogIndex::from_u64(401),
                    current_component_revision: ComponentRevision::new(9).unwrap(),
                    last_oplog_index: Some(OplogIndex::from_u64(400)),
                    fingerprint: Some(AgentFingerprint(uuid::Uuid::from_u128(9))),
                };
                get.apply(&failed);
                search.apply(&failed);
            }
        };

        let before = state(&get, &search);
        fail(&mut get, &mut search);
        assert_eq!(state(&get, &search), before);

        let read = HostResponseGolemApiOplogChunk {
            result: Ok(None),
            next_oplog_index: OplogIndex::from_u64(301),
            current_component_revision: ComponentRevision::new(2).unwrap(),
            last_oplog_index: Some(OplogIndex::from_u64(300)),
            fingerprint: Some(AgentFingerprint(uuid::Uuid::from_u128(2))),
        };
        get.apply(&read);
        search.apply(&read);
        let after_read = (
            (
                read.next_oplog_index,
                read.current_component_revision,
                read.fingerprint,
                true,
            ),
            (
                read.next_oplog_index,
                read.current_component_revision,
                read.last_oplog_index,
                read.fingerprint,
                true,
            ),
        );
        assert_eq!(state(&get, &search), after_read);
        fail(&mut get, &mut search);
        assert_eq!(state(&get, &search), after_read);
    }
}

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

use super::{AGENT_OPERATION_PERMISSION_DENIED, agent_operation_denial, resolve_agent_owner};
use crate::durable_host::DurabilityHost;
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::authorization::targets::oplog_target;
use crate::durable_host::concurrent::CallReplayOutcome;
use crate::durable_host::concurrent::DurableCallSession;
use crate::durable_host::concurrent::NotCancellable;
use crate::durable_host::concurrent::ResolvedCall;
use crate::model::public_oplog::OwnerStartAccess;
use crate::model::public_oplog::PublicOplogEntryOps;
use crate::model::public_oplog::{
    enrichment_owners, get_guest_oplog_chunk, guest_oplog_read_error, read_expected_requests,
    search_guest_oplog, unread_expected_requests,
};
use crate::preview2::golem_api_1_x;
use crate::preview2::golem_api_1_x::oplog::Host as OplogHost;
use crate::preview2::golem_api_1_x::oplog::HostGetOplog;
use crate::preview2::golem_api_1_x::oplog::HostSearchOplog;
use crate::preview2::golem_api_1_x::oplog::OplogReadError;
use crate::preview2::golem_api_1_x::oplog::SearchOplog;
use crate::services::HasOplogService;
use crate::services::oplog::retention::OplogRetention;
use crate::services::worker::ResolvedAgentIdentity;
use crate::worker::status::calculate_last_known_status_with_checkpoint;
use crate::worker::status::decoding_revision_at;
use crate::workerctx::WorkerCtx;
use anyhow::anyhow;
use golem_common::base_model::caller::ClaimVisibility;
use golem_common::model::AgentFingerprint;
use golem_common::model::AgentId;
use golem_common::model::OplogIndex;
use golem_common::model::OwnedAgentId;
use golem_common::model::agent::OwnerKind;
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
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::collections::BTreeSet;
use std::ops::RangeInclusive;
use uuid::Uuid;
use wasmtime::component::Resource;
use wasmtime_wasi::IoView;

async fn oplog_read_denied<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    owned_agent_id: &OwnedAgentId,
    start: OplogIndex,
    page_size: usize,
) -> Result<bool, WorkerExecutorError> {
    if owned_agent_id.environment_id != ctx.owned_agent_id.environment_id {
        return Ok(true);
    }
    let Some(owner) = resolve_agent_owner(ctx, &owned_agent_id.agent_id).await? else {
        return Ok(true);
    };
    let Some(end) = (page_size as u64)
        .checked_sub(1)
        .and_then(|offset| start.as_u64().checked_add(offset))
        .map(OplogIndex::from_u64)
    else {
        return Ok(true);
    };
    let target = match oplog_target(owner, Some(start.into()), Some(end.into())) {
        Ok(target) => target,
        Err(_) => return Ok(true),
    };
    Ok(ctx.authorize_live_permission(&target).await?.is_err())
}

async fn oplog_entries_denied<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    owned_agent_id: &OwnedAgentId,
    indexes: &[OplogIndex],
) -> Result<bool, WorkerExecutorError> {
    if owned_agent_id.environment_id != ctx.owned_agent_id.environment_id {
        return Ok(true);
    }
    let Some(owner) = resolve_agent_owner(ctx, &owned_agent_id.agent_id).await? else {
        return Ok(true);
    };
    let targets = indexes
        .iter()
        .map(|index| oplog_target(owner.clone(), Some((*index).into()), Some((*index).into())))
        .collect::<Result<Vec<_>, _>>();
    let Ok(targets) = targets else {
        return Ok(true);
    };
    Ok(ctx.authorize_live_permissions(&targets).await?.is_err())
}

/// The access of a guest oplog read to the owning `Start` entries outside its batch: it checks
/// the grant of the caller for each of them before the read reads it. An error of the check fails
/// the read, and is kept in `failure` for the caller to raise.
struct GuestOwnerStarts<'a, Ctx: WorkerCtx> {
    ctx: &'a mut DurableWorkerCtx<Ctx>,
    owned_agent_id: &'a OwnedAgentId,
    failure: Option<WorkerExecutorError>,
}

impl<'a, Ctx: WorkerCtx> GuestOwnerStarts<'a, Ctx> {
    fn new(ctx: &'a mut DurableWorkerCtx<Ctx>, owned_agent_id: &'a OwnedAgentId) -> Self {
        Self {
            ctx,
            owned_agent_id,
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

impl<Ctx: WorkerCtx> OwnerStartAccess for GuestOwnerStarts<'_, Ctx> {
    async fn check(&mut self, index: OplogIndex) -> Result<(), String> {
        match oplog_entries_denied(self.ctx, self.owned_agent_id, &[index]).await {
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
async fn guest_divergences_denied<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    owned_agent_id: &OwnedAgentId,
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
    let agent_mode = ctx
        .state
        .worker_service
        .resolve_agent_identity(owned_agent_id)
        .await?
        .ok_or_else(|| {
            WorkerExecutorError::unknown(format!("agent {owned_agent_id} does not exist"))
        })?
        .agent_mode;
    let oplog_service = ctx.state.oplog_service();
    let retention = oplog_service.retention(owned_agent_id, agent_mode).await?;
    let indexes = unread_expected_requests(entries, start, count, retention);
    if indexes.is_empty() {
        return Ok(false);
    }
    if oplog_entries_denied(ctx, owned_agent_id, &indexes).await? {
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

/// The indexes enrichment reads, including a failed update's divergence and the standalone
/// Create pin used to describe processor installations. A divergence below the start that
/// `retention` gives is not read, so it is not named.
fn enrichment_read_indexes(
    entries: &[(u64, golem_api_1_x::oplog::OplogEntry)],
    owner_kind: OwnerKind,
    retention: OplogRetention,
) -> Vec<OplogIndex> {
    entries
        .iter()
        .flat_map(|(index, entry)| {
            let divergence = match entry {
                golem_api_1_x::oplog::OplogEntry::FailedUpdate(params) => params
                    .divergence
                    .as_ref()
                    .map(|divergence| divergence.oplog_index)
                    .filter(|index| retention.retains(OplogIndex::from_u64(*index))),
                _ => None,
            };
            let pin = (owner_kind == OwnerKind::StandaloneTool
                && matches!(
                    entry,
                    golem_api_1_x::oplog::OplogEntry::Create(_)
                        | golem_api_1_x::oplog::OplogEntry::OplogProcessorCheckpoint(_)
                ))
            .then_some(OplogIndex::INITIAL.as_u64());
            std::iter::once(*index)
                .chain(divergence)
                .chain(pin)
                .map(OplogIndex::from_u64)
        })
        .collect()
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

/// Checks the grant for every oplog index that enriching `entries` reads. When the grant allows
/// the read, returns the retention that named the divergence indexes that the grant check covers,
/// and the incarnation of the agent that the grant check authorized.
/// When the grant denies the read, rejects the handles in `entries` and returns the request to
/// record with the denial, which holds only the entry indexes.
async fn oplog_enrichment_denial<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    owned_agent_id: &OwnedAgentId,
    entries: &mut Option<Vec<(u64, golem_api_1_x::oplog::OplogEntry)>>,
    component_revision: u64,
) -> Result<
    Result<(OplogRetention, AgentFingerprint), (HostRequestGolemApiOplogEnrich, String)>,
    WorkerExecutorError,
> {
    let mut authorized = None;
    let denied = if owned_agent_id.environment_id != ctx.owned_agent_id.environment_id {
        true
    } else if let Some(identity) = ctx
        .state
        .worker_service
        .resolve_agent_identity(owned_agent_id)
        .await?
    {
        let retention = ctx
            .state
            .oplog_service()
            .retention(owned_agent_id, identity.agent_mode)
            .await?;
        let read_indexes = enrichment_read_indexes(
            entries.as_ref().expect("raw oplog entries must be present"),
            identity.create_parameters().owner_kind,
            retention,
        );
        authorized = Some((retention, identity.fingerprint));
        oplog_entries_denied(ctx, owned_agent_id, &read_indexes).await?
    } else {
        true
    };
    let Some(denial) = agent_operation_denial(denied) else {
        return Ok(Ok(authorized.expect(
            "an allowed enrichment checked the grant with the retention",
        )));
    };
    let entries = entries.take().expect("raw oplog entries must be present");
    let entry_indexes = entries
        .iter()
        .map(|(index, _)| (*index, Vec::new()))
        .collect();
    let _ = crate::model::public_oplog::wit::reject_quota_handles_in_oplog_entries(entries, ctx);
    let request = HostRequestGolemApiOplogEnrich {
        environment_id: owned_agent_id.environment_id,
        agent_id: owned_agent_id.agent_id,
        entries: entry_indexes,
        component_revision,
    };
    Ok(Err((request, denial)))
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
async fn status_revision_lookup<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    identity: &ResolvedAgentIdentity,
    owned_agent_id: &OwnedAgentId,
    continued: Option<ComponentRevision>,
) -> Result<
    impl FnOnce(OplogIndex) -> std::future::Ready<Result<ComponentRevision, String>> + use<Ctx>,
    String,
> {
    let create_revision = identity.create_parameters().component_revision;
    let status = match continued {
        Some(_) => None,
        None => {
            let missing = || OPLOG_AGENT_NOT_FOUND.to_string();
            let cached = ctx
                .state
                .worker_service
                .get(owned_agent_id)
                .await
                .map_err(|err| err.to_string())?
                .ok_or_else(missing)?;
            Some(
                calculate_last_known_status_with_checkpoint(
                    &ctx.state,
                    owned_agent_id,
                    identity.fingerprint,
                    identity.agent_mode,
                    cached.last_known_status,
                )
                .await
                .map_err(|error| WorkerExecutorError::from(error).to_string())?
                .ok_or_else(missing)?,
            )
        }
    };
    Ok(move |start: OplogIndex| {
        std::future::ready(Ok(status
            .and_then(|status| decoding_revision_at(&status, start))
            .unwrap_or(create_revision)))
    })
}

/// The agent identity of a guest oplog read. A batch after the first names the incarnation that
/// the first batch read (`fingerprint`), and fails as not found when the agent is another
/// incarnation: the agent was deleted and created again under the same ID.
async fn guest_read_identity<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    owned_agent_id: &OwnedAgentId,
    fingerprint: Option<AgentFingerprint>,
) -> Result<ResolvedAgentIdentity, String> {
    let identity = ctx
        .state
        .worker_service
        .resolve_agent_identity(owned_agent_id)
        .await
        .map_err(|err| err.to_string())?
        .ok_or_else(|| OPLOG_AGENT_NOT_FOUND.to_string())?;
    if fingerprint.is_some_and(|fingerprint| fingerprint != identity.fingerprint) {
        return Err(OPLOG_AGENT_NOT_FOUND.to_string());
    }
    if identity.create_parameters().owner_kind == OwnerKind::StandaloneTool
        && oplog_entries_denied(ctx, owned_agent_id, &[OplogIndex::INITIAL])
            .await
            .map_err(|error| error.to_string())?
    {
        return Err(AGENT_OPERATION_PERMISSION_DENIED.to_string());
    }
    Ok(identity)
}

/// The result of a live guest batch that read the oplog of the incarnation `fingerprint`
/// (`None` when the batch failed before it resolved and authorized the agent, so it read no
/// oplog of an incarnation, also not for the status of the agent), after the grant check of the
/// replay divergences outside the batch. The batch fails with `agent-not-found` when the agent is
/// no longer that incarnation after these reads, also when a read failed: the storage of an oplog
/// does not name the incarnation, so a batch that the deletion of the agent, and its creation
/// again under the same ID, overtook can read entries of the new incarnation, or fail on the
/// deleted oplog. When the agent is still that incarnation, the batch keeps its own result and
/// error. Only a live batch reads the oplog, so replay does not run this check: it restores the
/// recorded response.
async fn checked_guest_batch<Ctx: WorkerCtx, T>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    owned_agent_id: &OwnedAgentId,
    start: OplogIndex,
    page_size: usize,
    mut result: Result<T, String>,
    entries: impl FnOnce(&mut T) -> &mut Vec<PublicOplogEntryWithIndex>,
    fingerprint: Option<AgentFingerprint>,
) -> Result<Result<T, String>, WorkerExecutorError> {
    let divergences_denied = match &mut result {
        Ok(batch) => {
            guest_divergences_denied(ctx, owned_agent_id, entries(batch), start, page_size).await
        }
        Err(_) => Ok(false),
    };
    if let Some(fingerprint) = fingerprint
        && let Some(error) = overtaken_read_error(ctx, owned_agent_id, fingerprint).await
    {
        return Ok(Err(error));
    }
    if divergences_denied? {
        result = Err(AGENT_OPERATION_PERMISSION_DENIED.to_string());
    }
    Ok(result)
}

/// The error of a live read of the oplog of the incarnation `fingerprint` of the agent when the
/// agent is no longer that incarnation after the read: `OPLOG_AGENT_NOT_FOUND`, or the error of
/// the lookup. `None` when the agent is still that incarnation.
async fn overtaken_read_error<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    owned_agent_id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
) -> Option<String> {
    match ctx
        .state
        .worker_service
        .resolve_agent_identity(owned_agent_id)
        .await
    {
        Ok(Some(identity)) if identity.fingerprint == fingerprint => None,
        Ok(_) => Some(OPLOG_AGENT_NOT_FOUND.to_string()),
        Err(error) => Some(error.to_string()),
    }
}

async fn get_oplog_chunk<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    entry: &GetOplogEntry,
) -> Result<
    (
        Result<crate::model::public_oplog::PublicOplogChunk, String>,
        Option<AgentFingerprint>,
    ),
    WorkerExecutorError,
> {
    let identity = match guest_read_identity(ctx, &entry.owned_agent_id, entry.fingerprint).await {
        Ok(identity) => identity,
        Err(error) => return Ok((Err(error), None)),
    };
    let revision_at = match status_revision_lookup(
        ctx,
        &identity,
        &entry.owned_agent_id,
        entry.continued(),
    )
    .await
    {
        Ok(revision_at) => revision_at,
        Err(error) => return Ok((Err(error), Some(identity.fingerprint))),
    };
    let component_service = ctx.state.component_service.clone();
    let oplog_service = ctx.state.oplog_service();
    let mut access = GuestOwnerStarts::new(ctx, &entry.owned_agent_id);
    let result = get_guest_oplog_chunk(
        component_service,
        oplog_service,
        &entry.owned_agent_id,
        identity.agent_mode,
        identity.create_parameters().component_id,
        identity.create_parameters().owner_kind,
        identity.create_parameters().agent_type_name.as_ref(),
        entry.next_oplog_index,
        entry.continued(),
        revision_at,
        entry.page_size,
        GUEST_CLAIM_VISIBILITY,
        &mut access,
    )
    .await;
    access
        .finish(result)
        .map(|result| (result, Some(identity.fingerprint)))
}

async fn get_search_oplog_chunk<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    entry: &SearchOplogEntry,
) -> Result<
    (
        Result<crate::model::public_oplog::PublicOplogSearchResult, String>,
        Option<AgentFingerprint>,
    ),
    WorkerExecutorError,
> {
    let identity = match guest_read_identity(ctx, &entry.owned_agent_id, entry.fingerprint).await {
        Ok(identity) => identity,
        Err(error) => return Ok((Err(error), None)),
    };
    let revision_at = match status_revision_lookup(
        ctx,
        &identity,
        &entry.owned_agent_id,
        entry.continued(),
    )
    .await
    {
        Ok(revision_at) => revision_at,
        Err(error) => return Ok((Err(error), Some(identity.fingerprint))),
    };
    let component_service = ctx.state.component_service.clone();
    let oplog_service = ctx.state.oplog_service();
    let scan_budget = ctx.state.config.limits.scan_budget;
    let mut access = GuestOwnerStarts::new(ctx, &entry.owned_agent_id);
    let result = search_guest_oplog(
        component_service,
        oplog_service,
        &entry.owned_agent_id,
        identity.agent_mode,
        identity.create_parameters().component_id,
        identity.create_parameters().owner_kind,
        identity.create_parameters().agent_type_name.as_ref(),
        entry.next_oplog_index,
        entry.last_oplog_index,
        entry.page_size,
        entry.continued(),
        revision_at,
        &entry.query,
        scan_budget,
        GUEST_CLAIM_VISIBILITY,
        &mut access,
    )
    .await;
    access
        .finish(result)
        .map(|result| (result, Some(identity.fingerprint)))
}

impl<Ctx: WorkerCtx> HostGetOplog for DurableWorkerCtx<Ctx> {
    async fn new(
        &mut self,
        agent_id: golem_api_1_x::oplog::AgentId,
        start: golem_api_1_x::oplog::OplogIndex,
    ) -> anyhow::Result<Resource<GetOplogEntry>> {
        self.observe_function_call("golem::api::get-oplog", "new");

        let agent_id: AgentId = agent_id.into();
        let owned_agent_id = OwnedAgentId::new(self.owned_agent_id.environment_id(), &agent_id);

        // The oplog starts at index 1, and a read from 0 reads from 1. The resource starts at the
        // first index that it reads, so the grant check of a batch covers the indexes it reads.
        let start = OplogIndex::from_u64(start).max(OplogIndex::INITIAL);
        let entry = GetOplogEntry::new(
            owned_agent_id,
            start,
            self.component_metadata().revision,
            100,
        );
        let resource = self.as_wasi_view().table().push(entry)?;
        Ok(resource)
    }

    async fn get_next(
        &mut self,
        self_: Resource<GetOplogEntry>,
    ) -> anyhow::Result<
        Result<Option<Vec<golem_api_1_x::oplog::AttributedPublicOplogEntry>>, OplogReadError>,
    > {
        self.observe_function_call("golem::api::get-oplog", "get-next");

        let begun = DurableCallSession::<GolemApiGetOplogNext, NotCancellable>::begin(
            self,
            DurableFunctionType::ReadRemote,
        )
        .await?;
        let response = 'response: {
            let (mut handle, entry) = match begun.resolve(self).await? {
                ResolvedCall::Live(begun) => {
                    let entry = self.as_wasi_view().table().get(&self_)?.clone();
                    let denied = oplog_read_denied(
                        self,
                        &entry.owned_agent_id,
                        entry.next_oplog_index,
                        entry.page_size,
                    )
                    .await?;
                    let request = HostRequestGolemApiOplogRead {
                        agent_id: entry.owned_agent_id.agent_id(),
                        next_oplog_index: entry.next_oplog_index,
                        query: None,
                        page_size: entry.page_size,
                        current_component_revision: entry
                            .initialized
                            .then_some(entry.current_component_revision),
                    };
                    if let Some(denial) = agent_operation_denial(denied) {
                        break 'response begun.start_live_denied(self, request, denial).await?;
                    }
                    (begun.start_live(self, request).await?, entry)
                }
                ResolvedCall::Replay(mut handle) => {
                    match handle.replay(self).await? {
                        CallReplayOutcome::Replayed(response) => break 'response response,
                        CallReplayOutcome::Incomplete(live) => {
                            handle = live;
                        }
                    }
                    let entry = self.as_wasi_view().table().get(&self_)?.clone();
                    (handle, entry)
                }
            };

            let (result, read_fingerprint) = get_oplog_chunk(self, &entry)
                .await
                .map_err(|error| handle.trap(error))?;
            let result = checked_guest_batch(
                self,
                &entry.owned_agent_id,
                entry.next_oplog_index,
                entry.page_size,
                result,
                |batch| &mut batch.entries,
                read_fingerprint,
            )
            .await
            .map_err(|error| handle.trap(error))?;
            let response = match result {
                Ok(chunk) if chunk.next_oplog_index != entry.next_oplog_index => {
                    let entries = chunk
                        .entries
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
                        next_oplog_index: chunk.next_oplog_index,
                        current_component_revision: chunk.current_component_revision,
                        last_oplog_index: None,
                        fingerprint: read_fingerprint,
                    }
                }
                Ok(chunk) => HostResponseGolemApiOplogChunk {
                    result: Ok(None),
                    next_oplog_index: chunk.next_oplog_index,
                    current_component_revision: chunk.current_component_revision,
                    last_oplog_index: None,
                    fingerprint: read_fingerprint,
                },
                Err(error) => HostResponseGolemApiOplogChunk {
                    result: Err(error),
                    next_oplog_index: entry.next_oplog_index,
                    current_component_revision: entry.current_component_revision,
                    last_oplog_index: None,
                    fingerprint: entry.fingerprint,
                },
            };
            handle.complete(self, response).await?
        };

        self.as_wasi_view()
            .table()
            .get_mut(&self_)
            .map(|entry| entry.apply(&response))?;
        match response.result {
            Ok(Some(entries)) => {
                let entries: Vec<PublicOplogEntryWithIndex> = serde_json::from_slice(&entries)
                    .map_err(|error| anyhow!("invalid persisted public oplog chunk: {error}"))?;
                let entries = entries
                    .into_iter()
                    .map(TryInto::try_into)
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

    async fn drop(&mut self, rep: Resource<GetOplogEntry>) -> anyhow::Result<()> {
        self.observe_function_call("golem::api::get-oplog", "drop");
        self.as_wasi_view().table().delete(rep)?;
        Ok(())
    }
}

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
    ) -> anyhow::Result<Resource<SearchOplog>> {
        self.observe_function_call("golem::api::search-oplog", "new");

        let agent_id: AgentId = agent_id.into();
        let owned_agent_id = OwnedAgentId::new(self.owned_agent_id.environment_id(), &agent_id);

        let start = OplogIndex::INITIAL;
        let entry = SearchOplogEntry::new(
            owned_agent_id,
            start,
            self.component_metadata().revision,
            100,
            text,
        );
        let resource = self.as_wasi_view().table().push(entry)?;
        Ok(resource)
    }

    async fn get_next(
        &mut self,
        self_: Resource<SearchOplog>,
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
        self.observe_function_call("golem::api::search-oplog", "get-next");

        let begun = DurableCallSession::<GolemApiSearchOplogNext, NotCancellable>::begin(
            self,
            DurableFunctionType::ReadRemote,
        )
        .await?;
        let response = 'response: {
            let (mut handle, entry) = match begun.resolve(self).await? {
                ResolvedCall::Live(begun) => {
                    let entry = self.as_wasi_view().table().get(&self_)?.clone();
                    let denied = oplog_read_denied(
                        self,
                        &entry.owned_agent_id,
                        entry.next_oplog_index,
                        entry.page_size,
                    )
                    .await?;
                    let request = HostRequestGolemApiOplogRead {
                        agent_id: entry.owned_agent_id.agent_id(),
                        next_oplog_index: entry.next_oplog_index,
                        query: Some(entry.query.clone()),
                        page_size: entry.page_size,
                        current_component_revision: entry
                            .initialized
                            .then_some(entry.current_component_revision),
                    };
                    if let Some(denial) = agent_operation_denial(denied) {
                        break 'response begun.start_live_denied(self, request, denial).await?;
                    }
                    (begun.start_live(self, request).await?, entry)
                }
                ResolvedCall::Replay(mut handle) => {
                    match handle.replay(self).await? {
                        CallReplayOutcome::Replayed(response) => break 'response response,
                        CallReplayOutcome::Incomplete(live) => {
                            handle = live;
                        }
                    }
                    let entry = self.as_wasi_view().table().get(&self_)?.clone();
                    (handle, entry)
                }
            };

            let (result, read_fingerprint) = get_search_oplog_chunk(self, &entry)
                .await
                .map_err(|error| handle.trap(error))?;
            let result = checked_guest_batch(
                self,
                &entry.owned_agent_id,
                entry.next_oplog_index,
                entry.page_size,
                result,
                |batch| &mut batch.entries,
                read_fingerprint,
            )
            .await
            .map_err(|error| handle.trap(error))?;
            let response = match result {
                Ok(chunk) if chunk.next_oplog_index != entry.next_oplog_index => {
                    let entries = chunk
                        .entries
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
                        next_oplog_index: chunk.next_oplog_index,
                        current_component_revision: chunk.current_component_revision,
                        last_oplog_index: Some(chunk.last_index),
                        fingerprint: read_fingerprint,
                    }
                }
                Ok(chunk) => HostResponseGolemApiOplogChunk {
                    result: Ok(None),
                    next_oplog_index: chunk.next_oplog_index,
                    current_component_revision: chunk.current_component_revision,
                    last_oplog_index: Some(chunk.last_index),
                    fingerprint: read_fingerprint,
                },
                Err(error) => HostResponseGolemApiOplogChunk {
                    result: Err(error),
                    next_oplog_index: entry.next_oplog_index,
                    current_component_revision: entry.current_component_revision,
                    last_oplog_index: entry.last_oplog_index,
                    fingerprint: entry.fingerprint,
                },
            };
            handle.complete(self, response).await?
        };

        self.as_wasi_view()
            .table()
            .get_mut(&self_)
            .map(|entry| entry.apply(&response))?;
        match response.result {
            Ok(Some(entries)) => {
                let entries: Vec<PublicOplogEntryWithIndex> = serde_json::from_slice(&entries)
                    .map_err(|error| {
                        anyhow!("invalid persisted public oplog search chunk: {error}")
                    })?;
                let entries = entries
                    .into_iter()
                    .map(|entry| {
                        let idx: golem_api_1_x::oplog::OplogIndex = entry.oplog_index.into();
                        let entry: golem_api_1_x::oplog::AttributedPublicOplogEntry =
                            entry.try_into()?;
                        Ok((idx, entry))
                    })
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

    async fn drop(&mut self, rep: Resource<SearchOplog>) -> anyhow::Result<()> {
        self.observe_function_call("golem::api::search-oplog", "drop");
        self.as_wasi_view().table().delete(rep)?;
        Ok(())
    }
}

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

impl<Ctx: WorkerCtx> OplogHost for DurableWorkerCtx<Ctx> {
    async fn enrich_oplog_entries(
        &mut self,
        environment_id: golem_api_1_x::host::EnvironmentId,
        agent_id: golem_api_1_x::oplog::AgentId,
        entries: Vec<(u64, golem_api_1_x::oplog::OplogEntry)>,
        component_revision: u64,
    ) -> anyhow::Result<Result<Vec<golem_api_1_x::oplog::AttributedPublicOplogEntry>, String>> {
        self.observe_function_call("golem::api::oplog", "enrich-oplog-entries");

        let begun = DurableCallSession::<GolemApiEnrichOplogEntries, NotCancellable>::begin(
            self,
            DurableFunctionType::ReadRemote,
        )
        .await?;

        let response = 'response: {
            let mut raw_entries = Some(entries);
            let (mut handle, owned_agent_id, prepared_entries, authorized) = match begun
                .resolve(self)
                .await?
            {
                ResolvedCall::Live(begun) => {
                    let environment_id =
                        golem_common::model::environment::EnvironmentId::from(Uuid::from_u64_pair(
                            environment_id.uuid.high_bits,
                            environment_id.uuid.low_bits,
                        ));
                    let agent_id: AgentId = agent_id.into();
                    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
                    let authorized = match oplog_enrichment_denial(
                        self,
                        &owned_agent_id,
                        &mut raw_entries,
                        component_revision,
                    )
                    .await?
                    {
                        Ok(authorized) => authorized,
                        Err((request, denial)) => {
                            break 'response begun.start_live_denied(self, request, denial).await?;
                        }
                    };
                    let (request_entries, prepared_entries) = prepare_oplog_enrichment_entries(
                        self,
                        raw_entries
                            .take()
                            .expect("raw oplog entries must be present"),
                    );
                    let request = HostRequestGolemApiOplogEnrich {
                        environment_id,
                        agent_id,
                        entries: request_entries,
                        component_revision,
                    };
                    (
                        begun.start_live(self, request).await?,
                        owned_agent_id,
                        prepared_entries,
                        authorized,
                    )
                }
                ResolvedCall::Replay(mut handle) => {
                    match handle.replay(self).await? {
                        CallReplayOutcome::Replayed(response) => {
                            let _ =
                            crate::model::public_oplog::wit::reject_quota_handles_in_oplog_entries(
                                raw_entries
                                    .take()
                                    .expect("raw oplog entries must be present"),
                                self,
                            );
                            break 'response response;
                        }
                        CallReplayOutcome::Incomplete(live) => {
                            handle = live;
                        }
                    }
                    let environment_id =
                        golem_common::model::environment::EnvironmentId::from(Uuid::from_u64_pair(
                            environment_id.uuid.high_bits,
                            environment_id.uuid.low_bits,
                        ));
                    let agent_id: AgentId = agent_id.into();
                    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
                    // The recorded `Start` authorized the read set of the recorded request. The
                    // repair reads the entries of the current arguments, which an updated guest
                    // can change, so it authorizes their read set again.
                    let authorized = match oplog_enrichment_denial(
                        self,
                        &owned_agent_id,
                        &mut raw_entries,
                        component_revision,
                    )
                    .await
                    .map_err(|error| handle.trap(error))?
                    {
                        Ok(authorized) => authorized,
                        Err((request, denial)) => {
                            let response = GolemApiEnrichOplogEntries::denied(&request, &denial);
                            break 'response handle.complete(self, response).await?;
                        }
                    };
                    let (_, prepared_entries) = prepare_oplog_enrichment_entries(
                        self,
                        raw_entries
                            .take()
                            .expect("raw oplog entries must be present"),
                    );
                    (handle, owned_agent_id, prepared_entries, authorized)
                }
            };
            let (authorized, fingerprint) = authorized;

            let entries = match prepared_entries {
                Ok(entries) => entries,
                Err(error) => {
                    break 'response handle
                        .complete(
                            self,
                            HostResponseGolemApiOplogEntries { result: Err(error) },
                        )
                        .await?;
                }
            };

            let identity = self
                .state
                .worker_service
                .resolve_agent_identity(&owned_agent_id)
                .await
                .map_err(|err| err.to_string())
                .and_then(|identity| {
                    identity.ok_or_else(|| format!("agent {owned_agent_id} does not exist"))
                });
            let owners = match &identity {
                Ok(identity) => {
                    let oplog_service = self.state.oplog_service();
                    let mut access = GuestOwnerStarts::new(self, &owned_agent_id);
                    let owners = enrichment_owners(
                        oplog_service,
                        &owned_agent_id,
                        identity.agent_mode,
                        &entries,
                        &mut access,
                    )
                    .await
                    .map_err(guest_oplog_read_error);
                    access.finish(owners).map_err(|error| handle.trap(error))?
                }
                Err(error) => Err(error.clone()),
            };
            let component_service = self.state.component_service.clone();
            let oplog_service = self.state.oplog_service();
            let mut access = GuestOwnerStarts::new(self, &owned_agent_id);
            let result = async {
                let identity = identity?;
                let owners = owners?;
                let mut current_revision = ComponentRevision::try_from(component_revision)?;
                let agent_mode = identity.agent_mode;
                let retention = oplog_service
                    .retention(&owned_agent_id, agent_mode)
                    .await
                    .map_err(|error| error.to_string())?;
                let expected_request_window = expected_request_window(authorized, retention);
                let mut access = EnrichedEntries {
                    passed: entries
                        .iter()
                        .map(|(index, _)| OplogIndex::from_u64(*index))
                        .collect(),
                    agent_id: &owned_agent_id.agent_id,
                    retention,
                    access: &mut access,
                };
                let agent_type = &identity.create_parameters().agent_type_name;
                let pinned_plugins =
                    identity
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
                        oplog_service.clone(),
                        component_service.clone(),
                        &owned_agent_id,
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
            let result = access.finish(result).map_err(|error| handle.trap(error))?;
            // The storage of an oplog does not name the incarnation. When the agent was deleted,
            // or deleted and created again under the same ID, after the grant check, the reads can
            // find entries of another incarnation, such as a writer that a line would name, so
            // the enrichment fails as not found.
            let result = match overtaken_read_error(self, &owned_agent_id, fingerprint).await {
                Some(error) => Err(error),
                None => result,
            };

            handle
                .complete(self, HostResponseGolemApiOplogEntries { result })
                .await?
        };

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
            timestamp: Timestamp::from(1_000).into(),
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
        let indexes = enrichment_read_indexes(
            &[(9, failed_update(Some(1))), (10, failed_update(None))],
            OwnerKind::ComponentAgent,
            OplogRetention::FULL,
        );
        assert_eq!(indexes, [9, 1, 10].map(OplogIndex::from_u64).to_vec());

        let indexes = enrichment_read_indexes(
            &[(9, failed_update(Some(2))), (10, failed_update(Some(3)))],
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
            let indexes = enrichment_read_indexes(
                &[(5, checkpoint.clone().try_into().unwrap())],
                owner_kind,
                OplogRetention::FULL,
            );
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
                enrichment_read_indexes(
                    &[(5, failed_update(None))],
                    owner_kind,
                    OplogRetention::FULL
                ),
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

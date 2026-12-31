use crate::services::oplog::{
    CommitLevel, Oplog, OplogPayloadDownloadError, OplogReadError, OplogReadSource, OplogService,
    OplogServiceOps, UnreadableOplog,
};
use crate::services::{HasComponentService, HasConfig, HasOplogService, HasWorkerService};
use golem_common::base_model::OplogIndex;
use golem_common::base_model::component::PluginInstallationId;
use golem_common::base_model::durable_stream::StreamSessionRecord;
use golem_common::model::agent::AgentMode;
use golem_common::model::component::ComponentRevision;
use golem_common::model::oplog::{
    AgentError, AgentResourceId, OplogEntry, OplogErrorKind, OplogPayload, QueuedCardEvent,
};
use golem_common::model::regions::DeletedRegions;
use golem_common::model::{
    AgentFingerprint, AgentResourceDescription, AgentStatus, AgentStatusRecord, AssistedSelection,
    AuthoritativeSnapshot, AuthoritativeSnapshotKind, AutomaticSnapshot, DurableStreamSessionIndex,
    ExportForkAdmissions, FailedUpdateRecord, InvocationEnd, InvocationRequestRef,
    InvocationResultMembership, InvocationResultPosition, OplogProcessorCheckpointState,
    OwnedAgentId, PendingCardEventRef, PendingInvocationRef, PendingInvocations, PendingUpdateKind,
    PendingUpdateRef, ReceivedCardTransferIndex, ReceivedCardTransferState, RetryConfig,
    RetryPolicyState, RunningInvocations, SnapshotFiles, SuccessfulUpdateRecord, Timestamp,
    ToolResultContractRef, UsableAutomaticSnapshot,
};
use golem_common::serialization::decode;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::{Display, Formatter};
use std::sync::Arc;

pub(crate) mod regions;
pub(crate) mod update_queue;

pub(crate) use regions::{
    RegionFold, deleted_regions, fold_regions_from, revert_validation_regions, skipped_regions,
};
use update_queue::UpdateStep;
pub(crate) use update_queue::request_operation;

#[cfg(test)]
pub(crate) use entity_replay::calculate_entity_replay_progress;
use execution::calculate_latest_worker_status;
use fields::calculate_durable_stream_sessions;
use fields::calculate_export_fork_admissions;
use fields::calculate_invocation_results;
pub(crate) use fields::calculate_pending_card_events;
use fields::calculate_plugin_status;
use fields::calculate_received_card_transfers;
use fields::calculate_revoked_cards;
use fields::calculate_rpc_waiters;
use fields::calculate_source_card_transfers;
use fields::calculate_tool_creation_records;
use fields::calculate_total_linear_memory_size;
use fields::calculate_update_fields;
use fields::collect_resources;
use fields::{DeadlineOrder, calculate_pending_invocations};
pub(crate) use fields::{
    InvocationRequests, OpenWebhooksAndPromises, fold_finished_webhooks_and_promises,
    fold_invocation_result_entries,
};
pub use reconstruction::StatusFoldRead;
pub use reconstruction::calculate_last_known_status;
pub use reconstruction::calculate_last_known_status_for_existing_worker;
pub use reconstruction::calculate_last_known_status_with_checkpoint;
pub use reconstruction::calculate_last_known_status_with_checkpoint_reader;
pub(super) use reconstruction::calculate_status_with_reader;
pub(super) use reconstruction::fold_committed_status;
pub(crate) use reconstruction::hydrate_lookup_payloads;
pub(crate) use reconstruction::hydrate_stream_session_payloads;
pub(crate) use reconstruction::latest_agent_status;
pub(crate) use reconstruction::skipped_regions_at;
pub use reconstruction::try_fold_status_from;
#[cfg(test)]
use reconstruction::try_fold_status_from_reader;

mod entity_replay;
mod execution;
mod fields;
mod reconstruction;
mod resolved_names;

/// Why the status of an agent could not be folded from its oplog.
#[derive(Clone, Debug)]
pub enum StatusError {
    /// The oplog of the agent does not read, so the agent cannot be recovered from it.
    Unreadable(UnreadableOplog),
    /// Any other failure, as text.
    Other(String),
}

impl Display for StatusError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable(error) => write!(f, "{error}"),
            Self::Other(error) => f.write_str(error),
        }
    }
}

impl From<UnreadableOplog> for StatusError {
    fn from(error: UnreadableOplog) -> Self {
        Self::Unreadable(error)
    }
}

impl From<String> for StatusError {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

impl From<&str> for StatusError {
    fn from(error: &str) -> Self {
        Self::Other(error.to_string())
    }
}

/// An unreadable oplog keeps its type, so the agent fails with it; any other failure is a
/// runtime error.
impl From<StatusError> for WorkerExecutorError {
    fn from(error: StatusError) -> Self {
        match error {
            StatusError::Unreadable(error) => error.into(),
            StatusError::Other(error) => WorkerExecutorError::runtime(error),
        }
    }
}

/// One immutable projection boundary, shared by region discovery and every baseline attempt.
pub(super) struct StatusOplogReader<'a> {
    service: Arc<dyn OplogService>,
    opened: Option<&'a dyn Oplog>,
    committed_entries: Option<&'a BTreeMap<OplogIndex, OplogEntry>>,
    owned_agent_id: &'a OwnedAgentId,
    agent_mode: AgentMode,
    horizon: OplogIndex,
}

/// The component revision that a read of the oplog decodes the entries from `index` with until the
/// next switch: the revision of the last switch before `index` in `status`, also a switch in a
/// deleted region. `None` when no switch comes before `index`.
pub(crate) fn decoding_revision_at(
    status: &AgentStatusRecord,
    index: OplogIndex,
) -> Option<ComponentRevision> {
    status
        .component_revision_switches
        .iter()
        .rev()
        .find(|(switch, _)| *switch < index)
        .map(|(_, revision)| *revision)
}

/// The component revision to decode the entry at `index` with: [`decoding_revision_at`] in
/// `status`, or else `create_revision`, the revision of the `Create` entry. It reads no oplog
/// entry.
pub(crate) fn component_revision_at(
    status: &AgentStatusRecord,
    create_revision: ComponentRevision,
    index: OplogIndex,
) -> ComponentRevision {
    decoding_revision_at(status, index).unwrap_or(create_revision)
}

/// The component revision to decode the entry at `index` with, from a cached status:
/// [`component_revision_at`] when `status` covers the entries before `index`, and `None`
/// otherwise. A status that ends earlier misses the revision switches between its end and
/// `index`, so the reader must scan the oplog instead.
pub(crate) fn cached_component_revision_at(
    status: &AgentStatusRecord,
    create_revision: ComponentRevision,
    index: OplogIndex,
) -> Option<ComponentRevision> {
    (status.oplog_idx >= index.previous())
        .then(|| component_revision_at(status, create_revision, index))
}

// update a worker status with new entries. Returns None if the status cannot be calculated from the new entries alone and needs to be recalculated from the beginning.
pub fn update_status_with_new_entries(
    agent_mode: AgentMode,
    last_known: AgentStatusRecord,
    new_entries: BTreeMap<OplogIndex, OplogEntry>,
    // TODO: changing the retry policy will cause inconsistencies when reading existing oplogs.
    default_retry_policy: &RetryConfig,
) -> Result<Option<AgentStatusRecord>, String> {
    let mut status = update_status_with_new_entries_internal(
        agent_mode,
        last_known,
        new_entries,
        default_retry_policy,
        true,
        DeadlineOrder::PerRegion,
    )?;
    if let Some(status) = &mut status {
        status.pending_invocations.order_deadlines();
    }
    Ok(status)
}

/// Folds like [`update_status_with_new_entries`], but adds the deadlines of the pending
/// invocations as `order` says and leaves them as the fold left them, so that a fold of many
/// chunks in turn orders them once, after its last chunk.
fn update_status_with_new_entries_internal(
    agent_mode: AgentMode,
    mut last_known: AgentStatusRecord,
    new_entries: BTreeMap<OplogIndex, OplogEntry>,
    default_retry_policy: &RetryConfig,
    validate_baseline: bool,
    order: DeadlineOrder,
) -> Result<Option<AgentStatusRecord>, String> {
    let pending_updates = std::mem::take(&mut last_known.pending_updates);
    let RegionFold {
        deleted,
        skipped,
        queue,
        steps,
        unreplayed,
    } = fold_regions_from(&last_known, pending_updates, &new_entries);

    // A baseline inside a newly dropped or skipped region cannot be folded forward.
    if validate_baseline && baseline_is_invalidated(&last_known, &deleted, &skipped) {
        return Ok(None);
    }

    let pending_updates = queue.into_open().0;
    let through = last_known.oplog_idx;
    let status = update_status_with_precomputed_regions(
        agent_mode,
        last_known,
        new_entries,
        default_retry_policy,
        FoldedRegions {
            deleted,
            skipped,
            unreplayed,
            steps: &steps,
            promoted: None,
            order,
        },
        pending_updates,
    )?;
    Ok((!validate_baseline || !missing_selected_snapshot(&status, through)).then_some(status))
}

// A later strategy can select a snapshot that had already left the checkpoint's
// candidate set. Only a fold covering that snapshot can supply its payload.
fn missing_selected_snapshot(status: &AgentStatusRecord, through: OplogIndex) -> bool {
    let missing = |index: OplogIndex| {
        index <= through
            && !status.deleted_regions.is_in_deleted_region(index)
            && !status.history.snapshots.contains_key(&index)
    };
    status.authoritative_snapshot.as_ref().is_some_and(|snapshot| {
        matches!(snapshot.kind, AuthoritativeSnapshotKind::SnapshotAssistedAutomatic { .. })
            && missing(snapshot.index)
    }) || status.pending_updates.iter().any(|update| {
        matches!(&update.kind, PendingUpdateKind::SnapshotAssistedAutomatic(selection) if missing(selection.snapshot.index))
    })
}

fn baseline_is_invalidated(
    baseline: &AgentStatusRecord,
    deleted_regions: &DeletedRegions,
    skipped_regions: &DeletedRegions,
) -> bool {
    // A baseline taken inside a region a later revert deleted still carries folded state from
    // entries that no longer exist, even when the baseline's own skipped coverage hides that
    // region in the comparison below.
    if deleted_regions.is_in_deleted_region(baseline.oplog_idx) {
        return true;
    }

    let baseline_without_overrides = if baseline.skipped_regions.is_overridden() {
        let mut cloned = baseline.skipped_regions.clone();
        cloned.merge_override();
        cloned
    } else {
        baseline.skipped_regions.clone()
    };
    let new_without_overrides = if skipped_regions.is_overridden() {
        let mut cloned = skipped_regions.clone();
        cloned.merge_override();
        cloned
    } else {
        skipped_regions.clone()
    };
    // Removing a temporary snapshot override exposes prefix entries absent from the baseline.
    // Both newly hidden and newly visible prefix entries require a different baseline.
    let has_uncovered_prefix = |regions: &DeletedRegions, other: &DeletedRegions| {
        regions.regions().any(|region| {
            if region.start > baseline.oplog_idx {
                return false;
            }
            let relevant_end = region.end.min(baseline.oplog_idx);
            !other.regions().any(|other_region| {
                other_region.start <= region.start && other_region.end >= relevant_end
            })
        })
    };
    new_without_overrides != baseline_without_overrides
        && (has_uncovered_prefix(&new_without_overrides, &baseline_without_overrides)
            || has_uncovered_prefix(&baseline_without_overrides, &new_without_overrides))
}

/// Borrows the decoded record retained by a live append, without decoding or loading its payload.
fn cached_stream_session_record(entry: &OplogEntry) -> Option<&StreamSessionRecord> {
    match entry {
        OplogEntry::StreamSession {
            record: OplogPayload::Inline(record),
            ..
        } => Some(record.as_ref()),
        OplogEntry::StreamSession {
            record:
                OplogPayload::SerializedInline {
                    cached: Some(record),
                    ..
                }
                | OplogPayload::External {
                    cached: Some(record),
                    ..
                },
            ..
        } => Some(record.as_ref()),
        _ => None,
    }
}

/// The regions and the update steps of a region fold, which the status after the folded range
/// takes: it moves the regions in.
struct FoldedRegions<'a> {
    deleted: DeletedRegions,
    skipped: DeletedRegions,
    unreplayed: DeletedRegions,
    steps: &'a BTreeMap<OplogIndex, UpdateStep>,
    promoted: Option<OplogIndex>,
    /// How the fold adds the deadlines of the schedules it pushes.
    order: DeadlineOrder,
}

/// The status after `new_entries`, with the regions and the update steps of `regions`, which a
/// region fold gave for a range that holds `new_entries`. `pending_updates` are the pending
/// updates of the status after `new_entries`; the caller takes them from the queue of the region
/// fold.
fn update_status_with_precomputed_regions(
    agent_mode: AgentMode,
    last_known: AgentStatusRecord,
    new_entries: BTreeMap<OplogIndex, OplogEntry>,
    default_retry_policy: &RetryConfig,
    regions: FoldedRegions<'_>,
    pending_updates: VecDeque<PendingUpdateRef>,
) -> Result<AgentStatusRecord, String> {
    let FoldedRegions {
        deleted,
        skipped,
        unreplayed,
        steps,
        promoted,
        order,
    } = regions;
    let deleted_regions = &deleted;
    let skipped_regions = &skipped;
    let requests = InvocationRequests::of_status(&last_known, skipped.clone());
    let webhooks_and_promises = fields::WebhookAndPromiseFields {
        webhooks: last_known.webhooks,
        promises: last_known.promises,
        webhook_deliveries: last_known.webhook_deliveries,
        finished: last_known.finished_targets,
        latest_promise_send: last_known.latest_promise_send,
        next_number: last_known.next_webhook_or_promise_number,
        evicts: agent_mode == AgentMode::Durable,
        open_changed: false,
    }
    .fold(&new_entries, deleted_regions);
    let mut invocations_since_snapshot = last_known.invocations_since_snapshot;
    let mut terminal_failure_at = last_known.terminal_failure_at;
    let mut terminal_failure_index = last_known.terminal_failure_index;
    let mut suspend_index = last_known.suspend_index;
    let (invocation_results, requests, running_after) = calculate_invocation_results(
        last_known.invocation_results,
        requests,
        deleted_regions,
        &new_entries,
        &mut invocations_since_snapshot,
    );
    let (status, last_error_kind, current_retry_state, current_retry_at, overridden_retry_config) =
        calculate_latest_worker_status(
            last_known.status,
            last_known.last_error_kind,
            last_known.current_retry_state,
            last_known.current_retry_at,
            last_known.overridden_retry_config,
            &running_after,
            default_retry_policy,
            skipped_regions,
            deleted_regions,
            &new_entries,
            &mut terminal_failure_at,
            &mut terminal_failure_index,
            &mut suspend_index,
        );

    let agent_id = new_entries
        .values()
        .find_map(|entry| match entry {
            OplogEntry::Create { parameters, .. } => Some(parameters.agent_id),
            _ => None,
        })
        .or(last_known.agent_id);
    let durable_stream_sessions = calculate_durable_stream_sessions(
        last_known.durable_stream_sessions,
        &last_known.history,
        deleted_regions,
        &new_entries,
    )?;
    let pending_invocations = calculate_pending_invocations(
        last_known.pending_invocations,
        agent_id.as_ref(),
        steps,
        &new_entries,
        order,
    );
    let pending_card_events =
        calculate_pending_card_events(last_known.pending_card_events, &new_entries);
    let received_card_transfers =
        calculate_received_card_transfers(last_known.received_card_transfers, &new_entries);
    let source_card_transfers =
        calculate_source_card_transfers(last_known.source_card_transfers, &new_entries);
    // A rejection belongs to the incarnation, not to the invocation history being reverted.
    let rejected_periodic_snapshots = new_entries
        .values()
        .rev()
        .find_map(|entry| match entry {
            OplogEntry::PeriodicSnapshotRejections {
                fingerprint,
                indexes,
                ..
            } => Some((*fingerprint, indexes.clone())),
            _ => None,
        })
        .or(last_known.rejected_periodic_snapshots);
    let mut secret_stand_ins = last_known.secret_stand_ins;
    for (index, entry) in &new_entries {
        if !deleted_regions.is_in_deleted_region(*index)
            && let OplogEntry::SecretStandInCreated { mapping, .. } = entry
        {
            if secret_stand_ins.iter().any(|existing| {
                existing.holder_environment_id == mapping.holder_environment_id
                    && existing.holder == mapping.holder
                    && existing.identity == mapping.identity
                    && existing != mapping.as_ref()
            }) {
                return Err("conflicting secret stand-in mapping".into());
            }
            if !secret_stand_ins.contains(mapping) {
                secret_stand_ins.push(mapping.as_ref().clone());
            }
        }
    }
    let tool_result_contracts =
        calculate_tool_result_contracts(last_known.tool_result_contracts, &new_entries)?;
    let entity_replay_progress = entity_replay::calculate_entity_replay_progress(
        last_known.entity_replay_progress,
        skipped_regions,
        deleted_regions,
        &new_entries,
    )?;
    let tool_creation_records = calculate_tool_creation_records(
        last_known.tool_creation_records,
        deleted_regions,
        &new_entries,
    );
    let resolved_names = resolved_names::calculate_resolved_names(
        last_known.resolved_names,
        &unreplayed,
        deleted_regions,
        &new_entries,
    )?;
    let mut awaited_rpc = last_known.awaited_rpc;
    for (index, entry) in &new_entries {
        if deleted_regions.is_in_deleted_region(*index) {
            continue;
        }
        awaited_rpc.apply_entry(*index, entry)?;
    }
    let export_fork_admissions = calculate_export_fork_admissions(
        last_known.export_fork_admissions,
        deleted_regions,
        &new_entries,
    )?;
    let mut pending_durable_stream_cancellations = last_known.pending_durable_stream_cancellations;
    for (index, entry) in &new_entries {
        if deleted_regions.is_in_deleted_region(*index) {
            continue;
        }
        if let Some(record) = cached_stream_session_record(entry) {
            match record {
                StreamSessionRecord::ConsumerCancelIntent(intent) => {
                    if !pending_durable_stream_cancellations
                        .values()
                        .flatten()
                        .any(|existing| {
                            existing.session_key == intent.session_key
                                && existing.source == intent.source
                        })
                    {
                        pending_durable_stream_cancellations
                            .entry((intent.source.clone(), intent.epoch))
                            .or_default()
                            .push(intent.clone());
                    }
                }
                StreamSessionRecord::ConsumerCancelApplied(receipt) => {
                    let key = (receipt.intent.source.clone(), receipt.intent.epoch);
                    if let Some(bucket) = pending_durable_stream_cancellations.get_mut(&key) {
                        bucket.retain(|intent| intent != &receipt.intent);
                        if bucket.is_empty() {
                            pending_durable_stream_cancellations.remove(&key);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let has_durable_stream_history = last_known.has_durable_stream_history
        || new_entries.values().any(|entry| {
            matches!(
                entry,
                OplogEntry::StreamRegistered { .. }
                    | OplogEntry::StreamItems { .. }
                    | OplogEntry::StreamTerminal { .. }
                    | OplogEntry::StreamSession { .. }
            )
        });
    let ephemeral_execution_begun = last_known.ephemeral_execution_begun
        || new_entries
            .values()
            .any(|entry| matches!(entry, OplogEntry::Restart { .. }));
    let never_live = new_entries
        .values()
        .find_map(|entry| match entry {
            OplogEntry::Create { parameters, .. } => Some(parameters.never_live),
            _ => None,
        })
        .unwrap_or(last_known.never_live);
    let UpdateFields {
        failed_updates,
        successful_updates,
        component_revision,
        component_size,
        component_revision_for_replay,
        component_revision_start_index,
        authoritative_snapshot,
        last_automatic_snapshot,
        previous_usable_automatic_snapshot,
    } = calculate_update_fields(
        UpdateFields {
            failed_updates: last_known.failed_updates,
            successful_updates: last_known.successful_updates,
            component_revision: last_known.component_revision,
            component_size: last_known.component_size,
            component_revision_for_replay: last_known.component_revision_for_replay,
            component_revision_start_index: last_known.component_revision_start_index,
            authoritative_snapshot: last_known.authoritative_snapshot,
            last_automatic_snapshot: last_known.last_automatic_snapshot,
            previous_usable_automatic_snapshot: last_known.previous_usable_automatic_snapshot,
        },
        deleted_regions,
        steps,
        &new_entries,
    )?;

    let total_linear_memory_size = calculate_total_linear_memory_size(
        last_known.total_linear_memory_size,
        skipped_regions,
        &new_entries,
    );

    let owned_resources =
        collect_resources(last_known.owned_resources, skipped_regions, &new_entries);

    let revoked_cards = calculate_revoked_cards(last_known.revoked_cards, &new_entries);

    let rpc_waiters =
        calculate_rpc_waiters(last_known.rpc_waiters, &invocation_results, &new_entries);

    let (active_plugins, oplog_processor_checkpoints) = calculate_plugin_status(
        last_known.active_plugins,
        last_known.oplog_processor_checkpoints,
        deleted_regions,
        &new_entries,
    );

    let mut component_revision_switches = last_known.component_revision_switches;
    component_revision_switches.extend(new_entries.iter().filter_map(|(index, entry)| {
        entry
            .specifies_component_revision()
            .map(|revision| (*index, revision))
    }));

    let mut status = AgentStatusRecord {
        history: last_known.history,
        agent_id,
        oplog_idx: new_entries
            .keys()
            .max()
            .cloned()
            .unwrap_or(last_known.oplog_idx),
        state_oplog_idx: new_entries
            .iter()
            .rev()
            .find(|(_, entry)| {
                !matches!(
                    entry,
                    OplogEntry::AgentInvocationSettled { .. }
                        | OplogEntry::RpcWaiterRegistered { .. }
                        | OplogEntry::RpcWaitersWoken { .. }
                )
            })
            .map(|(index, _)| *index)
            .unwrap_or(last_known.state_oplog_idx),
        status,
        last_error_kind,
        terminal_failure_at,
        terminal_failure_index,
        suspend_index,
        overridden_retry_config,
        pending_invocations,
        pending_card_events,
        skipped_regions: skipped,
        pending_updates,
        failed_updates,
        successful_updates,
        component_revision_switches,
        invocation_results,
        received_card_transfers,
        source_card_transfers,
        secret_stand_ins,
        tool_result_contracts,
        entity_replay_progress,
        tool_creation_records,
        resolved_names,
        durable_stream_sessions,
        awaited_rpc,
        export_fork_admissions,
        has_durable_stream_history,
        ephemeral_execution_begun,
        never_live,
        pending_durable_stream_cancellations,
        running: requests.running,
        rpc_waiters,
        webhooks: webhooks_and_promises.webhooks,
        promises: webhooks_and_promises.promises,
        webhook_deliveries: webhooks_and_promises.webhook_deliveries,
        finished_targets: webhooks_and_promises.finished,
        latest_promise_send: webhooks_and_promises.latest_promise_send,
        next_webhook_or_promise_number: webhooks_and_promises.next_number,
        cancel_requests: requests.cancel_requests,
        withdrawn_again: requests.withdrawn_again,
        component_revision,
        component_size,
        owned_resources,
        total_linear_memory_size,
        active_plugins,
        oplog_processor_checkpoints,
        revoked_cards,
        deleted_regions: deleted,
        component_revision_for_replay,
        component_revision_start_index,
        current_retry_state,
        current_retry_at,
        authoritative_snapshot,
        last_automatic_snapshot,
        previous_usable_automatic_snapshot,
        rejected_periodic_snapshots,
        invocations_since_snapshot,
        agent_mode,
    };
    status.history.stderr = requests.stderr;
    fold_history(&mut status, &new_entries, promoted);
    Ok(status)
}

fn record_stderr(
    history: &mut golem_common::model::agent::StderrHistory,
    index: OplogIndex,
    entry: &OplogEntry,
) {
    use golem_common::model::oplog::LogLevel;
    match entry {
        OplogEntry::AgentInvocationStarted { invocation_id, .. } => {
            if history
                .invocation
                .is_some_and(|(previous, _)| previous != *invocation_id)
            {
                history.logs.clear();
            }
            history.invocation = Some((*invocation_id, index));
        }
        OplogEntry::Log {
            level: LogLevel::Warn | LogLevel::Error | LogLevel::Critical | LogLevel::Stderr,
            ..
        } => {
            if let Some((_, start)) = history.invocation {
                history.logs.push_back((start, index));
                let limit = history.limit as usize;
                history
                    .logs
                    .drain(..history.logs.len().saturating_sub(limit));
            }
        }
        _ => {}
    }
    match entry {
        OplogEntry::RecoverySucceeded { .. }
        | OplogEntry::AgentInvocationStarted { .. }
        | OplogEntry::AgentInvocationFailed { .. }
        | OplogEntry::AgentInvocationFinished { .. } => {
            history.last_error = None;
            history.error_boundary = Some(index);
        }
        OplogEntry::Error {
            error, retry_from, ..
        } => {
            // A retry sequence reports the latest error with the first attempt's context.
            let stderr = history
                .last_error
                .as_ref()
                .filter(|last| last.retry_from == *retry_from)
                .map_or(&history.logs, |last| &last.stderr)
                .clone();
            history.last_error = Some(Arc::new(golem_common::model::agent::RecordedError {
                index,
                error: error.clone(),
                retry_from: *retry_from,
                stderr,
            }));
        }
        _ => {}
    }
}

fn fold_history(
    status: &mut AgentStatusRecord,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
    promoted: Option<OplogIndex>,
) {
    use golem_common::model::InvocationRequestOperation;
    use golem_common::model::agent::{
        InvocationPayloadRef, PendingInvocationContext, SnapshotRecord,
    };
    use golem_common::model::oplog::UpdateDescription;

    // Host calls and logs do not change which requests or recovery baselines are live.
    if !entries.values().any(|entry| {
        matches!(
            entry,
            OplogEntry::PendingAgentInvocation { .. }
                | OplogEntry::AgentInvocationStarted { .. }
                | OplogEntry::AgentInvocationFinished { .. }
                | OplogEntry::AgentInvocationFailed { .. }
                | OplogEntry::AgentInvocationSettled { .. }
                | OplogEntry::CancelPendingInvocation { .. }
                | OplogEntry::Error { .. }
                | OplogEntry::Exited { .. }
                | OplogEntry::Revert { .. }
                | OplogEntry::PendingUpdate { .. }
                | OplogEntry::SuccessfulUpdate { .. }
                | OplogEntry::FailedUpdate { .. }
                | OplogEntry::Snapshot { .. }
                | OplogEntry::SnapshotConfirmed { .. }
        )
    }) {
        return;
    }
    let history = &mut status.history;
    let pending: HashSet<_> = status
        .pending_invocations
        .iter()
        .map(|p| p.oplog_index)
        .collect();
    let mut active = pending.clone();
    active.extend(status.running.iter().map(|running| running.request().index));
    history.requests.retain(|index, _| active.contains(index));
    history
        .pending_contexts
        .retain(|index, _| pending.contains(index));
    let mut baselines = HashSet::new();
    baselines.extend(promoted);
    baselines.extend(status.authoritative_snapshot.iter().map(|s| s.index));
    baselines.extend(status.last_automatic_snapshot.iter().map(|s| s.index));
    baselines.extend(
        status
            .previous_usable_automatic_snapshot
            .iter()
            .map(|s| s.index),
    );
    for update in &status.pending_updates {
        baselines.insert(update.oplog_index);
        baselines.insert(update.admission_index);
        if let PendingUpdateKind::SnapshotAssistedAutomatic(selection) = &update.kind {
            baselines.insert(selection.snapshot.index);
        }
    }
    history.updates.retain(|index, _| baselines.contains(index));
    history
        .snapshots
        .retain(|index, _| baselines.contains(index));
    for (&index, entry) in entries {
        if active.contains(&index)
            && let Some(request) = InvocationPayloadRef::from_entry(entry)
        {
            history.requests.insert(index, Arc::new(request));
        }
        if pending.contains(&index)
            && let OplogEntry::PendingAgentInvocation {
                trace_id,
                trace_states,
                invocation_context,
                ancestors,
                ..
            } = entry
        {
            history.pending_contexts.insert(
                index,
                Arc::new(PendingInvocationContext {
                    trace_id: trace_id.clone(),
                    trace_states: trace_states.clone(),
                    invocation_context: invocation_context.clone(),
                    ancestors: ancestors.as_ref().clone(),
                }),
            );
        }
        if status.deleted_regions.is_in_deleted_region(index) {
            continue;
        }
        match entry {
            OplogEntry::PendingAgentInvocation {
                invocation_id,
                operation,
                ..
            }
            | OplogEntry::AgentInvocationStarted {
                invocation_id,
                operation,
                ..
            } if **operation == InvocationRequestOperation::AgentInitialization => {
                history
                    .initialization
                    .get_or_insert((index, *invocation_id));
            }
            OplogEntry::PendingUpdate {
                description,
                requester,
                ..
            } if baselines.contains(&index) => {
                let mut description = description.clone();
                if let UpdateDescription::SnapshotBased { payload, .. } = &mut description {
                    *payload = payload.reference();
                }
                history
                    .updates
                    .insert(index, Arc::new((description, requester.as_ref().clone())));
            }
            OplogEntry::Snapshot {
                data,
                mime_type,
                active_cards,
                wallet_generation,
                parked_invocations,
                ..
            } if baselines.contains(&index) => {
                history.snapshots.insert(
                    index,
                    Arc::new(SnapshotRecord {
                        data: data.reference(),
                        mime_type: mime_type.clone(),
                        active_cards: active_cards.clone(),
                        wallet_generation: *wallet_generation,
                        parked_invocations: *parked_invocations,
                    }),
                );
            }
            _ => {}
        }
    }
}

/// The tool result contracts and their last uses after `new_entries`, also those in deleted regions.
fn calculate_tool_result_contracts(
    mut contracts: BTreeMap<OplogIndex, ToolResultContractRef>,
    new_entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> Result<BTreeMap<OplogIndex, ToolResultContractRef>, String> {
    for (index, entry) in new_entries {
        if let OplogEntry::ToolResultContract { digest, .. } = entry {
            contracts.insert(
                *index,
                ToolResultContractRef {
                    digest: *digest,
                    last_use: None,
                },
            );
        } else if let Some(contract) = entry.tool_contract() {
            contracts
                .get_mut(&contract)
                .ok_or_else(|| {
                    format!(
                        "the entry at {index} names no earlier tool result contract at {contract}"
                    )
                })?
                .last_use = Some(*index);
        }
    }
    Ok(contracts)
}

/// The fields of the status that the component updates and the automatic snapshot entries decide.
#[derive(Debug)]
struct UpdateFields {
    failed_updates: Vec<FailedUpdateRecord>,
    successful_updates: Vec<SuccessfulUpdateRecord>,
    component_revision: ComponentRevision,
    component_size: u64,
    component_revision_for_replay: ComponentRevision,
    component_revision_start_index: OplogIndex,
    authoritative_snapshot: Option<AuthoritativeSnapshot>,
    last_automatic_snapshot: Option<AutomaticSnapshot>,
    previous_usable_automatic_snapshot: Option<UsableAutomaticSnapshot>,
}

#[cfg(test)]
#[path = "tests.rs"]
mod test;

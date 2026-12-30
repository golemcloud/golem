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
use golem_common::model::entity::EntityCreationRecord;
use golem_common::model::oplog::{
    AwaitedRpcAcknowledgement, AwaitedRpcBinding, AwaitedRpcReservation, AwaitedRpcState,
};
use golem_common::model::{EntityReplayBoundary, EntityReplayProgress, OpenEntityReplayScope};

// Presence marker only. All continuation maps use per-key fields, including their inverse
// membership indexes, so one new call never serializes an entire open entity's history.
const STATUS_ENTITY_REPLAY_CONTINUATION_FIELD: &str = "entity-replay";
const STATUS_ENTITY_REPLAY_BOUNDARY_PREFIX: &str = "er:";
const STATUS_ENTITY_REPLAY_OPEN_PREFIX: &str = "eo:";
const STATUS_ENTITY_REPLAY_ROUTE_PREFIX: &str = "ep:";
const STATUS_ENTITY_REPLAY_MEMBER_PREFIX: &str = "em:";
const STATUS_ENTITY_REPLAY_CHILD_PREFIX: &str = "ec:";
const REQUEST_PREFIX: &str = "request:";
const CONTEXT_PREFIX: &str = "context:";
const UPDATE_PREFIX: &str = "update:";
const SNAPSHOT_PREFIX: &str = "snapshot:";

#[cfg(test)]
#[path = "entity_replay_tests.rs"]
mod entity_replay_tests;

/// Hash field holding the small part of the cached `AgentStatusRecord`. Always present for a cached
/// status; its absence is treated as a cache miss.
pub(super) const STATUS_CORE_FIELD: &str = "core";
/// Hash field holding the bounded invocation-result membership. Written only when it changes.
pub(super) const STATUS_MEMBERSHIP_FIELD: &str = "membership";
/// Hash field holding `(skipped_regions, deleted_regions)`. Written only when the regions change.
pub(super) const STATUS_REGIONS_FIELD: &str = "regions";
/// Hash field holding `(failed_updates, successful_updates, component_revision_switches)`. Written
/// only when they change.
pub(super) const STATUS_UPDATES_FIELD: &str = "updates";
type StatusUpdates = (
    Vec<FailedUpdateRecord>,
    Vec<SuccessfulUpdateRecord>,
    Vec<(OplogIndex, ComponentRevision)>,
);
/// Hash field holding the hostname links of the agent's address lookups. Written only when they
/// change.
pub(super) const STATUS_RESOLVED_NAMES_FIELD: &str = "resolved-names";
/// Hash field holding the lookups and entity scopes that the fold of the hostname links follows.
/// Written only when they change, which calls that link nothing also do.
pub(super) const STATUS_FOLLOWED_LOOKUPS_FIELD: &str = "followed-lookups";
/// Prefix for per-transfer target receipt fields (`tr:{transfer_id}` -> receipt identity).
pub(super) const STATUS_RECEIVED_CARD_TRANSFER_PREFIX: &str = "tr:";
pub(super) fn status_received_card_transfer_field(transfer_id: &uuid::Uuid) -> String {
    format!("{STATUS_RECEIVED_CARD_TRANSFER_PREFIX}{transfer_id}")
}
/// Prefix for per-transfer source record fields (`ts:{transfer_id}` -> source records).
pub(super) const STATUS_SOURCE_CARD_TRANSFER_PREFIX: &str = "ts:";
pub(super) fn status_source_card_transfer_field(transfer_id: &uuid::Uuid) -> String {
    format!("{STATUS_SOURCE_CARD_TRANSFER_PREFIX}{transfer_id}")
}
/// Prefix for the fields of the open and draining webhooks (`wh:{number}` -> webhook record).
pub(super) const STATUS_WEBHOOK_PREFIX: &str = "wh:";
/// Prefix for the fields of the open promises (`pr:{number}` -> promise record).
pub(super) const STATUS_PROMISE_PREFIX: &str = "pr:";
/// Prefix for the fields of the queued webhook deliveries (`wd:{invocation_id}` -> delivery).
pub(super) const STATUS_WEBHOOK_DELIVERY_PREFIX: &str = "wd:";
/// Prefix for the fields of the awaited RPC reservations (`ar:{invocation_id}` -> reservation).
const STATUS_AWAITED_RPC_RESERVATION_PREFIX: &str = "ar:";
/// Prefix for the fields of the open awaited RPC bindings (`ab:{start_index}` -> binding).
const STATUS_AWAITED_RPC_BINDING_PREFIX: &str = "ab:";
/// Prefix for the fields of the acknowledged awaited RPC cancellations
/// (`ak:{start_index}` -> acknowledgement).
const STATUS_AWAITED_RPC_ACKNOWLEDGEMENT_PREFIX: &str = "ak:";
/// Prefix for the fields of the creation records of tool invocations (`tc:{start_index}` ->
/// record).
const STATUS_TOOL_CREATION_RECORD_PREFIX: &str = "tc:";
/// Hash field holding the recent finished webhooks and promises. Written only when they change.
pub(super) const STATUS_FINISHED_TARGETS_FIELD: &str = "finished-targets";
/// Moves the separately persisted fields out of `status`, leaving the small `core` that is
/// serialized into the `core` field. Uses `mem::take`/`mem::replace`, so it does not clone the
/// potentially large updates, regions, or transfer index.
pub(super) fn split_status(status: &mut AgentStatusRecord) -> SplitStatusParts {
    SplitStatusParts {
        history: golem_common::model::agent::WorkerHistory {
            requests: std::mem::take(&mut status.history.requests),
            pending_contexts: std::mem::take(&mut status.history.pending_contexts),
            updates: std::mem::take(&mut status.history.updates),
            snapshots: std::mem::take(&mut status.history.snapshots),
            ..Default::default()
        },
        invocation_results: std::mem::replace(
            &mut status.invocation_results,
            InvocationResultMembership::new(0, 1, 1),
        ),
        received_card_transfers: std::mem::take(&mut status.received_card_transfers),
        source_card_transfers: std::mem::take(&mut status.source_card_transfers),
        entity_replay_progress: std::mem::take(&mut status.entity_replay_progress),
        resolved_names: std::mem::take(&mut status.resolved_names),
        failed_updates: std::mem::take(&mut status.failed_updates),
        successful_updates: std::mem::take(&mut status.successful_updates),
        component_revision_switches: std::mem::take(&mut status.component_revision_switches),
        skipped_regions: std::mem::replace(&mut status.skipped_regions, DeletedRegions::new()),
        deleted_regions: std::mem::replace(&mut status.deleted_regions, DeletedRegions::new()),
        webhooks: std::mem::take(&mut status.webhooks),
        promises: std::mem::take(&mut status.promises),
        webhook_deliveries: std::mem::take(&mut status.webhook_deliveries),
        finished_targets: std::mem::take(&mut status.finished_targets),
        awaited_rpc_reservations: std::mem::take(&mut status.awaited_rpc.reservations),
        awaited_rpc_binding_records: std::mem::take(&mut status.awaited_rpc.binding_records),
        awaited_rpc_acknowledgements: std::mem::take(&mut status.awaited_rpc.acknowledgements),
        tool_creation_records: std::mem::take(&mut status.tool_creation_records),
    }
}

pub(super) fn status_core(status: &AgentStatusRecord) -> AgentStatusRecord {
    AgentStatusRecord {
        history: golem_common::model::agent::WorkerHistory {
            initialization: status.history.initialization,
            stderr: status.history.stderr.clone(),
            ..Default::default()
        },
        agent_id: status.agent_id,
        status: status.status,
        last_error_kind: status.last_error_kind,
        terminal_failure_at: status.terminal_failure_at,
        terminal_failure_index: status.terminal_failure_index,
        suspend_index: status.suspend_index,
        skipped_regions: DeletedRegions::new(),
        overridden_retry_config: status.overridden_retry_config.clone(),
        pending_invocations: status.pending_invocations.clone(),
        pending_card_events: status.pending_card_events.clone(),
        pending_updates: status.pending_updates.clone(),
        failed_updates: Vec::new(),
        successful_updates: Vec::new(),
        component_revision_switches: Vec::new(),
        invocation_results: InvocationResultMembership::new(0, 1, 1),
        received_card_transfers: ReceivedCardTransferIndex::default(),
        source_card_transfers: SourceCardTransferIndex::default(),
        entity_replay_progress: EntityReplayProgress::default(),
        tool_creation_records: Default::default(),
        resolved_names: Default::default(),
        secret_stand_ins: status.secret_stand_ins.clone(),
        tool_result_contracts: status.tool_result_contracts.clone(),
        durable_stream_sessions: status.durable_stream_sessions.clone(),
        awaited_rpc: AwaitedRpcState {
            reservations: Default::default(),
            bindings: status.awaited_rpc.bindings.clone(),
            binding_records: Default::default(),
            pending_cancellations: status.awaited_rpc.pending_cancellations.clone(),
            acknowledgements: Default::default(),
        },
        pending_durable_stream_cancellations: status.pending_durable_stream_cancellations.clone(),
        has_durable_stream_history: status.has_durable_stream_history,
        ephemeral_execution_begun: status.ephemeral_execution_begun,
        never_live: status.never_live,
        running: status.running.clone(),
        rpc_waiters: status.rpc_waiters.clone(),
        cancel_requests: status.cancel_requests.clone(),
        withdrawn_again: status.withdrawn_again,
        component_revision: status.component_revision,
        component_size: status.component_size,
        total_linear_memory_size: status.total_linear_memory_size,
        owned_resources: status.owned_resources.clone(),
        oplog_idx: status.oplog_idx,
        state_oplog_idx: status.state_oplog_idx,
        active_plugins: status.active_plugins.clone(),
        oplog_processor_checkpoints: status.oplog_processor_checkpoints.clone(),
        revoked_cards: status.revoked_cards.clone(),
        deleted_regions: DeletedRegions::new(),
        component_revision_for_replay: status.component_revision_for_replay,
        component_revision_start_index: status.component_revision_start_index,
        current_retry_state: status.current_retry_state.clone(),
        current_retry_at: status.current_retry_at.clone(),
        authoritative_snapshot: status.authoritative_snapshot.clone(),
        last_automatic_snapshot: status.last_automatic_snapshot.clone(),
        previous_usable_automatic_snapshot: status.previous_usable_automatic_snapshot.clone(),
        rejected_periodic_snapshots: status.rejected_periodic_snapshots.clone(),
        invocations_since_snapshot: status.invocations_since_snapshot,
        agent_mode: status.agent_mode,
        export_fork_admissions: status.export_fork_admissions.clone(),
        webhooks: BTreeMap::new(),
        promises: BTreeMap::new(),
        webhook_deliveries: BTreeMap::new(),
        finished_targets: FinishedTargets::default(),
        latest_promise_send: status.latest_promise_send,
        next_webhook_or_promise_number: status.next_webhook_or_promise_number,
    }
}

/// Computes the minimal set of hash-field writes/deletes needed to bring the cached status up to
/// date.
///
/// `core` must be the already-split (emptied) record. When `previous` is `Some`, the result is a
/// delta against it (this is the hot path, where `dels` is usually empty). When `previous` is
/// `None` (cold path: create / cache-miss recompute / detach reload), every part is written and
/// `existing_split_fields` is used to delete stale transfer and entity-replay fields.
///
/// `core` is always part of `sets` (it carries the `oplog_idx` marker), so the marker and every
/// written part advance together in one atomic `set_many` by the caller.
pub(super) fn compute_status_field_writes(
    previous: Option<&AgentStatusRecord>,
    existing_split_fields: &[String],
    core: &AgentStatusRecord,
    parts: &SplitStatusParts,
) -> Result<StatusFieldWrites, String> {
    let mut sets: Vec<(String, Vec<u8>)> = Vec::new();
    let mut dels: Vec<String> = Vec::new();

    sets.push((STATUS_CORE_FIELD.to_string(), serialize(core)?));
    let history = &parts.history;
    let old = previous.map(|status| &status.history);
    write_keyed_fields(
        old.map(|h| &h.requests),
        &history.requests,
        existing_split_fields,
        REQUEST_PREFIX,
        &mut sets,
        &mut dels,
    )?;
    write_keyed_fields(
        old.map(|h| &h.pending_contexts),
        &history.pending_contexts,
        existing_split_fields,
        CONTEXT_PREFIX,
        &mut sets,
        &mut dels,
    )?;
    write_keyed_fields(
        old.map(|h| &h.updates),
        &history.updates,
        existing_split_fields,
        UPDATE_PREFIX,
        &mut sets,
        &mut dels,
    )?;
    write_keyed_fields(
        old.map(|h| &h.snapshots),
        &history.snapshots,
        existing_split_fields,
        SNAPSHOT_PREFIX,
        &mut sets,
        &mut dels,
    )?;

    let progress = &parts.entity_replay_progress;
    let previous_progress = previous.map(|status| &status.entity_replay_progress);
    if previous_progress.is_none() {
        sets.push((
            STATUS_ENTITY_REPLAY_CONTINUATION_FIELD.to_string(),
            serialize(&true)?,
        ));
    }
    write_persistent_map_fields(
        previous_progress.map(|p| &p.completed),
        &progress.completed,
        existing_split_fields,
        STATUS_ENTITY_REPLAY_BOUNDARY_PREFIX,
        |i| u64::from(*i).to_string(),
        &mut sets,
        &mut dels,
    )?;
    write_persistent_map_fields(
        previous_progress.map(|p| &p.open),
        &progress.open,
        existing_split_fields,
        STATUS_ENTITY_REPLAY_OPEN_PREFIX,
        |i| u64::from(*i).to_string(),
        &mut sets,
        &mut dels,
    )?;
    write_persistent_map_fields(
        previous_progress.map(|p| &p.routes),
        &progress.routes,
        existing_split_fields,
        STATUS_ENTITY_REPLAY_ROUTE_PREFIX,
        |i| u64::from(*i).to_string(),
        &mut sets,
        &mut dels,
    )?;
    for (prefix, current, previous) in [
        (
            STATUS_ENTITY_REPLAY_MEMBER_PREFIX,
            &progress.route_members,
            previous_progress.map(|p| &p.route_members),
        ),
        (
            STATUS_ENTITY_REPLAY_CHILD_PREFIX,
            &progress.entity_children,
            previous_progress.map(|p| &p.entity_children),
        ),
    ] {
        write_persistent_map_fields(
            previous,
            current,
            existing_split_fields,
            prefix,
            |(parent, child)| format!("{}:{}", u64::from(*parent), u64::from(*child)),
            &mut sets,
            &mut dels,
        )?;
    }

    write_persistent_map_fields(
        previous.map(|previous| &previous.awaited_rpc.reservations),
        &parts.awaited_rpc_reservations,
        existing_split_fields,
        STATUS_AWAITED_RPC_RESERVATION_PREFIX,
        InvocationId::to_string,
        &mut sets,
        &mut dels,
    )?;
    write_persistent_map_fields(
        previous.map(|previous| &previous.awaited_rpc.binding_records),
        &parts.awaited_rpc_binding_records,
        existing_split_fields,
        STATUS_AWAITED_RPC_BINDING_PREFIX,
        |index| u64::from(*index).to_string(),
        &mut sets,
        &mut dels,
    )?;
    write_persistent_map_fields(
        previous.map(|previous| &previous.awaited_rpc.acknowledgements),
        &parts.awaited_rpc_acknowledgements,
        existing_split_fields,
        STATUS_AWAITED_RPC_ACKNOWLEDGEMENT_PREFIX,
        |index| u64::from(*index).to_string(),
        &mut sets,
        &mut dels,
    )?;
    write_persistent_map_fields(
        previous.map(|previous| &previous.tool_creation_records),
        &parts.tool_creation_records,
        existing_split_fields,
        STATUS_TOOL_CREATION_RECORD_PREFIX,
        |start_index| u64::from(*start_index).to_string(),
        &mut sets,
        &mut dels,
    )?;

    let membership_changed = match previous {
        Some(previous) => previous.invocation_results != parts.invocation_results,
        None => true,
    };
    if membership_changed {
        sets.push((
            STATUS_MEMBERSHIP_FIELD.to_string(),
            serialize(&parts.invocation_results)?,
        ));
    }

    let regions_changed = match previous {
        Some(previous) => {
            previous.skipped_regions != parts.skipped_regions
                || previous.deleted_regions != parts.deleted_regions
        }
        None => true,
    };
    if regions_changed {
        sets.push((
            STATUS_REGIONS_FIELD.to_string(),
            serialize(&(&parts.skipped_regions, &parts.deleted_regions))?,
        ));
    }

    let links_changed = match previous {
        Some(previous) => previous.resolved_names.links != parts.resolved_names.links,
        None => true,
    };
    if links_changed {
        sets.push((
            STATUS_RESOLVED_NAMES_FIELD.to_string(),
            serialize(&parts.resolved_names.links)?,
        ));
    }
    let followed_lookups_changed = match previous {
        Some(previous) => previous.resolved_names.following != parts.resolved_names.following,
        None => true,
    };
    if followed_lookups_changed {
        sets.push((
            STATUS_FOLLOWED_LOOKUPS_FIELD.to_string(),
            serialize(&parts.resolved_names.following)?,
        ));
    }

    let updates_changed = match previous {
        Some(previous) => {
            previous.failed_updates != parts.failed_updates
                || previous.successful_updates != parts.successful_updates
                || previous.component_revision_switches != parts.component_revision_switches
        }
        None => true,
    };
    if updates_changed {
        sets.push((
            STATUS_UPDATES_FIELD.to_string(),
            serialize(&(
                &parts.failed_updates,
                &parts.successful_updates,
                &parts.component_revision_switches,
            ))?,
        ));
    }

    write_keyed_fields(
        previous.map(|previous| &previous.webhooks),
        &parts.webhooks,
        existing_split_fields,
        STATUS_WEBHOOK_PREFIX,
        &mut sets,
        &mut dels,
    )?;
    write_keyed_fields(
        previous.map(|previous| &previous.promises),
        &parts.promises,
        existing_split_fields,
        STATUS_PROMISE_PREFIX,
        &mut sets,
        &mut dels,
    )?;
    write_keyed_fields(
        previous.map(|previous| &previous.webhook_deliveries),
        &parts.webhook_deliveries,
        existing_split_fields,
        STATUS_WEBHOOK_DELIVERY_PREFIX,
        &mut sets,
        &mut dels,
    )?;
    let finished_targets_changed = match previous {
        Some(previous) => previous.finished_targets != parts.finished_targets,
        None => true,
    };
    if finished_targets_changed {
        sets.push((
            STATUS_FINISHED_TARGETS_FIELD.to_string(),
            serialize(&parts.finished_targets)?,
        ));
    }

    write_card_transfer_fields(
        previous.map(|previous| &previous.received_card_transfers),
        &parts.received_card_transfers,
        existing_split_fields,
        STATUS_RECEIVED_CARD_TRANSFER_PREFIX,
        status_received_card_transfer_field,
        &mut sets,
        &mut dels,
    )?;
    write_card_transfer_fields(
        previous.map(|previous| &previous.source_card_transfers),
        &parts.source_card_transfers,
        existing_split_fields,
        STATUS_SOURCE_CARD_TRANSFER_PREFIX,
        status_source_card_transfer_field,
        &mut sets,
        &mut dels,
    )?;

    Ok((sets, dels))
}

/// Publishes only the changed entries of a persistent map; no change rewrites unrelated entries.
fn write_persistent_map_fields<K: Ord + Clone, V: Clone + PartialEq + BinarySerializer>(
    previous: Option<&im::OrdMap<K, V>>,
    current: &im::OrdMap<K, V>,
    existing: &[String],
    prefix: &str,
    key: impl Fn(&K) -> String,
    sets: &mut Vec<(String, Vec<u8>)>,
    dels: &mut Vec<String>,
) -> Result<(), String> {
    let field = |k: &K| format!("{prefix}{}", key(k));
    if let Some(previous) = previous {
        use im::ordmap::DiffItem;
        for change in previous.diff(current) {
            match change {
                DiffItem::Add(k, value)
                | DiffItem::Update {
                    new: (k, value), ..
                } => {
                    sets.push((field(k), serialize(value)?));
                }
                DiffItem::Remove(k, _) => dels.push(field(k)),
            }
        }
    } else {
        let fields: HashSet<_> = current.keys().map(&field).collect();
        for (k, value) in current {
            sets.push((field(k), serialize(value)?));
        }
        for old in existing {
            if old.starts_with(prefix) && !fields.contains(old) {
                dels.push(old.clone());
            }
        }
    }
    Ok(())
}

/// Adds the writes of one field per entry of `current`: a delta against `previous` when it is
/// given, otherwise every entry, and a delete of each stale `prefix` field.
fn write_keyed_fields<K: Ord + std::fmt::Display, V: PartialEq + BinarySerializer>(
    previous: Option<&BTreeMap<K, V>>,
    current: &BTreeMap<K, V>,
    existing_split_fields: &[String],
    prefix: &str,
    sets: &mut Vec<(String, Vec<u8>)>,
    dels: &mut Vec<String>,
) -> Result<(), String> {
    let field = |key: &K| format!("{prefix}{key}");
    match previous {
        Some(previous) => {
            for (key, value) in current {
                if previous.get(key) != Some(value) {
                    sets.push((field(key), serialize(value)?));
                }
            }
            for key in previous.keys() {
                if !current.contains_key(key) {
                    dels.push(field(key));
                }
            }
        }
        None => {
            let fields: HashSet<String> = current.keys().map(field).collect();
            for (key, value) in current {
                sets.push((field(key), serialize(value)?));
            }
            for existing in existing_split_fields {
                if existing.starts_with(prefix) && !fields.contains(existing) {
                    dels.push(existing.clone());
                }
            }
        }
    }
    Ok(())
}

/// Adds the writes of the per-transfer fields of one transfer index: a delta against `previous`
/// when it is given, otherwise every transfer, and a delete of each stale `prefix` field.
fn write_card_transfer_fields<S: PartialEq + BinarySerializer>(
    previous: Option<&CardTransferIndex<S>>,
    transfers: &CardTransferIndex<S>,
    existing_split_fields: &[String],
    prefix: &str,
    field: fn(&uuid::Uuid) -> String,
    sets: &mut Vec<(String, Vec<u8>)>,
    dels: &mut Vec<String>,
) -> Result<(), String> {
    match previous {
        Some(previous) => {
            for (transfer_id, state) in transfers.changes_from(previous) {
                match state {
                    Some(state) => sets.push((field(&transfer_id), serialize(state)?)),
                    None => dels.push(field(&transfer_id)),
                }
            }
        }
        None => {
            let new_transfer_fields: HashSet<String> = transfers
                .iter()
                .map(|(transfer_id, _)| field(transfer_id))
                .collect();
            for (transfer_id, state) in transfers.iter() {
                sets.push((field(transfer_id), serialize(state)?));
            }

            for existing in existing_split_fields {
                if existing.starts_with(prefix) && !new_transfer_fields.contains(existing) {
                    dels.push(existing.clone());
                }
            }
        }
    }
    Ok(())
}

/// Reassembles a cached [`AgentStatusRecord`] from the split hash fields. Returns `None` if the
/// `core` field is missing (cache miss) or any field fails to deserialize in the current format
/// (treated as a cache miss). `agent_mode` is `#[transient]` and not part of `core`, so the
/// returned record carries the `Durable` deserialization default; callers restore it.
pub(super) fn reassemble_cached_status(
    fields: impl IntoIterator<Item = (String, bytes::Bytes)>,
) -> Option<AgentStatusRecord> {
    let mut core: Option<AgentStatusRecord> = None;
    let mut invocation_results: Option<InvocationResultMembership> = None;
    let mut regions: Option<(DeletedRegions, DeletedRegions)> = None;
    let mut updates: Option<StatusUpdates> = None;
    let mut received_card_transfers = ReceivedCardTransferIndex::default();
    let mut source_card_transfers = SourceCardTransferIndex::default();
    let mut entity_replay_progress = EntityReplayProgress::default();
    let mut has_entity_replay_progress = false;
    let mut resolved_name_links: Option<golem_common::model::agent::ResolvedNames> = None;
    let mut followed_lookups: Option<golem_common::model::agent::FollowedLookups> = None;
    let mut webhooks = BTreeMap::new();
    let mut history = golem_common::model::agent::WorkerHistory::default();
    let mut promises = BTreeMap::new();
    let mut webhook_deliveries = BTreeMap::new();
    let mut finished_targets: Option<FinishedTargets> = None;
    let mut awaited_rpc_reservations = im::OrdMap::new();
    let mut awaited_rpc_binding_records = im::OrdMap::new();
    let mut awaited_rpc_acknowledgements = im::OrdMap::new();
    let mut tool_creation_records = im::OrdMap::new();

    for (name, bytes) in fields {
        if name == STATUS_CORE_FIELD {
            core = Some(decode::<AgentStatusRecord>(&bytes).ok()?);
        } else if name == STATUS_MEMBERSHIP_FIELD {
            invocation_results = Some(decode::<InvocationResultMembership>(&bytes).ok()?);
        } else if name == STATUS_REGIONS_FIELD {
            regions = Some(decode::<(DeletedRegions, DeletedRegions)>(&bytes).ok()?);
        } else if name == STATUS_UPDATES_FIELD {
            updates = Some(decode::<StatusUpdates>(&bytes).ok()?);
        } else if name == STATUS_RESOLVED_NAMES_FIELD {
            resolved_name_links = Some(decode(&bytes).ok()?);
        } else if name == STATUS_FOLLOWED_LOOKUPS_FIELD {
            followed_lookups = Some(decode(&bytes).ok()?);
        } else if name == STATUS_ENTITY_REPLAY_CONTINUATION_FIELD {
            has_entity_replay_progress = decode::<bool>(&bytes).ok()?;
        } else if let Some(index) = name.strip_prefix(STATUS_ENTITY_REPLAY_BOUNDARY_PREFIX) {
            let index = OplogIndex::from_u64(index.parse().ok()?);
            entity_replay_progress
                .completed
                .insert(index, decode::<EntityReplayBoundary>(&bytes).ok()?);
        } else if let Some(index) = name.strip_prefix(STATUS_ENTITY_REPLAY_OPEN_PREFIX) {
            let index = OplogIndex::from_u64(index.parse().ok()?);
            entity_replay_progress
                .open
                .insert(index, decode::<OpenEntityReplayScope>(&bytes).ok()?);
        } else if let Some(index) = name.strip_prefix(STATUS_ENTITY_REPLAY_ROUTE_PREFIX) {
            let index = OplogIndex::from_u64(index.parse().ok()?);
            entity_replay_progress
                .routes
                .insert(index, decode::<OplogIndex>(&bytes).ok()?);
        } else if let Some(pair) = name.strip_prefix(STATUS_ENTITY_REPLAY_MEMBER_PREFIX) {
            let (entity, start) = pair.split_once(':')?;
            entity_replay_progress.route_members.insert(
                (
                    OplogIndex::from_u64(entity.parse().ok()?),
                    OplogIndex::from_u64(start.parse().ok()?),
                ),
                decode::<()>(&bytes).ok()?,
            );
        } else if let Some(pair) = name.strip_prefix(STATUS_ENTITY_REPLAY_CHILD_PREFIX) {
            let (parent, child) = pair.split_once(':')?;
            entity_replay_progress.entity_children.insert(
                (
                    OplogIndex::from_u64(parent.parse().ok()?),
                    OplogIndex::from_u64(child.parse().ok()?),
                ),
                decode::<()>(&bytes).ok()?,
            );
        } else if let Some(index) = name.strip_prefix(REQUEST_PREFIX) {
            history.requests.insert(
                OplogIndex::from_u64(index.parse().ok()?),
                decode(&bytes).ok()?,
            );
        } else if let Some(index) = name.strip_prefix(CONTEXT_PREFIX) {
            history.pending_contexts.insert(
                OplogIndex::from_u64(index.parse().ok()?),
                decode(&bytes).ok()?,
            );
        } else if let Some(index) = name.strip_prefix(UPDATE_PREFIX) {
            history.updates.insert(
                OplogIndex::from_u64(index.parse().ok()?),
                decode(&bytes).ok()?,
            );
        } else if let Some(index) = name.strip_prefix(SNAPSHOT_PREFIX) {
            history.snapshots.insert(
                OplogIndex::from_u64(index.parse().ok()?),
                decode(&bytes).ok()?,
            );
        } else if let Some(number) = name.strip_prefix(STATUS_WEBHOOK_PREFIX) {
            webhooks.insert(
                number.parse::<u64>().ok()?,
                decode::<WebhookRecord>(&bytes).ok()?,
            );
        } else if let Some(number) = name.strip_prefix(STATUS_PROMISE_PREFIX) {
            promises.insert(
                number.parse::<u64>().ok()?,
                decode::<PromiseRecord>(&bytes).ok()?,
            );
        } else if let Some(invocation_id) = name.strip_prefix(STATUS_WEBHOOK_DELIVERY_PREFIX) {
            webhook_deliveries.insert(
                invocation_id.parse::<InvocationId>().ok()?,
                decode::<QueuedWebhookDelivery>(&bytes).ok()?,
            );
        } else if let Some(invocation_id) = name.strip_prefix(STATUS_AWAITED_RPC_RESERVATION_PREFIX)
        {
            awaited_rpc_reservations.insert(
                invocation_id.parse::<InvocationId>().ok()?,
                decode::<AwaitedRpcReservation>(&bytes).ok()?,
            );
        } else if let Some(index) = name.strip_prefix(STATUS_AWAITED_RPC_BINDING_PREFIX) {
            awaited_rpc_binding_records.insert(
                OplogIndex::from_u64(index.parse().ok()?),
                decode::<Arc<AwaitedRpcBinding>>(&bytes).ok()?,
            );
        } else if let Some(index) = name.strip_prefix(STATUS_AWAITED_RPC_ACKNOWLEDGEMENT_PREFIX) {
            awaited_rpc_acknowledgements.insert(
                OplogIndex::from_u64(index.parse().ok()?),
                decode::<AwaitedRpcAcknowledgement>(&bytes).ok()?,
            );
        } else if let Some(index) = name.strip_prefix(STATUS_TOOL_CREATION_RECORD_PREFIX) {
            tool_creation_records.insert(
                OplogIndex::from_u64(index.parse().ok()?),
                decode::<EntityCreationRecord>(&bytes).ok()?,
            );
        } else if name == STATUS_FINISHED_TARGETS_FIELD {
            finished_targets = Some(decode::<FinishedTargets>(&bytes).ok()?);
        } else if let Some(transfer_id) = name.strip_prefix(STATUS_RECEIVED_CARD_TRANSFER_PREFIX) {
            let transfer_id = uuid::Uuid::parse_str(transfer_id).ok()?;
            let state = decode::<ReceivedCardTransferState>(&bytes).ok()?;
            received_card_transfers.insert(transfer_id, state);
        } else if let Some(transfer_id) = name.strip_prefix(STATUS_SOURCE_CARD_TRANSFER_PREFIX) {
            let transfer_id = uuid::Uuid::parse_str(transfer_id).ok()?;
            let state = decode::<SourceCardTransferState>(&bytes).ok()?;
            source_card_transfers.insert(transfer_id, state);
        }
        // Unknown fields are ignored.
    }

    let mut status = core?;
    status.history.requests = history.requests;
    status.history.pending_contexts = history.pending_contexts;
    status.history.updates = history.updates;
    status.history.snapshots = history.snapshots;
    if !has_entity_replay_progress {
        return None;
    }
    status.entity_replay_progress = entity_replay_progress;
    status.resolved_names = golem_common::model::agent::ResolvedNameIndex {
        links: resolved_name_links?,
        following: followed_lookups?,
    };
    status.invocation_results = invocation_results?;
    if let Some((skipped_regions, deleted_regions)) = regions {
        status.skipped_regions = skipped_regions;
        status.deleted_regions = deleted_regions;
    }
    if let Some((failed_updates, successful_updates, component_revision_switches)) = updates {
        status.failed_updates = failed_updates;
        status.successful_updates = successful_updates;
        status.component_revision_switches = component_revision_switches;
    }
    status.received_card_transfers = received_card_transfers;
    status.source_card_transfers = source_card_transfers;
    status.webhooks = webhooks;
    status.promises = promises;
    status.webhook_deliveries = webhook_deliveries;
    status.finished_targets = finished_targets?;
    status.awaited_rpc.reservations = awaited_rpc_reservations;
    status.awaited_rpc.binding_records = awaited_rpc_binding_records;
    status.awaited_rpc.acknowledgements = awaited_rpc_acknowledgements;
    // A cache written apart from its fold has no other check that the two maps agree.
    if !status
        .awaited_rpc
        .bindings
        .keys()
        .eq(status.awaited_rpc.binding_records.keys())
    {
        return None;
    }
    status.tool_creation_records = tool_creation_records;
    Some(status)
}

impl DefaultWorkerService {
    /// Namespace holding the agent's split cached status (one per-agent hash whose fields are
    /// `core`, `membership`, `regions`, `updates`, per-transfer `tr:`/`ts:` fields, one `ar:` field
    /// per awaited RPC reservation, one `ab:` field per open awaited RPC binding, one `ak:` field
    /// per acknowledged awaited RPC cancellation, one `tc:` field per creation record of a tool
    /// invocation, and the `entity-replay` marker with per-entry `er:`/`eo:`/`ep:`/`em:`/`ec:`
    /// replay indexes).
    pub(super) fn status_namespace(
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> KeyValueStorageNamespace {
        KeyValueStorageNamespace::AgentStatus {
            owned_agent_id: owned_agent_id.clone(),
            fingerprint,
        }
    }

    /// Namespace holding the agent's *clean* status checkpoint. Same physical split layout as
    /// [`Self::status_namespace`], but written only at structurally clean boundaries (snapshot
    /// save / throttled idle) and never advanced by the background flusher, so it can serve as a
    /// fold baseline that always predates any later jump region.
    pub(super) fn checkpoint_namespace(
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> KeyValueStorageNamespace {
        KeyValueStorageNamespace::AgentStatusCheckpoint {
            owned_agent_id: owned_agent_id.clone(),
            fingerprint,
        }
    }

    /// Reads a split status record (live cache or checkpoint) from `namespace`, reassembling it
    /// from the `core` / `membership` / `regions` / `updates` / `tr:{transfer_id}` /
    /// `ts:{transfer_id}` fields. Returns `None` if `core` is missing (cache miss / torn write) or
    /// any field cannot be deserialized in the current format.
    ///
    /// `agent_mode` is `#[transient]` and not part of `core`, so the returned record carries the
    /// `Durable` deserialization default; callers must restore it from the authoritative source.
    pub(super) async fn read_split_status(
        &self,
        owned_agent_id: &OwnedAgentId,
        namespace: KeyValueStorageNamespace,
    ) -> Result<Option<AgentStatusRecord>, WorkerExecutorError> {
        // Single atomic read of every field of the per-agent status hash (`core`, `membership`,
        // `regions`, `updates`, `tr:{transfer_id}`, `ts:{transfer_id}`). This is one round-trip
        // (Redis `HGETALL`, a single `SELECT ... WHERE namespace`, or one locked scan in memory)
        // that observes a consistent snapshot, so it cannot reassemble a torn, mixed-generation
        // record. (A naive `keys` + `get_many` would be two round-trips, leaving a window where a
        // concurrent writer — the background status flusher for the live cache, or the
        // clean-checkpoint writer for the checkpoint namespace — could add a new split field that
        // the earlier `keys` did not list, yielding a record at the newer `core.oplog_idx` missing
        // derived status.)
        let fields = self
            .key_value_storage
            .with_entity("worker", "read_cached_status", "agent_status")
            .get_all_raw(namespace)
            .await
            .map_err(|err| {
                WorkerExecutorError::runtime(format!(
                    "failed to get agent status for {owned_agent_id} from KV storage: {err}"
                ))
            })?;

        // No `core` field -> nothing cached (or a torn/partial write); treat as a cache miss.
        if !fields.iter().any(|(name, _)| name == STATUS_CORE_FIELD) {
            return Ok(None);
        }

        Ok(reassemble_cached_status(fields))
    }

    /// Writes the split status fields for an agent, sending only the parts that changed.
    ///
    /// `core` is always written (it carries the `oplog_idx` marker that versions the whole record).
    /// `membership`/`regions`/`updates` are written only when they differ from `previous_status`,
    /// and received and source card transfers are written per key (only newly added/changed keys).
    ///
    /// Publication compares the exact serialized baseline `core` and atomically applies all sets,
    /// stale-field deletions, and expiry. A mismatch reloads one complete hash snapshot and retries
    /// with a full reconciliation guarded by that snapshot's raw core. Thus an expired hash or a
    /// concurrent publisher can never leave auxiliary fields from a different core generation.
    async fn write_status_fields(
        &self,
        owned_agent_id: &OwnedAgentId,
        namespace: KeyValueStorageNamespace,
        previous_status: Option<&AgentStatusRecord>,
        core: &AgentStatusRecord,
        parts: &SplitStatusParts,
    ) -> Result<(), String> {
        let cache_kind = match &namespace {
            KeyValueStorageNamespace::AgentStatus { .. } => "status",
            KeyValueStorageNamespace::AgentStatusCheckpoint { .. } => "checkpoint",
            _ => unreachable!("split status must use a status cache namespace"),
        };
        let (mut expected_core, mut existing_fields, mut use_delta) =
            if let Some(previous) = previous_status {
                let expected = serialize(&status_core(previous)).map_err(|err| {
                    format!("failed to serialize agent status for {owned_agent_id}: {err}")
                })?;
                (Some(expected), Vec::new(), true)
            } else {
                let snapshot = self
                    .key_value_storage
                    .with_entity("worker", "update_status", "agent_status")
                    .get_all_raw(namespace.clone())
                    .await
                    .map_err(|err| {
                        format!("failed to read agent status for {owned_agent_id}: {err}")
                    })?;
                let expected = snapshot
                    .iter()
                    .find(|(field, _)| field == STATUS_CORE_FIELD)
                    .map(|(_, value)| value.to_vec());
                let fields = snapshot.into_iter().map(|(field, _)| field).collect();
                (expected, fields, false)
            };

        loop {
            let baseline = use_delta.then_some(previous_status).flatten();
            let (sets, dels) = compute_status_field_writes(baseline, &existing_fields, core, parts)
                .map_err(|err| {
                    format!("failed to serialize agent status for {owned_agent_id}: {err}")
                })?;
            let pairs: Vec<(&str, &[u8])> = sets
                .iter()
                .map(|(field, bytes)| (field.as_str(), bytes.as_slice()))
                .collect();
            let deletions: Vec<&str> = dels.iter().map(String::as_str).collect();

            let published = self
                .key_value_storage
                .with_entity("worker", "update_status", "agent_status")
                .compare_and_mutate_many_raw(
                    namespace.clone(),
                    STATUS_CORE_FIELD,
                    expected_core.as_deref(),
                    &pairs,
                    &deletions,
                    DERIVED_CACHE_EXPIRY,
                )
                .await
                .map_err(|err| {
                    record_derived_cache_publication_failed(cache_kind);
                    format!("failed to set agent status in KV storage: {err}")
                })?;
            if published {
                record_status_cache_publication(
                    cache_kind,
                    if use_delta {
                        "delta_match"
                    } else {
                        "complete_reconciliation"
                    },
                );
                return Ok(());
            }

            if use_delta {
                record_status_cache_publication(cache_kind, "reconciliation_fallback");
            }

            // The remembered baseline is stale or the hash expired. Reconcile a complete record
            // against one atomic snapshot and guard that snapshot's exact core on publication.
            let snapshot = self
                .key_value_storage
                .with_entity("worker", "update_status", "agent_status")
                .get_all_raw(namespace.clone())
                .await
                .map_err(|err| {
                    format!("failed to reload agent status for {owned_agent_id}: {err}")
                })?;
            expected_core = snapshot
                .iter()
                .find(|(field, _)| field == STATUS_CORE_FIELD)
                .map(|(_, value)| value.to_vec());
            existing_fields = snapshot.into_iter().map(|(field, _)| field).collect();
            use_delta = false;
        }
    }

    /// Splits `status_value` and writes it to `namespace` (live cache or checkpoint), sending only
    /// the changed parts (delta against `previous_status` when provided). Returns the reassembled
    /// record so the caller can use it as the baseline for the next delta. No-op for ephemeral
    /// workers (their status is never persisted), returning the value unchanged.
    pub(super) async fn write_split_status(
        &self,
        owned_agent_id: &OwnedAgentId,
        namespace: KeyValueStorageNamespace,
        previous_status: Option<&AgentStatusRecord>,
        status_value: AgentStatusRecord,
    ) -> Result<AgentStatusRecord, String> {
        if status_value.agent_mode == AgentMode::Ephemeral {
            return Ok(status_value);
        }

        // Split the record: take the potentially large fields out so `core` stays small.
        // `split_status` moves the large fields out of `core` into `parts` (no clone).
        let mut core = status_value;
        let parts = split_status(&mut core);

        self.write_status_fields(owned_agent_id, namespace, previous_status, &core, &parts)
            .await?;

        // Reassemble the record (moving the parts back into `core`, no clone) so the caller gets
        // back a complete baseline for computing the next delta.
        let mut reassembled = core;
        reassembled.history.requests = parts.history.requests;
        reassembled.history.pending_contexts = parts.history.pending_contexts;
        reassembled.history.updates = parts.history.updates;
        reassembled.history.snapshots = parts.history.snapshots;
        reassembled.invocation_results = parts.invocation_results;
        reassembled.skipped_regions = parts.skipped_regions;
        reassembled.deleted_regions = parts.deleted_regions;
        reassembled.failed_updates = parts.failed_updates;
        reassembled.successful_updates = parts.successful_updates;
        reassembled.component_revision_switches = parts.component_revision_switches;
        reassembled.received_card_transfers = parts.received_card_transfers;
        reassembled.source_card_transfers = parts.source_card_transfers;
        reassembled.entity_replay_progress = parts.entity_replay_progress;
        reassembled.resolved_names = parts.resolved_names;
        reassembled.webhooks = parts.webhooks;
        reassembled.promises = parts.promises;
        reassembled.webhook_deliveries = parts.webhook_deliveries;
        reassembled.finished_targets = parts.finished_targets;
        reassembled.awaited_rpc.reservations = parts.awaited_rpc_reservations;
        reassembled.awaited_rpc.binding_records = parts.awaited_rpc_binding_records;
        reassembled.awaited_rpc.acknowledgements = parts.awaited_rpc_acknowledgements;
        Ok(reassembled)
    }

    /// Deletes every field of a split status hash, guarded by the observed core so a concurrent
    /// complete publication is either removed atomically or forces a retry.
    pub(super) async fn remove_split_status(
        &self,
        owned_agent_id: &OwnedAgentId,
        namespace: KeyValueStorageNamespace,
    ) -> Result<(), WorkerExecutorError> {
        loop {
            let snapshot = self
                .key_value_storage
                .with_entity("worker", "remove", "agent_status")
                .get_all_raw(namespace.clone())
                .await
                .map_err(|err| {
                    WorkerExecutorError::runtime(format!(
                        "failed to read cached status for {owned_agent_id} during removal: {err}"
                    ))
                })?;
            if snapshot.is_empty() {
                return Ok(());
            }
            let expected_core = snapshot
                .iter()
                .find(|(field, _)| field == STATUS_CORE_FIELD)
                .map(|(_, value)| &value[..]);
            let deletions: Vec<&str> = snapshot.iter().map(|(field, _)| field.as_str()).collect();
            if self
                .key_value_storage
                .with_entity("worker", "remove", "agent_status")
                .compare_and_mutate_many_raw(
                    namespace.clone(),
                    STATUS_CORE_FIELD,
                    expected_core,
                    &[],
                    &deletions,
                    DERIVED_CACHE_EXPIRY,
                )
                .await
                .map_err(|err| {
                    WorkerExecutorError::runtime(format!(
                        "failed to remove cached status for {owned_agent_id}: {err}"
                    ))
                })?
            {
                return Ok(());
            }
        }
    }
}

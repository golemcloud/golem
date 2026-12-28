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

pub mod cancellation_recovery;
mod identity;
pub mod recovery_index;
mod running_workers;
mod status;
mod worker_service;
pub use identity::IdentityRead;
pub use worker_service::IndexCatchUpRead;

#[cfg(test)]
use running_workers::{StaleReason, stale_reason};
#[cfg(test)]
use status::*;

use super::component::ComponentService;
use super::golem_config::GolemConfig;
use super::{HasComponentService, HasConfig, HasOplogService};
use crate::durable_host::durable_stream::metadata::{ProducerMetadataKey, ProducerMetadataRow};
use crate::durable_host::durable_stream::{SessionControlMetadata, SessionError};
use crate::metrics::workers::{
    record_agent_identity_resolution, record_derived_cache_publication_failed,
    record_stale_running_worker, record_status_cache_publication, record_worker_call,
};
use crate::services::oplog::{OplogLifecycleGuard, OplogService};
use crate::services::shard::ShardService;
use crate::services::stream_session_index::StreamSessionIndexService;
use crate::storage::keyvalue::{
    KeyValueStorage, KeyValueStorageLabelledApi, KeyValueStorageNamespace,
};
use crate::worker::status::calculate_last_known_status_with_checkpoint_reader;
use crate::worker::status::{
    InvocationRequests, OpenWebhooksAndPromises, fold_finished_webhooks_and_promises,
    fold_invocation_result_entries,
};
use async_trait::async_trait;
use desert_rust::BinarySerializer;
use futures::future::BoxFuture;
use golem_common::base_model::durable_stream::{StreamSessionKey, StreamSessionRecord};
use golem_common::model::InvocationEnd;
use golem_common::model::agent::{
    AgentMode, FinishedTarget, FinishedTargetRecord, FinishedTargets, PromiseRecord,
    QueuedWebhookDelivery, WebhookRecord, WebhookState,
};
use golem_common::model::card::CardTransferIndex;
use golem_common::model::component::ComponentRevision;
use golem_common::model::oplog::{OplogEntry, OplogIndex, OplogPayload};
use golem_common::model::regions::DeletedRegions;
use golem_common::model::{
    AgentFingerprint, AgentId, AgentMetadata, AgentStatus, AgentStatusRecord,
    DurableStreamSessionStatus, FailedUpdateRecord, InvocationId, InvocationResultMembership,
    InvocationResultPosition, OwnedAgentId, ReceivedCardTransferIndex, ReceivedCardTransferState,
    ShardEpoch, ShardId, SourceCardTransferIndex, SourceCardTransferState, SuccessfulUpdateRecord,
};
use golem_common::serialization::{decode, serialize};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use tokio::sync::{Mutex as AsyncMutex, RwLock};
use tracing::{debug, error};

pub(crate) const DERIVED_CACHE_EXPIRY: std::time::Duration =
    std::time::Duration::from_secs(7 * 24 * 60 * 60);
const INVOCATION_RESULT_INDEX_METADATA_FIELD: &str = "metadata";
const INVOCATION_RESULT_INDEX_FIELD_PREFIX: &str = "ir:";

/// Whether the index covered through `metadata` and the recent results of `status` hold every
/// result of `status`: the index covers the whole oplog, or the recent results reach back to an
/// entry that the index covers.
fn invocation_result_index_is_complete(
    metadata: &InvocationResultIndexMetadata,
    status: &AgentStatusRecord,
) -> bool {
    metadata.covered_through >= status.oplog_idx
        || status
            .invocation_results
            .oldest_retained_index()
            .is_some_and(|oldest| oldest <= metadata.covered_through)
}

fn invocation_result_index_field(key: &InvocationId) -> String {
    format!("{INVOCATION_RESULT_INDEX_FIELD_PREFIX}{key}")
}

#[derive(Debug, Clone, PartialEq, Eq, desert_rust::BinaryCodec)]
pub struct InvocationResultIndexMetadata {
    pub covered_through: OplogIndex,
    pub revert_generation: u64,
    pub requests: InvocationRequests,
}

#[derive(Debug, Clone, PartialEq, Eq, desert_rust::BinaryCodec)]
struct PersistedInvocationResult {
    // Catch-up is serialized per agent and clears the whole hash before advancing to a newer
    // revert generation, so a complete same-generation index cannot retain older-generation
    // fields.
    revert_generation: u64,
    position: InvocationResultPosition,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvocationResultIndexLookup {
    Found(InvocationResultPosition),
    DefinitiveMiss,
    Incomplete,
}

const WEBHOOK_AND_PROMISE_INDEX_METADATA_FIELD: &str = "metadata";
/// The open webhooks and promises and the queued deliveries that the catch-up carries to its next
/// chunk (`open` -> `OpenWebhooksAndPromises`). A missing field holds none of them.
const WEBHOOK_AND_PROMISE_INDEX_OPEN_FIELD: &str = "open";
/// Prefix for the finished targets (`ft:{number}` -> `FinishedTargetRecord`).
const WEBHOOK_AND_PROMISE_INDEX_FINISHED_PREFIX: &str = "ft:";
/// Prefix for the finished webhooks closed after a used finish (`wc:{number}` -> `()`).
const WEBHOOK_AND_PROMISE_INDEX_CLOSED_PREFIX: &str = "wc:";

fn finished_target_field(number: u64) -> String {
    format!("{WEBHOOK_AND_PROMISE_INDEX_FINISHED_PREFIX}{number}")
}

fn closed_webhook_field(number: u64) -> String {
    format!("{WEBHOOK_AND_PROMISE_INDEX_CLOSED_PREFIX}{number}")
}

/// The oplog that the webhook and promise index covered. The index answers for a status only
/// when it covers the whole status: a used one-shot webhook can be closed after its record left
/// the recent set, and then only the index holds the close. A lookup reads it, so it holds nothing
/// that grows with the open webhooks and promises: they are in a field of their own.
#[derive(Debug, Clone, PartialEq, desert_rust::BinaryCodec)]
pub struct WebhookAndPromiseIndexMetadata {
    pub covered_through: OplogIndex,
    pub revert_generation: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FinishedTargetLookup {
    Found(FinishedTargetRecord),
    DefinitiveMiss,
    Incomplete,
}

/// The result of computing a status cache write: `(fields_to_set, field_names_to_delete)`.
type StatusFieldWrites = (Vec<(String, Vec<u8>)>, Vec<String>);

pub struct DurableStreamRecoveryMetadata {
    pub(crate) covered_through: OplogIndex,
    pub(crate) sessions: Vec<(StreamSessionKey, SessionControlMetadata)>,
    pub(crate) consumer_deleting:
        Option<golem_common::model::durable_stream::StreamConsumerDeletingRecord>,
}

/// The potentially large parts of an [`AgentStatusRecord`] that are stored separately from `core`. They are
/// taken out of the record (`mem::take`) before serializing `core`, so this never clones the large
/// fields.
struct SplitStatusParts {
    history: golem_common::model::agent::WorkerHistory,
    invocation_results: InvocationResultMembership,
    received_card_transfers: ReceivedCardTransferIndex,
    source_card_transfers: SourceCardTransferIndex,
    entity_replay_progress: golem_common::model::EntityReplayProgress,
    resolved_names: golem_common::model::agent::ResolvedNameIndex,
    failed_updates: Vec<FailedUpdateRecord>,
    successful_updates: Vec<SuccessfulUpdateRecord>,
    component_revision_switches: Vec<(OplogIndex, ComponentRevision)>,
    skipped_regions: DeletedRegions,
    deleted_regions: DeletedRegions,
    webhooks: BTreeMap<u64, WebhookRecord>,
    promises: BTreeMap<u64, PromiseRecord>,
    webhook_deliveries: BTreeMap<InvocationId, QueuedWebhookDelivery>,
    finished_targets: FinishedTargets,
    awaited_rpc_reservations:
        im::OrdMap<InvocationId, golem_common::model::oplog::AwaitedRpcReservation>,
    awaited_rpc_binding_records:
        im::OrdMap<OplogIndex, Arc<golem_common::model::oplog::AwaitedRpcBinding>>,
    awaited_rpc_acknowledgements:
        im::OrdMap<OplogIndex, golem_common::model::oplog::AwaitedRpcAcknowledgement>,
    tool_creation_records:
        im::OrdMap<OplogIndex, golem_common::base_model::InvocationCreationRecord>,
}

#[derive(Debug, Clone)]
pub struct GetWorkerMetadataResult {
    // Status of the worker at the time of the create oplog entry
    pub initial_worker_metadata: AgentMetadata,
    // Last known cached status of the worker. Might be outdated
    pub last_known_status: Option<AgentStatusRecord>,
    /// Whether `last_known_status` is the one in the status cache. A status folded from the oplog
    /// on a cache miss is not written back.
    pub status_is_cached: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedAgentIdentity {
    pub agent_mode: AgentMode,
    pub fingerprint: AgentFingerprint,
    pub create_entry: OplogEntry,
}

impl ResolvedAgentIdentity {
    pub(crate) fn create_parameters(&self) -> &golem_common::model::oplog::CreateParameters {
        match &self.create_entry {
            OplogEntry::Create { parameters, .. } => parameters,
            _ => unreachable!("resolved identity requires an authoritative Create entry"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, desert_rust::BinaryCodec)]
struct RunningWorker {
    owned_agent_id: OwnedAgentId,
    fingerprint: AgentFingerprint,
}

/// Requests the delete of the filesystem snapshots of a dead incarnation of an agent, whose
/// recovery-index member is stale.
pub type OnStale<'a> = &'a (dyn Fn(&OwnedAgentId, AgentFingerprint) + Send + Sync);

/// Service for persisting the current set of Golem workers represented by their metadata
#[async_trait]
pub trait WorkerService: Send + Sync {
    /// Persistent discovery and serialization for outbound cancellation obligations.
    fn cancellation_recovery_index(&self) -> Arc<recovery_index::RecoveryIndex>;

    /// Loads the worker's initial metadata and last known cached status.
    ///
    /// `Ok(None)` means the worker has no oplog (it does not exist). Oplog storage failures follow
    /// the oplog service's fail-stop policy; other metadata and cache failures are returned.
    async fn get(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<Option<GetWorkerMetadataResult>, WorkerExecutorError>;

    /// Enumerates the workers this executor must recover, per assigned shard.
    ///
    /// Returns `Err` when the recovery index or a worker behind it cannot be read. Each member
    /// whose agent has no oplog, or whose agent now has another incarnation, is stale: the scan
    /// calls `on_stale` with it and then removes it from the index. A scan that fails later keeps
    /// the requests that it made, and a member whose removal failed stays for the next scan.
    async fn get_running_workers_in_shards(
        &self,
        on_stale: OnStale<'_>,
    ) -> Result<Vec<GetWorkerMetadataResult>, WorkerExecutorError>;

    /// Deletes the worker: its cached status, its indexes, its oplog and its entry in the recovery
    /// index, in that order.
    ///
    /// Returns `Err` when the storage could not be reached. Safe to run again, and it is: by
    /// `Worker::delete`'s staged deletion and by the worker service's re-dispatch. The oplog goes
    /// after everything it can rebuild, so a run that stops before the oplog delete leaves the
    /// oplog the next one re-derives the rest from. A run that stops inside the oplog delete,
    /// after it retired the `Create` entry, leaves no agent: the rest of the oplog and the promises
    /// stay as debris until a create of the same agent removes the oplog part. The promises of the
    /// incarnation, which nothing rebuilds, and the
    /// recovery-index entry follow it; a recovery-index entry a crash leaves behind names no
    /// oplog, and the next recovery scan drops it.
    ///
    /// `expected_epoch` is the epoch the caller's oplog handle asserts, confirmed before anything is
    /// removed; refused, nothing is removed and the result is [`WorkerExecutorError::OplogFenced`],
    /// because the agent's state belongs to the shard's new owner. `None` is an ephemeral oplog,
    /// which nothing fences.
    ///
    /// `after_oplog_delete` is called with `fingerprint` right after the oplog delete succeeded,
    /// or after it was skipped because the stored identity belongs to another incarnation or is
    /// gone. A call that fails before that point does not call it.
    async fn remove(
        &self,
        lifecycle: &mut OplogLifecycleGuard,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        fingerprint: AgentFingerprint,
        expected_epoch: Option<ShardEpoch>,
        after_oplog_delete: &(dyn Fn(AgentFingerprint) + Send + Sync),
    ) -> Result<(), WorkerExecutorError>;

    /// Runs `operation` while no [`remove`](Self::remove) of the agent runs on this executor:
    /// `remove` holds the agent's lifecycle gate exclusively and `operation` holds it shared. A
    /// check and a write that `operation` makes therefore both precede such a removal or both
    /// follow it. Only a running or waiting `remove` delays `operation`; the agent's execution
    /// does not.
    async fn run_excluding_removal<'a>(
        &self,
        agent_id: &AgentId,
        operation: BoxFuture<'a, Result<bool, WorkerExecutorError>>,
    ) -> Result<bool, WorkerExecutorError>;

    /// Deletes every derived cache of the incarnation: the status, its clean checkpoint, the
    /// invocation result index and the durable stream-session index, leaving the oplog untouched.
    /// Deletion removes them, and so does the archival of the oplog, so that an archived agent
    /// keeps nothing in the key-value storage.
    async fn remove_cached_status(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> Result<(), WorkerExecutorError>;

    async fn lookup_durable_stream_session(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        fingerprint: AgentFingerprint,
        status: &AgentStatusRecord,
        key: &InvocationId,
    ) -> Result<Option<DurableStreamSessionStatus>, SessionError>;

    /// Reads per-session metadata through a captured persisted horizon, independently of status
    /// publication. Payloads remain in the oplog and are addressed by index.
    async fn lookup_durable_stream_control_metadata(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _fingerprint: AgentFingerprint,
        _key: &StreamSessionKey,
    ) -> Result<SessionControlMetadata, SessionError> {
        Err("durable stream control metadata is unavailable".into())
    }

    async fn lookup_durable_stream_producer_metadata(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _fingerprint: AgentFingerprint,
        _keys: Vec<ProducerMetadataKey>,
    ) -> Result<(OplogIndex, Vec<Option<ProducerMetadataRow>>), SessionError> {
        Err("durable stream producer metadata is unavailable".into())
    }

    async fn durable_stream_session_payloads(
        &self,
        _owner: &OwnedAgentId,
        _mode: AgentMode,
        _fingerprint: AgentFingerprint,
        _positions: &[OplogIndex],
    ) -> Result<Vec<OplogPayload<StreamSessionRecord>>, SessionError> {
        Err("durable session payload references are unavailable".into())
    }

    async fn durable_stream_consumer_positions(
        &self,
        _owner: &OwnedAgentId,
        _mode: AgentMode,
        _fingerprint: AgentFingerprint,
        _key: &StreamSessionKey,
        _reader: golem_common::model::durable_stream::LocalStreamReaderId,
        _page: u64,
    ) -> Result<Vec<crate::services::stream_session_index::ConsumerPosition>, SessionError> {
        Err("durable stream consumer index is unavailable".into())
    }

    async fn read_durable_stream_consumer_page(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _fingerprint: AgentFingerprint,
        _key: &StreamSessionKey,
        _reader: golem_common::model::durable_stream::LocalStreamReaderId,
        _page: u64,
    ) -> Result<Vec<OplogIndex>, SessionError> {
        Err("durable stream consumer index is unavailable".into())
    }

    async fn lookup_durable_stream_resume_offset(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _fingerprint: AgentFingerprint,
        _key: &StreamSessionKey,
        _attempt: golem_common::model::durable_stream::AttemptId,
    ) -> Result<Option<OplogIndex>, SessionError> {
        Err("durable stream resume index is unavailable".into())
    }

    async fn lookup_durable_stream_recovery_metadata(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _fingerprint: AgentFingerprint,
    ) -> Result<DurableStreamRecoveryMetadata, SessionError> {
        Err("durable stream recovery index is unavailable".into())
    }

    async fn catch_up_invocation_result_index(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _fingerprint: AgentFingerprint,
        _status: &AgentStatusRecord,
    ) -> Result<(), WorkerExecutorError> {
        Ok(())
    }

    async fn lookup_invocation_result_index(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _fingerprint: AgentFingerprint,
        _status: &AgentStatusRecord,
        _idempotency_key: &InvocationId,
    ) -> Result<InvocationResultIndexLookup, String> {
        Ok(InvocationResultIndexLookup::Incomplete)
    }

    /// Folds the oplog after the covered index into the webhook and promise index, up to the
    /// index of `status`. A newer revert generation resets the index first. Fails as expired when
    /// the oplog no longer keeps an entry that the fold needs.
    async fn catch_up_webhook_and_promise_index(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _fingerprint: AgentFingerprint,
        _status: &AgentStatusRecord,
    ) -> Result<(), WorkerExecutorError> {
        Ok(())
    }

    /// The finished webhook or promise `number` in the webhook and promise index. The index
    /// answers only when it is complete for `status` and has its revert generation.
    async fn lookup_webhook_and_promise_index(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _fingerprint: AgentFingerprint,
        _status: &AgentStatusRecord,
        _number: u64,
    ) -> Result<FinishedTargetLookup, String> {
        Ok(FinishedTargetLookup::Incomplete)
    }

    /// Every result in the persisted result index, or `None` when the index is not complete for
    /// `status` under the same rule as [`WorkerService::lookup_invocation_result_index`]. The
    /// recent results of `status` complete it.
    async fn list_invocation_result_index(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _fingerprint: AgentFingerprint,
        _status: &AgentStatusRecord,
    ) -> Result<Option<Vec<(InvocationId, InvocationResultPosition)>>, String> {
        Ok(None)
    }

    /// Resolves the authoritative `Create` entry. The cached mode only selects which oplog
    /// namespace to probe first and is never proof that a worker still exists.
    async fn resolve_agent_identity(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<Option<ResolvedAgentIdentity>, WorkerExecutorError>;

    /// Writes the cached status *blob* for the worker (no `RunningWorkers` index maintenance).
    ///
    /// The cached `AgentStatusRecord` is stored split across several fields of a per-agent hash
    /// (see [`KeyValueStorageNamespace::AgentStatus`]): a small `core`, the bounded `membership`,
    /// the `regions`, the `updates`, and one field per received card transfer. Only fields that
    /// changed are written. The complete invocation-result index is maintained in its dedicated
    /// namespace.
    ///
    /// `previous_status` is the status currently held in the cache (i.e. the last value
    /// successfully written). When provided, the delta of changed fields is computed against it.
    /// Pass `None` on cold paths (worker create, recompute after a cache miss, detach reload) where
    /// the previously stored fields are reconciled by reading them back.
    ///
    /// On success the (reassembled) status is returned so the caller can use it as the baseline
    /// for the next delta. The `AgentMode` is read from `status_value.agent_mode`. Cached status is
    /// only written for durable workers; for ephemeral workers this is a no-op (returning the
    /// passed status unchanged).
    ///
    /// Returns `Err` instead of panicking so the background flusher can re-queue the worker on a
    /// transient storage failure.
    async fn write_cached_status(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        previous_status: Option<&AgentStatusRecord>,
        status_value: AgentStatusRecord,
    ) -> Result<AgentStatusRecord, WorkerExecutorError>;

    /// Reads the worker's cached status, if any. A miss does not recompute the status.
    ///
    /// Returns `Ok(None)` on a cache miss or stale format, and `Err` when the storage could not be
    /// read. The transient `agent_mode` field (not part of the persisted `core`) is restored from
    /// `agent_mode`.
    async fn read_cached_status(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        agent_mode: AgentMode,
    ) -> Result<Option<AgentStatusRecord>, WorkerExecutorError>;

    /// Reads the worker's *clean* status checkpoint, if any.
    ///
    /// The checkpoint is a full `AgentStatusRecord` written only at structurally clean boundaries
    /// (snapshot save / throttled idle) and stored in its own per-agent hash
    /// (see [`KeyValueStorageNamespace::AgentStatusCheckpoint`]). Because it is never advanced into
    /// an open jump region, it serves as a fold baseline for status recompute that predates any
    /// later jump, avoiding a full re-read of the oplog from index 1.
    ///
    /// Returns `Ok(None)` on a cache miss or stale format, and `Err` when the storage could not be
    /// read. The transient `agent_mode` field (not part of the persisted `core`) is restored from
    /// `agent_mode`.
    async fn read_status_checkpoint(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        agent_mode: AgentMode,
    ) -> Result<Option<AgentStatusRecord>, WorkerExecutorError>;

    /// Writes the worker's *clean* status checkpoint blob.
    ///
    /// Same split layout and delta semantics as [`write_cached_status`](Self::write_cached_status),
    /// but targeting the [`KeyValueStorageNamespace::AgentStatusCheckpoint`] hash. No-op for
    /// ephemeral workers (returning the value unchanged). Returns the reassembled record so the
    /// caller can use it as the baseline for the next delta. Returns `Err` instead of panicking so
    /// callers can treat checkpoint writes as best-effort (the oplog remains the source of truth).
    async fn write_status_checkpoint(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        previous_checkpoint: Option<&AgentStatusRecord>,
        checkpoint: AgentStatusRecord,
    ) -> Result<AgentStatusRecord, WorkerExecutorError>;

    /// Updates the `RunningWorkers` recovery index for the worker according to `status_value`.
    ///
    /// This is the authoritative index consulted on crash/reshard recovery to decide which workers
    /// to resume, so it is always maintained synchronously (never deferred to the background
    /// flusher). The worker is added when [`should_track_for_assignment_recovery`] holds and
    /// removed otherwise. No-op for ephemeral workers.
    ///
    /// Returns the storage error if the index could not be updated. No caller may carry on as if
    /// the worker were tracked: an agent missing from this index is an agent that a crash or a
    /// reshard will not resume, so it silently stops running with nothing recording that it should
    /// be. [`update_cached_status`](Self::update_cached_status) fails the operation it was part of,
    /// and the hot path (`AgentStatusFlusher::on_status_changed`) treats it as fatal.
    async fn set_assignment_tracking(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        status_value: &AgentStatusRecord,
    ) -> Result<(), String>;

    /// Adds the durable worker to the `RunningWorkers` recovery index before a commit that makes
    /// `should_track_for_assignment_recovery` hold, so a crash between that commit and the
    /// publication of its status cannot hide the worker from recovery. A commit that fails after
    /// it leaves a stale member: recovery folds the oplog and skips a worker with no work.
    async fn track_for_assignment_recovery(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> Result<(), String>;

    /// Removes the recovery-index member of the incarnation `fingerprint` of the agent when it
    /// is stale: when the agent has no oplog, or its oplog belongs to another incarnation. It
    /// calls `on_stale` before the removal, so a removal that fails leaves the member for the next
    /// scan. Gives `true` when the member was stale, and `false` when the incarnation is the
    /// stored one.
    async fn remove_if_stale(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        on_stale: OnStale<'_>,
    ) -> Result<bool, WorkerExecutorError>;

    /// Convenience cold-path helper that updates the recovery index *and* writes the blob in one
    /// call. Hot paths use [`set_assignment_tracking`](Self::set_assignment_tracking) (index)
    /// together with the background flusher (blob) instead.
    ///
    /// The index is updated first and its failure is not swallowed. Both callers go on to make the
    /// worker runnable, and a worker that runs while missing from `RunningWorkers` is one that no
    /// crash or reshard will resume - reporting success here would hand the caller that state
    /// silently.
    ///
    /// Both failures are returned rather than fatal. Both callers reach this from a path that can
    /// return an error, and a storage blip here would otherwise abort an executor holding live
    /// agents - forcing every one of them to replay from oplog or snapshot, which is far more
    /// expensive than failing the one operation that could not write.
    async fn update_cached_status(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        previous_status: Option<&AgentStatusRecord>,
        status_value: AgentStatusRecord,
    ) -> Result<(), WorkerExecutorError> {
        self.set_assignment_tracking(owned_agent_id, fingerprint, &status_value)
            .await
            .map_err(WorkerExecutorError::runtime)?;
        self.write_cached_status(owned_agent_id, fingerprint, previous_status, status_value)
            .await
            .map(|_| ())
    }
}

#[derive(Clone)]
pub struct DefaultWorkerService {
    key_value_storage: Arc<dyn KeyValueStorage + Send + Sync>,
    shard_service: Arc<dyn ShardService>,
    oplog_service: Arc<dyn OplogService>,
    component_service: Arc<dyn ComponentService>,
    config: Arc<GolemConfig>,
    lifecycle_gates: Arc<AgentLifecycleGates>,
    stream_session_index: Arc<StreamSessionIndexService>,
    cancellation_recovery_index: Arc<recovery_index::RecoveryIndex>,
    invocation_result_index_locks: Arc<StdMutex<HashMap<OwnedAgentId, Weak<AsyncMutex<()>>>>>,
}

#[derive(Default)]
struct AgentLifecycleGates {
    gates: StdMutex<HashMap<AgentId, Weak<RwLock<()>>>>,
}

struct AgentLifecycleGate {
    agent_id: AgentId,
    gate: Arc<RwLock<()>>,
    registry: Arc<AgentLifecycleGates>,
}

impl Drop for AgentLifecycleGate {
    fn drop(&mut self) {
        let mut gates = self.registry.gates.lock().unwrap();
        if Arc::strong_count(&self.gate) == 1
            && gates
                .get(&self.agent_id)
                .is_some_and(|registered| registered.ptr_eq(&Arc::downgrade(&self.gate)))
        {
            gates.remove(&self.agent_id);
        }
    }
}

impl AgentLifecycleGates {
    fn acquire(self: &Arc<Self>, agent_id: &AgentId) -> AgentLifecycleGate {
        let mut gates = self.gates.lock().unwrap();
        let gate = gates
            .get(agent_id)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let gate = Arc::new(RwLock::new(()));
                gates.insert(*agent_id, Arc::downgrade(&gate));
                gate
            });

        AgentLifecycleGate {
            agent_id: *agent_id,
            gate,
            registry: self.clone(),
        }
    }
}

struct InvocationResultIndexLock {
    registry: Arc<StdMutex<HashMap<OwnedAgentId, Weak<AsyncMutex<()>>>>>,
    owned_agent_id: OwnedAgentId,
    inner: Arc<AsyncMutex<()>>,
}

impl Drop for InvocationResultIndexLock {
    fn drop(&mut self) {
        let mut locks = self.registry.lock().unwrap();
        if Arc::strong_count(&self.inner) == 1
            && locks
                .get(&self.owned_agent_id)
                .is_some_and(|registered| registered.ptr_eq(&Arc::downgrade(&self.inner)))
        {
            locks.remove(&self.owned_agent_id);
        }
    }
}

impl DefaultWorkerService {
    pub fn new(
        key_value_storage: Arc<dyn KeyValueStorage + Send + Sync>,
        shard_service: Arc<dyn ShardService>,
        oplog_service: Arc<dyn OplogService>,
        component_service: Arc<dyn ComponentService>,
        config: Arc<GolemConfig>,
    ) -> Self {
        let stream_session_index = oplog_service.stream_session_index().unwrap_or_else(|| {
            let index = Arc::new(StreamSessionIndexService::new(
                key_value_storage.clone(),
                Arc::downgrade(&oplog_service),
            ));
            oplog_service.set_stream_session_index(index.clone());
            index
        });
        let cancellation_recovery_index =
            recovery_index::RecoveryIndex::new(key_value_storage.clone());
        Self {
            key_value_storage,
            shard_service,
            oplog_service,
            component_service,
            config,
            lifecycle_gates: Arc::new(AgentLifecycleGates::default()),
            stream_session_index,
            cancellation_recovery_index,
            invocation_result_index_locks: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    fn invocation_result_index_lock(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> InvocationResultIndexLock {
        let mut locks = self.invocation_result_index_locks.lock().unwrap();
        let inner = if let Some(lock) = locks.get(owned_agent_id).and_then(Weak::upgrade) {
            lock
        } else {
            let lock = Arc::new(AsyncMutex::new(()));
            locks.insert(owned_agent_id.clone(), Arc::downgrade(&lock));
            lock
        };
        InvocationResultIndexLock {
            registry: self.invocation_result_index_locks.clone(),
            owned_agent_id: owned_agent_id.clone(),
            inner,
        }
    }

    fn lifecycle_gate(&self, agent_id: &AgentId) -> AgentLifecycleGate {
        self.lifecycle_gates.acquire(agent_id)
    }

    fn invocation_result_index_namespace(
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> KeyValueStorageNamespace {
        KeyValueStorageNamespace::AgentInvocationResultIndex {
            owned_agent_id: owned_agent_id.clone(),
            fingerprint,
        }
    }

    /// Removes the persisted result index of the incarnation, under the lock that its catch-up
    /// holds, so a catch-up in progress cannot publish over the removal.
    async fn clear_invocation_result_index(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> Result<(), WorkerExecutorError> {
        let lock = self.invocation_result_index_lock(owned_agent_id);
        let _guard = lock.inner.lock().await;
        self.remove_all_fields(
            owned_agent_id,
            Self::invocation_result_index_namespace(owned_agent_id, fingerprint),
            "invocation-result index",
        )
        .await
    }

    fn webhook_and_promise_index_namespace(
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> KeyValueStorageNamespace {
        KeyValueStorageNamespace::AgentWebhookAndPromiseIndex {
            owned_agent_id: owned_agent_id.clone(),
            fingerprint,
        }
    }

    /// Removes the persisted webhook and promise index of the incarnation. Its catch-up holds
    /// the lock of the invocation result index, so the removal takes the same lock.
    async fn clear_webhook_and_promise_index(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> Result<(), WorkerExecutorError> {
        let lock = self.invocation_result_index_lock(owned_agent_id);
        let _guard = lock.inner.lock().await;
        self.remove_all_fields(
            owned_agent_id,
            Self::webhook_and_promise_index_namespace(owned_agent_id, fingerprint),
            "webhook and promise index",
        )
        .await
    }

    /// Removes the metadata of the webhook and promise index when it still is `expected`, so the
    /// next catch-up rebuilds the index from the oplog.
    async fn invalidate_webhook_and_promise_index(
        &self,
        namespace: &KeyValueStorageNamespace,
        expected: Option<&[u8]>,
    ) -> Result<(), String> {
        self.key_value_storage
            .with_entity("worker", "invalidate_webhook_and_promise_index", "metadata")
            .compare_and_mutate_many_raw(
                namespace.clone(),
                WEBHOOK_AND_PROMISE_INDEX_METADATA_FIELD,
                expected,
                &[],
                &[WEBHOOK_AND_PROMISE_INDEX_METADATA_FIELD],
                DERIVED_CACHE_EXPIRY,
            )
            .await
            .map(|_| ())
    }

    async fn invalidate_invocation_result_index(
        &self,
        namespace: &KeyValueStorageNamespace,
        expected_metadata: Option<&[u8]>,
    ) -> Result<(), WorkerExecutorError> {
        self.key_value_storage
            .with_entity("worker", "invalidate_invocation_result_index", "metadata")
            .compare_and_mutate_many_raw(
                namespace.clone(),
                INVOCATION_RESULT_INDEX_METADATA_FIELD,
                expected_metadata,
                &[],
                &[INVOCATION_RESULT_INDEX_METADATA_FIELD],
                DERIVED_CACHE_EXPIRY,
            )
            .await
            .map(|_| ())
            .map_err(WorkerExecutorError::runtime)
    }

    async fn remove_all_fields(
        &self,
        owned_agent_id: &OwnedAgentId,
        namespace: KeyValueStorageNamespace,
        description: &str,
    ) -> Result<(), WorkerExecutorError> {
        let fields = self
            .key_value_storage
            .with("worker", "remove")
            .keys(namespace.clone())
            .await
            .map_err(|err| {
                WorkerExecutorError::runtime(format!(
                    "failed to list {description} fields for {owned_agent_id}: {err}"
                ))
            })?;
        if !fields.is_empty() {
            self.key_value_storage
                .with("worker", "remove")
                .del_many(namespace, fields.into())
                .await
                .map_err(|err| {
                    WorkerExecutorError::runtime(format!(
                        "failed to remove {description} for {owned_agent_id}: {err}"
                    ))
                })?;
        }
        Ok(())
    }
}

impl HasOplogService for DefaultWorkerService {
    fn oplog_service(&self) -> Arc<dyn OplogService> {
        self.oplog_service.clone()
    }
}

impl HasConfig for DefaultWorkerService {
    fn config(&self) -> Arc<GolemConfig> {
        self.config.clone()
    }
}

impl HasComponentService for DefaultWorkerService {
    fn component_service(&self) -> Arc<dyn ComponentService> {
        self.component_service.clone()
    }
}

#[cfg(test)]
pub(crate) mod session_index_tests;

#[cfg(test)]
mod tests;

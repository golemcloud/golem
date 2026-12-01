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
use crate::services::golem_config::{OplogConfig, OplogSealMode};
use crate::services::oplog::epoch::retry_storage_op_fenceable;
use crate::services::oplog::{
    CreateStagedError, DeletionOutcome, OplogError, OplogFence, OplogLifecycleGuard,
    OplogOpenPurpose,
};
use crate::services::promise::{RedisPromiseState, promise_index_from_key, promise_namespace_of};
use crate::services::scheduler::SchedulerService;
use crate::services::shard::ShardService;
use crate::storage::indexed::{
    AgentDataObservation, AgentIndexedState, IndexedStorage, IndexedStorageError,
    IndexedStorageLabelledApi, IndexedStorageNamespace, KeyEpochChange, KeyEpochClaim,
    MAX_INDEXED_ID, ReleaseAgentResult, UnsealAgentResult,
};
use crate::storage::keyvalue::{
    KeyValueStorage, KeyValueStorageLabelledApi, KeyValueStorageNamespace,
};
use crate::worker::snapshot_selection::kept_rejections;
use bytes::Bytes;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::{PromiseId, RetryConfig, ScheduledAction};
use golem_common::serialization::{deserialize, serialize};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::storage::blob::PutIfAbsent;
use std::sync::{Arc, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

mod deletion;
mod scan;

#[cfg(test)]
mod tests;

pub(crate) enum AgentSealState {
    Present,
    Sealed(Box<SealRecord>),
    Absent,
}

pub(crate) struct PendingSeal {
    pub record: SealRecord,
    state: AgentIndexedState,
    key: SealRecordKey,
    listed_records: Vec<ListedSealRecord>,
    rejected_snapshot_copy: Option<Bytes>,
}

/// Shared storage boundary for sealed oplogs and their moved data. The scheduler is weak:
/// it already owns the outer oplog service that holds this service.
pub struct SealService {
    indexed: Arc<dyn IndexedStorage + Send + Sync>,
    pub(crate) blobs: Arc<dyn BlobStorage + Send + Sync>,
    kv: Arc<dyn KeyValueStorage + Send + Sync>,
    shard: Arc<dyn ShardService>,
    scheduler: Weak<dyn SchedulerService>,
    enabled: bool,
    sealing_enabled: bool,
    config: OplogConfig,
    indexed_retry: RetryConfig,
}

impl std::fmt::Debug for SealService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SealService")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl SealService {
    pub fn new(
        indexed: Arc<dyn IndexedStorage + Send + Sync>,
        blobs: Arc<dyn BlobStorage + Send + Sync>,
        kv: Arc<dyn KeyValueStorage + Send + Sync>,
        shard: Arc<dyn ShardService>,
        scheduler: Weak<dyn SchedulerService>,
        config: OplogConfig,
        indexed_retry: RetryConfig,
    ) -> Self {
        let enabled = config.seal.mode != OplogSealMode::Off && indexed.supports_release();
        let sealing_enabled =
            enabled && config.seal.mode == OplogSealMode::On && config.blob_storage_layers > 0;
        Self {
            indexed,
            blobs,
            kv,
            shard,
            scheduler,
            enabled,
            sealing_enabled,
            config,
            indexed_retry,
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) fn can_seal_mode(&self, mode: AgentMode) -> bool {
        self.sealing_enabled
            && (mode == AgentMode::Durable
                || self.config.indexed_storage_layers.saturating_sub(1)
                    + self.config.blob_storage_layers
                    > 1)
    }

    pub(crate) fn deadline(&self, id: &OwnedAgentId, epoch: ShardEpoch) -> Option<SystemTime> {
        self.shard
            .lease_valid_until(&id.agent_id, epoch, self.config.skew_margin)
    }

    fn target_epoch(&self, id: &OwnedAgentId) -> Result<ShardEpoch, CreateStagedError> {
        let assignment = self.shard.current_assignment()?;
        let shard =
            golem_common::model::ShardId::from_agent_id(&id.agent_id, assignment.number_of_shards);
        Ok(assignment
            .epoch_of(&shard)
            .ok_or(WorkerExecutorError::ShardingNotReady)?)
    }

    /// The publication caller holds the target lifecycle guard through any claim cleanup.
    pub(crate) async fn check_target(
        &self,
        id: &OwnedAgentId,
    ) -> Result<(ShardEpoch, bool), CreateStagedError> {
        let epoch = self.target_epoch(id)?;
        let claim = self.claim(id, epoch).await?;
        let inserted = (claim.change == KeyEpochChange::Inserted).then_some(epoch);
        let refusal = match self.record(id).await {
            Ok(None) => return Ok((epoch, inserted.is_some())),
            Ok(Some(_)) => CreateStagedError::TargetSealed,
            Err(error) => CreateStagedError::Retryable(error.to_string()),
        };
        if let Some(epoch) = inserted {
            self.remove_claim(id, epoch).await?;
        }
        Err(refusal)
    }

    pub(crate) async fn record(
        &self,
        id: &OwnedAgentId,
    ) -> Result<Option<Box<SealRecord>>, OplogArchiveError> {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            if let Some(record) = self.record_in_mode(id, mode).await? {
                return Ok(Some(record));
            }
        }
        Ok(None)
    }

    pub(crate) async fn record_in_mode(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
    ) -> Result<Option<Box<SealRecord>>, OplogArchiveError> {
        if !self.enabled() {
            return Ok(None);
        }
        let records = list_records(self.blobs.as_ref(), id, mode, "read_record").await?;
        match valid_record(&records) {
            Some(head) if matches!(head.key.kind, SealRecordKind::Sealed { .. }) => {
                read_sealed_record(self.blobs.as_ref(), id, mode, head)
                    .await
                    .map(Some)
            }
            _ => Ok(None),
        }
    }

    fn pinned_fingerprint(
        identity: Option<AgentFingerprint>,
        observation: &AgentDataObservation,
    ) -> Result<Option<AgentFingerprint>, OplogArchiveError> {
        if identity.is_some() {
            return Ok(identity);
        }
        if let (Some(durable), Some(ephemeral)) =
            (observation.durable_marker, observation.ephemeral_marker)
            && durable.fingerprint != ephemeral.fingerprint
        {
            return Err(OplogArchiveError::Corruption(
                "Indexed seal markers disagree on the agent incarnation".into(),
            ));
        }
        Ok(observation
            .durable_marker
            .or(observation.ephemeral_marker)
            .map(|marker| marker.fingerprint))
    }

    async fn record_for_fingerprint(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        records: &[ListedSealRecord],
    ) -> Result<Option<Box<SealRecord>>, OplogArchiveError> {
        let Some(listed) = newest_seal_for_fingerprint(records, fingerprint) else {
            return Ok(None);
        };
        read_sealed_record(self.blobs.as_ref(), id, mode, listed)
            .await
            .map(Some)
    }

    async fn record_for_moved_data(
        &self,
        id: &OwnedAgentId,
        mode: Option<AgentMode>,
    ) -> Result<Option<Box<SealRecord>>, WorkerExecutorError> {
        self.read_with_authority(
            id,
            mode,
            |observations| async move {
                self.indexed
                    .last_id_observed(
                        "oplog_seal",
                        "moved_data",
                        "marker",
                        IndexedStorageNamespace::SealedPresent {
                            owned_agent_id: id.clone(),
                            agent_mode: mode.unwrap_or(AgentMode::Durable),
                        },
                        &id.storage_key(),
                        &observations,
                    )
                    .await
                    .map_err(|error| Self::indexed_error(id, error))?;
                let observation = observations
                    .first()
                    .ok_or_else(OplogReadAttempt::invalidated)?;
                if observation.durable_marker.is_none() && observation.ephemeral_marker.is_none() {
                    return Ok(None);
                }
                let identity = self.indexed_identity_observed(id, &observations).await?;
                let Some(fingerprint) =
                    Self::pinned_fingerprint(identity, &observation).map_err(|error| {
                        WorkerExecutorError::oplog_failed(id.agent_id, error.to_string())
                    })?
                else {
                    return Ok(None);
                };
                for candidate_mode in [AgentMode::Durable, AgentMode::Ephemeral]
                    .into_iter()
                    .filter(|candidate| mode.is_none_or(|mode| mode == *candidate))
                {
                    let records =
                        list_records(self.blobs.as_ref(), id, candidate_mode, "moved_data").await?;
                    if let Some(record) = self
                        .record_for_fingerprint(id, candidate_mode, fingerprint, &records)
                        .await?
                    {
                        return Ok(Some(record));
                    }
                }
                Ok(None)
            },
            |record| async move { Ok(Some(record)) },
            || Ok(None),
            WorkerExecutorError::from,
        )
        .await
    }

    pub async fn begin_read_attempt(
        &self,
        id: &OwnedAgentId,
        mode: Option<AgentMode>,
    ) -> Result<OplogReadAttempt, OplogArchiveError> {
        Ok(self.read_attempt(id, mode, false, ReadOwnership::ReadOnly))
    }

    pub async fn begin_creation_read_attempt(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        ownership: AcquisitionReadOwnership,
    ) -> Result<OplogReadAttempt, OplogArchiveError> {
        let ownership = match ownership {
            AcquisitionReadOwnership::Claimed(claim) => {
                ReadOwnership::Claimed(tokio::sync::Mutex::new(Some(claim)))
            }
            AcquisitionReadOwnership::Reusable(pin) => ReadOwnership::Reusable(pin),
        };
        Ok(self.read_attempt(id, Some(mode), true, ownership))
    }

    fn read_attempt(
        &self,
        id: &OwnedAgentId,
        mode: Option<AgentMode>,
        creation: bool,
        ownership: ReadOwnership,
    ) -> OplogReadAttempt {
        OplogReadAttempt {
            id: id.clone(),
            mode,
            observation: Arc::new(AgentObservationSink::new()),
            source: if self.enabled() {
                tokio::sync::OnceCell::new()
            } else {
                tokio::sync::OnceCell::new_with(Some(ReadSelection::Present(
                    PresentReadSelection::default(),
                )))
            },
            frozen_read_failed: Default::default(),
            creation,
            ownership,
            claim: Default::default(),
            blobs: self.blobs.clone(),
        }
    }

    pub async fn claim_for_acquisition(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        epoch: ShardEpoch,
    ) -> Result<crate::storage::indexed::EpochClaimToken, WorkerExecutorError> {
        let state = self.indexed_state(id, mode, &SealManifest::new())?;
        let key = id.storage_key();
        retry_storage_op_fenceable(&self.indexed_retry, "set_key_epoch", &key, || {
            self.indexed.claim_key_epoch(
                "oplog_seal",
                "set_key_epoch",
                state.fence_namespace(),
                &key,
                epoch,
            )
        })
        .await
        .map_err(|error| Self::indexed_error(id, error))
    }

    pub async fn validate_read_attempt(
        &self,
        id: &OwnedAgentId,
        attempt: &OplogReadAttempt,
    ) -> Result<bool, OplogArchiveError> {
        if !attempt.reusable_is_live() {
            return Ok(false);
        }
        if !self.enabled() {
            return Ok(true);
        }
        if !attempt.observation.is_stable() || attempt.source.get().is_none() {
            return Ok(false);
        }
        if attempt.frozen_read_failed() {
            return Ok(attempt.observation.first().as_ref() == Some(&self.observe(id).await?));
        }
        Ok(attempt.observation.first().is_some())
    }

    pub async fn moved_rejections_for_attempt(
        &self,
        id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        attempt: &OplogReadAttempt,
    ) -> Result<BTreeSet<OplogIndex>, WorkerExecutorError> {
        let Some(ReadSelection::Present(present)) = attempt.source.get() else {
            return Ok(attempt
                .record()
                .filter(|record| record.metadata.fingerprint == fingerprint)
                .map_or_else(BTreeSet::new, |record| {
                    record.rejected_periodic_snapshots.clone()
                }));
        };
        let moved = present
            .moved
            .get_or_try_init(|| async {
                let observation = attempt
                    .observation
                    .first()
                    .ok_or_else(OplogReadAttempt::invalidated)?;
                if observation.durable_marker.is_none() && observation.ephemeral_marker.is_none() {
                    return Ok(None);
                }
                let identity = match present.identity.get() {
                    Some(identity) => *identity,
                    None => {
                        self.indexed_identity_observed(id, &attempt.observation)
                            .await?
                    }
                };
                let pinned = Self::pinned_fingerprint(identity, &observation)?;
                let Some(pinned) = pinned else {
                    return Ok(None);
                };
                for mode in [AgentMode::Durable, AgentMode::Ephemeral]
                    .into_iter()
                    .filter(|mode| attempt.mode.is_none_or(|known| known == *mode))
                {
                    let records =
                        list_records(self.blobs.as_ref(), id, mode, "read_attempt").await?;
                    if let Some(record) = self
                        .record_for_fingerprint(id, mode, pinned, &records)
                        .await?
                    {
                        return Ok(Some(record));
                    }
                }
                Ok::<_, WorkerExecutorError>(None)
            })
            .await?;
        Ok(moved
            .as_deref()
            .filter(|record| record.metadata.fingerprint == fingerprint)
            .map_or_else(BTreeSet::new, |record| {
                record.rejected_periodic_snapshots.clone()
            }))
    }

    pub(crate) async fn state(
        &self,
        id: &OwnedAgentId,
    ) -> Result<AgentSealState, OplogArchiveError> {
        self.read_with_authority(
            id,
            None,
            |observation| async move {
                observation.observe(self.observe(id).await?);
                Ok(AgentSealState::Present)
            },
            |record| async move { Ok(AgentSealState::Sealed(record)) },
            || Ok(AgentSealState::Absent),
            std::convert::identity,
        )
        .await
    }

    pub async fn observe(
        &self,
        id: &OwnedAgentId,
    ) -> Result<AgentDataObservation, OplogArchiveError> {
        self.indexed
            .observe_agent("oplog_seal", "observe", id)
            .await
            .map_err(|error| OplogArchiveError::of_indexed(&error, error.to_string()))
    }

    /// Validates a whole resident read against release and same-epoch restoration. An absent
    /// observation also brackets record selection; a record never overrides present indexed data.
    pub(crate) async fn read_with_authority<T, E, R, RF, S, SF, A>(
        &self,
        id: &OwnedAgentId,
        mode: Option<AgentMode>,
        mut present: R,
        mut sealed: S,
        mut absent: A,
        map_error: impl Fn(OplogArchiveError) -> E + Send,
    ) -> Result<T, E>
    where
        T: Send,
        E: Send,
        R: FnMut(Arc<AgentObservationSink>) -> RF + Send,
        RF: std::future::Future<Output = Result<T, E>> + Send,
        S: FnMut(Box<SealRecord>) -> SF + Send,
        SF: std::future::Future<Output = Result<T, E>> + Send,
        A: FnMut() -> Result<T, E> + Send,
    {
        if !self.enabled() {
            return present(Arc::new(AgentObservationSink::new())).await;
        }
        for _ in 0..self.indexed_retry.max_attempts.max(1) {
            let attempt = self.read_attempt(id, mode, false, ReadOwnership::ReadOnly);
            let result = present(attempt.observation.clone()).await;
            if attempt.observation.first().is_none() {
                return result;
            }
            let record = match attempt.select_after_read(Some(self), false).await {
                Ok(ReadSelection::Present(_)) => return result,
                Ok(ReadSelection::Absent) => return absent(),
                Ok(ReadSelection::Sealed(record)) => record,
                Err(AuthoritySelectionError::Changed(_)) => continue,
                Err(AuthoritySelectionError::Storage(error)) => return Err(map_error(error)),
            };
            let nonce = record.writer_nonce;
            let result = sealed(record).await;
            if result.is_err()
                && !attempt
                    .confirm_frozen_record(self, nonce)
                    .await
                    .map_err(&map_error)?
            {
                continue;
            }
            return result;
        }
        Err(map_error(OplogArchiveError::Unavailable(format!(
            "Oplog authority changed repeatedly while reading {id}"
        ))))
    }

    pub(crate) async fn pending_promise(
        &self,
        environment_id: EnvironmentId,
        promise_id: &PromiseId,
    ) -> Result<bool, WorkerExecutorError> {
        if !self.enabled() {
            return Ok(false);
        }
        Ok(self
            .record_for_moved_data(
                &OwnedAgentId::new(environment_id, &promise_id.agent_id),
                Some(AgentMode::Ephemeral),
            )
            .await?
            .is_some_and(|record| {
                record.metadata.agent_mode == AgentMode::Ephemeral
                    && record.metadata.fingerprint == promise_id.fingerprint
                    && record.pending_promises.contains(&promise_id.oplog_idx)
            }))
    }

    pub(crate) async fn completed_promise(
        &self,
        environment_id: EnvironmentId,
        promise_id: &PromiseId,
    ) -> Result<Option<Vec<u8>>, WorkerExecutorError> {
        if !self.enabled() {
            return Ok(None);
        }
        let id = OwnedAgentId::new(environment_id, &promise_id.agent_id);
        let record = self.record_for_moved_data(&id, None).await?;
        Ok(record
            .filter(|record| record.metadata.fingerprint == promise_id.fingerprint)
            .and_then(|record| {
                record
                    .completed_promises
                    .get(&promise_id.oplog_idx)
                    .cloned()
            }))
    }

    pub(crate) async fn read_initial(
        &self,
        id: &OwnedAgentId,
        record: &SealRecord,
    ) -> Result<golem_common::model::oplog::OplogEntry, WorkerExecutorError> {
        super::super::sealed_reader::read_sealed(
            self.blobs.as_ref(),
            id,
            record,
            OplogIndex::INITIAL,
            1,
        )
        .await
        .map_err(OplogArchiveError::from)?
        .remove(&OplogIndex::INITIAL)
        .ok_or_else(|| WorkerExecutorError::runtime("Sealed oplog has no initial entry"))
    }

    pub(crate) async fn rejected_snapshots(
        &self,
        id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> Result<BTreeSet<OplogIndex>, WorkerExecutorError> {
        if !self.enabled() {
            return Ok(BTreeSet::new());
        }
        Ok(self
            .record_for_moved_data(id, None)
            .await?
            .filter(|record| record.metadata.fingerprint == fingerprint)
            .map_or_else(BTreeSet::new, |record| record.rejected_periodic_snapshots))
    }

    fn indexed_state(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        manifest: &SealManifest,
    ) -> Result<AgentIndexedState, WorkerExecutorError> {
        let manifests = manifest
            .iter()
            .map(|(level, entries)| {
                let rows = entries
                    .iter()
                    .map(|(index, entry)| {
                        Ok((
                            index.as_u64(),
                            Bytes::from(serialize(entry).map_err(WorkerExecutorError::runtime)?),
                        ))
                    })
                    .collect::<Result<Vec<_>, WorkerExecutorError>>()?;
                Ok((*level, Arc::from(rows)))
            })
            .collect::<Result<_, WorkerExecutorError>>()?;
        Ok(AgentIndexedState {
            owned_agent_id: id.clone(),
            agent_mode: mode,
            compressed_layers: self.config.indexed_storage_layers.saturating_sub(1),
            manifests,
        })
    }

    fn presence_namespaces(&self, id: &OwnedAgentId) -> Vec<IndexedStorageNamespace> {
        [AgentMode::Durable, AgentMode::Ephemeral]
            .into_iter()
            .flat_map(|mode| {
                let manifests = (0..self.config.blob_storage_layers)
                    .map(|level| (level, Arc::from([])))
                    .collect();
                let state = AgentIndexedState {
                    owned_agent_id: id.clone(),
                    agent_mode: mode,
                    compressed_layers: self.config.indexed_storage_layers.saturating_sub(1),
                    manifests,
                };
                let mut namespaces = state.epoch_namespaces();
                namespaces.push(state.marker_namespace());
                namespaces
            })
            .collect()
    }

    fn indexed_error(id: &OwnedAgentId, error: IndexedStorageError) -> WorkerExecutorError {
        match error {
            error @ IndexedStorageError::Fenced { .. } => {
                OplogError::Fenced(OplogFence::refused(id.agent_id, error)).into()
            }
            error => OplogArchiveError::of_indexed(&error, error.to_string()).into(),
        }
    }

    /// The claim and presence answer share the backend transaction. A release that wins first
    /// therefore sends this open to unseal instead of letting it recreate an empty primary.
    pub(crate) async fn claim(
        &self,
        id: &OwnedAgentId,
        epoch: ShardEpoch,
    ) -> Result<KeyEpochClaim, WorkerExecutorError> {
        let namespaces = self.presence_namespaces(id);
        let key = id.storage_key();
        retry_storage_op_fenceable(&self.indexed_retry, "seal_claim", &key, || {
            self.indexed.set_key_epoch(
                "oplog_seal",
                "claim",
                IndexedStorageNamespace::OpLog {
                    owned_agent_id: id.clone(),
                    agent_mode: AgentMode::Durable,
                },
                &key,
                epoch,
                crate::storage::indexed::KeyEpochScope::Namespaces(&namespaces),
                false,
            )
        })
        .await
        .map_err(|error| Self::indexed_error(id, error))
    }

    pub async fn remove_inserted_claim(
        &self,
        id: &OwnedAgentId,
        claim: crate::storage::indexed::ReconciledEpochClaim,
    ) -> Result<(), WorkerExecutorError> {
        if !claim.inserted() {
            return Ok(());
        }
        retry_storage_op_fenceable(
            &self.indexed_retry,
            "seal_remove_claim",
            claim.key(),
            || {
                self.indexed.remove_key_epoch_if_empty(
                    "oplog_seal",
                    "remove_claim",
                    claim.namespace().clone(),
                    claim.key(),
                    claim.epoch(),
                )
            },
        )
        .await
        .map_err(|error| Self::indexed_error(id, error))?;
        Ok(())
    }

    pub(crate) async fn remove_claim(
        &self,
        id: &OwnedAgentId,
        epoch: ShardEpoch,
    ) -> Result<(), WorkerExecutorError> {
        let key = id.storage_key();
        retry_storage_op_fenceable(&self.indexed_retry, "seal_remove_claim", &key, || {
            self.indexed.remove_key_epoch_if_empty(
                "oplog_seal",
                "remove_claim",
                IndexedStorageNamespace::OpLog {
                    owned_agent_id: id.clone(),
                    agent_mode: AgentMode::Durable,
                },
                &key,
                epoch,
            )
        })
        .await
        .map_err(|error| Self::indexed_error(id, error))?;
        Ok(())
    }

    pub async fn unseal_record(
        &self,
        id: &OwnedAgentId,
        epoch: ShardEpoch,
        record: &SealRecord,
        purpose: OplogOpenPurpose,
    ) -> Result<(), WorkerExecutorError> {
        if record.metadata.agent_mode != AgentMode::Durable && purpose != OplogOpenPurpose::Delete {
            return Err(WorkerExecutorError::invalid_request(
                "An ephemeral agent cannot unseal",
            ));
        }
        let claim = self
            .claim_for_acquisition(id, record.metadata.agent_mode, epoch)
            .await?;
        let observation = AgentObservationSink::new();
        let (_, claim) = claim
            .exists_observed(&self.indexed.with("oplog_seal", "unseal"), &observation)
            .await
            .map_err(|error| Self::indexed_error(id, error))?;
        let result = async {
            let current = self.record_in_mode(id, record.metadata.agent_mode).await?;
            if current.as_deref() != Some(record) {
                return Err(OplogReadAttempt::invalidated());
            }
            self.restore_record(id, epoch, record, purpose).await
        }
        .await;
        if result.is_err() {
            self.remove_inserted_claim(id, claim).await?;
        }
        result
    }

    pub async fn restore_record(
        &self,
        id: &OwnedAgentId,
        epoch: ShardEpoch,
        record: &SealRecord,
        purpose: OplogOpenPurpose,
    ) -> Result<(), WorkerExecutorError> {
        if record.metadata.agent_mode != AgentMode::Durable && purpose != OplogOpenPurpose::Delete {
            return Err(WorkerExecutorError::invalid_request(
                "An ephemeral agent cannot unseal",
            ));
        }
        let deadline = self
            .deadline(id, epoch)
            .ok_or(WorkerExecutorError::ShardingNotReady)?;
        let scheduler =
            self.scheduler
                .upgrade()
                .ok_or_else(|| WorkerExecutorError::OplogUnavailable {
                    details: "Scheduler unavailable while restoring a sealed oplog".into(),
                })?;
        scheduler
            .schedule(
                jiff::Timestamp::now() + self.config.archive_interval,
                ScheduledAction::ArchiveOplog {
                    account_id: record.metadata.created_by,
                    owned_agent_id: id.clone(),
                    agent_mode: record.metadata.agent_mode,
                    last_oplog_index: record.metadata.last_known_status.oplog_idx,
                    next_after: self.config.archive_interval,
                },
            )
            .await;
        let state = self.indexed_state(id, record.metadata.agent_mode, &record.manifest)?;
        match retry_storage_op_fenceable(&self.indexed_retry, "unseal", &id.storage_key(), || {
            self.indexed.unseal_agent(
                "oplog_seal",
                "unseal",
                &state,
                epoch,
                record.writer_epoch,
                deadline,
                record.metadata.fingerprint,
            )
        })
        .await
        .map_err(|error| Self::indexed_error(id, error))?
        {
            UnsealAgentResult::Unsealed | UnsealAgentResult::AlreadyPresent => Ok(()),
            UnsealAgentResult::Expired => Err(WorkerExecutorError::ShardingNotReady),
        }
    }

    async fn snapshot_manifest(
        &self,
        metadata: &AgentMetadata,
    ) -> Result<Option<(SealManifest, AgentIndexedState)>, WorkerExecutorError> {
        let id = metadata.owned_agent_id();
        let mut manifest = SealManifest::new();
        for level in 0..self.config.blob_storage_layers {
            let rows = self
                .indexed
                .with_entity("oplog_seal", "snapshot_manifest", "manifest")
                .read_raw(
                    IndexedStorageNamespace::BlobOplogManifest {
                        owned_agent_id: id.clone(),
                        agent_mode: metadata.agent_mode,
                        level,
                    },
                    &id.storage_key(),
                    0,
                    MAX_INDEXED_ID,
                )
                .await
                .map_err(|error| Self::indexed_error(&id, error))?;
            let rows = rows
                .into_iter()
                .map(|(index, bytes)| {
                    Ok((
                        OplogIndex::from_u64(index),
                        decode(&bytes)
                            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?,
                    ))
                })
                .collect::<Result<_, WorkerExecutorError>>()?;
            manifest.insert(level, rows);
        }
        let state = self.indexed_state(&id, metadata.agent_mode, &manifest)?;
        for namespace in std::iter::once(state.primary_namespace()).chain(
            (1..=state.compressed_layers).map(|level| IndexedStorageNamespace::CompressedOpLog {
                owned_agent_id: id.clone(),
                agent_mode: metadata.agent_mode,
                level,
            }),
        ) {
            if self
                .indexed
                .with("oplog_seal", "check_empty")
                .length(namespace, &id.storage_key())
                .await
                .map_err(|error| Self::indexed_error(&id, error))?
                != 0
            {
                return Ok(None);
            }
        }
        Ok(Some((manifest, state)))
    }

    pub(crate) async fn prepare(
        &self,
        metadata: AgentMetadata,
        epoch: ShardEpoch,
    ) -> Result<Option<PendingSeal>, WorkerExecutorError> {
        if !self.can_seal_mode(metadata.agent_mode) {
            return Ok(None);
        }
        let id = metadata.owned_agent_id();
        let Some(deadline) = self.deadline(&id, epoch) else {
            return Ok(None);
        };
        let valid_until_ms = u64::try_from(
            deadline
                .duration_since(UNIX_EPOCH)
                .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
                .as_millis(),
        )
        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
        let Some((manifest, state)) = self.snapshot_manifest(&metadata).await? else {
            return Ok(None);
        };
        let identity = self.indexed_identity(&id).await?;
        let observation = self.observe(&id).await?;
        let pinned = Self::pinned_fingerprint(identity, &observation)
            .map_err(|error| WorkerExecutorError::oplog_failed(id.agent_id, error.to_string()))?;
        if pinned.is_some_and(|fingerprint| fingerprint != metadata.fingerprint) {
            return Err(WorkerExecutorError::oplog_failed(
                id.agent_id,
                "Retired worker fingerprint differs from indexed authority",
            ));
        }
        let records =
            list_records(self.blobs.as_ref(), &id, metadata.agent_mode, "prepare").await?;
        let previous = match pinned {
            Some(fingerprint) => {
                self.record_for_fingerprint(&id, metadata.agent_mode, fingerprint, &records)
                    .await?
            }
            None => None,
        };
        let superseded_marker = match metadata.agent_mode {
            AgentMode::Durable => observation.durable_marker,
            AgentMode::Ephemeral => observation.ephemeral_marker,
        }
        .filter(|marker| identity.is_some_and(|fingerprint| fingerprint != marker.fingerprint));
        let completed_promises = previous
            .as_ref()
            .map_or_else(BTreeMap::new, |record| record.completed_promises.clone());
        let mut record = SealRecord {
            writer_nonce: Uuid::new_v4(),
            writer_epoch: epoch,
            metadata,
            manifest,
            completed_promises,
            pending_promises: previous
                .as_ref()
                .map_or_else(BTreeSet::new, |record| record.pending_promises.clone()),
            rejected_periodic_snapshots: previous
                .map_or_else(BTreeSet::new, |record| record.rejected_periodic_snapshots),
        };
        let fields = self
            .kv
            .with_entity("oplog_seal", "snapshot_promises", "promise")
            .get_all_raw(promise_namespace_of(&id, record.metadata.fingerprint))
            .await
            .map_err(WorkerExecutorError::runtime)?;
        Self::merge_moved_promises(&mut record, &fields)?;
        let rejected_snapshot_copy = self
            .kv
            .with_entity("oplog_seal", "snapshot_rejections", "rejected_snapshots")
            .get_raw(
                KeyValueStorageNamespace::AgentRejectedPeriodicSnapshots {
                    owned_agent_id: id.clone(),
                },
                &record.metadata.fingerprint.0.to_string(),
            )
            .await
            .map_err(WorkerExecutorError::runtime)?;
        Self::merge_moved_rejections(&mut record, rejected_snapshot_copy.as_deref())?;
        let Some((key, listed_records)) = self
            .publish_record(&record, records, deadline, valid_until_ms)
            .await?
        else {
            return Ok(None);
        };
        self.mark(&state, &record, superseded_marker).await?;
        Ok(Some(PendingSeal {
            record,
            state,
            key,
            listed_records,
            rejected_snapshot_copy,
        }))
    }

    fn merge_moved_promises(
        record: &mut SealRecord,
        fields: &[(String, Bytes)],
    ) -> Result<(), WorkerExecutorError> {
        let keys: BTreeSet<_> = fields.iter().map(|(key, _)| key.as_str()).collect();
        for (key, bytes) in fields {
            let Some(base) = key.strip_suffix(":completed") else {
                continue;
            };
            let Some(index) = promise_index_from_key(base) else {
                continue;
            };
            if !keys.contains(base) && !record.pending_promises.contains(&index) {
                continue;
            }
            if let RedisPromiseState::Complete(payload) =
                decode(bytes).map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
            {
                record.completed_promises.entry(index).or_insert(payload);
            }
        }
        if record.metadata.agent_mode == AgentMode::Ephemeral {
            for (key, _) in fields {
                if key.ends_with(":completed") {
                    continue;
                }
                if let Some(index) = promise_index_from_key(key) {
                    if !record.completed_promises.contains_key(&index) {
                        record.pending_promises.insert(index);
                    }
                }
            }
            record
                .pending_promises
                .retain(|index| !record.completed_promises.contains_key(index));
        }
        Ok(())
    }

    fn merge_moved_rejections(
        record: &mut SealRecord,
        rejected_snapshot_copy: Option<&[u8]>,
    ) -> Result<(), WorkerExecutorError> {
        let rejected = rejected_snapshot_copy
            .map(deserialize::<Vec<OplogIndex>>)
            .transpose()
            .map_err(WorkerExecutorError::runtime)?;
        record
            .rejected_periodic_snapshots
            .extend(rejected.into_iter().flatten());
        record.rejected_periodic_snapshots = kept_rejections(
            &record.metadata.last_known_status,
            record.rejected_periodic_snapshots.iter().copied(),
        );
        Ok(())
    }

    async fn publish_record(
        &self,
        record: &SealRecord,
        mut records: Vec<ListedSealRecord>,
        deadline: SystemTime,
        valid_until_ms: u64,
    ) -> Result<Option<(SealRecordKey, Vec<ListedSealRecord>)>, WorkerExecutorError> {
        let id = record.metadata.owned_agent_id();
        let epoch = record.writer_epoch;
        let mut seq = next_sequence(
            records
                .iter()
                .filter(|record| record.key.epoch == epoch)
                .map(|record| record.key.seq),
        )
        .ok_or_else(|| WorkerExecutorError::runtime("Seal sequence exhausted"))?;
        // A competing writer can only add a finite prefix under this lease. Every collision
        // consumes a sequence; an expired lease stops retries rather than extending the deadline.
        loop {
            if SystemTime::now() >= deadline {
                return Ok(None);
            }
            let key = SealRecordKey {
                agent_id: id.agent_id,
                epoch,
                seq,
                kind: SealRecordKind::Sealed { valid_until_ms },
                fingerprint: record.metadata.fingerprint,
            };
            let bytes = serialize(record).map_err(WorkerExecutorError::runtime)?;
            let outcome = self
                .blobs
                .with("oplog_seal", "write_record")
                .put_raw_if_absent_once(
                    seal_namespace(&id, record.metadata.agent_mode),
                    &key.path(),
                    &bytes,
                    self.config.seal_put_timeout,
                )
                .await
                .map_err(|error| OplogArchiveError::of_blob(&error, error.to_string()))?;
            records = list_records(
                self.blobs.as_ref(),
                &id,
                record.metadata.agent_mode,
                "verify_record",
            )
            .await?;
            let Some(listed) = records.iter().find(|listed| listed.key == key) else {
                return Err(WorkerExecutorError::runtime(
                    "Written seal record is not listed",
                ));
            };
            if !listed.admissible() {
                return Ok(None);
            }
            if outcome == PutIfAbsent::AlreadyExists {
                let stored = read_sealed_record(
                    self.blobs.as_ref(),
                    &id,
                    record.metadata.agent_mode,
                    listed,
                )
                .await?;
                if stored.writer_nonce != record.writer_nonce {
                    seq = next_sequence(
                        records
                            .iter()
                            .filter(|record| record.key.epoch == epoch)
                            .map(|record| record.key.seq)
                            .chain(std::iter::once(seq)),
                    )
                    .ok_or_else(|| WorkerExecutorError::runtime("Seal sequence exhausted"))?;
                    continue;
                }
            }
            return Ok(Some((key, records)));
        }
    }

    async fn mark(
        &self,
        state: &AgentIndexedState,
        record: &SealRecord,
        superseded_marker: Option<crate::storage::indexed::SealMarker>,
    ) -> Result<(), WorkerExecutorError> {
        let id = &state.owned_agent_id;
        retry_storage_op_fenceable(
            &self.indexed_retry,
            "mark_sealed",
            &id.storage_key(),
            || {
                self.indexed.mark_sealed(
                    "oplog_seal",
                    "mark",
                    state,
                    record.writer_epoch,
                    record.metadata.fingerprint,
                    superseded_marker,
                )
            },
        )
        .await
        .map_err(|error| Self::indexed_error(id, error))
    }

    pub(crate) async fn remove_moved_copies(
        &self,
        pending: &PendingSeal,
    ) -> Result<(), WorkerExecutorError> {
        let record = &pending.record;
        let id = record.metadata.owned_agent_id();
        let namespace = promise_namespace_of(&id, record.metadata.fingerprint);
        for index in record
            .completed_promises
            .keys()
            .chain(record.pending_promises.iter())
        {
            let key = PromiseId {
                agent_id: id.agent_id,
                fingerprint: record.metadata.fingerprint,
                oplog_idx: *index,
            }
            .storage_key(id.environment_id());
            self.kv
                .with("oplog_seal", "remove_promise")
                .del(namespace.clone(), &key)
                .await
                .map_err(WorkerExecutorError::runtime)?;
            if record.completed_promises.contains_key(index) {
                self.kv
                    .with("oplog_seal", "remove_promise_result")
                    .del(namespace.clone(), &format!("{key}:completed"))
                    .await
                    .map_err(WorkerExecutorError::runtime)?;
            }
        }
        let fields = self
            .kv
            .with_entity("oplog_seal", "find_orphan_promises", "promise")
            .get_all_raw(namespace.clone())
            .await
            .map_err(WorkerExecutorError::runtime)?;
        let keys: BTreeSet<_> = fields.iter().map(|(key, _)| key.as_str()).collect();
        for (key, _) in &fields {
            if let Some(base) = key.strip_suffix(":completed")
                && !keys.contains(base)
                && !promise_index_from_key(base)
                    .is_some_and(|index| record.pending_promises.contains(&index))
            {
                self.kv
                    .with("oplog_seal", "remove_orphan_promise")
                    .del(namespace.clone(), key)
                    .await
                    .map_err(WorkerExecutorError::runtime)?;
            }
        }
        if let Some(expected) = &pending.rejected_snapshot_copy {
            let field = record.metadata.fingerprint.0.to_string();
            // A newer owner may have persisted additional rejections since this snapshot.
            // Only the exact copy now held by the immutable record can be removed.
            self.kv
                .with_entity("oplog_seal", "remove_rejections", "rejected_snapshots")
                .compare_and_set_many_raw(
                    KeyValueStorageNamespace::AgentRejectedPeriodicSnapshots { owned_agent_id: id },
                    &field,
                    Some(expected),
                    &[&field],
                    &[],
                )
                .await
                .map_err(WorkerExecutorError::runtime)?;
        }
        Ok(())
    }

    pub(crate) async fn release(&self, pending: &PendingSeal) -> Result<bool, WorkerExecutorError> {
        let id = pending.record.metadata.owned_agent_id();
        let released = retry_storage_op_fenceable(
            &self.indexed_retry,
            "release_agent",
            &id.storage_key(),
            || {
                self.indexed.release_agent(
                    "oplog_seal",
                    "release",
                    &pending.state,
                    pending.record.writer_epoch,
                )
            },
        )
        .await
        .map_err(|error| Self::indexed_error(&id, error))?
            == ReleaseAgentResult::Released;
        if released {
            for old in pending.listed_records.iter().filter(|listed| {
                matches!(listed.key.kind, SealRecordKind::Sealed { .. }) && listed.key < pending.key
            }) {
                if let Err(error) = self
                    .blobs
                    .with("oplog_seal", "remove_old_record")
                    .delete(
                        seal_namespace(&id, pending.record.metadata.agent_mode),
                        &old.entry.path,
                    )
                    .await
                {
                    warn!(agent_id = %id, %error, "Failed to remove an older seal record");
                }
            }
        }
        Ok(released)
    }
}

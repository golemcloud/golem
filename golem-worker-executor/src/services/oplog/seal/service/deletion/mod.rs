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
use crate::services::oplog::{
    BlobOplogArchiveService, CompressedOplogArchiveService, OplogArchiveService,
};
use crate::storage::indexed::{DeleteFence, KeyEpochScope};
use golem_common::model::oplog::OplogEntry;
use golem_service_base::storage::blob::BlobStorageNamespace;
use std::time::Duration;

fn maintenance(error: impl std::fmt::Display) -> OplogError {
    OplogError::Maintenance(error.to_string())
}

impl SealService {
    fn gc_delay(&self) -> Duration {
        self.config.shard_lease_max_ttl
            + self.config.seal_put_timeout
            + self.config.server_commit_bound
            + self.config.skew_margin * 2
    }

    async fn schedule_collection(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        time: SystemTime,
    ) -> Result<(), OplogError> {
        let scheduler = self
            .scheduler
            .upgrade()
            .ok_or_else(|| maintenance("Scheduler unavailable"))?;
        scheduler
            .schedule(
                jiff::Timestamp::try_from(time).map_err(maintenance)?,
                ScheduledAction::CollectTombstone {
                    owned_agent_id: id.clone(),
                    agent_mode: mode,
                },
            )
            .await;
        Ok(())
    }

    async fn deletion_records(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        epoch: ShardEpoch,
    ) -> Result<Vec<ListedSealRecord>, OplogError> {
        let records = list_records(self.blobs.as_ref(), id, mode, "deletion")
            .await
            .map_err(maintenance)?;
        if let Some(actual) = records.iter().map(|record| record.key.epoch).max()
            && actual > epoch
        {
            return Err(OplogError::Fenced(OplogFence {
                agent_id: id.agent_id,
                expected_epoch: epoch,
                actual_epoch: Some(actual),
            }));
        }
        Ok(records)
    }

    /// Runs before deletion's early ownership assertion, which can itself write an epoch row.
    pub async fn check_deletion_epoch(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        epoch: ShardEpoch,
    ) -> Result<(), OplogError> {
        if self.enabled() && self.deletion_presence(id, mode).await?.1 {
            self.deletion_records(id, mode, epoch).await?;
        }
        Ok(())
    }

    /// Ordinary indexed-only agents do not need blob authority or collection work.
    async fn deletion_presence(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
    ) -> Result<(bool, bool), OplogError> {
        let observation = self.observe(id).await.map_err(maintenance)?;
        if !observation.has_data {
            return Ok((false, true));
        }
        if observation.durable_marker.is_some() || observation.ephemeral_marker.is_some() {
            return Ok((true, true));
        }
        let state = self
            .indexed_state(id, mode, &SealManifest::new())
            .map_err(maintenance)?;
        for level in 0..self.config.blob_storage_layers {
            if self
                .indexed
                .exists(
                    "oplog_seal",
                    "deletion_presence",
                    state.manifest_namespace(level),
                    &id.storage_key(),
                )
                .await
                .map_err(maintenance)?
            {
                return Ok((true, true));
            }
        }
        Ok((true, false))
    }

    /// Returns whether deletion finished or requires the ordinary indexed deletion path.
    pub async fn delete_with_tombstone(
        &self,
        lifecycle: &mut OplogLifecycleGuard,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
        expected_epoch: Option<ShardEpoch>,
    ) -> Result<DeletionOutcome, OplogError> {
        lifecycle.assert_agent(&id.agent_id);
        if !self.indexed.supports_release() {
            return Ok(DeletionOutcome::DeleteIndexed {
                epoch: expected_epoch,
            });
        }
        let state = self
            .indexed_state(id, mode, &SealManifest::new())
            .map_err(maintenance)?;
        let (present, needs_tombstone) = if self.enabled() {
            self.deletion_presence(id, mode).await?
        } else {
            (true, false)
        };
        if !needs_tombstone {
            let expected_epoch = if mode == AgentMode::Ephemeral && expected_epoch.is_none() {
                let epoch = self.target_epoch(id).map_err(maintenance)?;
                self.indexed
                    .set_key_epoch(
                        "oplog_seal",
                        "delete_claim",
                        state.fence_namespace(),
                        &id.storage_key(),
                        epoch,
                        KeyEpochScope::Agent,
                        false,
                    )
                    .await
                    .map_err(|error| match error {
                        error @ IndexedStorageError::Fenced { .. } => {
                            OplogError::Fenced(OplogFence::refused(id.agent_id, error))
                        }
                        error => maintenance(error),
                    })?;
                Some(epoch)
            } else {
                expected_epoch
            };
            self.indexed
                .delete_agent(
                    "oplog_seal",
                    "delete_agent",
                    &state,
                    expected_epoch.map_or(DeleteFence::Unfenced, DeleteFence::Assert),
                )
                .await
                .map_err(|error| match error {
                    error @ IndexedStorageError::Fenced { .. } => {
                        OplogError::Fenced(OplogFence::refused(id.agent_id, error))
                    }
                    error => maintenance(error),
                })?;
            self.delete_incarnation_chunks(id, mode, fingerprint)
                .await?;
            return Ok(DeletionOutcome::Completed);
        }
        let epoch = match expected_epoch {
            Some(epoch) => epoch,
            None => self.target_epoch(id).map_err(maintenance)?,
        };
        let mut records = self.deletion_records(id, mode, epoch).await?;
        let key = id.storage_key();
        if !present
            && !records.is_empty()
            && valid_record(&records).is_none_or(|head| head.key.fingerprint != fingerprint)
        {
            return Ok(DeletionOutcome::Completed);
        }
        let deadline = self
            .deadline(id, epoch)
            .ok_or_else(|| OplogError::Unavailable("Deletion lease expired".into()))?;
        let valid_until_ms = u64::try_from(
            deadline
                .duration_since(UNIX_EPOCH)
                .map_err(maintenance)?
                .as_millis(),
        )
        .map_err(maintenance)?;
        self.schedule_collection(
            id,
            mode,
            UNIX_EPOCH
                + Duration::from_millis(valid_until_ms)
                + self.config.server_commit_bound
                + self.config.skew_margin * 2,
        )
        .await?;
        if !present || expected_epoch.is_none() {
            self.indexed
                .set_key_epoch(
                    "oplog_seal",
                    "delete_claim",
                    state.fence_namespace(),
                    &key,
                    epoch,
                    KeyEpochScope::Agent,
                    false,
                )
                .await
                .map_err(|error| match error {
                    error @ IndexedStorageError::Fenced { .. } => {
                        OplogError::Fenced(OplogFence::refused(id.agent_id, error))
                    }
                    error => maintenance(error),
                })?;
        }
        let body = DeletionRecord {
            writer_nonce: Uuid::new_v4(),
            writer_epoch: epoch,
            fingerprint,
        };
        let tombstone = loop {
            if SystemTime::now() >= deadline {
                return Err(OplogError::Unavailable(
                    "Deletion lease expired before tombstone publication".into(),
                ));
            }
            let seq = next_sequence(records.iter().map(|record| record.key.seq))
                .ok_or_else(|| maintenance("Deletion sequence exhausted"))?;
            let tombstone = SealRecordKey {
                agent_id: id.agent_id,
                epoch,
                seq,
                kind: SealRecordKind::Deleted { valid_until_ms },
                fingerprint,
            };
            let bytes = serialize(&body).map_err(maintenance)?;
            let outcome = self
                .blobs
                .with("oplog_seal", "write_tombstone")
                .put_raw_if_absent_once(
                    seal_namespace(id, mode),
                    &tombstone.path(),
                    &bytes,
                    self.config.seal_put_timeout,
                )
                .await
                .map_err(|error| {
                    OplogError::Unavailable(format!("Tombstone PUT outcome unavailable: {error}"))
                })?;
            records = self.deletion_records(id, mode, epoch).await?;
            let listed = records
                .iter()
                .find(|record| record.key == tombstone)
                .ok_or_else(|| OplogError::Unavailable("Written tombstone is not listed".into()))?;
            if !listed.admissible() {
                self.blobs
                    .with("oplog_seal", "invalid_tombstone")
                    .delete(seal_namespace(id, mode), &listed.entry.path)
                    .await
                    .map_err(|error| {
                        OplogError::Unavailable(format!(
                            "Tombstone committed after its lease deadline; cleanup failed: {error}"
                        ))
                    })?;
                return Err(OplogError::Unavailable(
                    "Tombstone committed after its lease deadline".into(),
                ));
            }
            if outcome == PutIfAbsent::Written
                || read_deletion_record(self.blobs.as_ref(), id, mode, listed)
                    .await
                    .map_err(maintenance)?
                    .writer_nonce
                    == body.writer_nonce
            {
                let timestamp: prost_types::Timestamp = listed.entry.last_modified_at.into();
                let modified = UNIX_EPOCH
                    + Duration::from_secs(u64::try_from(timestamp.seconds).map_err(maintenance)?)
                    + Duration::from_nanos(u64::try_from(timestamp.nanos).map_err(maintenance)?);
                self.schedule_collection(id, mode, modified + self.gc_delay())
                    .await?;
                break tombstone;
            }
        };

        self.indexed
            .delete_agent(
                "oplog_seal",
                "delete_fenced",
                &state,
                DeleteFence::RetainFence(epoch),
            )
            .await
            .map_err(|error| match error {
                error @ IndexedStorageError::Fenced { .. } => {
                    OplogError::Fenced(OplogFence::refused(id.agent_id, error))
                }
                error => maintenance(error),
            })?;
        crate::services::worker::cache::remove_cached_status(self.kv.as_ref(), id, fingerprint)
            .await
            .map_err(maintenance)?;
        crate::services::stream_session_index::StreamSessionIndexService::clear_stored(
            self.kv.as_ref(),
            id,
            fingerprint,
        )
        .await
        .map_err(maintenance)?;
        self.delete_incarnation_chunks(id, mode, fingerprint)
            .await?;
        for record in records.iter().filter(|record| {
            matches!(record.key.kind, SealRecordKind::Sealed { .. })
                && record.key.position() < tombstone.position()
        }) {
            self.blobs
                .with("oplog_seal", "delete_old_record")
                .delete(seal_namespace(id, mode), &record.entry.path)
                .await
                .map_err(maintenance)?;
        }
        Ok(DeletionOutcome::Completed)
    }

    async fn delete_incarnation_chunks(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        fingerprint: AgentFingerprint,
    ) -> Result<(), OplogError> {
        let path = Path::new("chunks")
            .join(agent_path_segment(&id.agent_id))
            .join(fingerprint.to_string());
        for level in 0..self.config.blob_storage_layers {
            self.blobs
                .with("oplog_seal", "delete_incarnation_chunks")
                .delete_dir(
                    BlobStorageNamespace::CompressedOplog {
                        environment_id: id.environment_id(),
                        type_tag: id.agent_id.type_tag(),
                        agent_mode: mode,
                        level,
                    },
                    &path,
                )
                .await
                .map_err(maintenance)?;
        }
        Ok(())
    }

    /// Reads only indexed authority, including its blob manifests, never a seal snapshot.
    pub async fn indexed_identity(
        &self,
        id: &OwnedAgentId,
    ) -> Result<Option<AgentFingerprint>, OplogError> {
        self.indexed_identity_observed(id, &AgentObservationSink::new())
            .await
    }

    pub async fn indexed_identity_observed(
        &self,
        id: &OwnedAgentId,
        observation: &AgentObservationSink,
    ) -> Result<Option<AgentFingerprint>, OplogError> {
        for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
            let mut entry = self
                .indexed
                .read_observed(
                    "oplog_seal",
                    "identity",
                    "entry",
                    IndexedStorageNamespace::OpLog {
                        owned_agent_id: id.clone(),
                        agent_mode: mode,
                    },
                    &id.storage_key(),
                    1,
                    1,
                    observation,
                )
                .await
                .map_err(maintenance)?
                .pop()
                .map(|(_, bytes)| deserialize::<OplogEntry>(&bytes))
                .transpose()
                .map_err(maintenance)?;
            for level in 1..self.config.indexed_storage_layers {
                if entry.is_some() {
                    break;
                }
                entry = CompressedOplogArchiveService::new(
                    self.indexed.clone(),
                    level,
                    self.indexed_retry.clone(),
                )
                .read_source_observed(id, mode, OplogIndex::INITIAL, 1, observation)
                .await
                .map_err(maintenance)?
                .remove(&OplogIndex::INITIAL);
            }
            for level in 0..self.config.blob_storage_layers {
                if entry.is_some() {
                    break;
                }
                entry = BlobOplogArchiveService::new(
                    self.blobs.clone(),
                    self.indexed.clone(),
                    level,
                    self.indexed_retry.clone(),
                )
                .read_source_observed(id, mode, OplogIndex::INITIAL, 1, observation)
                .await
                .map_err(maintenance)?
                .remove(&OplogIndex::INITIAL);
            }
            match entry {
                Some(OplogEntry::Create { parameters, .. }) if parameters.agent_mode == mode => {
                    return Ok(Some(AgentFingerprint(parameters.instance_id)));
                }
                _ => {}
            }
        }
        Ok(None)
    }

    pub async fn collect_tombstone(
        &self,
        lifecycle: &mut OplogLifecycleGuard,
        id: &OwnedAgentId,
        mode: AgentMode,
    ) -> Result<(), OplogError> {
        lifecycle.assert_agent(&id.agent_id);
        if !self.enabled() {
            return Ok(());
        }
        let mut tombstones = list_records(self.blobs.as_ref(), id, mode, "gc_tombstones")
            .await
            .map_err(maintenance)?;
        tombstones.retain(|record| {
            matches!(record.key.kind, SealRecordKind::Deleted { .. }) && record.admissible()
        });
        tombstones.sort_by_key(|record| record.key);
        let mut previous = None;
        for tombstone in tombstones {
            let timestamp: prost_types::Timestamp = tombstone.entry.last_modified_at.into();
            let modified = UNIX_EPOCH
                + Duration::from_secs(u64::try_from(timestamp.seconds).map_err(maintenance)?)
                + Duration::from_nanos(u64::try_from(timestamp.nanos).map_err(maintenance)?);
            let deadline = modified + self.gc_delay();
            if SystemTime::now() < deadline {
                return self.schedule_collection(id, mode, deadline).await;
            }
            let epoch = self.target_epoch(id).map_err(maintenance)?;
            let state = self
                .indexed_state(id, mode, &SealManifest::new())
                .map_err(maintenance)?;
            let claim = match self
                .indexed
                .set_key_epoch(
                    "oplog_seal",
                    "gc_claim",
                    state.fence_namespace(),
                    &id.storage_key(),
                    epoch,
                    KeyEpochScope::Agent,
                    false,
                )
                .await
            {
                Ok(claim) => claim,
                Err(IndexedStorageError::Fenced { .. }) => {
                    return self
                        .schedule_collection(id, mode, SystemTime::now() + self.gc_delay())
                        .await;
                }
                Err(error) => return Err(maintenance(error)),
            };
            // The claim fences paused deletions before their publication anchor is removed.
            // Identity must precede the fresh listing so a racing release publishes first.
            let identity = self.indexed_identity(id).await?;
            let observation = self.observe(id).await.map_err(maintenance)?;
            let pinned = Self::pinned_fingerprint(identity, &observation).map_err(maintenance)?;
            let records = list_records(self.blobs.as_ref(), id, mode, "gc_revalidate")
                .await
                .map_err(maintenance)?;
            if !records.iter().any(|record| record.key == tombstone.key) {
                self.indexed
                    .remove_key_epoch_if_empty(
                        "oplog_seal",
                        "gc_missing_fence",
                        state.fence_namespace(),
                        &id.storage_key(),
                        epoch,
                    )
                    .await
                    .map_err(maintenance)?;
                previous = Some(tombstone.key.position());
                continue;
            }
            if records
                .iter()
                .any(|record| record.key == tombstone.key && !record.admissible())
            {
                self.indexed
                    .remove_key_epoch_if_empty(
                        "oplog_seal",
                        "gc_invalid_fence",
                        state.fence_namespace(),
                        &id.storage_key(),
                        epoch,
                    )
                    .await
                    .map_err(maintenance)?;
                continue;
            }
            let fingerprint = tombstone.key.fingerprint;
            let unidentified = claim.has_data && pinned.is_none();
            if unidentified {
                crate::metrics::oplog::record_archive_maintenance_failure(
                    "gc_identity_unavailable",
                );
            }
            let lost = unidentified
                || (claim.has_data && pinned == Some(fingerprint))
                || records.iter().any(|record| {
                    matches!(record.key.kind, SealRecordKind::Sealed { .. })
                        && record.key.fingerprint == fingerprint
                        && record.key > tombstone.key
                        && record.admissible()
                });
            if !lost {
                for record in records.iter().filter(|record| {
                    matches!(record.key.kind, SealRecordKind::Sealed { .. })
                        && previous.is_none_or(|lower| record.key.position() > lower)
                        && record.key.position() <= tombstone.key.position()
                }) {
                    self.blobs
                        .with("oplog_seal", "gc_record")
                        .delete(seal_namespace(id, mode), &record.entry.path)
                        .await
                        .map_err(maintenance)?;
                }
                self.delete_incarnation_chunks(id, mode, fingerprint)
                    .await?;
            }
            // Collection raised or inserted this fence. Remove only that exact epoch and
            // only while the whole agent is empty; a live replacement keeps its fence.
            self.indexed
                .remove_key_epoch_if_empty(
                    "oplog_seal",
                    "gc_fence",
                    state.fence_namespace(),
                    &id.storage_key(),
                    epoch,
                )
                .await
                .map_err(maintenance)?;
            self.blobs
                .with("oplog_seal", "gc_tombstone")
                .delete(seal_namespace(id, mode), &tombstone.entry.path)
                .await
                .map_err(maintenance)?;
            previous = Some(tombstone.key.position());
        }
        Ok(())
    }
}

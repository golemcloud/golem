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
use crate::services::oplog::seal::ReadSelection;
use crate::services::oplog::{OpenContext, OplogArchiveError};
use crate::storage::indexed::AgentObservationSink;

impl CreateOplogConstructor {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        shard_epoch: Option<ShardEpoch>,
        epoch_record: EpochRecord,
        indexed_storage: Arc<dyn IndexedStorage + Send + Sync>,
        seal_service: Option<Arc<super::super::SealService>>,
        blob_storage: Arc<dyn BlobStorage + Send + Sync>,
        replicas: u8,
        max_operations_before_commit: u64,
        max_payload_size: usize,
        max_retained_auto_commit_batches: usize,
        retry_config: RetryConfig,
        key: String,
        last_oplog_idx: Option<OplogIndex>,
        reconcile_last_index: bool,
        owned_agent_id: OwnedAgentId,
        agent_mode: AgentMode,
        fingerprint: AgentFingerprint,
        stream_session_index: Option<Arc<crate::services::oplog::StreamSessionIndexService>>,
    ) -> Self {
        Self {
            shard_epoch,
            epoch_record,
            indexed_storage,
            seal_service,
            blob_storage,
            replicas,
            max_operations_before_commit,
            max_payload_size,
            max_retained_auto_commit_batches,
            retry_config,
            key,
            last_oplog_idx,
            reconcile_last_index,
            owned_agent_id,
            agent_mode,
            fingerprint,
            stream_session_index,
        }
    }
}

impl CreateOplogConstructor {
    /// The last stored index. A failed read fails the open with the read error; it is never
    /// taken as an empty oplog.
    async fn stored_last_index(&self) -> Result<OplogIndex, WorkerExecutorError> {
        PrimaryOplogService::get_last_index_from_storage(
            &*self.indexed_storage,
            &self.owned_agent_id,
            self.agent_mode,
            &self.retry_config,
        )
        .await
        .map_err(|error| UnreadableOplog::new(&self.owned_agent_id.agent_id, error).into())
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl OplogConstructor for CreateOplogConstructor {
    fn shard_epoch(&self) -> Option<ShardEpoch> {
        self.shard_epoch
    }

    async fn create_oplog(
        self,
        _lifecycle: &mut OplogLifecycleGuard,
        context: &mut OpenContext,
        close: Box<dyn FnOnce() + Send + Sync>,
    ) -> Result<Arc<dyn Oplog>, WorkerExecutorError> {
        // Recorded before the oplog is usable, so an executor whose shard has moved is refused
        // at its very first write rather than after replaying the new owner's entries.
        let mut post_claim_last_index = None;
        let fence = match (
            &self.epoch_record,
            self.shard_epoch,
            self.seal_service.as_ref(),
        ) {
            (EpochRecord::Recorded(fence), _, _) => fence.clone(),
            (EpochRecord::Pending, Some(shard_epoch), Some(service))
                if self.agent_mode == AgentMode::Durable && service.enabled() =>
            {
                let mut held_claim = None;
                let result = async {
                    let prepared = match context.attempt.as_ref() {
                        Some(attempt) => attempt.take_claim().await,
                        None => None,
                    };
                    let already_claimed = prepared.is_some();
                    let observations = context
                        .attempt
                        .as_ref()
                        .map(|attempt| attempt.observation.clone())
                        .unwrap_or_else(|| Arc::new(AgentObservationSink::new()));
                    let api = self
                        .indexed_storage
                        .with_entity("oplog", "get_last_index", "entry");
                    let last_id = if let Some(claim) = prepared {
                        held_claim = Some(claim);
                        api.last_id_observed(
                            PrimaryOplogService::namespace(&self.owned_agent_id, self.agent_mode),
                            &self.key,
                            &observations,
                        )
                        .await
                        .map_err(|error| OplogArchiveError::of_indexed(&error, error.to_string()))?
                    } else {
                        let claim = record_owning_epoch(
                            &*self.indexed_storage,
                            &self.retry_config,
                            PrimaryOplogService::namespace(&self.owned_agent_id, self.agent_mode),
                            &self.owned_agent_id.agent_id,
                            &self.key,
                            shard_epoch,
                        )
                        .await
                        .map_err(OplogError::Fenced)?;
                        let (last_id, claim) = claim
                            .last_id_observed(&api, &observations)
                            .await
                            .map_err(|error| {
                                OplogArchiveError::of_indexed(&error, error.to_string())
                            })?;
                        held_claim = Some(claim);
                        last_id
                    };
                    post_claim_last_index = Some(OplogIndex::from_u64(last_id.unwrap_or_default()));
                    let present = observations
                        .first()
                        .ok_or_else(super::super::OplogReadAttempt::invalidated)?
                        .has_data;
                    let selected_record = match context.attempt.as_ref() {
                        Some(attempt) => {
                            let record = match (present, attempt.selected_source()?) {
                                (true, ReadSelection::Present(_)) => None,
                                (false, ReadSelection::Sealed(record)) => Some(record),
                                _ => return Err(super::super::OplogReadAttempt::invalidated()),
                            };
                            if !service
                                .validate_read_attempt(&self.owned_agent_id, attempt)
                                .await?
                            {
                                return Err(super::super::OplogReadAttempt::invalidated());
                            }
                            record
                        }
                        None => None,
                    };
                    if !present {
                        if context.purpose == super::super::OplogOpenPurpose::Archive {
                            return Err(WorkerExecutorError::worker_not_found(
                                self.owned_agent_id.agent_id,
                            ));
                        }
                        let record = if already_claimed {
                            selected_record.cloned()
                        } else {
                            service
                                .record_in_mode(&self.owned_agent_id, self.agent_mode)
                                .await?
                        }
                        .ok_or_else(|| {
                            if context.attempt.is_some() {
                                super::super::OplogReadAttempt::invalidated()
                            } else {
                                WorkerExecutorError::worker_not_found(self.owned_agent_id.agent_id)
                            }
                        })?;
                        if selected_record.is_some_and(|selected| selected != &record) {
                            return Err(super::super::OplogReadAttempt::invalidated());
                        }
                        service
                            .restore_record(
                                &self.owned_agent_id,
                                shard_epoch,
                                &record,
                                context.purpose,
                            )
                            .await?;
                        // Unseal changes authority itself. Keep the acquisition's absent sink
                        // intact and validate construction against the restored incarnation.
                        let restored = Arc::new(AgentObservationSink::new());
                        post_claim_last_index = Some(
                            PrimaryOplogService::try_get_last_index_from_storage_with_observation(
                                &*self.indexed_storage,
                                &self.owned_agent_id,
                                self.agent_mode,
                                &self.retry_config,
                                Some(&restored),
                            )
                            .await
                            .map_err(|error| {
                                UnreadableOplog::new(&self.owned_agent_id.agent_id, error)
                            })?,
                        );
                        if !restored.is_stable()
                            || !restored.first().is_some_and(|observation| {
                                observation.has_data
                                    && observation.durable_marker.is_some_and(|marker| {
                                        marker.fingerprint == self.fingerprint
                                    })
                            })
                        {
                            return Err(super::super::OplogReadAttempt::invalidated());
                        }
                        context.construction_observation = Some(restored);
                    }
                    Ok::<_, WorkerExecutorError>(())
                }
                .await;
                if let Err(error) = result {
                    if let Some(claim) = held_claim {
                        service
                            .remove_inserted_claim(&self.owned_agent_id, claim)
                            .await?;
                    }
                    close();
                    return Err(error);
                }
                None
            }
            (EpochRecord::Pending, Some(shard_epoch), _) => record_owning_epoch(
                &*self.indexed_storage,
                &self.retry_config,
                PrimaryOplogService::namespace(&self.owned_agent_id, self.agent_mode),
                &self.owned_agent_id.agent_id,
                &self.key,
                shard_epoch,
            )
            .await
            .err(),
            (EpochRecord::Pending, None, seal_service) => {
                if self.agent_mode == AgentMode::Durable
                    && let Some(service) = seal_service
                {
                    if let Some(attempt) = context.attempt.as_ref() {
                        match attempt.selected_source() {
                            Ok(ReadSelection::Present(_)) => {}
                            _ => {
                                close();
                                return Err(WorkerExecutorError::OplogUnavailable {
                                    details:
                                        "Oplog authority changed before opening without ownership"
                                            .into(),
                                });
                            }
                        }
                    } else {
                        match service.state(&self.owned_agent_id).await {
                            Ok(super::super::seal::AgentSealState::Sealed(_)) => {
                                close();
                                return Err(WorkerExecutorError::OplogUnavailable {
                                    details: "Sealed durable oplog requires an owning open".into(),
                                });
                            }
                            Err(error) => {
                                close();
                                return Err(error.into());
                            }
                            Ok(_) => {}
                        }
                    }
                }
                None
            }
        };

        // Read after the claim: once it returns, every writer at an older epoch is refused, so the
        // read sees every entry that will ever precede this handle's first write. An index a
        // caller read before the claim can be behind by whatever a losing executor committed in
        // between, and this handle's first append would collide with it. That index is merged
        // rather than replaced, because it may count entries this layer no longer holds, such as
        // ones already moved to an archive.
        let stored_last_index = || async {
            match post_claim_last_index {
                Some(index) => Ok(index),
                None => self.stored_last_index().await,
            }
        };
        let last_oplog_idx = match self.last_oplog_idx {
            None => stored_last_index().await?,
            Some(idx)
                if self.reconcile_last_index && self.shard_epoch.is_some() && fence.is_none() =>
            {
                OplogIndex::from_u64(idx.as_u64().max(stored_last_index().await?.as_u64()))
            }
            Some(idx) => idx,
        };

        Ok(Arc::new(PrimaryOplog::new(
            self.shard_epoch,
            fence,
            self.indexed_storage,
            self.blob_storage,
            self.replicas,
            self.max_operations_before_commit,
            self.max_payload_size,
            self.max_retained_auto_commit_batches,
            self.retry_config,
            PrimaryOplogService::namespace(&self.owned_agent_id, self.agent_mode),
            self.key,
            last_oplog_idx,
            self.owned_agent_id,
            self.agent_mode,
            self.fingerprint,
            self.stream_session_index,
            close,
        )))
    }
}

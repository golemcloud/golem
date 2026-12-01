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

impl CreateOplogConstructor {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        owned_agent_id: OwnedAgentId,
        agent_mode: AgentMode,
        initial_entry: Option<OplogEntry>,
        primary: Arc<dyn OplogService>,
        service: MultiLayerOplogService,
        last_oplog_index: Option<OplogIndex>,
        fresh: bool,
        initial_worker_metadata: AgentMetadata,
        last_known_status: read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord>,
        execution_status: read_only_lock::std::ReadOnlyLock<ExecutionStatus>,
        shard_epoch: Option<ShardEpoch>,
    ) -> Self {
        Self {
            owned_agent_id,
            agent_mode,
            initial_entry,
            primary,
            service,
            last_oplog_index,
            fresh,
            initial_worker_metadata,
            last_known_status,
            execution_status,
            shard_epoch,
        }
    }

    /// The last index stored for the agent in any layer. A layer whose index does not read fails
    /// the open.
    async fn stored_last_index(
        &self,
        agent_mode: AgentMode,
    ) -> Result<OplogIndex, UnreadableOplog> {
        self.service
            .get_last_index(&self.owned_agent_id, agent_mode)
            .await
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
        lifecycle: &mut OplogLifecycleGuard,
        close: Box<dyn FnOnce() + Send + Sync>,
    ) -> Result<Arc<dyn Oplog>, WorkerExecutorError> {
        // A failed open caches nothing, so its slot is released at once.
        let failed = |close: Box<dyn FnOnce() + Send + Sync>,
                      error: WorkerExecutorError|
         -> Result<Arc<dyn Oplog>, WorkerExecutorError> {
            close();
            Err(error)
        };
        let agent_mode = self.agent_mode;
        let fingerprint = self.initial_worker_metadata.fingerprint;

        // A deletion without stream history needs only the sealed fence path, not restored
        // indexed authority. The stream-history case has already unsealed under both guards.
        if lifecycle.open_purpose() == super::super::OplogOpenPurpose::Delete
            && let Some(seal) = self.primary.seal_service()
            && let super::super::seal::AgentSealState::Sealed(record) = seal
                .state(&self.owned_agent_id)
                .await
                .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
        {
            return Ok(super::super::sealed_reader::SealedOplog::new(
                self.owned_agent_id,
                record,
                seal.blobs.clone(),
                self.primary,
                self.shard_epoch,
                close,
            ));
        }

        match agent_mode {
            AgentMode::Durable => {
                if self.initial_entry.is_none()
                    && self.shard_epoch.is_none()
                    && let Some(seal) = self.service.seal_service()
                    && seal.enabled()
                {
                    let record = match lifecycle.read_attempt() {
                        Some(attempt) => {
                            attempt.assert_id(&self.owned_agent_id);
                            attempt.record().cloned().map(Box::new)
                        }
                        None => match seal.state(&self.owned_agent_id).await {
                            Ok(super::super::seal::AgentSealState::Sealed(record)) => Some(record),
                            Ok(_) => None,
                            Err(error) => {
                                return failed(
                                    close,
                                    WorkerExecutorError::runtime(error.to_string()),
                                );
                            }
                        },
                    };
                    if let Some(record) = record {
                        return Ok(super::super::sealed_reader::SealedOplog::new(
                            self.owned_agent_id,
                            record,
                            seal.blobs.clone(),
                            self.primary,
                            None,
                            close,
                        ));
                    }
                }
                let last_oplog_index = match self.last_oplog_index {
                    Some(idx) => idx,
                    None => match match lifecycle.read_attempt() {
                        Some(attempt) => {
                            attempt
                                .get_last_index(&self.service, &self.owned_agent_id, agent_mode)
                                .await
                        }
                        None => self.stored_last_index(agent_mode).await,
                    } {
                        Ok(idx) => idx,
                        Err(error) => return failed(close, error.into()),
                    },
                };
                let primary = if let Some(initial_entry) = self.initial_entry {
                    if self.fresh {
                        self.primary
                            .create_fresh(
                                lifecycle,
                                &self.owned_agent_id,
                                agent_mode,
                                initial_entry,
                                self.initial_worker_metadata,
                                self.last_known_status,
                                self.execution_status,
                                self.shard_epoch,
                            )
                            .await
                    } else {
                        self.primary
                            .create(
                                lifecycle,
                                &self.owned_agent_id,
                                agent_mode,
                                initial_entry,
                                self.initial_worker_metadata,
                                self.last_known_status,
                                self.execution_status,
                                self.shard_epoch,
                            )
                            .await
                    }
                } else {
                    self.primary
                        .open(
                            lifecycle,
                            &self.owned_agent_id,
                            agent_mode,
                            Some(last_oplog_index),
                            self.initial_worker_metadata,
                            self.last_known_status,
                            self.execution_status,
                            self.shard_epoch,
                        )
                        .await
                };
                let primary = match primary {
                    Ok(primary) => primary,
                    Err(error) => return failed(close, error),
                };
                MultiLayerOplog::new(
                    self.owned_agent_id,
                    agent_mode,
                    primary,
                    self.service,
                    close,
                    self.shard_epoch,
                    fingerprint,
                    lifecycle
                        .construction_observation()
                        .map(|observation| observation.as_ref()),
                )
                .await
            }
            AgentMode::Ephemeral => {
                lifecycle.assert_agent(&self.owned_agent_id.agent_id);
                let mut first_opened = None;
                let mut post_claim_first_index = None;
                let mut reconciled_claims = Vec::new();
                let observations = lifecycle
                    .read_attempt()
                    .map(|attempt| attempt.observation.clone())
                    .unwrap_or_else(|| Arc::new(AgentObservationSink::new()));
                if let Some(attempt) = lifecycle.read_attempt() {
                    if self.initial_entry.is_some() && !attempt.is_absent() {
                        if let Some(claim) = attempt.take_claim().await
                            && let Some(seal) = self.service.seal_service()
                        {
                            seal.remove_inserted_claim(&self.owned_agent_id, claim)
                                .await?;
                        }
                        return failed(close, super::super::OplogReadAttempt::invalidated());
                    }
                    first_opened = attempt
                        .open_claimed_archive(
                            self.service.lower.first().as_ref(),
                            agent_mode,
                            fingerprint,
                        )
                        .await
                        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
                }
                if self.initial_entry.is_none()
                    && let Some(seal) = self.service.seal_service()
                    && seal.enabled()
                {
                    let state = match lifecycle.read_attempt() {
                        Some(attempt) => {
                            attempt.assert_id(&self.owned_agent_id);
                            if !attempt.is_selected() || !attempt.observation.is_stable() {
                                return failed(
                                    close,
                                    super::super::OplogReadAttempt::invalidated(),
                                );
                            }
                            Some(match attempt.record() {
                                Some(record) => super::super::seal::AgentSealState::Sealed(
                                    Box::new(record.clone()),
                                ),
                                None if attempt.is_absent() => {
                                    super::super::seal::AgentSealState::Absent
                                }
                                None => super::super::seal::AgentSealState::Present,
                            })
                        }
                        None if self.shard_epoch.is_some() => None,
                        None => match seal.state(&self.owned_agent_id).await {
                            Ok(state) => Some(state),
                            Err(error) => {
                                return failed(
                                    close,
                                    WorkerExecutorError::runtime(error.to_string()),
                                );
                            }
                        },
                    };
                    match state {
                        Some(super::super::seal::AgentSealState::Sealed(record)) => {
                            if let Some(attempt) = lifecycle.read_attempt()
                                && let Some(claim) = attempt.take_claim().await
                            {
                                seal.remove_inserted_claim(&self.owned_agent_id, claim)
                                    .await?;
                            }
                            return Ok(super::super::sealed_reader::SealedOplog::new(
                                self.owned_agent_id,
                                record,
                                seal.blobs.clone(),
                                self.primary,
                                self.shard_epoch,
                                close,
                            ));
                        }
                        Some(super::super::seal::AgentSealState::Absent) => {
                            return failed(
                                close,
                                WorkerExecutorError::worker_not_found(self.owned_agent_id.agent_id),
                            );
                        }
                        Some(super::super::seal::AgentSealState::Present) | None => {}
                    }
                    if let Some(epoch) = self.shard_epoch.filter(|_| first_opened.is_none()) {
                        let layer = self.service.lower.first();
                        let (raw, claim) = match layer
                            .open_with_claim(&self.owned_agent_id, agent_mode, epoch, fingerprint)
                            .await
                        {
                            Ok(opened) => opened,
                            Err(error) => {
                                return failed(
                                    close,
                                    unreadable_archive(&self.owned_agent_id, 0, error).into(),
                                );
                            }
                        };
                        // The fresh sink retains the post-claim snapshot even when it differs
                        // from acquisition's first observation. Both snapshots feed its latch.
                        let post_claim = AgentObservationSink::new();
                        let (index, reconciled) = match claim {
                            Some(claim) => match layer
                                .get_last_index_claimed(
                                    &self.owned_agent_id,
                                    agent_mode,
                                    claim,
                                    &post_claim,
                                )
                                .await
                            {
                                Ok((index, claim)) => (index, Some(claim)),
                                Err(error) => {
                                    return failed(
                                        close,
                                        unreadable_archive(&self.owned_agent_id, 0, error).into(),
                                    );
                                }
                            },
                            None if raw.fence().is_some() => match layer
                                .get_last_index_observed(
                                    &self.owned_agent_id,
                                    agent_mode,
                                    &post_claim,
                                )
                                .await
                            {
                                Ok(index) => (index, None),
                                Err(error) => {
                                    return failed(
                                        close,
                                        unreadable_archive(&self.owned_agent_id, 0, error).into(),
                                    );
                                }
                            },
                            None => {
                                return failed(
                                    close,
                                    super::super::OplogReadAttempt::invalidated(),
                                );
                            }
                        };
                        let Some(current) = post_claim.first() else {
                            return failed(close, super::super::OplogReadAttempt::invalidated());
                        };
                        observations.observe(current);
                        if !current.has_data {
                            // Release may have published a different head after acquisition.
                            let record =
                                seal.record_in_mode(&self.owned_agent_id, agent_mode).await;
                            if let Some(claim) = reconciled {
                                if let Err(error) = seal
                                    .remove_inserted_claim(&self.owned_agent_id, claim)
                                    .await
                                {
                                    return failed(close, error);
                                }
                            }
                            let record = match record {
                                Ok(record) => record,
                                Err(error) => {
                                    return failed(
                                        close,
                                        WorkerExecutorError::runtime(error.to_string()),
                                    );
                                }
                            };
                            let after_list = match seal.observe(&self.owned_agent_id).await {
                                Ok(observation) => observation,
                                Err(error) => {
                                    return failed(
                                        close,
                                        WorkerExecutorError::runtime(error.to_string()),
                                    );
                                }
                            };
                            observations.observe(after_list);
                            if after_list != current {
                                return failed(
                                    close,
                                    super::super::OplogReadAttempt::invalidated(),
                                );
                            }
                            if lifecycle.read_attempt().is_some() {
                                return failed(
                                    close,
                                    super::super::OplogReadAttempt::invalidated(),
                                );
                            }
                            return match record {
                                Some(record) => Ok(super::super::sealed_reader::SealedOplog::new(
                                    self.owned_agent_id,
                                    record,
                                    seal.blobs.clone(),
                                    self.primary,
                                    self.shard_epoch,
                                    close,
                                )),
                                None => failed(
                                    close,
                                    WorkerExecutorError::worker_not_found(
                                        self.owned_agent_id.agent_id,
                                    ),
                                ),
                            };
                        }
                        if !observations.is_stable()
                            || lifecycle
                                .read_attempt()
                                .is_some_and(|attempt| !attempt.is_present())
                        {
                            if let Some(claim) = reconciled {
                                seal.remove_inserted_claim(&self.owned_agent_id, claim)
                                    .await?;
                            }
                            return failed(close, super::super::OplogReadAttempt::invalidated());
                        }
                        reconciled_claims.extend(reconciled);
                        post_claim_first_index = Some(index);
                        first_opened = Some(raw);
                    }
                }
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                let prepared_creation = self.initial_entry.is_some()
                    && lifecycle
                        .read_attempt()
                        .is_some_and(|attempt| attempt.is_creation());
                let track_claims = !self.fresh
                    && self.shard_epoch.is_some()
                    && self
                        .service
                        .seal_service()
                        .is_some_and(|seal| seal.enabled());
                let mut layer_claims = Vec::new();
                let construction = async {
                let lower = EphemeralOplog::build_lower_layers(
                    &self.service.lower,
                    &self.owned_agent_id,
                    agent_mode,
                    self.service.entry_count_limit,
                    &tx,
                    &self.service,
                    self.fresh,
                    self.shard_epoch,
                    fingerprint,
                    first_opened,
                    self.service
                        .seal_service()
                        .filter(|seal| seal.enabled())
                        .map(|_| observations.as_ref()),
                    track_claims.then_some(&mut layer_claims),
                )
                .await;
                let mut post_claim_primary_index = None;
                if prepared_creation
                    && let Some(seal) = self.service.seal_service()
                {
                    let post_claim = AgentObservationSink::new();
                    let (observed, claims) = EpochClaimToken::reconcile_batch_observed_read(
                        std::mem::take(&mut layer_claims),
                        &self.owned_agent_id,
                        &post_claim,
                        async {
                            let observed = seal.observe(&self.owned_agent_id).await?;
                            post_claim.observe(observed);
                            Ok::<_, OplogArchiveError>(observed)
                        },
                    ).await;
                    reconciled_claims.extend(claims);
                    observations.observe(observed.map_err(|error| WorkerExecutorError::runtime(error.to_string()))?);
                } else if track_claims {
                    // This is the primary probe of the existing stored-index read. The first
                    // lower-layer probe already reconciled its owning claim above.
                    let post_claim = AgentObservationSink::new();
                    let (index, claims) = EpochClaimToken::reconcile_batch_observed_read(
                        std::mem::take(&mut layer_claims),
                        &self.owned_agent_id,
                        &post_claim,
                        self.service.primary.get_last_index_present(
                            &self.owned_agent_id,
                            agent_mode,
                            &post_claim,
                        ),
                    ).await;
                    reconciled_claims.extend(claims);
                    if let Some(observed) = post_claim.first() {
                        observations.observe(observed);
                    }
                    post_claim_primary_index = Some(index?);
                }
                let lower = lower.map_err(WorkerExecutorError::from)?;

                // Read after the layers record the epoch, as the primary oplog reads its last index
                // after its claim: an index a caller read before can be behind by whatever an
                // older owner's writer appended in between, and this handle's first append would
                // collide with it.
                let stored_last_index = || async {
                    if let Some(mut index) = post_claim_primary_index {
                        if index == OplogIndex::NONE {
                            if let Some(first) = post_claim_first_index {
                                index = first;
                            }
                        }
                        if index == OplogIndex::NONE {
                            for (level, layer) in self.service.lower.iter().enumerate().skip(usize::from(post_claim_first_index.is_some())) {
                                index = layer
                                    .get_last_index_observed(
                                        &self.owned_agent_id,
                                        agent_mode,
                                        &observations,
                                    )
                                    .await
                                    .map_err(|error| {
                                        unreadable_archive(&self.owned_agent_id, level, error)
                                    })?;
                                if index != OplogIndex::NONE {
                                    break;
                                }
                            }
                        }
                        Ok(index)
                    } else {
                        self.service
                            .get_last_index_present(&self.owned_agent_id, agent_mode, &observations)
                            .await
                    }
                };
                let last_oplog_index = match self.last_oplog_index {
                    None => stored_last_index().await,
                    Some(idx)
                        if self.initial_entry.is_none()
                            && self.shard_epoch.is_some()
                            && lower.iter().all(|layer| layer.fence().is_none()) =>
                    {
                        stored_last_index()
                            .await
                            .map(|stored| OplogIndex::from_u64(idx.as_u64().max(stored.as_u64())))
                    }
                    Some(idx) => Ok(idx),
                };
                let last_oplog_index = match last_oplog_index {
                    Ok(idx) => idx,
                    Err(error) => return Err(error.into()),
                };
                if (post_claim_first_index.is_some() || lifecycle.read_attempt().is_some())
                    && !observations.is_stable()
                {
                    return Err(super::super::OplogReadAttempt::invalidated());
                }

                if let Some(initial_entry) = self.initial_entry {
                    // A refusal latches on the layer, and the ephemeral oplog built over it below
                    // reports it: the handle is finished, as a stale create of a primary oplog is.
                    match lower
                        .first()
                        .append(&[(OplogIndex::INITIAL, initial_entry)])
                        .await
                    {
                        Ok(_) | Err(OplogError::Fenced(_)) => {}
                        // Nothing of the oplog is persisted, so the create can be tried again.
                        Err(error) => {
                            return Err(WorkerExecutorError::runtime(format!(
                                    "failed to persist the initial ephemeral oplog entry of {}: {error}",
                                    self.owned_agent_id
                                )));
                        }
                    }
                }
                Ok::<_, WorkerExecutorError>((lower, last_oplog_index))
                }.await;
                if track_claims
                    && (construction.is_err()
                        || construction.as_ref().is_ok_and(|(lower, _)| {
                            lower.iter().any(|layer| layer.fence().is_some())
                        }))
                    && let Some(seal) = self.service.seal_service()
                {
                    if let Some(attempt) = lifecycle.read_attempt()
                        && let Some(claim) = attempt.take_claim().await
                    {
                        reconciled_claims.push(claim);
                    }
                    for claim in reconciled_claims {
                        if let Err(error) = seal
                            .remove_inserted_claim(&self.owned_agent_id, claim)
                            .await
                        {
                            return failed(close, error);
                        }
                    }
                }
                let (lower, last_oplog_index) = match construction {
                    Ok(built) => built,
                    Err(error) => return failed(close, error),
                };

                let transfer_fiber = new_transfer_fiber();
                self.service
                    .register_transfer(self.owned_agent_id.agent_id, &transfer_fiber);
                let (start_tx, start_rx) = tokio::sync::oneshot::channel();
                let transfer = EphemeralOplog::spawn_background_transfer(
                    self.owned_agent_id.clone(),
                    lower.clone(),
                    self.service.clone(),
                    rx,
                    start_rx,
                );
                MultiLayerOplogService::start_transfer(&transfer_fiber, start_tx, transfer).await;

                Ok(Arc::new(
                    EphemeralOplog::new(
                        self.owned_agent_id,
                        agent_mode,
                        fingerprint,
                        last_oplog_index,
                        self.service.max_operations_before_commit_ephemeral,
                        self.primary.clone(),
                        lower,
                        tx,
                        transfer_fiber,
                        self.service,
                        close,
                        self.shard_epoch,
                    )
                    .await,
                ))
            }
        }
    }
}

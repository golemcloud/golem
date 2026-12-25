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
use golem_common::model::oplog::DroppedRpcCancelProof;
use golem_common::model::{ShardEpoch, ShardId};

#[derive(Clone)]
pub struct PendingRpcCancellation {
    pub proof: DroppedRpcCancelProof,
    pub binding_index: OplogIndex,
    /// The relay of the proof must hold a lease of this generation.
    pub relay: crate::services::worker::recovery_index::RelayGeneration,
}

impl<Ctx: WorkerCtx> StatusState<Ctx> {
    /// Owner writers have drained before preflight. The status queue also excludes cancellation
    /// acknowledgements while the cut and its recovery membership become durable.
    pub async fn revert(
        &self,
        expected_tail: OplogIndex,
        entries: Vec<crate::services::oplog::DurableStreamOplogRecord>,
        pending_cancellation: bool,
    ) -> Result<(), WorkerExecutorError> {
        let index = self.deps.worker_service().cancellation_recovery_index();
        let mut guard = if self.agent_mode == AgentMode::Durable {
            let (shard, epoch) = self.cancellation_epoch()?;
            let guard = index
                .lock(&self.owned_agent_id, self.fingerprint, shard, epoch)
                .await;
            index.claim(shard, epoch).await?;
            self.cancellation_epoch()?;
            Some(guard)
        } else {
            None
        };
        // A relay that is already in flight would deliver a cancellation that the revert can
        // remove, and the target cannot detect that.
        if let Some(guard) = &guard {
            guard.fence_relays().await;
        }
        let actual_tail = self.oplog.current_oplog_index().await;
        if actual_tail != expected_tail {
            return Err(WorkerExecutorError::invalid_request(format!(
                "Oplog changed while validating revert: expected oplog index {expected_tail}, found {actual_tail}"
            )));
        }
        if pending_cancellation {
            guard
                .as_mut()
                .ok_or_else(|| {
                    WorkerExecutorError::invalid_request(
                        "Ephemeral revert cannot restore a durable RPC cancellation",
                    )
                })?
                .register()
                .await?;
        }
        self.oplog
            .add_durable_stream_batch(Box::new(move |_| entries))
            .await
            .inspect_err(|error| self.retire_if_fenced(error))?;
        self.commit_and_update_state(CommitLevel::Always, None)
            .await?;
        if let Some(guard) = &mut guard {
            guard
                .remove_if(async {
                    self.cancellation_epoch()?;
                    self.has_no_pending_cancellation().await
                })
                .await?;
        }
        drop(guard);
        if pending_cancellation {
            index.notify();
        }
        Ok(())
    }

    /// Reads the status that the last commit of this actor folded.
    async fn has_no_pending_cancellation(&self) -> Result<bool, WorkerExecutorError> {
        Ok(self
            .last_known_status
            .load()
            .awaited_rpc
            .pending_cancellations
            .is_empty())
    }

    fn cancellation_epoch(&self) -> Result<(ShardId, ShardEpoch), WorkerExecutorError> {
        let shard_service = self.deps.shard_service();
        shard_service.check_admission(&self.owned_agent_id.agent_id)?;
        let assignment = shard_service.current_assignment()?;
        let shard =
            ShardId::from_agent_id(&self.owned_agent_id.agent_id, assignment.number_of_shards);
        let epoch = self
            .oplog
            .shard_epoch()
            .ok_or(WorkerExecutorError::ShardingNotReady)?;
        if assignment.shard_epochs.get(&shard) != Some(&epoch)
            || self.agent_mode != AgentMode::Durable
        {
            return Err(WorkerExecutorError::ShardingNotReady);
        }
        Ok((shard, epoch))
    }

    pub async fn record_dropped_rpc(
        &self,
        mut entry: OplogEntry,
        expected_binding: Option<OplogIndex>,
    ) -> Result<(), WorkerExecutorError> {
        let OplogEntry::Cancelled { start_index, .. } = &entry else {
            return Err(WorkerExecutorError::invalid_request(
                "RPC drop requires Cancelled",
            ));
        };
        let start_index = *start_index;
        let (shard, epoch) = self.cancellation_epoch()?;
        let index = self.deps.worker_service().cancellation_recovery_index();
        let mut guard = index
            .lock(&self.owned_agent_id, self.fingerprint, shard, epoch)
            .await;
        index.claim(shard, epoch).await?;
        self.commit_and_update_state(CommitLevel::Always, None)
            .await?;
        let status = self.last_known_status.load();
        let awaited = &status.awaited_rpc;
        let binding_index = awaited
            .bindings
            .get(&start_index)
            .map(|binding| binding.index);
        // A bound call keeps its binding until the target answers its cancellation, and its
        // acknowledgement after that.
        if awaited.acknowledgements.contains_key(&start_index)
            || binding_index.is_some_and(|bound_at| {
                awaited
                    .pending_cancellations
                    .values()
                    .any(|cancelled| *cancelled == bound_at)
            })
        {
            return Err(WorkerExecutorError::invalid_request(
                "Awaited RPC already has a committed terminal",
            ));
        }
        if expected_binding.is_some() && binding_index != expected_binding {
            return Err(WorkerExecutorError::invalid_request(
                "RPC drop lost its dispatch binding",
            ));
        }
        drop(status);
        if let Some(binding_index) = binding_index {
            self.cancellation_epoch()?;
            guard.register().await?;
            let OplogEntry::Cancelled {
                awaited_rpc_binding,
                ..
            } = &mut entry
            else {
                unreachable!()
            };
            *awaited_rpc_binding = Some(binding_index);
        }
        self.oplog
            .add(entry)
            .await
            .inspect_err(|error| self.retire_if_fenced(error))?;
        self.commit_and_update_state(CommitLevel::Always, None)
            .await?;
        // The member and published intent outlive this receipt. No source lock crosses the relay.
        drop(guard);
        if binding_index.is_some() {
            index.notify();
        }
        Ok(())
    }

    pub async fn reconcile_dropped_rpcs(
        &self,
        expected_epoch: ShardEpoch,
    ) -> Result<Vec<PendingRpcCancellation>, WorkerExecutorError> {
        let (shard, epoch) = self.cancellation_epoch()?;
        if epoch != expected_epoch {
            return Err(WorkerExecutorError::ShardingNotReady);
        }
        let index = self.deps.worker_service().cancellation_recovery_index();
        let mut guard = index
            .lock(&self.owned_agent_id, self.fingerprint, shard, epoch)
            .await;
        index.claim(shard, epoch).await?;
        self.commit_and_update_state(CommitLevel::Always, None)
            .await?;
        let relay = guard.relay_generation().await;
        let status = self.last_known_status.load();
        let awaited = &status.awaited_rpc;
        let mut pending = Vec::new();
        for (cancelled_index, binding_index) in &awaited.pending_cancellations {
            let binding = awaited
                .binding_at(*binding_index)
                .and_then(|(start_index, _)| awaited.binding(start_index))
                .ok_or_else(|| WorkerExecutorError::invalid_request("RPC intent has no binding"))?;
            if binding.source.owner != self.owned_agent_id
                || binding.source.fingerprint != self.fingerprint
            {
                return Err(WorkerExecutorError::invalid_request(
                    "RPC intent belongs to another source",
                ));
            }
            pending.push(PendingRpcCancellation {
                proof: DroppedRpcCancelProof {
                    binding: Box::new(binding.clone()),
                    cancelled_index: *cancelled_index,
                    source_epoch: epoch,
                },
                binding_index: *binding_index,
                relay: relay.clone(),
            });
        }
        drop(status);
        if pending.is_empty() {
            guard
                .remove_if(async {
                    self.cancellation_epoch()?;
                    Ok(true)
                })
                .await?;
        }
        Ok(pending)
    }

    pub async fn acknowledge_dropped_rpc(
        &self,
        pending: PendingRpcCancellation,
        disposition: DroppedRpcCancelDisposition,
    ) -> Result<(), WorkerExecutorError> {
        let (shard, epoch) = self.cancellation_epoch()?;
        if pending.proof.source_epoch != epoch
            || pending.proof.binding.source.owner != self.owned_agent_id
            || pending.proof.binding.source.fingerprint != self.fingerprint
        {
            return Err(WorkerExecutorError::ShardingNotReady);
        }
        let index = self.deps.worker_service().cancellation_recovery_index();
        let mut guard = index
            .lock(&self.owned_agent_id, self.fingerprint, shard, epoch)
            .await;
        index.claim(shard, epoch).await?;
        self.commit_and_update_state(CommitLevel::Always, None)
            .await?;
        let cancelled_index = pending.proof.cancelled_index;
        let binding_index = pending.binding_index;
        let status = self.last_known_status.load();
        let awaited = &status.awaited_rpc;
        let start_index = pending.proof.binding.source.start_index;
        if let Some(acknowledged) = awaited.acknowledgements.get(&start_index) {
            if acknowledged.cancelled_index != cancelled_index
                || acknowledged.binding_index != binding_index
                || acknowledged.disposition != disposition
            {
                return Err(WorkerExecutorError::invalid_request(
                    "RPC acknowledgement conflicts",
                ));
            }
            drop(status);
        } else {
            let digest = pending
                .proof
                .binding
                .digest()
                .map_err(WorkerExecutorError::runtime)?;
            if !awaited
                .bindings
                .get(&start_index)
                .is_some_and(|binding| binding.index == binding_index && binding.digest == digest)
            {
                return Err(WorkerExecutorError::invalid_request(
                    "RPC acknowledgement binding changed",
                ));
            }
            if awaited.pending_cancellations.get(&cancelled_index) != Some(&binding_index) {
                return Err(WorkerExecutorError::invalid_request(
                    "RPC intent is no longer retained",
                ));
            }
            drop(status);
            self.cancellation_epoch()?;
            let record = self
                .oplog
                .upload_payload_owned(AwaitedRpcRecord::Acknowledged {
                    invocation_id: pending.proof.binding.invocation_id(),
                    cancelled_index,
                    binding_index,
                    disposition,
                })
                .await
                .map_err(WorkerExecutorError::runtime)?;
            self.oplog
                .add(OplogEntry::awaited_rpc(record))
                .await
                .inspect_err(|error| self.retire_if_fenced(error))?;
            self.commit_and_update_state(CommitLevel::Always, None)
                .await?;
        }
        guard
            .remove_if(async {
                self.cancellation_epoch()?;
                self.has_no_pending_cancellation().await
            })
            .await?;
        Ok(())
    }
}

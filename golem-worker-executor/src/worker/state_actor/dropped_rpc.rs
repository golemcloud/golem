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
use crate::services::rpc::awaited_rpc::validate_retained_binding;
use crate::worker::status::{read_awaited_rpc_state, read_retained_oplog_evidence};
use golem_common::model::oplog::DroppedRpcCancelProof;
use golem_common::model::{ShardEpoch, ShardId};

#[derive(Clone)]
pub(crate) struct PendingRpcCancellation {
    pub proof: DroppedRpcCancelProof,
    pub binding_index: OplogIndex,
    pub binding: Box<AwaitedRpcBinding>,
}

impl<Ctx: WorkerCtx> StatusState<Ctx> {
    /// Owner writers have drained before preflight. The status queue also excludes cancellation
    /// acknowledgements while the cut and its recovery membership become durable.
    pub(super) async fn revert(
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
                    Ok(
                        read_awaited_rpc_state(&self.deps, &self.owned_agent_id, self.fingerprint)
                            .await?
                            .is_none_or(|state| state.pending_cancellations.is_empty()),
                    )
                })
                .await?;
        }
        drop(guard);
        if pending_cancellation {
            index.notify();
        }
        Ok(())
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

    pub(super) async fn record_dropped_rpc(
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
        let state = read_awaited_rpc_state(&self.deps, &self.owned_agent_id, self.fingerprint)
            .await?
            .ok_or_else(|| WorkerExecutorError::worker_not_found(self.owned_agent_id.agent_id))?;
        if state.source_terminals.contains_key(&start_index) {
            return Err(WorkerExecutorError::invalid_request(
                "Awaited RPC already has a committed terminal",
            ));
        }
        let binding = state.bindings.get(&start_index);
        if expected_binding
            .is_some_and(|expected| !binding.is_some_and(|(actual, _)| *actual == expected))
        {
            return Err(WorkerExecutorError::invalid_request(
                "RPC drop lost its dispatch binding",
            ));
        }
        if let Some((binding_index, binding)) = binding {
            let evidence = read_retained_oplog_evidence(
                &self.deps,
                &self.owned_agent_id,
                self.fingerprint,
                &[start_index, *binding_index],
            )
            .await?
            .ok_or_else(|| {
                WorkerExecutorError::invalid_request("RPC drop binding is not retained")
            })?;
            let verified =
                validate_retained_binding(&self.deps, &binding.source, *binding_index, &evidence)
                    .await?;
            if verified.source.owner != self.owned_agent_id
                || verified.source.fingerprint != self.fingerprint
            {
                return Err(WorkerExecutorError::invalid_request(
                    "RPC drop binding belongs to another incarnation",
                ));
            }
            self.cancellation_epoch()?;
            guard.register().await?;
            let OplogEntry::Cancelled {
                awaited_rpc_binding,
                ..
            } = &mut entry
            else {
                unreachable!()
            };
            *awaited_rpc_binding = Some(*binding_index);
        }
        self.oplog
            .add(entry)
            .await
            .inspect_err(|error| self.retire_if_fenced(error))?;
        self.commit_and_update_state(CommitLevel::Always, None)
            .await?;
        // The member and published intent outlive this receipt. No source lock crosses the relay.
        drop(guard);
        if binding.is_some() {
            index.notify();
        }
        Ok(())
    }

    pub(super) async fn reconcile_dropped_rpcs(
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
        let state = read_awaited_rpc_state(&self.deps, &self.owned_agent_id, self.fingerprint)
            .await?
            .ok_or_else(|| WorkerExecutorError::worker_not_found(self.owned_agent_id.agent_id))?;
        let mut pending = Vec::new();
        for (cancelled_index, binding_index) in &state.pending_cancellations {
            let (_, binding) = state
                .bindings
                .values()
                .find(|(index, _)| index == binding_index)
                .ok_or_else(|| {
                    WorkerExecutorError::invalid_request("RPC intent lost its binding")
                })?;
            if binding.source.owner != self.owned_agent_id
                || binding.source.fingerprint != self.fingerprint
            {
                return Err(WorkerExecutorError::invalid_request(
                    "RPC intent belongs to another source",
                ));
            }
            pending.push(PendingRpcCancellation {
                proof: DroppedRpcCancelProof {
                    source: binding.source.clone(),
                    cancelled_index: *cancelled_index,
                    source_epoch: epoch,
                },
                binding_index: *binding_index,
                binding: binding.clone(),
            });
        }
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

    pub(super) async fn acknowledge_dropped_rpc(
        &self,
        pending: PendingRpcCancellation,
        disposition: DroppedRpcCancelDisposition,
    ) -> Result<(), WorkerExecutorError> {
        let (shard, epoch) = self.cancellation_epoch()?;
        if pending.proof.source_epoch != epoch
            || pending.proof.source.owner != self.owned_agent_id
            || pending.proof.source.fingerprint != self.fingerprint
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
        let state = read_awaited_rpc_state(&self.deps, &self.owned_agent_id, self.fingerprint)
            .await?
            .ok_or_else(|| WorkerExecutorError::worker_not_found(self.owned_agent_id.agent_id))?;
        let cancelled_index = pending.proof.cancelled_index;
        let binding_index = pending.binding_index;
        if state.bindings.get(&pending.proof.source.start_index)
            != Some(&(binding_index, pending.binding.clone()))
        {
            return Err(WorkerExecutorError::invalid_request(
                "RPC acknowledgement binding changed",
            ));
        }
        if let Some(acknowledged) = state.acknowledgements.get(&cancelled_index) {
            if acknowledged != &(binding_index, disposition) {
                return Err(WorkerExecutorError::invalid_request(
                    "RPC acknowledgement conflicts",
                ));
            }
        } else {
            if state.pending_cancellations.get(&cancelled_index) != Some(&binding_index) {
                return Err(WorkerExecutorError::invalid_request(
                    "RPC intent is no longer retained",
                ));
            }
            self.cancellation_epoch()?;
            let record = self
                .oplog
                .upload_payload_owned(AwaitedRpcRecord::Acknowledged {
                    invocation_id: pending.binding.invocation_id(),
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
                Ok(
                    read_awaited_rpc_state(&self.deps, &self.owned_agent_id, self.fingerprint)
                        .await?
                        .is_none_or(|state| state.pending_cancellations.is_empty()),
                )
            })
            .await?;
        Ok(())
    }
}

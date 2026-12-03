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
use crate::services::HasRpc;
use crate::services::rpc::awaited_rpc::validate_retained_binding;
use crate::worker::status::{read_awaited_rpc_state, read_retained_oplog_evidence};
use golem_api_grpc::proto::golem::worker::{AwaitedRpcRelayRequest, awaited_rpc_relay_request};
use golem_common::model::ShardId;
use golem_common::model::oplog::DroppedRpcCancelProof;

impl<Ctx: WorkerCtx> StatusState<Ctx> {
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
        let cancelled_index = self.oplog.add(entry).await?;
        self.commit_and_update_state(CommitLevel::Always, None)
            .await?;
        // The member and published intent outlive this receipt. No source lock crosses the relay.
        drop(guard);
        if let Some((_, binding)) = binding {
            let request = AwaitedRpcRelayRequest {
                agent_id: Some(binding.target.agent_id.into()),
                environment_id: Some(binding.target.environment_id.into()),
                operation: Some(awaited_rpc_relay_request::Operation::Cancel(
                    DroppedRpcCancelProof {
                        source: binding.source.clone(),
                        cancelled_index,
                        source_epoch: epoch,
                    }
                    .into(),
                )),
            };
            let rpc = self.deps.rpc();
            let source = self.owned_agent_id.clone();
            if let Some(tasks) = self.oplog.task_owner() {
                tasks.spawn(async move {
                    // A lost reply leaves discovery membership and the unacknowledged intent.
                    if let Err(error) = rpc.relay_awaited_rpc(request).await {
                        tracing::warn!(
                            source = %source,
                            cancelled_index = %cancelled_index,
                            error = %error,
                            "Awaited RPC cancellation remains unacknowledged"
                        );
                    }
                });
            }
        }
        Ok(())
    }
}

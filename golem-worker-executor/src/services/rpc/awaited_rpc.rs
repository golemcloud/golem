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

use crate::services::oplog::{Oplog, OplogOps, OplogServiceOps};
use crate::services::{HasOplogService, HasShardManagerService, HasShardService};
use crate::worker::status::read_retained_oplog_evidence;
use golem_common::model::AgentInvocationOutput;
use golem_common::model::OplogIndex;
use golem_common::model::ShardId;
use golem_common::model::agent::AgentMode;
use golem_common::model::durable_stream::StreamInvocationId;
use golem_common::model::oplog::payload::host_functions::HostFunctionName;
use golem_common::model::oplog::{
    AwaitedRpcBinding, AwaitedRpcProof, AwaitedRpcRecord, AwaitedRpcSource, DroppedRpcCancelProof,
    HostRequest, OplogEntry,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::collections::BTreeMap;

/// The binding in the committed `Bound` entry at `index` of the source's own oplog.
pub async fn read_binding(
    oplog: &dyn Oplog,
    index: OplogIndex,
) -> Result<Box<AwaitedRpcBinding>, WorkerExecutorError> {
    match read_record(oplog, index).await? {
        AwaitedRpcRecord::Bound { binding } => Ok(binding),
        _ => Err(WorkerExecutorError::runtime(format!(
            "oplog entry {index} is not an awaited RPC binding"
        ))),
    }
}

/// The output in the committed `Observed` entry at `index` of the target's own oplog.
pub async fn read_observation(
    oplog: &dyn Oplog,
    index: OplogIndex,
) -> Result<Box<AgentInvocationOutput>, WorkerExecutorError> {
    match read_record(oplog, index).await? {
        AwaitedRpcRecord::Observed { output, .. } => Ok(output),
        _ => Err(WorkerExecutorError::runtime(format!(
            "oplog entry {index} is not an awaited RPC observation"
        ))),
    }
}

async fn read_record(
    oplog: &dyn Oplog,
    index: OplogIndex,
) -> Result<AwaitedRpcRecord, WorkerExecutorError> {
    let OplogEntry::AwaitedRpc { record, .. } = oplog.read(index).await? else {
        return Err(WorkerExecutorError::runtime(format!(
            "oplog entry {index} is not an awaited RPC record"
        )));
    };
    oplog
        .download_payload(record)
        .await
        .map_err(WorkerExecutorError::runtime)
}

pub fn relay_target(
    request: &golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
) -> Result<golem_common::model::OwnedAgentId, WorkerExecutorError> {
    let agent = request
        .agent_id
        .ok_or_else(|| WorkerExecutorError::invalid_request("agent_id not found"))?
        .try_into()
        .map_err(WorkerExecutorError::invalid_request)?;
    let environment = request
        .environment_id
        .ok_or_else(|| WorkerExecutorError::invalid_request("environment_id not found"))?
        .try_into()
        .map_err(WorkerExecutorError::invalid_request)?;
    Ok(golem_common::model::OwnedAgentId::new(environment, &agent))
}

pub async fn relay<Ctx: crate::workerctx::WorkerCtx>(
    deps: &(impl crate::services::HasAll<Ctx> + Send + 'static),
    request: golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
) -> Result<
    golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result,
    WorkerExecutorError,
> {
    use golem_api_grpc::proto::golem::worker::awaited_rpc_relay_request::Operation;
    use golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result as RelayResult;
    let envelope = relay_target(&request)?;
    let (binding, cancellation) = match request.operation {
        Some(Operation::Reserve(proof)) => {
            let proof = proof
                .try_into()
                .map_err(WorkerExecutorError::invalid_request)?;
            let verified = validate_reservation(deps, &proof).await?;
            (verified.binding, None)
        }
        Some(Operation::Cancel(proof)) => {
            let proof = proof
                .try_into()
                .map_err(WorkerExecutorError::invalid_request)?;
            let verified = validate_cancellation(deps, &proof).await?;
            (verified.binding.clone(), Some(verified))
        }
        None => {
            return Err(WorkerExecutorError::invalid_request(
                "awaited RPC operation not found",
            ));
        }
    };
    if envelope != binding.target {
        return Err(WorkerExecutorError::invalid_request(
            "awaited RPC target envelope does not match retained binding",
        ));
    }
    deps.shard_manager_service()
        .check_registration()
        .map_err(|_| WorkerExecutorError::ShardingNotReady)?;
    deps.shard_service()
        .check_admission(&binding.target.agent_id)?;
    let acquired = crate::worker::Worker::get_exact_existing_suspended_for_response(
        deps,
        &binding.target,
        Some(binding.target_fingerprint),
    )
    .await;
    // Exact acquisition reports `AgentNotFound` only after storage shows no oplog of the bound
    // incarnation, or another incarnation, or after its deletion removed the durable state. No
    // dispatch can reach that incarnation again, so its cancellation is finished. A deletion in
    // progress, unreadable storage and uncertain ownership return other errors and stay
    // retryable.
    let (worker, _response_lease) = match acquired {
        Err(WorkerExecutorError::AgentNotFound { .. }) if cancellation.is_some() => {
            return Ok(RelayResult::Cancelled(
                golem_api_grpc::proto::golem::worker::DroppedRpcCancelDisposition::TargetGone
                    as i32,
            ));
        }
        acquired => acquired?,
    };
    if let Some(evidence) = cancellation {
        let disposition = worker.cancel_awaited_rpc(evidence).await?;
        Ok(RelayResult::Cancelled(
            golem_api_grpc::proto::golem::worker::DroppedRpcCancelDisposition::from(disposition)
                as i32,
        ))
    } else {
        let fingerprint = binding.target_fingerprint;
        let reserved = worker.reserve_awaited_rpc(binding).await;
        worker
            .deleted_incarnation_as_not_found(Some(fingerprint), reserved)
            .await?;
        Ok(RelayResult::Reserved(
            golem_schema::proto::golem::common::Empty {},
        ))
    }
}

/// Evidence captured from committed storage between two authoritative epoch reads.
/// Construction stays here; target admission must still check its current reservation.
/// An epoch mismatch is retryable: the source's shard may be moving.
pub struct VerifiedAwaitedRpc {
    pub binding: Box<AwaitedRpcBinding>,
}

/// A retained source cancellation authorizes protection of only this exact dispatch.
pub struct VerifiedDroppedRpc {
    pub binding: Box<AwaitedRpcBinding>,
}

fn invalid_proof() -> WorkerExecutorError {
    WorkerExecutorError::invalid_request(
        "Awaited RPC proof does not match retained source evidence",
    )
}

pub async fn validate_dispatch(
    deps: &(impl HasOplogService + HasShardManagerService + HasShardService + Sync),
    proof: &AwaitedRpcProof,
    origin: Option<&StreamInvocationId>,
) -> Result<VerifiedAwaitedRpc, WorkerExecutorError> {
    let verified = validate_reservation(deps, proof).await?;
    if verified.binding.logical_streaming_origin.as_ref() != origin {
        return Err(invalid_proof());
    }
    Ok(verified)
}

async fn validate_reservation(
    deps: &(impl HasOplogService + HasShardManagerService + HasShardService + Sync),
    proof: &AwaitedRpcProof,
) -> Result<VerifiedAwaitedRpc, WorkerExecutorError> {
    let assignment = deps.shard_service().current_assignment()?;
    let shard = ShardId::from_agent_id(&proof.source.owner.agent_id, assignment.number_of_shards);
    let manager = deps.shard_manager_service();
    let before = manager
        .get_live_shard_epoch(shard)
        .await
        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
    if before != Some(proof.source_epoch) {
        return Err(WorkerExecutorError::ShardingNotReady);
    }
    let entries = read_retained_oplog_evidence(
        deps,
        &proof.source.owner,
        proof.source.fingerprint,
        &[proof.source.start_index, proof.binding_index],
    )
    .await?
    .ok_or_else(invalid_proof)?;
    let binding =
        validate_retained_binding(deps, &proof.source, proof.binding_index, &entries).await?;
    let after = manager
        .get_live_shard_epoch(shard)
        .await
        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
    if after != before {
        return Err(WorkerExecutorError::ShardingNotReady);
    }
    Ok(VerifiedAwaitedRpc { binding })
}

async fn validate_cancellation(
    deps: &(impl HasOplogService + HasShardManagerService + HasShardService + Sync),
    proof: &DroppedRpcCancelProof,
) -> Result<VerifiedDroppedRpc, WorkerExecutorError> {
    let assignment = deps.shard_service().current_assignment()?;
    let shard = ShardId::from_agent_id(&proof.source.owner.agent_id, assignment.number_of_shards);
    let manager = deps.shard_manager_service();
    let before = manager
        .get_live_shard_epoch(shard)
        .await
        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
    if before != Some(proof.source_epoch) {
        return Err(WorkerExecutorError::ShardingNotReady);
    }
    let pointer = read_retained_oplog_evidence(
        deps,
        &proof.source.owner,
        proof.source.fingerprint,
        &[proof.cancelled_index],
    )
    .await?
    .ok_or_else(invalid_proof)?;
    let Some(OplogEntry::Cancelled {
        awaited_rpc_binding: Some(binding_index),
        ..
    }) = pointer.get(&proof.cancelled_index)
    else {
        return Err(invalid_proof());
    };
    let binding_index = *binding_index;
    if binding_index <= proof.source.start_index || proof.cancelled_index <= binding_index {
        return Err(invalid_proof());
    }
    // The first lookup supplies only a pointer. All authority comes from this retained view.
    let entries = read_retained_oplog_evidence(
        deps,
        &proof.source.owner,
        proof.source.fingerprint,
        &[
            proof.source.start_index,
            binding_index,
            proof.cancelled_index,
        ],
    )
    .await?
    .ok_or_else(invalid_proof)?;
    let Some(OplogEntry::Cancelled {
        start_index,
        awaited_rpc_binding: Some(retained_binding),
        ..
    }) = entries.get(&proof.cancelled_index)
    else {
        return Err(invalid_proof());
    };
    if *start_index != proof.source.start_index || *retained_binding != binding_index {
        return Err(invalid_proof());
    }
    let binding = validate_retained_binding(deps, &proof.source, binding_index, &entries).await?;
    let after = manager
        .get_live_shard_epoch(shard)
        .await
        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
    if after != before {
        return Err(WorkerExecutorError::ShardingNotReady);
    }
    Ok(VerifiedDroppedRpc { binding })
}

pub async fn validate_retained_binding(
    deps: &(impl HasOplogService + Sync),
    source: &AwaitedRpcSource,
    binding_index: OplogIndex,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
) -> Result<Box<AwaitedRpcBinding>, WorkerExecutorError> {
    if binding_index <= source.start_index {
        return Err(invalid_proof());
    }
    let OplogEntry::Start {
        function_name: HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult,
        request: Some(request),
        denial: None,
        ..
    } = entries.get(&source.start_index).ok_or_else(invalid_proof)?
    else {
        return Err(invalid_proof());
    };
    let OplogEntry::AwaitedRpc { record, .. } =
        entries.get(&binding_index).ok_or_else(invalid_proof)?
    else {
        return Err(invalid_proof());
    };
    let service = deps.oplog_service();
    let request = service
        .download_payload(&source.owner, AgentMode::Durable, request.clone())
        .await
        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
    let record = service
        .download_payload(&source.owner, AgentMode::Durable, record.clone())
        .await
        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
    let AwaitedRpcRecord::Bound { binding } = record else {
        return Err(invalid_proof());
    };
    let HostRequest::GolemRpcInvoke(requested) = &request else {
        return Err(invalid_proof());
    };
    if binding.source != *source
        || binding.target.environment_id != source.owner.environment_id
        || binding.target.agent_id != requested.remote_agent_id
        || binding.method_name != requested.method_name
        || binding.request_key != requested.request_key
        || binding.logical_streaming_origin != requested.logical_streaming_origin
        || binding.source_request_digest
            != AwaitedRpcBinding::request_digest(&request).map_err(WorkerExecutorError::runtime)?
    {
        return Err(invalid_proof());
    }
    Ok(binding)
}

#[cfg(test)]
mod tests;

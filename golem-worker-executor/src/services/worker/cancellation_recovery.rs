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

use super::recovery_index::RecoveryIndex;
use crate::services::{
    All, HasActiveAgents, HasAll, HasOplog, HasRpc, HasShardService, HasWorkerService,
};
use crate::worker::{PendingRpcCancellation, RetirementReason, Worker};
use crate::workerctx::WorkerCtx;
use futures::{StreamExt, stream, stream::FuturesUnordered};
use golem_api_grpc::proto::golem::worker::{
    AwaitedRpcRelayRequest, DroppedRpcCancelDisposition as WireDisposition,
    awaited_rpc_relay_request, awaited_rpc_relay_response,
};
use golem_common::model::oplog::DroppedRpcCancelDisposition;
use golem_common::model::{AgentFingerprint, InterruptKind, OwnedAgentId, ShardEpoch, ShardId};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tracing::warn;

const CONCURRENCY: usize = 4;
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
const RESCAN_INTERVAL: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Recovery belongs to the executor, not to a source Store or a disposable cached worker shell.
pub(crate) fn start<Ctx: WorkerCtx>(
    deps: &(impl HasAll<Ctx> + Send + 'static),
) -> Result<(), WorkerExecutorError> {
    let index = deps.worker_service().cancellation_recovery_index();
    index.notify();
    if index.supervisor_started.swap(true, Ordering::AcqRel) {
        return Ok(());
    }
    let loops = deps.active_agents().invocation_loops();
    if !loops.spawn_background(run(All::from_other(deps), index.clone())) {
        index.supervisor_started.store(false, Ordering::Release);
        return Err(WorkerExecutorError::runtime(
            "Cancellation recovery executor is stopping",
        ));
    }
    Ok(())
}

async fn run<Ctx: WorkerCtx>(deps: All<Ctx>, index: Arc<RecoveryIndex>) {
    let io = Arc::new(Semaphore::new(CONCURRENCY));
    let mut scans = FuturesUnordered::new();
    let mut attempts = FuturesUnordered::new();
    let mut in_flight = HashSet::new();
    let mut retries = HashMap::<_, (Instant, Duration)>::new();
    let mut interval = tokio::time::interval(RESCAN_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut delay = RESCAN_INTERVAL;
    let mut next_scan = Instant::now();
    let mut scan_failed = false;
    loop {
        let discover = tokio::select! {
            _ = index.changed.notified() => true,
            _ = interval.tick() => Instant::now() >= next_scan,
            Some((key, result)) = attempts.next(), if !attempts.is_empty() => {
                let key: (OwnedAgentId, AgentFingerprint) = key;
                in_flight.remove(&key);
                if let Err(error) = result {
                    warn!(source = %key.0, error = %error, "Cancellation source recovery will retry");
                    let delay = retries.get(&key).map_or(RESCAN_INTERVAL, |(_, delay)|
                        (*delay * 2).min(MAX_BACKOFF));
                    retries.insert(key, (Instant::now() + delay, delay));
                } else {
                    retries.remove(&key);
                }
                false
            }
            Some((shard, epoch, result)) = scans.next(), if !scans.is_empty() => {
                let result: Result<Vec<(OwnedAgentId, AgentFingerprint)>, WorkerExecutorError> = result;
                match result {
                    Ok(members) => {
                        for (owner, fingerprint) in members {
                            let key = (owner.clone(), fingerprint);
                            if retries.get(&key).is_some_and(|(at, _)| *at > Instant::now())
                                || !in_flight.insert(key.clone())
                            {
                                continue;
                            }
                            let deps = deps.clone();
                            let index = index.clone();
                            let io = io.clone();
                            // Keep the original actor receipts across scans. Only external I/O
                            // occupies a permit, so a stalled actor cannot starve another source.
                            attempts.push(async move {
                                let result = recover_source(&deps, &index, &io, &owner,
                                    fingerprint, shard, epoch).await;
                                (key, result)
                            });
                        }
                    }
                    Err(error) => {
                        warn!(shard = %shard, epoch = ?epoch, error = %error, "Cancellation recovery scan will retry");
                        scan_failed = true;
                    }
                }
                if scans.is_empty() {
                    delay = if scan_failed { (delay * 2).min(MAX_BACKOFF) } else { RESCAN_INTERVAL };
                    next_scan = Instant::now() + delay;
                }
                false
            }
        };
        if !discover || !scans.is_empty() || !deps.shard_service().is_ready() {
            continue;
        }
        let Ok(assignment) = deps.shard_service().current_assignment() else {
            continue;
        };
        retries.retain(|(owner, _), _| {
            deps.shard_service()
                .check_admission(&owner.agent_id)
                .is_ok()
        });
        scan_failed = false;
        for (shard, epoch) in assignment.shard_epochs {
            let index = index.clone();
            let io = io.clone();
            scans.push(async move {
                let result = bounded_io(
                    &io,
                    "Cancellation recovery scan",
                    index.members(shard, epoch),
                )
                .await;
                (shard, epoch, result)
            });
        }
    }
}

async fn bounded_io<T>(
    io: &Semaphore,
    operation: &str,
    work: impl Future<Output = Result<T, WorkerExecutorError>>,
) -> Result<T, WorkerExecutorError> {
    let _permit = io.acquire().await.expect("recovery I/O is never closed");
    tokio::time::timeout(ATTEMPT_TIMEOUT, work)
        .await
        .map_err(|_| WorkerExecutorError::runtime(format!("{operation} timed out")))?
}

fn check_source_epoch(
    deps: &impl HasShardService,
    owner: &OwnedAgentId,
    epoch: ShardEpoch,
) -> Result<ShardId, WorkerExecutorError> {
    let shards = deps.shard_service();
    shards.check_admission(&owner.agent_id)?;
    let assignment = shards.current_assignment()?;
    let shard = ShardId::from_agent_id(&owner.agent_id, assignment.number_of_shards);
    if assignment.shard_epochs.get(&shard) != Some(&epoch) {
        return Err(WorkerExecutorError::ShardingNotReady);
    }
    Ok(shard)
}

async fn recover_source<Ctx: WorkerCtx>(
    deps: &All<Ctx>,
    index: &Arc<RecoveryIndex>,
    io: &Semaphore,
    owner: &OwnedAgentId,
    fingerprint: AgentFingerprint,
    shard: ShardId,
    epoch: ShardEpoch,
) -> Result<(), WorkerExecutorError> {
    if check_source_epoch(deps, owner, epoch)? != shard {
        return Err(WorkerExecutorError::ShardingNotReady);
    }
    let identity = bounded_io(io, "Cancellation source identity", async {
        deps.worker_service().resolve_agent_identity(owner).await
    })
    .await?;
    if !identity.is_some_and(|identity| identity.fingerprint == fingerprint) {
        let mut guard = index.lock(owner, fingerprint, shard, epoch).await;
        guard
            .remove_if(async {
                let stale = !bounded_io(io, "Cancellation source identity", async {
                    deps.worker_service().resolve_agent_identity(owner).await
                })
                .await?
                .is_some_and(|identity| identity.fingerprint == fingerprint);
                check_source_epoch(deps, owner, epoch)?;
                Ok(stale)
            })
            .await?;
        return Ok(());
    }
    let active = deps.active_agents();
    let mut worker = bounded_io(
        io,
        "Cancellation source acquisition",
        active.get_existing_with_fingerprint(deps, owner, Some(fingerprint)),
    )
    .await?;
    check_source_epoch(deps, owner, epoch)?;
    if worker.oplog().shard_epoch() != Some(epoch) {
        let retirement = tokio::time::timeout(
            ATTEMPT_TIMEOUT,
            worker
                .interrupt_and_retire(InterruptKind::ShardLost, RetirementReason::ShardNotAssigned),
        )
        .await
        .map_err(|_| WorkerExecutorError::runtime("Cancellation source retirement timed out"))?;
        match retirement {
            Ok(()) | Err(WorkerExecutorError::ShardingNotReady) => {}
            Err(error) => return Err(error),
        }
        check_source_epoch(deps, owner, epoch)?;
        worker = bounded_io(
            io,
            "Cancellation source reacquisition",
            active.get_existing_with_fingerprint(deps, owner, Some(fingerprint)),
        )
        .await?;
        if worker.oplog().shard_epoch() != Some(epoch) {
            return Err(WorkerExecutorError::ShardingNotReady);
        }
    }
    // Opening the source above claims its oplog epoch before an empty scan can remove membership.
    let pending = worker.reconcile_dropped_rpcs(epoch).await?;
    let mut attempts = stream::iter(
        pending
            .into_iter()
            .map(|pending| relay_and_acknowledge(deps, &worker, io, pending)),
    )
    .buffer_unordered(CONCURRENCY);
    let mut failed = None;
    while let Some(result) = attempts.next().await {
        if let Err(error) = result {
            failed = Some(error);
        }
    }
    failed.map_or(Ok(()), Err)
}

async fn relay_and_acknowledge<Ctx: WorkerCtx>(
    deps: &All<Ctx>,
    worker: &Worker<Ctx>,
    io: &Semaphore,
    pending: PendingRpcCancellation,
) -> Result<(), WorkerExecutorError> {
    check_source_epoch(
        deps,
        &pending.proof.source.owner,
        pending.proof.source_epoch,
    )?;
    let request = AwaitedRpcRelayRequest {
        agent_id: Some(pending.binding.target.agent_id.into()),
        environment_id: Some(pending.binding.target.environment_id.into()),
        operation: Some(awaited_rpc_relay_request::Operation::Cancel(
            pending.proof.clone().into(),
        )),
    };
    let result = bounded_io(io, "Awaited RPC cancellation", async {
        deps.rpc().relay_awaited_rpc(request).await
    })
    .await?;
    let awaited_rpc_relay_response::Result::Cancelled(disposition) = result else {
        return Err(WorkerExecutorError::invalid_request(
            "Cancellation relay returned no disposition",
        ));
    };
    let disposition = WireDisposition::try_from(disposition)
        .map_err(|_| WorkerExecutorError::invalid_request("Unknown cancellation disposition"))?;
    let disposition = DroppedRpcCancelDisposition::try_from(disposition)
        .map_err(WorkerExecutorError::invalid_request)?;
    worker.acknowledge_dropped_rpc(pending, disposition).await
}

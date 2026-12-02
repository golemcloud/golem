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

//! Helpers that two or more of the `api` test modules use.

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use futures::future::BoxFuture;
use golem_api_grpc::proto::golem::shardmanager::{ShardEpochEntry, ShardId};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    AssignShardsRequest, GetAgentWalletRequest, RevokeShardsRequest, assign_shards_response,
    get_agent_wallet_response, revoke_shards_response,
};
use golem_common::model::oplog::{
    PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{AgentId, OwnedAgentId, PromiseId};
use golem_common::schema::{FromSchema, SchemaValue};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::dsl::spin_until;
use golem_worker_executor::worker::{WorkerDeletionHook, WorkerDeletionStage};
use golem_worker_executor_test_utils::{TestWorkerExecutor, callers};
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

/// The shard manager process every shard push in these tests names.
pub(super) const TEST_SHARD_MANAGER: &str = "5eed0000-0000-4000-8000-000000000001";

/// A deletion hook for one target agent. It counts the stages and claims of the target's
/// deletions, and can hold one stage, fail one stage once, hold the filesystem cleanup, and
/// shorten the unload deadline. Build it with [`DeletionStageHook::observing`] and the `with_*`
/// and `*_at` methods.
pub(super) struct DeletionStageHook {
    target: OwnedAgentId,
    calls: Mutex<HashMap<WorkerDeletionStage, usize>>,
    gated_stage: Option<WorkerDeletionStage>,
    gated_once: AtomicBool,
    entered: Semaphore,
    release: Semaphore,
    fail_once: Mutex<Option<WorkerDeletionStage>>,
    claims: AtomicUsize,
    started_claims: AtomicUsize,
    claim_events: Semaphore,
    cleanup_timeout: Option<Duration>,
    cleanup_gate: bool,
    cleanup_calls: AtomicUsize,
    cleanup_entered: Semaphore,
    cleanup_release: Semaphore,
    first_result: Mutex<Option<BoxFuture<'static, Result<(), WorkerExecutorError>>>>,
}

impl DeletionStageHook {
    /// Counts the stages and claims of the deletions of `target`, and changes nothing.
    pub(super) fn observing(target: OwnedAgentId) -> Self {
        Self {
            target,
            calls: Mutex::new(HashMap::new()),
            gated_stage: None,
            gated_once: AtomicBool::new(false),
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
            fail_once: Mutex::new(None),
            claims: AtomicUsize::new(0),
            started_claims: AtomicUsize::new(0),
            claim_events: Semaphore::new(0),
            cleanup_timeout: None,
            cleanup_gate: false,
            cleanup_calls: AtomicUsize::new(0),
            cleanup_entered: Semaphore::new(0),
            cleanup_release: Semaphore::new(0),
            first_result: Mutex::new(None),
        }
    }

    /// Holds the first deletion that reaches `stage` until [`DeletionStageHook::release`].
    pub(super) fn gated_at(mut self, stage: WorkerDeletionStage) -> Self {
        self.gated_stage = Some(stage);
        self
    }

    /// Fails the first deletion that reaches `stage` with an injected runtime error.
    pub(super) fn failing_once_at(self, stage: WorkerDeletionStage) -> Self {
        *self.fail_once.lock().unwrap() = Some(stage);
        self
    }

    /// Holds every filesystem cleanup of the target until [`DeletionStageHook::release_cleanup`].
    pub(super) fn with_cleanup_gate(mut self) -> Self {
        self.cleanup_gate = true;
        self
    }

    /// Gives the target's unload `timeout` from now instead of the executor's deadline.
    pub(super) fn with_cleanup_timeout(mut self, timeout: Duration) -> Self {
        self.cleanup_timeout = Some(timeout);
        self
    }

    pub(super) async fn wait_until_gated(&self) {
        self.entered.acquire().await.unwrap().forget();
    }

    pub(super) fn release(&self) {
        self.release.add_permits(1);
    }

    pub(super) async fn wait_until_cleanup_gated(&self) -> anyhow::Result<()> {
        self.cleanup_entered.acquire().await?.forget();
        Ok(())
    }

    pub(super) fn release_cleanup(&self) {
        self.cleanup_release.add_permits(1);
    }

    pub(super) fn cleanup_calls(&self) -> usize {
        self.cleanup_calls.load(Ordering::Acquire)
    }

    /// The result of the first deletion of the target, which the executor hands to the hook.
    pub(super) fn take_first_result(
        &self,
    ) -> Option<BoxFuture<'static, Result<(), WorkerExecutorError>>> {
        self.first_result.lock().unwrap().take()
    }

    pub(super) fn calls(&self, stage: WorkerDeletionStage) -> usize {
        self.calls.lock().unwrap().get(&stage).copied().unwrap_or(0)
    }

    pub(super) async fn wait_for_claims(&self, count: u32) {
        self.claim_events
            .acquire_many(count)
            .await
            .unwrap()
            .forget();
    }

    /// The claims of the target so far, and how many of them claimed a started runtime.
    pub(super) fn claims(&self) -> (usize, usize) {
        (
            self.claims.load(Ordering::Acquire),
            self.started_claims.load(Ordering::Acquire),
        )
    }
}

#[async_trait]
impl WorkerDeletionHook for DeletionStageHook {
    fn observe_result(
        &self,
        owned_agent_id: &OwnedAgentId,
        result: BoxFuture<'static, Result<(), WorkerExecutorError>>,
    ) {
        if owned_agent_id == &self.target && self.claims.load(Ordering::Acquire) == 0 {
            self.first_result.lock().unwrap().replace(result);
        }
    }

    fn unload_deadline(&self, owned_agent_id: &OwnedAgentId, deadline: Instant) -> Instant {
        if owned_agent_id == &self.target {
            self.cleanup_timeout
                .map_or(deadline, |timeout| Instant::now() + timeout)
        } else {
            deadline
        }
    }

    async fn before_filesystem_cleanup(&self, owned_agent_id: &OwnedAgentId) {
        if owned_agent_id == &self.target && self.cleanup_gate {
            self.cleanup_calls.fetch_add(1, Ordering::AcqRel);
            self.cleanup_entered.add_permits(1);
            self.cleanup_release.acquire().await.unwrap().forget();
        }
    }

    fn claimed(&self, owned_agent_id: &OwnedAgentId, started: bool) {
        if owned_agent_id == &self.target {
            self.claims.fetch_add(1, Ordering::AcqRel);
            if started {
                self.started_claims.fetch_add(1, Ordering::AcqRel);
            }
            self.claim_events.add_permits(1);
        }
    }

    async fn before_stage(
        &self,
        owned_agent_id: &OwnedAgentId,
        stage: WorkerDeletionStage,
    ) -> Result<(), WorkerExecutorError> {
        if owned_agent_id != &self.target {
            return Ok(());
        }
        *self.calls.lock().unwrap().entry(stage).or_default() += 1;
        if self.gated_stage == Some(stage) && !self.gated_once.swap(true, Ordering::AcqRel) {
            self.entered.add_permits(1);
            self.release.acquire().await.unwrap().forget();
        }
        let mut fail_once = self.fail_once.lock().unwrap();
        if *fail_once == Some(stage) {
            *fail_once = None;
            return Err(WorkerExecutorError::runtime(
                "injected worker deletion stage failure",
            ));
        }
        Ok(())
    }
}

pub(super) async fn get_agent_wallet_cards(
    executor: &TestWorkerExecutor,
    agent_id: &AgentId,
) -> anyhow::Result<Vec<Vec<u8>>> {
    let response = executor
        .client
        .clone()
        .get_agent_wallet(GetAgentWalletRequest {
            agent_id: Some((*agent_id).into()),
            component_owner_account_id: Some(executor.context.account_id.into()),
            environment_id: Some(executor.context.default_environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
        })
        .await?
        .into_inner();
    match response.result {
        Some(get_agent_wallet_response::Result::Success(success)) => Ok(success.wallet_cards),
        Some(get_agent_wallet_response::Result::Failure(error)) => {
            Err(anyhow!("failed to read agent wallet: {error:?}"))
        }
        None => Err(anyhow!("get agent wallet returned no result")),
    }
}

pub(super) fn promise_id_from_value(value: &SchemaValue) -> PromiseId {
    PromiseId::from_value(value).expect("expected a promise ID returned by the guest")
}

/// The test executor runs `ShardManagerServiceSingleShard`, so every agent in
/// these tests lives on shard 0. Moving that one shard moves all of them.
pub(super) async fn revoke_shard_zero(executor: &TestWorkerExecutor) -> anyhow::Result<()> {
    let revoked = executor
        .client
        .clone()
        .revoke_shards(RevokeShardsRequest {
            shard_ids: vec![ShardId { value: 0 }],
            revision: 1,
            incarnation_id: TEST_SHARD_MANAGER.to_string(),
            executor_count: 1,
        })
        .await?
        .into_inner();
    match revoked.result {
        Some(revoke_shards_response::Result::Success(_)) => Ok(()),
        other => bail!("the executor refused the revoke: {other:?}"),
    }
}

/// Hands shard 0 back at `epoch`, so the agents on it are this executor's again.
pub(super) async fn assign_shard_zero(
    executor: &TestWorkerExecutor,
    epoch: u64,
) -> anyhow::Result<()> {
    let assigned = executor
        .client
        .clone()
        .assign_shards(AssignShardsRequest {
            executor_count: 1,
            shard_epochs: vec![ShardEpochEntry {
                shard_id: Some(ShardId { value: 0 }),
                epoch,
            }],
            number_of_shards: 1,
            revision: 2,
            incarnation_id: TEST_SHARD_MANAGER.to_string(),
        })
        .await?
        .into_inner();
    match assigned.result {
        Some(assign_shards_response::Result::Success(_)) => Ok(()),
        other => bail!("the executor refused the assignment: {other:?}"),
    }
}

/// Yields until `agent` is no longer loaded. Fails after `timeout`.
pub(super) async fn wait_until_unloaded(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    timeout: Duration,
) -> anyhow::Result<()> {
    spin_until(timeout, format!("{agent} to be unloaded"), || async {
        Ok(if executor.worker_is_loaded(agent).await {
            Err("still loaded".to_string())
        } else {
            Ok(())
        })
    })
    .await
}

/// Asks `agent` to stop when it is idle, yielding between the asks, until it is no longer
/// loaded. Fails after `timeout`.
pub(super) async fn unload_when_idle(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    timeout: Duration,
) -> anyhow::Result<()> {
    spin_until(timeout, format!("{agent} to unload when idle"), || async {
        if !executor.worker_is_loaded(agent).await {
            return Ok(Ok(()));
        }
        executor.stop_worker_if_idle(agent).await?;
        Ok(Err("still loaded".to_string()))
    })
    .await
}

/// The `AgentInvocationStarted` and `AgentInvocationFinished` entries of `method`, counted as
/// `(started, finished)`. Method names compare with `-` read as `_`.
pub(super) fn method_invocation_pair(
    oplog: &[PublicOplogEntryWithIndex],
    method: &str,
) -> (usize, usize) {
    let is_method = |name: &str| name.replace('-', "_") == method;
    let started = oplog
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(params)
                if matches!(&params.invocation,
                    PublicAgentInvocation::AgentMethodInvocation(invocation)
                        if is_method(&invocation.method_name)))
        })
        .count();
    let finished = oplog
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(params)
                if params.method_name.as_deref().is_some_and(is_method))
        })
        .count();
    (started, finished)
}

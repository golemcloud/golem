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

//! Restarting a test executor on the same storage, so that a test reconstructs its agents.

use crate::{
    AgentInitializationEnqueueGateHandle, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start_customized, start_with_overrides,
    start_with_redis_oplog_config,
};
use anyhow::anyhow;
use golem_common::model::RetryConfig;
use golem_worker_executor::services::golem_config::{
    HttpClientConfig, OplogConfig, SnapshotPolicy,
};
use tokio::task::JoinHandle;

/// How [`TestWorkerExecutor::restart`] tears the old executor down before it starts the new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Teardown {
    /// Drops the executor. This only asks its tasks to stop; the next start waits until the
    /// invocation loops of the dropped executor have exited.
    Drop,
    /// [`TestWorkerExecutor::shutdown_and_wait_for_invocation_loops`], then drops the executor.
    Shutdown,
    /// [`TestWorkerExecutor::release`]: evicts the cached agents and waits until the service
    /// graph is released. Tests on managed XFS roots need it.
    Release,
}

/// The start function, and its arguments, that created an executor.
#[derive(Clone)]
pub(crate) enum StartedWith {
    Customized {
        system_memory_override: Option<u64>,
        retry_override: Option<RetryConfig>,
        snapshot_policy_override: Option<SnapshotPolicy>,
        http_client_override: Option<HttpClientConfig>,
        oplog_config_override: Option<OplogConfig>,
    },
    Overrides(Box<TestExecutorOverrides>),
    RedisOplog(Option<OplogConfig>),
}

impl StartedWith {
    async fn start(
        self,
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
    ) -> anyhow::Result<TestWorkerExecutor> {
        match self {
            StartedWith::Customized {
                system_memory_override,
                retry_override,
                snapshot_policy_override,
                http_client_override,
                oplog_config_override,
            } => {
                start_customized(
                    deps,
                    context,
                    system_memory_override,
                    retry_override,
                    snapshot_policy_override,
                    http_client_override,
                    oplog_config_override,
                )
                .await
            }
            StartedWith::Overrides(overrides) => {
                start_with_overrides(deps, context, *overrides).await
            }
            StartedWith::RedisOplog(oplog_config_override) => {
                start_with_redis_oplog_config(deps, context, oplog_config_override).await
            }
        }
    }
}

impl TestWorkerExecutor {
    /// Tears this executor down as `teardown` says, then starts a new executor on the same
    /// dependencies and test context, with the start function and arguments that created this
    /// one. The new executor uses the same storage, so its agents are reconstructed from their
    /// oplogs.
    ///
    /// Only the executor is torn down: gates, servers and other handles the test holds stay
    /// alive. The new executor authenticates as the test account, also when this handle was
    /// made by [`TestWorkerExecutor::as_caller`].
    ///
    /// Supported for executors created by `start`, `start_with_snapshot_policy`,
    /// `start_with_http_client_config`, `start_with_oplog_config`, `start_customized`,
    /// `start_with_overrides`, `start_with_redis_storage` and `start_with_redis_oplog_config`.
    /// For the others, `restart` fails before it tears anything down.
    pub async fn restart(self, teardown: Teardown) -> anyhow::Result<Self> {
        let started_with = self.started_with.clone().ok_or_else(|| {
            anyhow!(
                "restart does not know the start function of this executor; \
                 tear it down and call that function again"
            )
        })?;
        let deps = self.deps.clone();
        let context = self.context.clone();
        self.tear_down(teardown).await?;
        Box::pin(started_with.start(&deps, &context)).await
    }

    /// Tears this executor down as `teardown` says, then starts a new executor with
    /// `start_with_overrides(deps, context, overrides)`. Use it when the restart changes the
    /// overrides on purpose; the new executor remembers `overrides` for a later
    /// [`TestWorkerExecutor::restart`].
    pub async fn restart_with(
        self,
        teardown: Teardown,
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        let deps = self.deps.clone();
        let context = self.context.clone();
        self.tear_down(teardown).await?;
        Box::pin(start_with_overrides(&deps, &context, overrides)).await
    }

    /// Ends a crash window: aborts the test's own task of a running `invocation` and waits for
    /// it, then restarts as [`TestWorkerExecutor::restart`] does. With [`Teardown::Shutdown`],
    /// the executor shuts down before the task is aborted, so the invocation cannot finish
    /// after the window; with the other teardowns, the abort comes first.
    pub async fn abort_and_restart<T>(
        self,
        invocation: JoinHandle<T>,
        teardown: Teardown,
    ) -> anyhow::Result<Self> {
        let started_with = self.started_with.clone().ok_or_else(|| {
            anyhow!(
                "restart does not know the start function of this executor; \
                 tear it down and call that function again"
            )
        })?;
        let deps = self.deps.clone();
        let context = self.context.clone();
        let teardown = if teardown == Teardown::Shutdown {
            self.shutdown_and_wait_for_invocation_loops().await?;
            Teardown::Drop
        } else {
            teardown
        };
        invocation.abort();
        let _ = invocation.await;
        self.tear_down(teardown).await?;
        Box::pin(started_with.start(&deps, &context)).await
    }

    /// Crashes this executor while an agent is held at `gate`, then restarts it as
    /// [`TestWorkerExecutor::restart`] does: marks the held append or commit to be refused,
    /// shuts the executor down (which fences the oplog, so the refusal takes effect), drops the
    /// gate, and starts the new executor. The gate is dropped before the new executor starts, so
    /// the new executor never meets it.
    pub async fn crash_at_gate(
        self,
        gate: AgentInitializationEnqueueGateHandle,
    ) -> anyhow::Result<Self> {
        gate.abort();
        self.shutdown_and_wait_for_invocation_loops().await?;
        drop(gate);
        self.restart(Teardown::Drop).await
    }

    async fn tear_down(self, teardown: Teardown) -> anyhow::Result<()> {
        match teardown {
            Teardown::Drop => drop(self),
            Teardown::Shutdown => {
                self.shutdown_and_wait_for_invocation_loops().await?;
                drop(self);
            }
            Teardown::Release => self.release().await?,
        }
        Ok(())
    }
}

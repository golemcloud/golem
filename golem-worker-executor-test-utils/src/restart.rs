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
    WorkerExecutorTestDependencies, start_with_overrides, start_with_redis_cache,
};
use anyhow::anyhow;
use tokio::task::JoinHandle;

/// The failure of an append or commit that a test gate refused.
pub(crate) const ABANDONED_CHECKPOINT: &str = "test checkpoint abandoned at executor shutdown";

/// Whether a shutdown failed only because a test gate refused a commit or an append. The refusal
/// ends the status actor of one agent with a panic. The lifecycle actor of that agent then fails
/// if it sends a request to the status actor or waits for a reply. Any other failure, which the
/// executor joins with "; ", is not part of the refusal.
pub fn is_abandoned_checkpoint(failure: &anyhow::Error) -> bool {
    let failure = format!("{failure:#}");
    let status = match failure.strip_prefix("Worker lifecycle actor failed: ") {
        Some(failures) => failures
            .split_once("; worker status actor failed: ")
            .filter(|(lifecycle, _)| {
                lifecycle.contains("Worker state actor for ")
                    && (lifecycle.contains(" dropped a request without replying")
                        || lifecycle.contains(" terminated unexpectedly"))
                    && !lifecycle.contains("; ")
            })
            .map(|(_, status)| status),
        None => failure.strip_prefix("Worker status actor failed: "),
    };
    status.is_some_and(|status| status.contains(ABANDONED_CHECKPOINT) && !status.contains("; "))
}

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
    Overrides(Box<TestExecutorOverrides>),
    RedisCache,
}

impl StartedWith {
    async fn start(
        self,
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
    ) -> anyhow::Result<TestWorkerExecutor> {
        match self {
            StartedWith::Overrides(overrides) => {
                start_with_overrides(deps, context, *overrides).await
            }
            StartedWith::RedisCache => start_with_redis_cache(deps, context).await,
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
    /// `start_with_http_client_config`, `start_with_oplog_config`,
    /// `start_with_overrides` and `start_with_redis_cache`.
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
    ///
    /// A refused commit, or a refused append that the status actor makes, ends that actor with a
    /// panic, which the shutdown can report. That failure is the crash itself; any other shutdown
    /// failure is returned.
    pub async fn crash_at_gate(
        self,
        gate: AgentInitializationEnqueueGateHandle,
    ) -> anyhow::Result<Self> {
        // The first backtrace of a process reads the symbols of the whole test binary. Doing it
        // here keeps that out of the timed shutdown, in which tasks panic.
        let _ = std::backtrace::Backtrace::force_capture().to_string();
        gate.abort();
        if let Err(error) = self.shutdown_and_wait_for_invocation_loops().await {
            anyhow::ensure!(is_abandoned_checkpoint(&error), error);
        }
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

#[cfg(test)]
mod tests {
    use super::{ABANDONED_CHECKPOINT, is_abandoned_checkpoint};
    use anyhow::anyhow;
    use test_r::test;

    #[test]
    fn only_the_refused_checkpoint_of_one_agent_is_an_abandoned_checkpoint() {
        let refused = format!("Worker status actor failed: {ABANDONED_CHECKPOINT}");
        assert!(is_abandoned_checkpoint(&anyhow!(refused.clone())));
        let lost_reply = "Worker state actor for agent dropped a request without replying";
        let lost_actor = "Worker state actor for agent terminated unexpectedly";
        let [with_lost_reply, with_lost_actor] = [lost_reply, lost_actor].map(|lifecycle| {
            format!(
                "Worker lifecycle actor failed: {lifecycle}; \
                 worker status actor failed: {ABANDONED_CHECKPOINT}"
            )
        });
        assert!(is_abandoned_checkpoint(&anyhow!(with_lost_reply.clone())));
        assert!(is_abandoned_checkpoint(&anyhow!(with_lost_actor)));

        for failure in [
            "Worker status actor failed: index out of bounds".to_string(),
            format!("Worker lifecycle actor failed: {ABANDONED_CHECKPOINT}"),
            format!(
                "Worker lifecycle actor failed: unrelated; \
                 worker status actor failed: {ABANDONED_CHECKPOINT}"
            ),
            format!("Worker lifecycle actor failed: {lost_reply}"),
            format!("{with_lost_reply}; {refused}"),
            format!("{refused}; Forwarding oplog actor panicked"),
        ] {
            assert!(
                !is_abandoned_checkpoint(&anyhow!(failure.clone())),
                "{failure}"
            );
        }
    }
}

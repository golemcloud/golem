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

//! `golem:file-lock` through the Golem SQLite VFS: the agent's Store and the Stores of its tool
//! bodies share the locks of SQLite database files. The caller's `sqlite_scenario` method runs
//! each scenario and returns what the agent and its tool calls observed.

use super::support::{CALLER_AGENT_TYPE, RESTART_CALL_TIMEOUT, RustProviderFixture, replay_probe};
use super::*;
use golem_common::model::OwnedAgentId;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::oplog::HostResponseFileLockAcquire;
use golem_common::model::oplog::types::SerializableFileLockError;
use golem_test_framework::dsl::poll_until;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::Teardown;
use test_r::test;

/// The host function that acquires a file lock.
const FILE_LOCK_ACQUIRE_FN: &str = "golem::file-lock::locks::acquire";

/// How long the test waits between two oplog reads while the tool body's acquire starts.
const ACQUIRE_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// An agent that has the `capable-streaming` tool, on its own executor.
struct SqliteOwner {
    fixture: RustProviderFixture,
    agent: ParsedAgentKey,
    worker_id: OwnedAgentId,
}

impl SqliteOwner {
    async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        provider: &PrecompiledComponent,
        caller: &PrecompiledComponent,
        name: &str,
        env: HashMap<String, String>,
    ) -> anyhow::Result<Self> {
        let fixture =
            RustProviderFixture::start(deps, last_unique_id, provider, caller, Default::default())
                .await?;
        fixture.deploy(fixture.provider_deployment());
        let agent = agent_key!(CALLER_AGENT_TYPE, name);
        let worker_id = fixture
            .executor
            .start_agent_with(&fixture.caller.id, agent.clone(), env, Vec::new())
            .await?;
        Ok(Self {
            fixture,
            agent,
            worker_id,
        })
    }

    async fn scenario(&self, scenario: &str) -> anyhow::Result<Vec<String>> {
        within(
            RESTART_CALL_TIMEOUT,
            format!("the `{scenario}` scenario"),
            self.fixture.executor.invoke_and_await_agent(
                &self.fixture.caller,
                &self.agent,
                "sqlite_scenario",
                data_value!(scenario),
            ),
        )
        .await??
        .into_typed()
    }

    /// Replaces the executor by a new one that has no agent in memory.
    async fn restart_the_executor(mut self) -> anyhow::Result<Self> {
        self.fixture.executor = self.fixture.executor.restart(Teardown::Drop).await?;
        Ok(self)
    }

    /// The acquires in the agent's oplog, in order, with the result each one recorded: `None`
    /// for an acquire without an `End`.
    async fn recorded_acquires(
        &self,
    ) -> anyhow::Result<Vec<Option<Result<(), SerializableFileLockError>>>> {
        let executor = &self.fixture.executor;
        executor.commit_oplog(&self.worker_id.agent_id).await?;
        let oplog = executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?;
        oplog
            .starts_of(FILE_LOCK_ACQUIRE_FN)
            .into_iter()
            .map(|start| {
                oplog
                    .call(start.oplog_index)
                    .ends
                    .into_iter()
                    .find_map(|entry| match &entry.entry {
                        PublicOplogEntry::End(end) => end.response.as_ref(),
                        _ => None,
                    })
                    .map(|response| {
                        Ok(HostResponseFileLockAcquire::from_value(response.value())
                            .map_err(|error| anyhow::anyhow!("{error}"))?
                            .result)
                    })
                    .transpose()
            })
            .collect()
    }

    /// The agent's next call loads the agent, and the load replays every earlier call, tool
    /// bodies included. The replay must not fail, and the next call must run.
    async fn the_next_call_runs_after_the_replay(&self) -> anyhow::Result<()> {
        let executor = &self.fixture.executor;
        let next_call = within(
            RESTART_CALL_TIMEOUT,
            "the call after the restart",
            replay_probe(executor, &self.fixture.caller, &self.agent),
        )
        .await;
        let oplog = executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?;
        anyhow::ensure!(
            oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))) == 0,
            "the replay must not fail: {:?}",
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
                .collect::<Vec<_>>()
        );
        assert_eq!(next_call??, "replayed");
        Ok(())
    }
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn sqlite_locks_are_shared_by_the_agent_and_its_tool_bodies_and_replay_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let owner = SqliteOwner::start(
        last_unique_id,
        deps,
        provider,
        caller,
        "sqlite-locks",
        HashMap::new(),
    )
    .await?;

    // The tool body's insert waits for the agent's open transaction and lands after it.
    assert_eq!(
        owner.scenario("agent-holds-tool-waits").await?,
        ["ok", "ok", "agent,tool"]
    );
    // The trapped body's lock ended with its Store: the agent writes without waiting, and its
    // write rolled the trapped body's transaction back.
    assert_eq!(
        owner.scenario("trapped-tool").await?,
        ["error", "ok", "after"]
    );
    // A second connection of the same Store is refused at once and reads beside the writer.
    assert_eq!(
        owner.scenario("two-connections").await?,
        ["busy", "fast", "0", "ok", "a,b"]
    );
    // The request that closes the cycle is refused at once; the other body completes.
    assert_eq!(owner.scenario("cycle").await?, ["busy", "ok", "fast"]);

    let acquires = owner.recorded_acquires().await?;
    assert!(
        acquires.iter().all(Option::is_some),
        "every acquire has its End: {acquires:?}"
    );
    assert_eq!(
        acquires
            .iter()
            .filter(|end| **end == Some(Err(SerializableFileLockError::Cycle)))
            .count(),
        1,
        "one acquire recorded the cycle: {acquires:?}"
    );

    let owner = owner.restart_the_executor().await?;
    owner.the_next_call_runs_after_the_replay().await?;
    assert_eq!(
        owner.recorded_acquires().await?,
        acquires,
        "the replay records no acquire again"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_sqlite_lock_held_beyond_the_wait_bound_makes_the_waiter_busy(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let owner = SqliteOwner::start(
        last_unique_id,
        deps,
        provider,
        caller,
        "sqlite-timeout",
        HashMap::new(),
    )
    .await?;
    // The tool holds the file for 8 s; the agent's write waits for the 5 s bound and is busy.
    assert_eq!(
        owner.scenario("timeout").await?,
        ["ok", "busy", "true", "tool"]
    );
    let acquires = owner.recorded_acquires().await?;
    assert!(
        acquires.contains(&Some(Err(SerializableFileLockError::Timeout))),
        "an acquire recorded the timeout: {acquires:?}"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("5m")]
async fn a_tool_body_waiting_for_the_agents_sqlite_lock_completes_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut checkpoints = PromiseCheckpointServer::start().await?;
    let owner = SqliteOwner::start(
        last_unique_id,
        deps,
        provider,
        caller,
        "sqlite-restart",
        checkpoints.agent_env("CALLER"),
    )
    .await?;
    let key = IdempotencyKey::fresh();
    let invoke = |owner: &SqliteOwner| {
        let executor = owner.fixture.executor.clone();
        let component = owner.fixture.caller.clone();
        let agent = owner.agent.clone();
        let key = key.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &agent,
                    &key,
                    "sqlite_scenario",
                    data_value!("restart-while-tool-waits"),
                )
                .await
        })
    };

    // The agent holds its transaction at the checkpoint, and the tool body's acquire waits.
    let invocation = invoke(&owner);
    let checkpoint = checkpoints.reach("sqlite-agent-holds").await?;
    let what = "the tool body's acquire to start";
    within(
        SETTLE_TIMEOUT,
        what,
        poll_until(SETTLE_TIMEOUT, ACQUIRE_POLL_INTERVAL, what, || async {
            let acquires = owner.recorded_acquires().await?;
            if acquires.last() == Some(&None) {
                Ok(Ok(()))
            } else {
                Ok(Err(format!("acquires: {acquires:?}")))
            }
        }),
    )
    .await??;

    invocation.abort();
    let _ = invocation.await;
    let owner = owner.restart_the_executor().await?;

    // The recovered agent still holds its transaction, so the tool body's repaired acquire
    // waits for the commit after the checkpoint.
    let resumed = invoke(&owner);
    owner
        .fixture
        .executor
        .complete_promise_at(&owner.worker_id, checkpoint.oplog_index)
        .await?;
    let result: Vec<String> = within(RESTART_CALL_TIMEOUT, "the resumed scenario", resumed)
        .await???
        .into_typed()?;
    assert_eq!(result, ["ok", "ok", "agent,tool"]);
    let acquires = owner.recorded_acquires().await?;
    assert!(
        acquires.iter().all(Option::is_some),
        "the waiting acquire got its End under its own Start: {acquires:?}"
    );
    Ok(())
}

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

use super::*;
use golem_common::model::oplog::HostResponseFileLockAcquire;
use golem_common::model::oplog::types::SerializableFileLockError;
use test_r::test;

/// An agent that has the `capable-streaming` tool, on its own executor.
struct SqliteOwner {
    context: TestContext,
    environment_state: Arc<TestEnvironmentStateService>,
    executor: TestWorkerExecutor,
    caller_component: golem_common::model::component::ComponentDto,
    agent: golem_common::model::agent::ParsedAgentKey,
    worker_id: golem_common::model::OwnedAgentId,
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
        let context = TestContext::new(last_unique_id);
        let environment_state = Arc::new(TestEnvironmentStateService::default());
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                environment_state_service: Some(environment_state.clone()),
                ..Default::default()
            },
        )
        .await?;
        let provider_component = executor
            .component_dep(&context.default_environment_id, provider)
            .store()
            .await?;
        let caller_component = executor
            .component_dep(&context.default_environment_id, caller)
            .store()
            .await?;
        let metadata = extract_component_metadata(
            &deps
                .component_directory
                .join(format!("{}.wasm", provider.wasm_name)),
            false,
            true,
        )
        .await?;
        environment_state.set_tool_deployment(
            context.default_environment_id,
            caller_component.id,
            caller_component.revision,
            Some(deployment_state(
                context.account_id,
                provider_component.id,
                provider_component.revision,
                "golem-it:tool-streaming-rust-provider",
                "ToolStreamingCaller",
                metadata.tools,
            )),
        );
        let agent = agent_key!("ToolStreamingCaller", name);
        let worker_id = executor
            .start_agent_with(&caller_component.id, agent.clone(), env, Vec::new())
            .await?;
        Ok(Self {
            context,
            environment_state,
            executor,
            caller_component,
            agent,
            worker_id,
        })
    }

    async fn scenario(&self, scenario: &str) -> anyhow::Result<Vec<String>> {
        tokio::time::timeout(
            Duration::from_secs(60),
            self.executor.invoke_and_await_agent(
                &self.caller_component,
                &self.agent,
                "sqlite_scenario",
                data_value!(scenario),
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("waited 60 s for the `{scenario}` scenario"))??
        .into_typed()
    }

    /// Replaces the executor by a new one that has no agent in memory.
    async fn restart_the_executor(
        self,
        deps: &WorkerExecutorTestDependencies,
    ) -> anyhow::Result<Self> {
        let Self {
            context,
            environment_state,
            executor,
            caller_component,
            agent,
            worker_id,
        } = self;
        drop(executor);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                environment_state_service: Some(environment_state.clone()),
                ..Default::default()
            },
        )
        .await?;
        Ok(Self {
            context,
            environment_state,
            executor,
            caller_component,
            agent,
            worker_id,
        })
    }

    /// The acquires in the agent's oplog, in order, with the result each one recorded: `None`
    /// for an acquire without an `End`.
    async fn recorded_acquires(
        &self,
    ) -> anyhow::Result<Vec<Option<Result<(), SerializableFileLockError>>>> {
        self.executor.commit_oplog(&self.worker_id.agent_id).await?;
        let oplog = self
            .executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?;
        oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start)
                    if start.function_name == "golem::file-lock::locks::acquire" =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .map(|start| {
                oplog
                    .iter()
                    .find_map(|entry| match &entry.entry {
                        PublicOplogEntry::End(end) if end.start_index == start => {
                            end.response.as_ref()
                        }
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
        let next_call = tokio::time::timeout(
            Duration::from_secs(60),
            self.executor.invoke_and_await_agent(
                &self.caller_component,
                &self.agent,
                "replay_probe",
                data_value!(),
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("waited 60 s for the call after the restart"));
        let oplog = self
            .executor
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?;
        anyhow::ensure!(
            oplog
                .iter()
                .all(|entry| !matches!(entry.entry, PublicOplogEntry::Error(_))),
            "the replay must not fail: {:?}",
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
                .collect::<Vec<_>>()
        );
        assert_eq!(next_call??.into_typed::<String>()?, "replayed");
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

    let owner = owner.restart_the_executor(deps).await?;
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
    let (port, _server, mut checkpoints) = start_promise_checkpoint_server().await;
    let owner = SqliteOwner::start(
        last_unique_id,
        deps,
        provider,
        caller,
        "sqlite-restart",
        HashMap::from([(
            "CALLER_PROMISE_CHECKPOINT_PORT".to_string(),
            port.to_string(),
        )]),
    )
    .await?;
    let key = IdempotencyKey::fresh();
    let invoke = |owner: &SqliteOwner| {
        let executor = owner.executor.clone();
        let component = owner.caller_component.clone();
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
    let checkpoint = next_promise_checkpoint(&mut checkpoints, "sqlite-agent-holds").await?;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if owner.recorded_acquires().await?.last() == Some(&None) {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("the tool body's acquire did not start"))??;

    invocation.abort();
    let _ = invocation.await;
    let owner = owner.restart_the_executor(deps).await?;

    // The recovered agent still holds its transaction, so the tool body's repaired acquire
    // waits for the commit after the checkpoint.
    let resumed = invoke(&owner);
    owner
        .executor
        .complete_promise(
            &owner.context.default_environment_id,
            &owner
                .executor
                .promise_id(&owner.worker_id, checkpoint.oplog_idx)
                .await?,
            Vec::new(),
        )
        .await?;
    let result: Vec<String> = tokio::time::timeout(Duration::from_secs(60), resumed)
        .await
        .map_err(|_| anyhow::anyhow!("waited 60 s for the resumed scenario"))???
        .into_typed()?;
    assert_eq!(result, ["ok", "ok", "agent,tool"]);
    let acquires = owner.recorded_acquires().await?;
    assert!(
        acquires.iter().all(Option::is_some),
        "the waiting acquire got its End under its own Start: {acquires:?}"
    );
    Ok(())
}

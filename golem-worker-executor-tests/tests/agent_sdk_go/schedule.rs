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

//! Scheduled invocations from a Go guest: `MethodDef.Schedule` runs a cross-agent
//! call later without the caller waiting, and `Invocation.Cancel` withdraws one
//! that has not started yet and reports `false` for one already cancelled.

use super::go_agent;
use crate::Tracing;
use golem_common::agent_key;
use golem_common::data_value;
use golem_common::model::account::AccountId;
use golem_common::model::caller::Caller;
use golem_test_framework::dsl::{TestDsl, poll_until};
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, WorkerExecutorTestDependencies, callers,
};
use std::collections::HashMap;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_sdk_go")]
    PrecompiledComponent
);

/// How long the test waits for the scheduled increment to run.
const SCHEDULED_RUN_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the test reads the target counter while it waits for the scheduled increment.
const COUNTER_POLL_INTERVAL: Duration = Duration::from_millis(200);
/// How long the test waits, well past the scheduled time, before it checks that a cancelled
/// invocation did not run.
const PAST_SCHEDULED_TIME: Duration = Duration::from_secs(3);

/// A scheduled increment runs on its own: the caller returns immediately and the
/// target counter moves once the scheduled time passes.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_scheduled_invocation_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let scheduler = go_agent(&test, "SchedulerAgent", "go-sched-1", HashMap::new()).await?;
    let counter_key = agent_key!("CounterAgent", "go-sched-target-1");
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let account = callers::account(AccountId::new());
    executor
        .invoke_and_await_agent_as_caller(
            &component,
            &scheduler.key,
            account.clone(),
            "bump",
            data_value!("go-sched-target-1", 500i64),
        )
        .await?;

    // The scheduled call runs on its own schedule, so poll for its effect.
    let value = poll_until(
        SCHEDULED_RUN_TIMEOUT,
        COUNTER_POLL_INTERVAL,
        "the scheduled increment to run",
        || {
            let executor = &executor;
            let component = &component;
            let counter_key = &counter_key;
            async move {
                let value = executor
                    .invoke_and_await_typed::<i64>(component, counter_key, "value", data_value!())
                    .await?;
                Ok(if value >= 1 {
                    Ok(value)
                } else {
                    Err(format!("the counter is {value}"))
                })
            }
        },
    )
    .await?;
    assert_eq!(value, 1, "the scheduled increment should have run");

    // The counter recorded the account that started `bump` as the original caller and the
    // scheduler as the immediate caller, for the schedule and for the run.
    let counter = executor.keyed_agent_id(component.environment_id, &counter_key)?;
    let expected = Caller {
        immediate: callers::agent_in(
            scheduler.id.agent_id,
            scheduler.key.agent_type.clone(),
            executor
                .get_worker_metadata(&scheduler.id)
                .await?
                .fingerprint,
            component.environment_id,
        )
        .immediate,
        ..account
    };
    let recorded = executor
        .recorded_callers(&counter.agent_id)
        .await
        .into_iter()
        .filter(|(name, _)| name.ends_with("increment"))
        .collect::<Vec<_>>();
    assert_eq!(
        recorded
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        ["pending increment", "increment"]
    );
    for (name, recorded) in recorded {
        assert_eq!(recorded, expected, "{name}");
    }
    drop(executor);
    Ok(())
}

/// Cancelling a scheduled invocation before its time arrives prevents it: the
/// target counter never moves.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_scheduled_invocation_can_be_cancelled(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let scheduler = go_agent(&test, "SchedulerAgent", "go-sched-2", HashMap::new()).await?;
    let counter_key = agent_key!("CounterAgent", "go-sched-target-2");
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    // The first cancellation withdraws the invocation; a repeated one finds it
    // already cancelled.
    let cancelled = executor
        .invoke_and_await_typed::<Vec<bool>>(
            &component,
            &scheduler.key,
            "bump-cancelled",
            data_value!("go-sched-target-2", 500i64),
        )
        .await?;
    assert_eq!(cancelled, vec![true, false]);

    // Well past the scheduled time: the cancelled invocation must not have run.
    tokio::time::sleep(PAST_SCHEDULED_TIME).await;
    let value = executor
        .invoke_and_await_typed::<i64>(&component, &counter_key, "value", data_value!())
        .await?;
    drop(executor);

    assert_eq!(value, 0, "the cancelled increment must not have run");
    Ok(())
}

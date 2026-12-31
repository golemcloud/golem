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

//! The Go SDK's promise wrapper: awaiting a promise durably SUSPENDS the worker
//! (it does not spin or return early), and completing it from outside resumes the
//! agent with the payload. Mirrors `api::promise`.

use super::create_promise;
use crate::Tracing;
use anyhow::anyhow;
use golem_common::data_value;
use golem_common::model::AgentStatus;
use golem_common::model::IdempotencyKey;
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
use golem_test_framework::dsl::{GATE_TIMEOUT, TestDsl};
use golem_test_framework::oplog::{OplogRules, OplogView};
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, Teardown, TestExecutorOverrides,
    WorkerExecutorTestDependencies,
};
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_sdk_go")]
    PrecompiledComponent
);

/// A default actor can complete a promise while another invocation awaits it.
#[test]
#[timeout("2m")]
async fn go_default_agent_overlaps_invocations(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let promise = create_promise(&test, "go-overlap").await?;
    let waiting = test.executor.spawn_invoke_and_await(
        &test.component,
        &promise.agent.key,
        "await",
        data_value!(promise.oplog_idx),
    );
    test.executor.wait_for_committed_oplog(
        &promise.agent.id,
        GATE_TIMEOUT,
        "the invocation awaits its promise",
        |entries| entries.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::Start(start) if start.function_name == "golem::api::get_promise_result")),
    ).await?;

    let completed = test
        .executor
        .invoke_and_await_agent(
            &test.component,
            &promise.agent.key,
            "complete",
            data_value!(promise.oplog_idx, "overlapped"),
        )
        .await?
        .into_typed::<bool>()?;
    assert!(
        completed,
        "the completing invocation must run before await returns"
    );
    assert_eq!(waiting.await??.into_typed::<String>()?, "overlapped");
    Ok(())
}

/// Two pending exports reconstruct with their own results after restart.
#[test]
#[timeout("2m")]
async fn go_overlapping_invocations_survive_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    async fn start_pending_invocations(test: &ExecutorTest) -> anyhow::Result<PendingPromises> {
        let promise = create_promise(test, "go-restart-overlap").await?;
        let second_gate = test
            .executor
            .invoke_and_await_agent(&test.component, &promise.agent.key, "create", data_value!())
            .await?
            .into_typed::<i64>()?;
        let first = IdempotencyKey::fresh();
        let second = IdempotencyKey::fresh();
        for (key, gate) in [(&first, promise.oplog_idx), (&second, second_gate)] {
            test.executor
                .invoke_agent_with_key(
                    &test.component,
                    &promise.agent.key,
                    key,
                    "await",
                    data_value!(gate),
                )
                .await?;
        }
        test.executor
            .wait_for_committed_oplog(
                &promise.agent.id,
                GATE_TIMEOUT,
                "both invocations await their promises",
                |entries| entries.starts_of("golem::api::get_promise_result").len() == 2,
            )
            .await?;
        Ok(PendingPromises {
            promise,
            second_gate,
            first,
            second,
        })
    }

    struct PendingPromises {
        promise: super::PromiseTarget,
        second_gate: i64,
        first: IdempotencyKey,
        second: IdempotencyKey,
    }

    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let PendingPromises {
        promise,
        second_gate,
        first,
        second,
    } = start_pending_invocations(&test).await?;
    let executor = test.executor.restart(Teardown::Drop).await?;
    for (key, gate, payload) in [
        (&second, second_gate, "second"),
        (&first, promise.oplog_idx, "first"),
    ] {
        let completed = executor
            .invoke_and_await_agent(
                &test.component,
                &promise.agent.key,
                "complete",
                data_value!(gate, payload),
            )
            .await?
            .into_typed::<bool>()?;
        assert!(completed);
        let value = executor
            .invoke_and_await_agent_with_key(
                &test.component,
                &promise.agent.key,
                key,
                "await",
                data_value!(gate),
            )
            .await?
            .into_typed::<String>()?;
        assert_eq!(
            value, payload,
            "completion order must not swap invocation results"
        );
    }
    for (key, gate, payload) in [
        (&first, promise.oplog_idx, "first"),
        (&second, second_gate, "second"),
    ] {
        let value = executor
            .invoke_and_await_agent_with_key(
                &test.component,
                &promise.agent.key,
                key,
                "await",
                data_value!(gate),
            )
            .await?
            .into_typed::<String>()?;
        assert_eq!(value, payload);
    }
    let oplog = executor
        .get_oplog(&promise.agent.id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        oplog.method_starts("await").len(),
        2,
        "same-key lookups must not admit new invocations"
    );
    OplogRules::of(&oplog)
        .settled_history(|shape| shape)
        .check();
    Ok(())
}

/// The agent creates a promise and awaits it in a second invocation; the worker
/// must reach Suspended rather than returning, and completing the promise through
/// the executor API resumes it with the completed payload.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_promise_suspends_until_completed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    // The executor checks a blocked guest for suspension after `wait_suspend_grace` and then
    // every `wait_suspend_check_interval`. The default interval equals the wait for Suspended
    // below, so a guest that blocks after the first check would never suspend in time.
    let test = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        agent_sdk_go,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            ..Default::default()
        },
    )
    .await?;
    let promise = create_promise(&test, "go-promise-1").await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let mut fiber = executor.spawn_invoke_and_await(
        &component,
        &promise.agent.key,
        "await",
        data_value!(promise.oplog_idx),
    );

    // The await must park the worker rather than complete.
    tokio::select! {
        result = &mut fiber => {
            let invoke_result = result??;
            return Err(anyhow!("await returned instead of suspending: {invoke_result:?}"));
        }
        status = executor.wait_for_status(&promise.agent.id, AgentStatus::Suspended, GATE_TIMEOUT) => {
            status?;
        }
    }

    promise.approve(&executor).await?;

    let awaited = fiber.await??.into_typed::<String>()?;

    executor.check_oplog_is_queryable(&promise.agent.id).await?;
    drop(executor);

    assert_eq!(awaited, "approved");
    Ok(())
}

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

use super::{create_promise, go_agent};
use crate::Tracing;
use golem_api_grpc::proto::golem::worker::log_event;
use golem_common::data_value;
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
use golem_common::model::{AgentStatus, IdempotencyKey};
use golem_common::schema::FromSchema;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::assert_worker_error;
use golem_test_framework::dsl::{GATE_TIMEOUT, SETTLE_TIMEOUT, TestDsl, within};
use golem_test_framework::oplog::{OplogRules, OplogView};
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, WorkerExecutorTestDependencies,
};
use std::collections::HashMap;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_sdk_go")]
    PrecompiledComponent
);

#[test]
#[timeout("2m")]
async fn go_child_cancellation_is_per_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let agent = go_agent(
        &test,
        "GoCancellation",
        "child-cancellation",
        HashMap::new(),
    )
    .await?;
    let mut invocations = Vec::new();
    let mut promises = Vec::new();
    for label in ["Alice", "Bob"] {
        let key = IdempotencyKey::fresh();
        let result = test
            .executor
            .invoke_and_await_agent_with_key(
                &test.component,
                &agent.key,
                &key,
                "background",
                data_value!(label),
            )
            .await?
            .into_typed::<i64>()?;
        promises.push(result);
        invocations.push(
            test.executor
                .external_invocation_key(&agent.id.agent_id, &key, "background")
                .await?,
        );
        test.executor
            .wait_for_committed_oplog(
                &agent.id,
                GATE_TIMEOUT,
                "the child awaits its host promise",
                |entries| {
                    entries.starts_of("golem::api::get_promise_result").len() == promises.len()
                },
            )
            .await?;
    }
    assert!(
        test.executor
            .cancel_invocation(&agent.id, &invocations[0])
            .await?
    );
    let first = test.executor.wait_for_oplog(&agent.id, GATE_TIMEOUT, "Alice's child observes cancellation", |entries| {
        entries.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::Log(log) if log.context == "child-cancelled" && log.message == "Alice"))
    }).await?;
    assert!(!first.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::Log(log) if log.context == "child-cancelled" && log.message == "Bob")));
    assert!(
        test.executor
            .cancel_invocation(&agent.id, &invocations[1])
            .await?
    );
    let settled = test
        .executor
        .wait_for_oplog(
            &agent.id,
            GATE_TIMEOUT,
            "Bob's child observes cancellation",
            |entries| {
                entries.iter().any(|entry| {
                    matches!(&entry.entry,
            PublicOplogEntry::Log(log) if log.context == "child-cancelled" && log.message == "Bob")
                })
            },
        )
        .await?;
    let labels: Vec<_> = settled
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Log(log) if log.context == "child-cancelled" => {
                Some(log.message.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(labels, ["Alice", "Bob"]);
    for promise in promises {
        test.executor
            .complete_promise(
                &test.context.default_environment_id,
                &test
                    .executor
                    .promise_id(&agent.id, OplogIndex::from_u64(promise as u64))
                    .await?,
                b"\"released\"".to_vec(),
            )
            .await?;
    }
    test.executor
        .wait_for_status(&agent.id, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    let oplog = test
        .executor
        .get_oplog(&agent.id, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&oplog)
        .settled_history(|shape| shape)
        .check();
    Ok(())
}

#[derive(Debug, PartialEq, FromSchema)]
struct LockedAdd {
    contended: bool,
    value: i64,
}

#[test]
#[timeout("2m")]
async fn go_mutex_protects_state_across_awaited_rpc(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let agent = go_agent(&test, "PromiseAgent", "mutex-owner", HashMap::new()).await?;
    let first_gate = create_promise(&test, "mutex-first").await?;
    let second_gate = create_promise(&test, "mutex-second").await?;
    let mut output = test.executor.capture_output(&agent.id).await?;
    let first = test.executor.spawn_invoke_and_await(
        &test.component,
        &agent.key,
        "locked-add",
        data_value!("mutex-first", first_gate.oplog_idx, 3i64),
    );
    test.executor.wait_for_committed_oplog(&first_gate.agent.id, GATE_TIMEOUT, "the lock owner awaits its RPC", |entries| {
        entries.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::Start(start) if start.function_name == "golem::api::get_promise_result"))
    }).await?;
    let second = test.executor.spawn_invoke_and_await(
        &test.component,
        &agent.key,
        "locked-add",
        data_value!("mutex-second", second_gate.oplog_idx, 7i64),
    );
    within(
        GATE_TIMEOUT,
        "the second invocation finds the mutex held",
        async {
            while let Some(event) = output.recv().await {
                if let Some(log_event::Event::Log(log)) = event.event
                    && log.context == "mutex"
                    && log.message == "contended"
                {
                    return Ok::<_, anyhow::Error>(());
                }
            }
            anyhow::bail!("the output ended before mutex contention")
        },
    )
    .await??;
    second_gate.approve(&test.executor).await?;
    first_gate.approve(&test.executor).await?;
    assert_eq!(
        first.await??.into_typed::<LockedAdd>()?,
        LockedAdd {
            contended: false,
            value: 3
        }
    );
    assert_eq!(
        second.await??.into_typed::<LockedAdd>()?,
        LockedAdd {
            contended: true,
            value: 10
        }
    );
    let oplog = test
        .executor
        .get_oplog(&agent.id, OplogIndex::INITIAL)
        .await?;
    OplogRules::of(&oplog)
        .settled_history(|shape| shape)
        .check();
    Ok(())
}

#[test]
#[timeout("2m")]
async fn go_child_panic_stops_overlapping_invocations_and_background_work(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] fixture: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let agent = go_agent(&test, "GoCancellation", "child-panic", HashMap::new()).await?;
    let background = IdempotencyKey::fresh();
    let background_promise = test
        .executor
        .invoke_and_await_agent_with_key(
            &test.component,
            &agent.key,
            &background,
            "background",
            data_value!("parked"),
        )
        .await?
        .into_typed::<i64>()?;
    test.executor
        .wait_for_committed_oplog(
            &agent.id,
            GATE_TIMEOUT,
            "the returned invocation retains active host work",
            |entries| entries.starts_of("golem::api::get_promise_result").len() == 1,
        )
        .await?;
    let waiting = test.executor.spawn_invoke_and_await(
        &test.component,
        &agent.key,
        "wait",
        data_value!("completed"),
    );
    test.executor
        .wait_for_committed_oplog(
            &agent.id,
            GATE_TIMEOUT,
            "the overlapping handler enters its cancellation scope",
            |entries| {
                entries.iter().any(|entry| {
                    matches!(&entry.entry,
            PublicOplogEntry::Start(start) if start.function_name.contains("inner"))
                })
            },
        )
        .await?;
    let failure = test
        .executor
        .invoke_and_await_agent(&test.component, &agent.key, "child-panic", data_value!())
        .await
        .expect_err("an unhandled child panic must trap");
    assert_worker_error!(
        failure,
        WorkerExecutorError::InvocationFailed { .. },
        "child panic failure"
    );
    let failure = waiting
        .await?
        .expect_err("the panic must stop the overlapping handler");
    assert_worker_error!(
        failure,
        WorkerExecutorError::InvocationFailed { .. },
        "overlapping invocation failure"
    );
    test.executor
        .wait_for_status(&agent.id, AgentStatus::Failed, SETTLE_TIMEOUT)
        .await?;
    let result = test
        .executor
        .invoke_and_await_agent_with_key(
            &test.component,
            &agent.key,
            &background,
            "background",
            data_value!("parked"),
        )
        .await?;
    assert!(
        result.background_failure().is_some(),
        "the trap must terminate background work too"
    );
    assert_eq!(
        result.into_typed::<i64>()?,
        background_promise,
        "the earlier result remains recorded"
    );
    let oplog = test
        .executor
        .get_oplog(&agent.id, OplogIndex::INITIAL)
        .await?;
    assert!(
        oplog.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::Log(log) if log.message.contains("unhandled child panic"))),
        "the failure must come from the child panic, not a missing result"
    );
    assert!(
        !oplog.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::Log(log) if log.context == "child-cancelled")),
        "a trap must not continue the parked goroutine"
    );
    Ok(())
}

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

//! Cross-agent RPC for the Go SDK: a caller agent invokes a durable ledger agent
//! synchronously (Call) and through a triggered invocation (Trigger +
//! Invocation.AwaitResult), and the
//! ledger's accumulating state confirms the calls reached a real target.

use super::{create_promise, go_agent};
use crate::Tracing;
use golem_common::model::AgentStatus;
use golem_common::schema::{FromSchema, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{AgentResult, SETTLE_TIMEOUT, TestDsl, poll_until, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, Teardown, TestExecutorOverrides,
    WorkerExecutorTestDependencies,
};
use std::collections::HashMap;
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

/// How long a suspended caller gets to be resumed with the result after the promise is
/// completed; the target wakes it, or its `rpc_poll_after` poll resumes it.
const RESUME_TIMEOUT: Duration = Duration::from_secs(45);
/// The host function the guest calls to read the status of the second handle.
const HANDLE_STATUS: &str = "golem::rpc::invocation::status";
/// How long the test waits for the guest to read the second handle's status.
const COLLECTION_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the test reads the caller's oplog while it waits for the status read.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// The report of `invocation-handles` in the `RpcAgent`.
#[derive(Debug, PartialEq, FromSchema)]
#[schema(rename_all = "camelCase")]
struct HandlesReport {
    triggered_status: String,
    cancel_completed: bool,
    rebuilt_value: i64,
    scheduled_status: String,
    cancel_scheduled: bool,
    cancelled_status: String,
    await_cancelled: String,
    value: i64,
}

/// The report of `cancel-running` in the `RpcAgent`.
#[derive(Debug, FromSchema)]
#[schema(rename_all = "camelCase")]
struct CancelRunningReport {
    running_status: String,
    cancel_running: String,
}

/// The report of `collected-handle` in the `RpcAgent`.
#[derive(Debug, PartialEq, FromSchema)]
#[schema(rename_all = "camelCase")]
struct CollectedHandleReport {
    collected: bool,
    pending_at_collection: bool,
    value: String,
    final_status: String,
}

const HANDLES_REPORT_FIELDS: usize = 8;
const CANCEL_RUNNING_REPORT_FIELDS: usize = 2;
const COLLECTED_HANDLE_REPORT_FIELDS: usize = 4;

/// Decodes a guest report record that must have exactly `field_count` fields, as the
/// record's full field list is part of the report.
fn into_report<T: FromSchema>(result: AgentResult, field_count: usize) -> anyhow::Result<T> {
    let Some(SchemaValue::Record { fields }) = result.value() else {
        panic!("expected a report record: {result:?}");
    };
    assert_eq!(
        fields.len(),
        field_count,
        "the report record has exactly the expected fields: {fields:?}"
    );
    result.into_typed()
}

/// Synchronous Call accumulates on the target (same region → same durable ledger
/// instance), and Trigger + Invocation.AwaitResult works and routes by region.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_rpc_sync_and_async_calls(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let rpc = go_agent(&test, "RpcAgent", "go-rpc-1", HashMap::new()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    // Two synchronous calls to the same region accumulate on that ledger instance.
    let r1 = executor
        .invoke_and_await_typed::<i64>(&component, &rpc.key, "call", data_value!("eu", 10i64))
        .await?;
    assert_eq!(r1, 10);

    let r2 = executor
        .invoke_and_await_typed::<i64>(&component, &rpc.key, "call", data_value!("eu", 5i64))
        .await?;
    assert_eq!(r2, 15);

    // A triggered call to a different region, awaited through its handle, hits a
    // fresh ledger instance.
    let r3 = executor
        .invoke_and_await_typed::<i64>(
            &component,
            &rpc.key,
            "trigger-await",
            data_value!("us", 7i64),
        )
        .await?;
    assert_eq!(r3, 7);

    Ok(())
}

/// A Go caller that is still waiting on an RPC when the executor's RPC idle
/// window closes is suspended, and must be resumed into the same call once the
/// target answers.
///
/// The target blocks on a promise, so the test decides when the call returns:
/// it waits for the caller to be suspended mid-call, then completes the promise.
/// A Rust caller in the same position is resumed and returns the result.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_rpc_caller_resumes_after_suspending_mid_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    rpc_caller_resumes_after_suspending_mid_call(last_unique_id, deps, agent_sdk_go, "await-remote")
        .await
}

/// The same through `Trigger` + `Invocation.AwaitResult`.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_trigger_await_caller_resumes_after_suspending_mid_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    rpc_caller_resumes_after_suspending_mid_call(
        last_unique_id,
        deps,
        agent_sdk_go,
        "await-remote-trigger",
    )
    .await
}

async fn rpc_caller_resumes_after_suspending_mid_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_sdk_go: &PrecompiledComponent,
    method: &'static str,
) -> anyhow::Result<()> {
    // A short RPC idle window, so the caller is suspended within seconds.
    let test = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        agent_sdk_go,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.rpc_suspend_after = Duration::from_secs(2);
                config.suspend.rpc_poll_after = Duration::from_secs(1);
            })),
            ..TestExecutorOverrides::default()
        },
    )
    .await?;

    let target_name = format!("go-rpc-suspend-target-{method}");
    let target = create_promise(&test, &target_name).await?;
    let caller = go_agent(
        &test,
        "RpcAgent",
        &format!("go-rpc-suspend-caller-{method}"),
        HashMap::new(),
    )
    .await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let call = executor.spawn_invoke_and_await(
        &component,
        &caller.key,
        method,
        data_value!(target_name, target.oplog_idx),
    );

    // The caller is still inside the RPC, so it outlasts the idle window.
    executor
        .wait_for_status(&caller.id, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;

    target.approve(&executor).await?;

    // Resumption is scheduled rpc_poll_after later; a caller that is never
    // resumed fails here rather than hanging the suite.
    let returned = within(
        RESUME_TIMEOUT,
        "the Go caller, suspended mid-RPC, to be resumed with the result",
        call,
    )
    .await???
    .into_typed::<String>()?;

    executor.check_oplog_is_queryable(&caller.id).await?;
    drop(executor);

    assert_eq!(returned, "approved");
    Ok(())
}

/// Goroutines call several ledgers at once; after a restart the replay serves
/// those calls from the oplog instead of re-issuing them, so a second round
/// leaves every ledger at exactly twice the amount.
#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn go_parallel_rpc_from_goroutines_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let rpc = go_agent(&test, "RpcAgent", "go-rpc-parallel", HashMap::new()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;
    let regions: Vec<String> = (0..8).map(|i| format!("parallel-{i}")).collect();

    let first = executor
        .invoke_and_await_typed::<Vec<i64>>(
            &component,
            &rpc.key,
            "call-parallel",
            data_value!(regions.clone(), 3i64),
        )
        .await?;
    assert_eq!(first, vec![3; 8]);
    executor.check_oplog_is_queryable(&rpc.id).await?;

    let executor = executor.restart(Teardown::Drop).await?;

    let second = executor
        .invoke_and_await_typed::<Vec<i64>>(
            &component,
            &rpc.key,
            "call-parallel",
            data_value!(regions, 3i64),
        )
        .await?;
    assert_eq!(
        second,
        vec![6; 8],
        "replaying the first round must not record on the ledgers again"
    );
    executor.check_oplog_is_queryable(&rpc.id).await?;
    Ok(())
}

/// The Go SDK's invocation handles: a triggered invocation completes and can no
/// longer be cancelled, a handle rebuilt from its ID awaits the same typed
/// result, and an invocation scheduled an hour ahead is cancelled before it
/// starts, so awaiting it fails with the `RemoteCancelled` kind and the counter
/// never sees the scheduled addition.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_invocation_handles(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let rpc = go_agent(&test, "RpcAgent", "go-invocation-handles", HashMap::new()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &rpc.key,
            "invocation-handles",
            data_value!("go-invocation-handles-counter"),
        )
        .await?;
    let report: HandlesReport = into_report(result, HANDLES_REPORT_FIELDS)?;
    executor.check_oplog_is_queryable(&rpc.id).await?;

    assert_eq!(
        report,
        HandlesReport {
            triggered_status: "completed".to_string(),
            cancel_completed: false,
            rebuilt_value: 3,
            scheduled_status: "scheduled".to_string(),
            cancel_scheduled: true,
            cancelled_status: "cancelled".to_string(),
            await_cancelled: "cancelled".to_string(),
            value: 3,
        }
    );

    // The cancelled addition of 100 never ran on the counter.
    let counter_key = agent_key!("CounterAgent", "go-invocation-handles-counter");
    let value = executor
        .invoke_and_await_typed::<i64>(&component, &counter_key, "value", data_value!())
        .await?;
    assert_eq!(value, 3, "only the triggered addition ran");
    Ok(())
}

/// Cancelling an invocation that has already started records its cancel
/// request, and the invocation, which ignores the request, keeps running: it
/// returns once its promise is completed.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_invocation_handle_requests_the_cancel_of_a_running_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let target = create_promise(&test, "go-cancel-running-target").await?;
    let caller = go_agent(
        &test,
        "RpcAgent",
        "go-cancel-running-caller",
        HashMap::new(),
    )
    .await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &caller.key,
            "cancel-running",
            data_value!("go-cancel-running-target", target.oplog_idx),
        )
        .await?;
    let report: CancelRunningReport = into_report(result, CANCEL_RUNNING_REPORT_FIELDS)?;
    executor.check_oplog_is_queryable(&caller.id).await?;

    assert!(
        report.running_status == "running" || report.running_status == "waiting",
        "the await should have started: {}",
        report.running_status
    );
    assert_eq!(report.cancel_running, "requested");

    // The ignored cancel request left the await running: completing its promise
    // lets it finish.
    target.approve(&executor).await?;
    // The target runs its invocations in order, so this one starts only after
    // the await has finished.
    let completed = executor
        .invoke_and_await_typed::<bool>(
            &component,
            &target.agent.key,
            "complete",
            data_value!(target.oplog_idx, "again"),
        )
        .await?;
    assert!(!completed, "the promise was already completed");
    executor.check_oplog_is_queryable(&target.agent.id).await?;
    Ok(())
}

/// The garbage collector releases one handle of an invocation while a second handle built from
/// its ID awaits it. The release neither cancels the invocation nor ends the other await: the
/// await receives the result, and the target runs the invocation once. The guest reads the
/// second handle's status only after the collection, and the promise is completed only after
/// that read, so the collection happens while the await is pending.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_collected_invocation_handle_does_not_cancel_its_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let test = ExecutorTest::start(deps, last_unique_id, agent_sdk_go).await?;
    let target = create_promise(&test, "go-collected-handle-target").await?;
    let caller = go_agent(
        &test,
        "RpcAgent",
        "go-collected-handle-caller",
        HashMap::new(),
    )
    .await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    let collecting = executor.spawn_invoke_and_await(
        &component,
        &caller.key,
        "collected-handle",
        data_value!("go-collected-handle-target", target.oplog_idx),
    );
    // The guest reads the status only after the first handle is collected.
    poll_until(
        COLLECTION_TIMEOUT,
        POLL_INTERVAL,
        "the guest to read the second handle's status",
        || {
            let executor = &executor;
            let caller = &caller;
            async move {
                let oplog = executor.committed_oplog(&caller.id).await?;
                Ok(if oplog.starts_of(HANDLE_STATUS).is_empty() {
                    Err(format!("no {HANDLE_STATUS} Start"))
                } else {
                    Ok(())
                })
            }
        },
    )
    .await?;
    target.approve(&executor).await?;
    let report: CollectedHandleReport =
        into_report(collecting.await??, COLLECTED_HANDLE_REPORT_FIELDS)?;
    executor.check_oplog_is_queryable(&caller.id).await?;

    assert_eq!(
        report,
        CollectedHandleReport {
            collected: true,
            pending_at_collection: true,
            value: "approved".to_string(),
            final_status: "completed".to_string(),
        }
    );
    let awaits = executor
        .committed_oplog(&target.agent.id)
        .await?
        .method_starts("await")
        .len();
    assert_eq!(awaits, 1, "the target ran the awaited invocation once");
    Ok(())
}

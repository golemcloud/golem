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

use crate::Tracing;
use golem_common::model::AgentStatus;
use golem_common::model::oplog::public_oplog_entry::AgentInvocationFinishedParams;
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry, PublicOplogEntryWithIndex};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{
    GATE_TIMEOUT, SETTLE_TIMEOUT, TestDsl, poll_until, spin_until, within,
};
use golem_worker_executor::services::resource_limits::AtomicResourceEntry;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, SharedResourceLimits, TestContext,
    WorkerExecutorTestDependencies, start_with_fuel_tracking, start_with_resource_limits,
};
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);

/// The seconds that `sleep_for` sleeps: 50 ms, which spans several epoch ticks of 10 ms each.
const SLEEP_SECONDS: f64 = 0.05;

/// How often the zero-fuel test checks whether the suspended agent is still loaded.
const UNLOAD_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Extracts the `consumed_fuel` values from all `AgentInvocationFinished`
/// entries in an oplog, in order.
fn consumed_fuel_from_oplog(oplog: &[PublicOplogEntryWithIndex]) -> Vec<i64> {
    oplog
        .iter()
        .filter_map(|e| {
            if let PublicOplogEntry::AgentInvocationFinished(AgentInvocationFinishedParams {
                consumed_fuel,
                ..
            }) = &e.entry
            {
                Some(*consumed_fuel)
            } else {
                None
            }
        })
        .collect()
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn fuel_is_consumed_during_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    // Verifies that consumed_fuel in the oplog is non-zero after a real
    // invocation — i.e. borrow_fuel was called during epoch ticks and the
    // net consumption was recorded correctly.
    let context = TestContext::new(last_unique_id);
    let executor = start_with_fuel_tracking(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_key!("Clocks", "fuel-consumed-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Sleep for 50ms — guaranteed to span multiple epoch ticks (default 10ms each)
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "sleep_for",
            data_value!(SLEEP_SECONDS),
        )
        .await?;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let fuel_values = consumed_fuel_from_oplog(&oplog);

    assert!(
        !fuel_values.is_empty(),
        "expected at least one AgentInvocationFinished entry in oplog"
    );
    assert!(
        fuel_values.iter().any(|&f| f > 0),
        "expected consumed_fuel > 0 after a real invocation, got: {fuel_values:?}"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn zero_fuel_suspends_and_unloads_runnable_constructor(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let entry = Arc::new(AtomicResourceEntry::new(
        0,
        usize::MAX,
        usize::MAX,
        u64::MAX,
        AtomicResourceEntry::UNLIMITED_CONCURRENT_AGENTS,
    ));
    let executor = start_with_resource_limits(
        deps,
        &context,
        Arc::new(SharedResourceLimits(entry.clone())),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    // Clocks::new only stores its name: it is runnable and has no guest wait
    // that could cause voluntary suspension. Do not invoke a sleeping method.
    let agent = agent_key!("Clocks", "zero-fuel-runnable-constructor");
    let worker_id = executor.keyed_agent_id(context.default_environment_id, &agent)?;
    let create = executor.start_agent(&component.id, agent);
    tokio::pin!(create);
    tokio::select! {
        result = &mut create => panic!("zero-fuel construction must remain pending: {result:?}"),
        result = within(SETTLE_TIMEOUT, "the zero-fuel agent to suspend", async {
            spin_until(SETTLE_TIMEOUT, "the zero-fuel agent to exist", || async {
                Ok(if executor.get_worker_metadata_opt(&worker_id).await?.is_none() {
                    Err("the agent has no metadata".to_string())
                } else {
                    Ok(())
                })
            })
            .await?;
            executor.wait_for_status(
                &worker_id, AgentStatus::Suspended, SETTLE_TIMEOUT,
            ).await
        }) => { result??; },
    }

    let owned_agent_id = worker_id.clone();
    poll_until(
        GATE_TIMEOUT,
        UNLOAD_POLL_INTERVAL,
        "the suspended agent to unload",
        || async {
            Ok(if executor.worker_is_loaded(&owned_agent_id).await {
                Err("the agent is loaded".to_string())
            } else {
                Ok(())
            })
        },
    )
    .await?;

    let oplog = within(
        GATE_TIMEOUT,
        "the oplog of the suspended agent",
        executor.get_oplog(&worker_id, OplogIndex::INITIAL),
    )
    .await??;
    assert_eq!(
        consumed_fuel_from_oplog(&oplog).len(),
        0,
        "zero fuel must prevent constructor completion, not suspend after it succeeds"
    );
    assert!(
        !entry.borrow_fuel(1),
        "no account fuel may remain after suspension"
    );
    assert!(
        !executor.worker_is_loaded(&owned_agent_id).await,
        "mandatory fuel suspension must actually unload the instance"
    );
    assert!(
        futures::poll!(&mut create).is_pending(),
        "create must still await the suspended constructor"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn each_invocation_fuel_is_accounted_independently(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    // Verifies that fuel is correctly returned at invocation end and does not
    // leak into the next invocation. Two identical invocations must report
    // approximately equal consumed_fuel (within one fuel_to_borrow unit).
    let context = TestContext::new(last_unique_id);
    let executor = start_with_fuel_tracking(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_key!("Clocks", "fuel-independent-1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Two identical 50ms invocations
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "sleep_for",
            data_value!(SLEEP_SECONDS),
        )
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "sleep_for",
            data_value!(SLEEP_SECONDS),
        )
        .await?;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let fuel_values = consumed_fuel_from_oplog(&oplog);

    // Take the last two entries (skipping the constructor invocation which comes first).
    let last_two: Vec<i64> = fuel_values.into_iter().rev().take(2).collect();
    assert!(
        last_two.len() == 2,
        "expected at least 2 AgentInvocationFinished entries in oplog"
    );
    let (second, first) = (last_two[0], last_two[1]);

    assert!(first > 0, "first invocation must consume fuel, got {first}");
    assert!(
        second > 0,
        "second invocation must consume fuel, got {second}"
    );

    // Both identical invocations should have similar fuel consumption.
    // Variance comes from ±1 epoch tick of scheduler jitter (~10,000 units on a
    // ~50,000 base), so 2× is a generous but realistic bound.
    let ratio = (first as f64 / second as f64).max(second as f64 / first as f64);
    assert!(
        ratio < 2.0,
        "fuel consumption for identical invocations should be similar: first={first} second={second} ratio={ratio:.2}"
    );

    Ok(())
}

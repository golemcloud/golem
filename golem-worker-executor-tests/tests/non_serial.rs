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

//! Agents with `serial = false`. Exercises the `SharedTally` agent of the shared
//! `agent_sdk_rust` component, whose `&self` methods and background work share one agent value.

use crate::Tracing;
use crate::fork::start_with_local_resume_and_snapshot_policy;
use crate::hot_update::wait_for_snapshot_after;
use golem_api_grpc::proto::golem::worker::{
    InputStreamItem, InvocationRequest, StreamDirection, StreamEnd, StreamTerminalAuthor,
    input_stream_item, invocation_request, invocation_response, invocation_session_result,
};
use golem_common::model::AgentStatus;
use golem_common::model::account::AccountId;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::durable_stream::StreamTerminal;
use golem_common::model::oplog::{OplogIndex, PublicAgentInvocation, PublicOplogEntry};
use golem_common::model::{IdempotencyKey, OwnedAgentId, PromiseId};
use golem_common::schema::{FromSchema, SchemaValue, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, callers, start, start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_update_v1")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

async fn invoke<T: FromSchema>(
    executor: &(impl TestDsl + Sync),
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    method: &str,
    params: TypedSchemaValue,
) -> anyhow::Result<T> {
    executor
        .invoke_and_await_agent(component, agent, method, params)
        .await?
        .into_typed::<T>()
}

/// The agent type reports `serial = false`. An invocation and the background work spawned by an
/// earlier invocation update the same agent value, and a real restart replays that value with
/// the additions in the order they ran.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_non_serial_agent_shares_its_value_with_its_background_work(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let serial_of = |type_name: &str| {
        component
            .metadata
            .agent_types
            .iter()
            .find(|agent| agent.declaration.type_name.0 == type_name)
            .map(|agent| agent.declaration.serial)
    };
    assert_eq!(serial_of("SharedTally"), Some(false));
    assert_eq!(serial_of("Tally"), Some(true));

    let agent = agent_key!("SharedTally", context.redis_prefix());
    executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = invoke(
        &executor,
        &component,
        &agent,
        "create_release",
        data_value!(),
    )
    .await?;

    let total: u64 = invoke(
        &executor,
        &component,
        &agent,
        "add_when_released",
        data_value!(Option::<PromiseId>::None, 3u64),
    )
    .await?;
    assert_eq!(total, 3);
    let returned: String = invoke(
        &executor,
        &component,
        &agent,
        "add_in_background",
        data_value!(release.clone(), 4u64),
    )
    .await?;
    assert_eq!(returned, "returned");

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let total: u64 = invoke(
        &executor,
        &component,
        &agent,
        "add_when_released",
        data_value!(Option::<PromiseId>::None, 5u64),
    )
    .await?;
    assert_eq!(total, 12);

    drop(executor);
    let executor = start(deps, &context).await?;
    let total: u64 = invoke(&executor, &component, &agent, "total", data_value!()).await?;
    let additions: Vec<u64> =
        invoke(&executor, &component, &agent, "additions", data_value!()).await?;
    assert_eq!(total, 12);
    assert_eq!(additions, vec![3, 4, 5]);

    drop(executor);
    Ok(())
}

/// Where each `observe_when_released` invocation's `AgentInvocationStarted` and
/// `AgentInvocationFinished` lie in the agent's oplog, with its invocation id as the guest
/// reports it (`<agent uuid>.<id>`), in the order the invocations started.
async fn observed_invocations(
    executor: &impl TestDsl,
    agent_id: &OwnedAgentId,
) -> anyhow::Result<Vec<(String, OplogIndex, Option<OplogIndex>)>> {
    method_invocations(executor, agent_id, "observe_when_released").await
}

/// Where each invocation of `method` has its `AgentInvocationStarted` and its
/// `AgentInvocationFinished` in the agent's oplog, with its invocation id as the guest reports it
/// (`<agent uuid>.<id>`), in the order the invocations started.
async fn method_invocations(
    executor: &impl TestDsl,
    agent_id: &OwnedAgentId,
    method: &str,
) -> anyhow::Result<Vec<(String, OplogIndex, Option<OplogIndex>)>> {
    let oplog = executor.get_oplog(agent_id, OplogIndex::INITIAL).await?;
    let mut invocations: Vec<(golem_common::model::InvocationId, OplogIndex)> = Vec::new();
    for entry in &oplog {
        if let PublicOplogEntry::AgentInvocationStarted(params) = &entry.entry
            && let PublicAgentInvocation::AgentMethodInvocation(call) = &params.invocation
            && call.method_name == method
        {
            invocations.push((call.invocation_id, entry.oplog_index));
        }
    }
    Ok(invocations
        .into_iter()
        .map(|(invocation_id, started)| {
            let finished = oplog
                .iter()
                .find(|entry| {
                    matches!(
                        &entry.entry,
                        PublicOplogEntry::AgentInvocationFinished(params)
                            if params.invocation_id == invocation_id
                    )
                })
                .map(|entry| entry.oplog_index);
            (
                format!("{}.{invocation_id}", agent_id.agent_id),
                started,
                finished,
            )
        })
        .collect())
}

/// S3 acceptance: two invocations of a `serial = false` agent run in one Store at once. A waits
/// on a promise; B starts, runs and returns while A waits. Each one reads its own invocation id
/// and its own caller after its wait, and both update the one agent value. A real restart
/// replays both, in the order they ran.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_second_invocation_runs_and_returns_while_the_first_waits(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = invoke(
        &executor,
        &component,
        &agent,
        "create_release",
        data_value!(),
    )
    .await?;

    let account_a = AccountId::new();
    let account_b = AccountId::new();
    let first = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        let release = release.clone();
        async move {
            executor
                .invoke_and_await_agent_as_caller(
                    &component,
                    &agent,
                    callers::account(account_a),
                    "observe_when_released",
                    data_value!(Some(release), 1u64),
                )
                .await?
                .into_typed::<String>()
        }
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while observed_invocations(&executor, &agent_id).await?.is_empty() {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the first invocation did not start"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // B must not wait for A: A's promise is completed only after B returned.
    let second = tokio::time::timeout(
        Duration::from_secs(30),
        executor.invoke_and_await_agent_as_caller(
            &component,
            &agent,
            callers::account(account_b),
            "observe_when_released",
            data_value!(Option::<PromiseId>::None, 2u64),
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the second invocation waited for the first"))??
    .into_typed::<String>()?;
    assert!(!first.is_finished(), "the first invocation did not wait");

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let first = first.await??;

    let invocations = observed_invocations(&executor, &agent_id).await?;
    assert_eq!(invocations.len(), 2);
    let (a_id, a_started, a_finished) = invocations[0].clone();
    let (b_id, b_started, b_finished) = invocations[1].clone();
    let (a_finished, b_finished) = (
        a_finished.expect("the first invocation finished"),
        b_finished.expect("the second invocation finished"),
    );
    assert!(
        a_started < b_started && b_started < b_finished && b_finished < a_finished,
        "B starts and finishes inside A: A {a_started}..{a_finished}, B {b_started}..{b_finished}"
    );
    let (a_observed_id, a_caller) = first.split_once(' ').expect("id and caller");
    let (b_observed_id, b_caller) = second.split_once(' ').expect("id and caller");
    assert_eq!(a_observed_id, a_id);
    assert_eq!(b_observed_id, b_id);
    assert!(
        a_caller.contains(&account_a.to_string()) && !a_caller.contains(&account_b.to_string()),
        "A reads its own caller: {a_caller}"
    );
    assert!(
        b_caller.contains(&account_b.to_string()) && !b_caller.contains(&account_a.to_string()),
        "B reads its own caller: {b_caller}"
    );

    drop(executor);
    let executor = start(deps, &context).await?;
    let total: u64 = invoke(&executor, &component, &agent, "total", data_value!()).await?;
    let additions: Vec<u64> =
        invoke(&executor, &component, &agent, "additions", data_value!()).await?;
    assert_eq!(total, 3);
    assert_eq!(additions, vec![2, 1]);

    drop(executor);
    Ok(())
}

/// A real restart while A waits: replay hands A over to the invocation loop, still waiting on
/// its promise, so B starts, runs and returns while A waits after the restart too. A then
/// finishes with the result the restarted agent records, and both additions count once.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_recovered_invocation_keeps_waiting_while_a_new_one_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = invoke(
        &executor,
        &component,
        &agent,
        "create_release",
        data_value!(),
    )
    .await?;

    let first_key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &first_key,
            "observe_when_released",
            data_value!(Some(release.clone()), 1u64),
        )
        .await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while observed_invocations(&executor, &agent_id).await?.is_empty() {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the first invocation did not start"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    drop(executor);
    let executor = start(deps, &context).await?;

    // B must not wait for the recovered A: A's promise is completed only after B returned.
    let second: String = tokio::time::timeout(
        Duration::from_secs(30),
        invoke(
            &executor,
            &component,
            &agent,
            "observe_when_released",
            data_value!(Option::<PromiseId>::None, 2u64),
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the second invocation waited for the recovered first one"))??;

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let first = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &first_key,
            "observe_when_released",
            data_value!(Some(release), 1u64),
        )
        .await?
        .into_typed::<String>()?;

    let invocations = observed_invocations(&executor, &agent_id).await?;
    assert_eq!(invocations.len(), 2);
    let (a_id, a_started, a_finished) = invocations[0].clone();
    let (b_id, b_started, b_finished) = invocations[1].clone();
    let (a_finished, b_finished) = (
        a_finished.expect("the first invocation finished"),
        b_finished.expect("the second invocation finished"),
    );
    assert!(
        a_started < b_started && b_started < b_finished && b_finished < a_finished,
        "B starts and finishes inside A: A {a_started}..{a_finished}, B {b_started}..{b_finished}"
    );
    assert_eq!(first.split_once(' ').expect("id and caller").0, a_id);
    assert_eq!(second.split_once(' ').expect("id and caller").0, b_id);
    let total: u64 = invoke(&executor, &component, &agent, "total", data_value!()).await?;
    let additions: Vec<u64> =
        invoke(&executor, &component, &agent, "additions", data_value!()).await?;
    assert_eq!(total, 3);
    assert_eq!(additions, vec![2, 1]);

    drop(executor);
    Ok(())
}

/// Waits until `count` invocations of `method` started.
async fn wait_for_started(
    executor: &impl TestDsl,
    agent_id: &OwnedAgentId,
    method: &str,
    count: usize,
) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while method_invocations(executor, agent_id, method).await?.len() < count {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "{count} invocations of {method} did not start"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

/// The running bound: with `max_running_invocations_per_agent = 2`, a third invocation stays
/// pending while A and B wait, and starts only after A ended.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_third_invocation_waits_for_a_free_running_slot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.limits.max_running_invocations_per_agent = NonZeroUsize::new(2).unwrap();
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release_a: PromiseId = invoke(
        &executor,
        &component,
        &agent,
        "create_release",
        data_value!(),
    )
    .await?;
    let release_b: PromiseId = invoke(
        &executor,
        &component,
        &agent,
        "create_release",
        data_value!(),
    )
    .await?;

    let (key_a, key_b, key_c) = (
        IdempotencyKey::fresh(),
        IdempotencyKey::fresh(),
        IdempotencyKey::fresh(),
    );
    for (key, release, amount) in [
        (&key_a, Some(release_a.clone()), 1u64),
        (&key_b, Some(release_b.clone()), 2u64),
        (&key_c, None, 4u64),
    ] {
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                key,
                "observe_when_released",
                data_value!(release, amount),
            )
            .await?;
    }
    wait_for_started(&executor, &agent_id, "observe_when_released", 2).await?;

    executor
        .complete_promise(&component.environment_id, &release_a, vec![1])
        .await?;
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key_c,
            "observe_when_released",
            data_value!(Option::<PromiseId>::None, 4u64),
        )
        .await?;
    executor
        .complete_promise(&component.environment_id, &release_b, vec![1])
        .await?;
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key_b,
            "observe_when_released",
            data_value!(Some(release_b), 2u64),
        )
        .await?;

    let invocations = observed_invocations(&executor, &agent_id).await?;
    assert_eq!(invocations.len(), 3);
    let finished = |index: usize| invocations[index].2.expect("the invocation finished");
    let (a_finished, b_started, b_finished, c_started) =
        (finished(0), invocations[1].1, finished(1), invocations[2].1);
    assert!(
        a_finished < c_started && b_started < c_started && c_started < b_finished,
        "C starts after A ended and while B waits: A finished {a_finished}, B {b_started}..{b_finished}, C started {c_started}"
    );
    let additions: Vec<u64> =
        invoke(&executor, &component, &agent, "additions", data_value!()).await?;
    assert_eq!(additions, vec![1, 4, 2]);

    drop(executor);
    Ok(())
}

/// A real restart while A and B both wait: replay hands both over, each finishes once with its
/// own addition after its promise is completed, and the next invocation sees both.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn two_recovered_invocations_finish_once_each(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release_a: PromiseId = invoke(
        &executor,
        &component,
        &agent,
        "create_release",
        data_value!(),
    )
    .await?;
    let release_b: PromiseId = invoke(
        &executor,
        &component,
        &agent,
        "create_release",
        data_value!(),
    )
    .await?;
    let (key_a, key_b) = (IdempotencyKey::fresh(), IdempotencyKey::fresh());
    for (key, release, amount) in [(&key_a, &release_a, 1u64), (&key_b, &release_b, 2u64)] {
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                key,
                "observe_when_released",
                data_value!(Some(release.clone()), amount),
            )
            .await?;
    }
    wait_for_started(&executor, &agent_id, "observe_when_released", 2).await?;

    drop(executor);
    let executor = start(deps, &context).await?;

    // B's promise first: completion order differs from start order.
    for (key, release, amount) in [(&key_b, &release_b, 2u64), (&key_a, &release_a, 1u64)] {
        executor
            .complete_promise(&component.environment_id, release, vec![1])
            .await?;
        executor
            .invoke_and_await_agent_with_key(
                &component,
                &agent,
                key,
                "observe_when_released",
                data_value!(Some(release.clone()), amount),
            )
            .await?;
    }

    let additions: Vec<u64> =
        invoke(&executor, &component, &agent, "additions", data_value!()).await?;
    assert_eq!(additions, vec![2, 1]);
    assert_each_invocation_finished_once(&executor, &agent_id).await?;

    // A second restart replays the interleaved history: the same additions in the same order,
    // and no invocation finishes again.
    drop(executor);
    let executor = start(deps, &context).await?;
    let replayed: Vec<u64> =
        invoke(&executor, &component, &agent, "additions", data_value!()).await?;
    assert_eq!(replayed, additions);
    assert_each_invocation_finished_once(&executor, &agent_id).await?;

    drop(executor);
    Ok(())
}

async fn assert_each_invocation_finished_once(
    executor: &TestWorkerExecutor,
    agent_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    let oplog = executor.get_oplog(agent_id, OplogIndex::INITIAL).await?;
    for (id, ..) in observed_invocations(executor, agent_id).await? {
        let finished = oplog
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::AgentInvocationFinished(params)
                        if format!("{}.{}", agent_id.agent_id, params.invocation_id) == id
                )
            })
            .count();
        assert_eq!(finished, 1, "{id} finished once");
    }
    Ok(())
}

/// How an automatic update changes the `serial` flag of an agent type.
#[derive(Clone, Copy, Debug)]
enum SerialFlip {
    /// Serial before the update and `serial = false` after it (`OverlapFlipTest`).
    ToOverlapping,
    /// `serial = false` before the update and serial after it (`OverlapFlipBackTest`).
    ToSerial,
}

/// An automatic update changes the `serial` flag both ways. The update loads the snapshot of
/// the old revision (snapshot-assisted), A and B start on the new revision, and the executor
/// restarts while A waits: replay starts on the old revision and switches at the
/// `SuccessfulUpdate`, which the read of A's start consumes. After the restart, both
/// invocations finish once each, overlapping only when the new revision is not serial.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn invocations_overlap_after_an_update_and_a_restart_when_the_new_revision_is_not_serial(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    serial_flip_survives_a_restart(
        last_unique_id,
        deps,
        agent_update_v1,
        SerialFlip::ToOverlapping,
    )
    .await
}

#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn invocations_stay_serial_after_an_update_and_a_restart_when_the_new_revision_is_serial(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    serial_flip_survives_a_restart(last_unique_id, deps, agent_update_v1, SerialFlip::ToSerial)
        .await
}

async fn serial_flip_survives_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    flip: SerialFlip,
) -> anyhow::Result<()> {
    // Three finished invocations take the snapshot that the update loads.
    let snapshots = SnapshotPolicy::EveryNInvocation { count: 3 };
    let context = TestContext::new(last_unique_id);
    let executor =
        start_with_local_resume_and_snapshot_policy(deps, &context, snapshots.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent = match flip {
        SerialFlip::ToOverlapping => agent_key!("OverlapFlipTest"),
        SerialFlip::ToSerial => agent_key!("OverlapFlipBackTest"),
    };
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release_a: PromiseId = invoke(
        &executor,
        &component,
        &agent,
        "create_release",
        data_value!(),
    )
    .await?;
    let release_b: PromiseId = invoke(
        &executor,
        &component,
        &agent,
        "create_release",
        data_value!(),
    )
    .await?;
    let _: u64 = invoke(
        &executor,
        &component,
        &agent,
        "add_when_released",
        data_value!(None::<PromiseId>, 1u64),
    )
    .await?;
    wait_for_snapshot_after(&executor, &agent_id, OplogIndex::INITIAL).await?;

    let updated = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&agent_id, updated.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&agent_id, updated.revision, Duration::from_secs(30))
        .await?;
    let (key_a, key_b) = (IdempotencyKey::fresh(), IdempotencyKey::fresh());
    for (key, release, amount) in [(&key_a, &release_a, 3u64), (&key_b, &release_b, 4u64)] {
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                key,
                "add_when_released",
                data_value!(Some(release.clone()), amount),
            )
            .await?;
    }
    let started_before_restart = match flip {
        SerialFlip::ToOverlapping => 2,
        SerialFlip::ToSerial => 1,
    };
    wait_for_started(
        &executor,
        &agent_id,
        "add_when_released",
        1 + started_before_restart,
    )
    .await?;

    drop(executor);
    let executor = start_with_local_resume_and_snapshot_policy(deps, &context, snapshots).await?;

    // B's promise first: on the overlapping revision B finishes while A still waits.
    let order = match flip {
        SerialFlip::ToOverlapping => [(&key_b, &release_b, 4u64), (&key_a, &release_a, 3u64)],
        SerialFlip::ToSerial => [(&key_a, &release_a, 3u64), (&key_b, &release_b, 4u64)],
    };
    for (key, release, amount) in order {
        executor
            .complete_promise(&component.environment_id, release, vec![1])
            .await?;
        executor
            .invoke_and_await_agent_with_key(
                &component,
                &agent,
                key,
                "add_when_released",
                data_value!(Some(release.clone()), amount),
            )
            .await?;
    }

    let additions: Vec<u64> =
        invoke(&executor, &component, &agent, "additions", data_value!()).await?;
    let invocations = method_invocations(&executor, &agent_id, "add_when_released").await?;
    let [
        _,
        (_, a_started, Some(a_finished)),
        (_, b_started, Some(b_finished)),
    ] = invocations.as_slice()
    else {
        anyhow::bail!("three finished invocations of add_when_released: {invocations:?}");
    };
    match flip {
        SerialFlip::ToOverlapping => {
            assert_eq!(additions, vec![1, 4, 3]);
            assert!(
                b_started < a_finished && b_finished < a_finished,
                "B starts and finishes while A waits"
            );
        }
        SerialFlip::ToSerial => {
            assert_eq!(additions, vec![1, 3, 4]);
            assert!(a_finished < b_started, "B starts only after A finished");
        }
    }
    assert!(a_started < b_started);

    drop(executor);
    Ok(())
}

/// The serial gate on a default agent: `Tally` keeps `serial = true`, so B starts only after A
/// ended, even though A waits on a promise.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_serial_agent_starts_the_next_invocation_after_the_first_ends(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("Tally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = invoke(
        &executor,
        &component,
        &agent,
        "create_release",
        data_value!(),
    )
    .await?;
    let (key_a, key_b) = (IdempotencyKey::fresh(), IdempotencyKey::fresh());
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key_a,
            "add_when_released",
            data_value!(Some(release.clone()), 1u64),
        )
        .await?;
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key_b,
            "add_when_released",
            data_value!(Option::<PromiseId>::None, 2u64),
        )
        .await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !executor
        .get_oplog(&agent_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .any(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(params)
                    if matches!(&params.invocation, PublicAgentInvocation::AgentMethodInvocation(call)
                        if call.method_name == "add_when_released")
            )
        })
    {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the first invocation did not start"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let second: u64 = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key_b,
            "add_when_released",
            data_value!(Option::<PromiseId>::None, 2u64),
        )
        .await?
        .into_typed()?;
    assert_eq!(second, 3, "B ran after A added its amount");

    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let position = |matches: &dyn Fn(&PublicOplogEntry) -> bool| {
        oplog
            .iter()
            .filter(|entry| matches(&entry.entry))
            .map(|entry| entry.oplog_index)
            .collect::<Vec<_>>()
    };
    let started = position(&|entry| {
        matches!(entry, PublicOplogEntry::AgentInvocationStarted(params)
            if matches!(&params.invocation, PublicAgentInvocation::AgentMethodInvocation(call)
                if call.method_name == "add_when_released"))
    });
    let settled = position(&|entry| matches!(entry, PublicOplogEntry::AgentInvocationSettled(_)));
    assert_eq!(started.len(), 2);
    assert!(
        settled
            .iter()
            .any(|index| started[0] < *index && *index < started[1]),
        "B starts after A settled: started {started:?}, settled {settled:?}"
    );

    drop(executor);
    Ok(())
}

/// Both invocations wait on long timers, so the agent suspends and unloads. A call that arrives
/// while it is suspended loads it and returns without waiting for the timers. The agent wakes at
/// the earlier deadline and each invocation resumes its own wait.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn two_invocations_on_long_timers_suspend_and_both_resume(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let started = tokio::time::Instant::now();
    let (key_a, key_b) = (IdempotencyKey::fresh(), IdempotencyKey::fresh());
    // B's deadline is the later one, but B starts first.
    for (key, secs, amount) in [(&key_b, 20u64, 2u64), (&key_a, 12u64, 1u64)] {
        executor
            .invoke_agent_with_key(
                &component,
                &agent,
                key,
                "add_after_sleep",
                data_value!(secs, amount),
            )
            .await?;
    }
    wait_for_started(&executor, &agent_id, "add_after_sleep", 2).await?;
    executor
        .wait_for_status(&agent_id, AgentStatus::Suspended, Duration::from_secs(15))
        .await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while executor.worker_is_loaded(&agent_id).await {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("the suspended agent did not unload"))?;
    anyhow::ensure!(
        started.elapsed() < Duration::from_secs(12),
        "the agent suspended only after the earlier deadline"
    );

    let total: u64 = tokio::time::timeout(
        Duration::from_secs(10),
        invoke(&executor, &component, &agent, "total", data_value!()),
    )
    .await
    .map_err(|_| anyhow::anyhow!("a call to the suspended agent waited for the timers"))??;
    assert_eq!(total, 0);

    let a: u64 = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key_a,
            "add_after_sleep",
            data_value!(12u64, 1u64),
        )
        .await?
        .into_typed()?;
    let b: u64 = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key_b,
            "add_after_sleep",
            data_value!(20u64, 2u64),
        )
        .await?
        .into_typed()?;
    assert_eq!((a, b), (1, 3));
    assert!(started.elapsed() >= Duration::from_secs(20));
    let additions: Vec<u64> =
        invoke(&executor, &component, &agent, "additions", data_value!()).await?;
    assert_eq!(additions, vec![1, 2]);

    drop(executor);
    Ok(())
}

/// A trap in B stops every running invocation: A, which waits on a promise, ends with B's trap
/// too, instead of running on or waiting for ever. The `Error` of the trap names B, whose code
/// trapped, and the agent fails.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_trap_in_one_invocation_stops_every_running_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = invoke(
        &executor,
        &component,
        &agent,
        "create_release",
        data_value!(),
    )
    .await?;
    let a = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    "add_when_released",
                    data_value!(Some(release), 1u64),
                )
                .await
        }
    });
    wait_for_started(&executor, &agent_id, "add_when_released", 1).await?;

    let b = executor
        .invoke_and_await_agent(
            &component,
            &agent,
            "trap_when_released",
            data_value!(Option::<PromiseId>::None),
        )
        .await
        .expect_err("B traps");
    assert!(
        b.to_string().contains("trap_when_released traps"),
        "B gets its trap: {b}"
    );
    let a = tokio::time::timeout(Duration::from_secs(30), a)
        .await
        .map_err(|_| anyhow::anyhow!("A kept waiting after B's trap"))??
        .expect_err("B's trap stops A");
    assert!(
        a.to_string().contains("trap_when_released traps"),
        "A gets B's trap: {a}"
    );

    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let started = |method: &str| {
        oplog
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                    PublicAgentInvocation::AgentMethodInvocation(call)
                        if call.method_name == method =>
                    {
                        Some((call.invocation_id, entry.oplog_index))
                    }
                    _ => None,
                },
                _ => None,
            })
            .expect("the invocation started")
    };
    let (_, a_started) = started("add_when_released");
    let (b_invocation, _) = started("trap_when_released");
    // The trap names B, and the agent retries from the start of the oldest invocation, A.
    let errors = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Error(params) => Some((params.invocation_id, params.retry_from)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(errors, vec![(Some(b_invocation), a_started)]);
    let metadata = executor.get_worker_metadata(&agent_id).await?;
    assert_eq!(metadata.status, AgentStatus::Failed);

    drop(executor);
    Ok(())
}

/// An interrupt while A and B both wait stops both: each waiter gets the interrupt.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn an_interrupt_stops_every_running_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let release: PromiseId = invoke(
        &executor,
        &component,
        &agent,
        "create_release",
        data_value!(),
    )
    .await?;
    let waiters = [1u64, 2u64].map(|amount| {
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        let release = release.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    "add_when_released",
                    data_value!(Some(release), amount),
                )
                .await
        })
    });
    wait_for_started(&executor, &agent_id, "add_when_released", 2).await?;

    executor.interrupt(&agent_id).await?;
    for (amount, waiter) in [1u64, 2u64].into_iter().zip(waiters) {
        let result = tokio::time::timeout(Duration::from_secs(30), waiter)
            .await
            .map_err(|_| {
                anyhow::anyhow!("invocation {amount} kept waiting after the interrupt")
            })??;
        let error = result.expect_err("the interrupt stops the invocation");
        assert!(
            error.to_string().contains("Interrupted via the Golem API"),
            "invocation {amount} gets the interrupt: {error}"
        );
    }

    drop(executor);
    Ok(())
}

/// An HTTP server that holds the response to its first request until `release` is notified.
struct HeldHttpServer {
    url: String,
    /// Notified once the server has read the request.
    received: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

async fn start_held_http_server() -> anyhow::Result<HeldHttpServer> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let received = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    tokio::spawn({
        let received = received.clone();
        let release = release.clone();
        async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut buffer).await {
                    Ok(0) | Err(_) => return,
                    Ok(read) => request.extend_from_slice(&buffer[..read]),
                }
            }
            received.notify_one();
            release.notified().await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await;
        }
    });
    Ok(HeldHttpServer {
        url: format!("http://127.0.0.1:{port}/"),
        received,
        release,
    })
}

/// A waits on a long timer, which alone would suspend the agent, while B's HTTP request is in
/// flight. B's active request keeps the agent loaded and running; once B returns, A's wait
/// suspends the agent, and A resumes at its deadline.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn an_active_invocation_keeps_the_agent_from_suspending(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.suspend_after = Duration::from_secs(1);
                config.suspend.wait_suspend_grace = Duration::from_millis(200);
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let server = start_held_http_server().await?;
    let received = server.received.notified();
    let (key_a, key_b) = (IdempotencyKey::fresh(), IdempotencyKey::fresh());
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key_a,
            "add_after_sleep",
            data_value!(10u64, 1u64),
        )
        .await?;
    wait_for_started(&executor, &agent_id, "add_after_sleep", 1).await?;
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key_b,
            "add_after_http",
            data_value!(server.url.clone(), 2u64),
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(30), received)
        .await
        .map_err(|_| anyhow::anyhow!("B's request did not arrive"))?;

    // A alone on its timer may suspend the agent before B starts; count only later suspensions.
    let suspensions = || async {
        anyhow::Ok(
            executor
                .get_oplog(&agent_id, OplogIndex::INITIAL)
                .await?
                .iter()
                .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Suspend(_)))
                .count(),
        )
    };
    let suspended_before = suspensions().await?;
    let loads = executor.instance_load_count(&agent_id.agent_id);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        assert!(executor.worker_is_loaded(&agent_id).await);
        assert_eq!(
            executor.get_worker_metadata(&agent_id).await?.status,
            AgentStatus::Running
        );
        assert_eq!(
            suspensions().await?,
            suspended_before,
            "the agent suspended while B's request was in flight"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(executor.instance_load_count(&agent_id.agent_id), loads);

    server.release.notify_one();
    let b: u64 = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key_b,
            "add_after_http",
            data_value!(server.url.clone(), 2u64),
        )
        .await?
        .into_typed()?;
    assert_eq!(b, 2);
    executor
        .wait_for_status(&agent_id, AgentStatus::Suspended, Duration::from_secs(5))
        .await?;
    let a: u64 = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key_a,
            "add_after_sleep",
            data_value!(10u64, 1u64),
        )
        .await?
        .into_typed()?;
    assert_eq!(a, 3);
    assert!(executor.instance_load_count(&agent_id.agent_id) > loads);

    drop(executor);
    Ok(())
}

/// B's HTTP request fails, and B waits out a long retry backoff inside the call. A starts,
/// runs and returns meanwhile; B then sends again under the same `Start` and returns. Only B
/// retries: the failures are in-function retries, not traps of the agent.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_sibling_runs_while_an_invocation_waits_out_a_retry_backoff(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        crate::background_work::trap_retry_overrides(Duration::from_secs(5)),
    )
    .await?;
    let server = crate::background_work::start_flaky_http_server(1).await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent = agent_key!("SharedTally", context.redis_prefix());
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    let key_b = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &key_b,
            "add_after_http",
            data_value!(server.url.clone(), 2u64),
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(30), async {
        while server.connections.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("B's first request did not arrive"))?;

    let a: u64 = tokio::time::timeout(
        Duration::from_secs(3),
        invoke(
            &executor,
            &component,
            &agent,
            "add_when_released",
            data_value!(Option::<PromiseId>::None, 1u64),
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("A waited for B's retry backoff"))??;
    assert_eq!(a, 1);
    assert_eq!(
        server.connections.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "B is still in its backoff when A returns"
    );

    let b: u64 = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key_b,
            "add_after_http",
            data_value!(server.url.clone(), 2u64),
        )
        .await?
        .into_typed()?;
    assert_eq!(b, 3);
    assert_eq!(
        server.connections.load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    let errors = executor
        .get_oplog(&agent_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter_map(|entry| match entry.entry {
            PublicOplogEntry::Error(params) => Some(params),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].error.contains("in-function retry") && errors[0].retry_at.is_some(),
        "the failure is an in-function retry of B's request: {errors:?}"
    );

    drop(executor);
    Ok(())
}

/// Asserts that `inner` started after `outer` started and finished before `outer` finished, each
/// given as the `AgentInvocationStarted` and `AgentInvocationFinished` of one invocation.
fn assert_runs_inside(
    outer: &(String, OplogIndex, Option<OplogIndex>),
    inner: &(String, OplogIndex, Option<OplogIndex>),
) {
    let (outer_started, outer_finished) = (outer.1, outer.2.expect("the outer one finished"));
    let (inner_started, inner_finished) = (inner.1, inner.2.expect("the inner one finished"));
    assert!(
        outer_started < inner_started
            && inner_started < inner_finished
            && inner_finished < outer_finished,
        "{} starts and finishes inside {}: {outer_started}..{outer_finished} and \
         {inner_started}..{inner_finished}",
        inner.0,
        outer.0
    );
}

/// A method with a stream input waits for its next item while a sibling starts, runs and
/// returns. The input then ends and the stream method returns the sum. A real restart replays
/// both, in the order they added.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_stream_input_invocation_waits_while_a_sibling_runs_and_returns(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let tally_name = context.redis_prefix();
    let tally = agent_key!("SharedTally", tally_name.clone());
    let tally_id = executor.start_agent(&component.id, tally.clone()).await?;
    let caller = agent_key!("SharedTallyStreamCaller", tally_name.clone());
    let input_release: PromiseId = invoke(
        &executor,
        &component,
        &caller,
        "create_release",
        data_value!(),
    )
    .await?;

    let streaming = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let caller = caller.clone();
        let input_release = input_release.clone();
        let tally_name = tally_name.clone();
        async move {
            invoke::<u64>(
                &executor,
                &component,
                &caller,
                "add_stream",
                data_value!(tally_name, 1u64, input_release, vec![2u64, 3u64]),
            )
            .await
        }
    });
    wait_for_started(&executor, &tally_id, "add_stream", 1).await?;

    // The sibling must not wait for the stream method: its input ends only after the sibling
    // returned.
    let total: u64 = tokio::time::timeout(
        Duration::from_secs(30),
        invoke(
            &executor,
            &component,
            &tally,
            "add_when_released",
            data_value!(Option::<PromiseId>::None, 10u64),
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the sibling waited for the stream method"))??;
    assert_eq!(total, 10);
    assert!(!streaming.is_finished(), "the stream method did not wait");

    executor
        .complete_promise(&component.environment_id, &input_release, vec![1])
        .await?;
    assert_eq!(streaming.await??, 16);

    let streams = method_invocations(&executor, &tally_id, "add_stream").await?;
    let siblings = method_invocations(&executor, &tally_id, "add_when_released").await?;
    assert_eq!((streams.len(), siblings.len()), (1, 1));
    assert_runs_inside(&streams[0], &siblings[0]);

    drop(executor);
    let executor = start(deps, &context).await?;
    let additions: Vec<u64> =
        invoke(&executor, &component, &tally, "additions", data_value!()).await?;
    assert_eq!(additions, vec![10, 6]);

    drop(executor);
    Ok(())
}

/// Two methods with a stream result overlap after their exports returned: A's producer waits on
/// a promise, so A stays in flight while B starts, streams all its items and finishes. A then
/// streams its items and finishes after B. A real restart replays both terminals where they lie.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn two_stream_result_invocations_overlap_and_finish_in_either_order(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let tally_name = context.redis_prefix();
    let tally = agent_key!("SharedTally", tally_name.clone());
    let tally_id = executor.start_agent(&component.id, tally.clone()).await?;
    let release: PromiseId = invoke(
        &executor,
        &component,
        &tally,
        "create_release",
        data_value!(),
    )
    .await?;
    let caller_a = agent_key!("SharedTallyStreamCaller", format!("{tally_name}-a"));
    let caller_b = agent_key!("SharedTallyStreamCaller", format!("{tally_name}-b"));

    let first = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let release = release.clone();
        let tally_name = tally_name.clone();
        async move {
            invoke::<Vec<u64>>(
                &executor,
                &component,
                &caller_a,
                "collect_count",
                data_value!(tally_name, Some(release), 2u64),
            )
            .await
        }
    });
    wait_for_started(&executor, &tally_id, "count_to", 1).await?;

    let second: Vec<u64> = tokio::time::timeout(
        Duration::from_secs(30),
        invoke(
            &executor,
            &component,
            &caller_b,
            "collect_count",
            data_value!(tally_name.clone(), Option::<PromiseId>::None, 3u64),
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the second stream method waited for the first"))??;
    assert_eq!(second, vec![1, 2, 3]);
    assert!(!first.is_finished(), "the first stream method did not wait");

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    assert_eq!(first.await??, vec![1, 2]);

    let invocations = method_invocations(&executor, &tally_id, "count_to").await?;
    assert_eq!(invocations.len(), 2);
    assert_runs_inside(&invocations[0], &invocations[1]);

    drop(executor);
    let executor = start(deps, &context).await?;
    let additions: Vec<u64> =
        invoke(&executor, &component, &tally, "additions", data_value!()).await?;
    assert_eq!(additions, vec![3, 2]);

    drop(executor);
    Ok(())
}

/// A real restart while a method with a stream input waits for its next item: replay hands the
/// stream method over to the invocation loop, still waiting, so a sibling starts, runs and
/// returns. The input then ends and the stream method returns the sum it read before and after
/// the restart, once.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_recovered_stream_input_invocation_keeps_waiting_while_a_sibling_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let tally_name = context.redis_prefix();
    let tally = agent_key!("SharedTally", tally_name.clone());
    let tally_id = executor.start_agent(&component.id, tally.clone()).await?;
    let caller = agent_key!("SharedTallyStreamCaller", tally_name.clone());
    let input_release: PromiseId = invoke(
        &executor,
        &component,
        &caller,
        "create_release",
        data_value!(),
    )
    .await?;
    let key = IdempotencyKey::fresh();
    let params = || {
        data_value!(
            tally_name.clone(),
            1u64,
            input_release.clone(),
            vec![2u64, 3u64]
        )
    };
    executor
        .invoke_agent_with_key(&component, &caller, &key, "add_stream", params())
        .await?;
    wait_for_started(&executor, &tally_id, "add_stream", 1).await?;

    drop(executor);
    let executor = start(deps, &context).await?;

    let total: u64 = tokio::time::timeout(
        Duration::from_secs(30),
        invoke(
            &executor,
            &component,
            &tally,
            "add_when_released",
            data_value!(Option::<PromiseId>::None, 10u64),
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the sibling waited for the recovered stream method"))??;
    assert_eq!(total, 10);

    executor
        .complete_promise(&component.environment_id, &input_release, vec![1])
        .await?;
    let sum: u64 = executor
        .invoke_and_await_agent_with_key(&component, &caller, &key, "add_stream", params())
        .await?
        .into_typed()?;
    assert_eq!(sum, 16);

    let streams = method_invocations(&executor, &tally_id, "add_stream").await?;
    let siblings = method_invocations(&executor, &tally_id, "add_when_released").await?;
    assert_eq!((streams.len(), siblings.len()), (1, 1));
    assert_runs_inside(&streams[0], &siblings[0]);
    let additions: Vec<u64> =
        invoke(&executor, &component, &tally, "additions", data_value!()).await?;
    assert_eq!(additions, vec![10, 6]);

    drop(executor);
    Ok(())
}

/// Every invocation waits: one for its next item of an external stream input, one on a promise.
/// The agent suspends, and no timer wakes it. The next input item wakes it and the stream method
/// returns; the promise then wakes the other one.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_stream_input_wait_and_a_promise_wait_suspend_the_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.suspend_after = Duration::from_secs(1);
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let tally_name = context.redis_prefix();
    let tally = agent_key!("SharedTally", tally_name.clone());
    let tally_id = executor.start_agent(&component.id, tally.clone()).await?;
    let release: PromiseId = invoke(
        &executor,
        &component,
        &tally,
        "create_release",
        data_value!(),
    )
    .await?;

    let caller = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("SharedTallyStreamCaller", tally_name.clone()),
    );
    let fingerprint = executor.get_worker_metadata(&tally_id).await?.fingerprint.0;
    let (frames, mut responses, accepted) = crate::rpc::open_raw_session(
        &executor,
        crate::rpc::origin_observer_start(
            &executor,
            &component,
            &tally_id,
            &caller,
            "SharedTallyStreamCaller",
            fingerprint,
            &IdempotencyKey::fresh(),
            "add_stream",
        ),
    )
    .await?;
    wait_for_started(&executor, &tally_id, "add_stream", 1).await?;
    let waiting = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let tally = tally.clone();
        let release = release.clone();
        async move {
            invoke::<u64>(
                &executor,
                &component,
                &tally,
                "add_when_released",
                data_value!(Some(release), 10u64),
            )
            .await
        }
    });
    wait_for_started(&executor, &tally_id, "add_when_released", 1).await?;
    executor
        .wait_for_status(&tally_id, AgentStatus::Suspended, Duration::from_secs(30))
        .await?;
    let loads = executor.instance_load_count(&tally_id.agent_id);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        executor.instance_load_count(&tally_id.agent_id),
        loads,
        "the agent resumed before its input arrived"
    );

    let stream_id = accepted.stream_mappings[0]
        .handle
        .as_ref()
        .unwrap()
        .stream_id;
    let items = [1u64, 2, 3];
    for (sequence, item) in items.into_iter().enumerate() {
        frames
            .send(InvocationRequest {
                request: Some(invocation_request::Request::InputItem(InputStreamItem {
                    transport_stream_id: 1,
                    sequence: sequence as u64,
                    durable_stream_id: stream_id,
                    epoch: accepted.epoch,
                    payload: Some(input_stream_item::Payload::Value(
                        SchemaValue::U64(item)
                            .try_into()
                            .map_err(anyhow::Error::msg)?,
                    )),
                })),
            })
            .await?;
    }
    frames
        .send(InvocationRequest {
            request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                transport_stream_id: 1,
                producer_sequence: items.len() as u64,
                direction: StreamDirection::Input as i32,
                authored_by: StreamTerminalAuthor::Guest as i32,
                outcome: Some(StreamTerminal::Finished.try_into().unwrap()),
                durable_stream_id: stream_id,
                epoch: accepted.epoch,
                ..Default::default()
            })),
        })
        .await?;
    let mut output = None;
    while let Some(response) =
        tokio::time::timeout(Duration::from_secs(30), responses.message()).await??
    {
        match response.response {
            Some(invocation_response::Response::Result(result)) => {
                let Some(invocation_session_result::Result::MethodResult(value)) = result.result
                else {
                    anyhow::bail!("missing method result");
                };
                output = Some(SchemaValue::try_from(value).map_err(anyhow::Error::msg)?);
            }
            Some(invocation_response::Response::Finished(_)) => break,
            _ => {}
        }
    }
    assert_eq!(output, Some(SchemaValue::U64(6)));
    assert!(
        executor.instance_load_count(&tally_id.agent_id) > loads,
        "the input did not resume the agent"
    );
    assert!(!waiting.is_finished(), "the promise wait did not wait");

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    assert_eq!(waiting.await??, 16);
    let additions: Vec<u64> =
        invoke(&executor, &component, &tally, "additions", data_value!()).await?;
    assert_eq!(additions, vec![6, 10]);

    drop(executor);
    Ok(())
}

/// A real restart while a method with a stream result produces its stream: its producer waits on
/// a promise. Replay hands the stream method over to the invocation loop, still in flight, so a
/// sibling starts, runs and returns. The promise then lets the producer write its items, and the
/// caller reads the whole stream once.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_recovered_stream_result_invocation_keeps_producing_while_a_sibling_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let tally_name = context.redis_prefix();
    let tally = agent_key!("SharedTally", tally_name.clone());
    let tally_id = executor.start_agent(&component.id, tally.clone()).await?;
    let release: PromiseId = invoke(
        &executor,
        &component,
        &tally,
        "create_release",
        data_value!(),
    )
    .await?;
    let caller = agent_key!("SharedTallyStreamCaller", tally_name.clone());
    let key = IdempotencyKey::fresh();
    let params = || data_value!(tally_name.clone(), Some(release.clone()), 3u64);
    executor
        .invoke_agent_with_key(&component, &caller, &key, "collect_count", params())
        .await?;
    wait_for_started(&executor, &tally_id, "count_to", 1).await?;

    drop(executor);
    let executor = start(deps, &context).await?;

    let total: u64 = tokio::time::timeout(
        Duration::from_secs(30),
        invoke(
            &executor,
            &component,
            &tally,
            "add_when_released",
            data_value!(Option::<PromiseId>::None, 10u64),
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the sibling waited for the recovered stream method"))??;
    assert_eq!(total, 10);

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    let items: Vec<u64> = executor
        .invoke_and_await_agent_with_key(&component, &caller, &key, "collect_count", params())
        .await?
        .into_typed()?;
    assert_eq!(items, vec![1, 2, 3]);

    let streams = method_invocations(&executor, &tally_id, "count_to").await?;
    let siblings = method_invocations(&executor, &tally_id, "add_when_released").await?;
    assert_eq!((streams.len(), siblings.len()), (1, 1));
    assert_runs_inside(&streams[0], &siblings[0]);
    let additions: Vec<u64> =
        invoke(&executor, &component, &tally, "additions", data_value!()).await?;
    assert_eq!(additions, vec![10, 3]);

    drop(executor);
    Ok(())
}

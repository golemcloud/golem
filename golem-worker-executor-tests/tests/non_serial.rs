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
use golem_common::model::account::AccountId;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{OplogIndex, PublicAgentInvocation, PublicOplogEntry};
use golem_common::model::{IdempotencyKey, OwnedAgentId, PromiseId};
use golem_common::schema::{FromSchema, TypedSchemaValue};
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
    let oplog = executor.get_oplog(agent_id, OplogIndex::INITIAL).await?;
    let mut invocations: Vec<(golem_common::model::InvocationId, OplogIndex)> = Vec::new();
    for entry in &oplog {
        if let PublicOplogEntry::AgentInvocationStarted(params) = &entry.entry
            && let PublicAgentInvocation::AgentMethodInvocation(call) = &params.invocation
            && call.method_name == "observe_when_released"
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

/// Waits until `count` invocations of `observe_when_released` started.
async fn wait_for_started(
    executor: &impl TestDsl,
    agent_id: &OwnedAgentId,
    count: usize,
) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while observed_invocations(executor, agent_id).await?.len() < count {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "{count} invocations did not start"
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
    wait_for_started(&executor, &agent_id, 2).await?;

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
    wait_for_started(&executor, &agent_id, 2).await?;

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

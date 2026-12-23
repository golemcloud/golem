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

use super::EVERY_SECOND_INVOCATION;
use crate::Tracing;
use golem_common::model::agent::SnapshotKind;
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicOplogEntry, UpdateFailureClass,
};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{
    SETTLE_TIMEOUT, TestDsl, UpdateCounts, WorkerLogEventStream, failed_updates, successful_updates,
};
use golem_test_framework::oplog::{OplogShape, OplogView};
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, Teardown, TestExecutorOverrides,
    WorkerExecutorTestDependencies,
};
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("snapshot_decline")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

const SNAPSHOT_DECLINE_WASM: &str = "snapshot_decline_release";
const ONE_FAILED: UpdateCounts = UpdateCounts::new(0, 0, 1);
const ONE_SUCCEEDED: UpdateCounts = UpdateCounts::new(0, 1, 0);

/// An executor that takes an application snapshot after every second invocation. The component
/// declares no snapshot kind, so the executor default decides it, and the save hook declines.
async fn start_with_application_snapshots(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    snapshot_decline: &PrecompiledComponent,
) -> anyhow::Result<ExecutorTest> {
    ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        snapshot_decline,
        TestExecutorOverrides::configured(|config| {
            config.oplog.default_snapshotting = EVERY_SECOND_INVOCATION;
            config.oplog.default_snapshot_kind = SnapshotKind::Application;
        }),
    )
    .await
}

#[test]
#[timeout("120s")]
async fn manual_update_declined_snapshot_fails_once_and_keeps_the_source_running(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_decline")] snapshot_decline: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, snapshot_decline).await?;
    let key = agent_key!("SnapshotDecline");
    let worker = executor.start_agent(&component.id, key.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &key, "increment", data_value!())
        .await?;
    let target = executor
        .update_component(&component.id, SNAPSHOT_DECLINE_WASM)
        .await?;

    executor
        .manual_update_worker(&worker, target.revision, false)
        .await?;
    let failed = executor
        .wait_for_update_counts(&worker, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;

    assert_eq!(failed.component_revision, component.revision);
    let failure = failed_updates(&failed)
        .next()
        .expect("the decline must fail the manual update");
    assert_eq!(failure.failure_class, UpdateFailureClass::Other);
    assert_eq!(
        failure.details.as_deref(),
        Some("snapshot save declined: snapshot deliberately declined"),
        "the failed update must report the guest's decline reason"
    );
    let counter = executor
        .invoke_and_await_typed::<u32>(&component, &key, "increment", data_value!())
        .await?;
    assert_eq!(counter, 2, "the source must retain its state");
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::FailedUpdate(_))),
        1
    );
    assert!(oplog.snapshot_indexes().is_empty());
    OplogShape::of(&oplog).assert_settled();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn automatic_update_replays_when_declines_leave_no_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_decline")] snapshot_decline: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = start_with_application_snapshots(deps, last_unique_id, snapshot_decline).await?;
    let key = agent_key!("SnapshotDecline");
    let worker = executor.start_agent(&component.id, key.clone()).await?;
    let mut output = executor.make_worker_log_event_stream(&worker).await?;
    executor
        .invoke_and_await_agent(&component, &key, "increment", data_value!())
        .await?;
    output
        .wait_for_stdout("snapshot deliberately declined\n", SETTLE_TIMEOUT)
        .await?;
    let target = executor
        .update_component(&component.id, SNAPSHOT_DECLINE_WASM)
        .await?;

    executor
        .auto_update_worker(&worker, target.revision, false)
        .await?;
    let updated = executor
        .wait_for_update_counts(&worker, ONE_SUCCEEDED, SETTLE_TIMEOUT)
        .await?;

    assert_eq!(updated.component_revision, target.revision);
    assert!(
        successful_updates(&updated).any(|update| update.snapshot_assisted_details.is_none()),
        "the update must replay without a snapshot"
    );
    let counter = executor
        .invoke_and_await_typed::<u32>(&target, &key, "increment", data_value!())
        .await?;
    assert_eq!(counter, 2, "replay must restore the original increment");
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert!(oplog.snapshot_indexes().is_empty());
    OplogShape::of(&oplog).assert_settled();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn automatic_update_keeps_the_snapshot_before_a_decline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_decline")] snapshot_decline: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = start_with_application_snapshots(deps, last_unique_id, snapshot_decline).await?;
    let key = agent_key!("SnapshotDecline");
    let worker = executor.start_agent(&component.id, key.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &key, "allow", data_value!())
        .await?;
    let saved = executor
        .wait_for_snapshot_after(&worker, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;
    let mut output = executor.make_worker_log_event_stream(&worker).await?;
    executor
        .invoke_and_await_agent(&component, &key, "increment", data_value!())
        .await?;
    executor
        .invoke_and_await_agent(&component, &key, "decline", data_value!())
        .await?;
    output
        .wait_for_stdout("snapshot deliberately declined\n", SETTLE_TIMEOUT)
        .await?;
    let target = executor
        .update_component(&component.id, SNAPSHOT_DECLINE_WASM)
        .await?;

    executor
        .auto_update_worker(&worker, target.revision, false)
        .await?;
    let updated = executor
        .wait_for_update_counts(&worker, ONE_SUCCEEDED, SETTLE_TIMEOUT)
        .await?;

    assert!(
        successful_updates(&updated).any(|update| update.snapshot_assisted_details.is_some()),
        "the update must use the retained snapshot"
    );
    let counter = executor
        .invoke_and_await_typed::<u32>(&target, &key, "get", data_value!())
        .await?;
    assert_eq!(
        counter, 1,
        "replay must include the increment after the snapshot"
    );
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(oplog.snapshot_indexes(), [saved]);
    OplogShape::of(&oplog).assert_settled();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn recorded_lines_name_the_invocation_that_wrote_them(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("snapshot_decline")] snapshot_decline: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, snapshot_decline).await?;
    let key = agent_key!("SnapshotDecline");
    let worker = executor.start_agent(&component.id, key.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &key, "decline", data_value!())
        .await?;
    let target = executor
        .update_component(&component.id, SNAPSHOT_DECLINE_WASM)
        .await?;
    executor
        .manual_update_worker(&worker, target.revision, false)
        .await?;
    executor
        .wait_for_update_counts(&worker, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let counter = executor
        .invoke_and_await_typed::<u32>(&component, &key, "get", data_value!())
        .await?;
    assert_eq!(
        counter, 0,
        "the agent must replay across its recorded lines"
    );

    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let decline_invocation = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.method_name == "decline" =>
                {
                    Some(method.invocation_id)
                }
                _ => None,
            },
            _ => None,
        })
        .expect("the oplog must record the decline invocation");
    let line_source = |message: &str| {
        oplog
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::Log(log) if log.message == message => Some(log.invocation_id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("the oplog must record the line {message:?}"))
    };
    assert_eq!(
        line_source("declining the next snapshot\n"),
        Some(decline_invocation),
        "a line of an agent method must name the method's invocation"
    );
    assert_eq!(
        line_source("snapshot deliberately declined\n"),
        None,
        "a line of the snapshot save hook must name no invocation"
    );
    Ok(())
}

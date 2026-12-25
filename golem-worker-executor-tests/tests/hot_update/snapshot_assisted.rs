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

use super::*;
use golem_test_framework::dsl::within;
use golem_worker_executor_test_utils::Teardown;
use pretty_assertions::assert_eq;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(UpdateV2);
inherit_test_dep!(UpdateV3);
inherit_test_dep!(UpdateV4);
inherit_test_dep!(
    #[tagged_as("agent_update_v1")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_update_v2")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("http_update_effect")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("constructor_parameter_echo")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

const ONE_PENDING: UpdateCounts = UpdateCounts::new(1, 0, 0);
const ONE_SUCCEEDED: UpdateCounts = UpdateCounts::new(0, 1, 0);
const ONE_FAILED: UpdateCounts = UpdateCounts::new(0, 0, 1);
const ONE_SUCCEEDED_ONE_FAILED: UpdateCounts = UpdateCounts::new(0, 1, 1);

/// How long a test reads the recovery events of a restarted agent.
const RECOVERY_EVENTS_TIMEOUT: Duration = Duration::from_secs(10);

/// The number of snapshot records in the agent's oplog.
async fn snapshot_records(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<usize> {
    Ok(executor
        .get_oplog(worker_id, OplogIndex::INITIAL)
        .await?
        .count_of(|entry| matches!(entry, PublicOplogEntry::Snapshot(_))))
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn automatic_update_promotes_snapshot_from_previous_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_update_v1,
        EVERY_INVOCATION,
    )
    .await?;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, HashMap::new()).await?;

    let initial = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(initial, 0);

    // Invocation completion does not wait for its queued automatic snapshot.
    let invocation_start = last_start_of(&executor, &worker_id, "loaded_snapshot_revision").await?;
    executor
        .wait_for_snapshot_after(&worker_id, invocation_start, SETTLE_TIMEOUT)
        .await?;
    let snapshots_before_update = snapshot_records(&executor, &worker_id).await?;
    assert!(snapshots_before_update > 0);

    let updated_component = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, updated_component.revision, SETTLE_TIMEOUT)
        .await?;

    // The update promotes the existing record instead of writing a new one.
    assert_eq!(
        snapshot_records(&executor, &worker_id).await?,
        snapshots_before_update
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let loaded_snapshot_revision = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    // The restarted agent loads the promoted record at the updated revision.
    assert_eq!(loaded_snapshot_revision, 1);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn snapshot_after_auto_update_recovers_with_updated_component_context(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_update_v1,
        EVERY_INVOCATION,
    )
    .await?;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, HashMap::new()).await?;

    let updated_component = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, updated_component.revision, SETTLE_TIMEOUT)
        .await?;

    let revision_before_snapshot = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(revision_before_snapshot, 2);

    // Automatic snapshot creation is queued after the invocation result is published.
    let invocation_start = last_start_of(&executor, &worker_id, "revision_two_only").await?;
    executor
        .wait_for_snapshot_after(&worker_id, invocation_start, SETTLE_TIMEOUT)
        .await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;

    let revision = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_snapshot_recovery_loaded(&mut events).await;
    let loaded_snapshot_revision = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    // The record written after the update recovers the agent at the updated revision.
    assert_eq!(revision, 2);
    assert_eq!(loaded_snapshot_revision, 2);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn snapshot_assisted_update_skips_pre_snapshot_history_and_replays_in_flight_tail(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    skips_pre_snapshot_history_and_replays_in_flight_tail(
        last_unique_id,
        deps,
        agent_update_v1,
        v2,
        AgentFiles::Untouched,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_update_with_filesystem_snapshots_skips_pre_snapshot_history_and_keeps_the_files(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        skips_pre_snapshot_history_and_replays_in_flight_tail(
            last_unique_id,
            deps,
            agent_update_v1,
            v2,
            AgentFiles::Snapshotted(store),
        )
        .await
    })
    .await
}

async fn skips_pre_snapshot_history_and_replays_in_flight_tail(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    files: AgentFiles,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = files
        .start_with_local_resume(deps, &context, EVERY_SECOND_INVOCATION)
        .await?;
    let mut http_server = TestHttpServer::start().await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent = start_snapshot_update_agent(&executor, &component, http_server.env()).await?;

    let update =
        update_under_an_in_flight_tail(&executor, &mut http_server, &component, &agent, &files, v2)
            .await?;

    // Each start creates its own emulated worker service, so the restart starts the executor
    // again instead of calling `restart`.
    drop(executor);
    let executor = files
        .start_with_local_resume(deps, &context, EVERY_SECOND_INVOCATION)
        .await?;
    assert_restart_keeps_the_update_and_its_provenance(
        &executor,
        &component,
        &agent,
        update.selected_record,
    )
    .await?;
    assert_fork_at_the_success_keeps_the_state(
        &executor,
        &component,
        &agent.worker_id,
        update.success_index,
        &files,
    )
    .await?;
    assert_an_empty_later_snapshot_falls_back_to_the_promoted_record(
        &executor, &component, &agent, &update, &files,
    )
    .await?;
    executor.check_oplog_is_queryable(&agent.worker_id).await?;
    http_server.abort();
    Ok(())
}

/// A snapshot-assisted update that succeeded while an invocation of its tail was in flight.
struct InFlightTailUpdate {
    /// The snapshot record that the update selected.
    selected_record: OplogIndex,
    /// The index of the `SuccessfulUpdate` entry.
    success_index: OplogIndex,
}

/// Writes history before and after a snapshot record, updates the agent while an invocation
/// after the record is held at f1, and checks that the invocation spans the update.
async fn update_under_an_in_flight_tail(
    executor: &TestWorkerExecutor,
    http_server: &mut TestHttpServer,
    component: &ComponentDto,
    agent: &UpdateAgent,
    files: &AgentFiles,
    v2: &UpdateV2,
) -> anyhow::Result<InFlightTailUpdate> {
    let UpdateAgent {
        agent_id,
        worker_id,
    } = agent;
    files
        .write(executor, component, agent_id, "/before.txt")
        .await?;

    let result = executor
        .invoke_and_await_typed::<u32>(component, agent_id, "pre_snapshot_value", data_value!())
        .await?;
    assert_eq!(result, 1);
    let untouched_snapshot = if files.snapshotted() {
        None
    } else {
        Some(
            executor
                .wait_for_snapshot_after(worker_id, OplogIndex::INITIAL, SETTLE_TIMEOUT)
                .await?,
        )
    };
    let post_snapshot = executor
        .invoke_and_await_typed::<u32>(component, agent_id, "stable_value", data_value!())
        .await?;
    assert_eq!(post_snapshot, 7);
    let selected_record = match untouched_snapshot {
        Some(snapshot_index) => snapshot_index,
        None => {
            files
                .selected_record(executor, worker_id, OplogIndex::INITIAL, "stable_value")
                .await?
        }
    };
    files
        .write(executor, component, agent_id, "/tail.txt")
        .await?;
    if files.snapshotted() {
        assert!(selected_record < last_start_of(executor, worker_id, "write_file").await?);
    }
    let updated_component = executor.update_component(&component.id, v2.0).await?;

    let mut control = http_server.f1_control(900).await;
    let invocation = executor.spawn_invoke_and_await(
        component,
        agent_id,
        "blocking_stable",
        data_value!(900u64),
    );
    control.await_reached().await;

    executor
        .auto_update_worker(worker_id, updated_component.revision, false)
        .await?;
    let pending_index = executor
        .get_oplog(worker_id, selected_record.next())
        .await?
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::PendingUpdate(_)))
        .expect("assisted update must append PendingUpdate before source work completes");

    assert!(!invocation.is_finished());
    control.resume();
    assert_eq!(invocation.await??.into_typed::<u32>()?, 111);
    executor
        .wait_for_component_revision(worker_id, updated_component.revision, SETTLE_TIMEOUT)
        .await?;

    // The held invocation starts before the strategy entry and finishes after the update.
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    let invocation_start = oplog
        .method_starts("blocking_stable")
        .first()
        .map(|entry| entry.oplog_index)
        .expect("blocking agent invocation must have a start");
    let success_index = oplog
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::SuccessfulUpdate(_)))
        .expect("assisted update must record SuccessfulUpdate");
    let invocation_end = oplog
        .first_index_of(|entry| {
            matches!(entry, PublicOplogEntry::AgentInvocationFinished(params)
                if params.method_name.as_deref() == Some("blocking_stable"))
        })
        .expect("blocking invocation must finish after the update handoff");
    assert!(
        invocation_start < pending_index
            && pending_index < success_index
            && success_index < invocation_end,
        "blocking invocation must span P and finish only after U: start={invocation_start}, P={pending_index}, U={success_index}, end={invocation_end}"
    );
    Ok(InFlightTailUpdate {
        selected_record,
        success_index,
    })
}

/// After a restart, the agent runs at the updated revision with the state of the replayed tail,
/// and the update keeps the provenance of the record it selected.
async fn assert_restart_keeps_the_update_and_its_provenance(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &UpdateAgent,
    selected_record: OplogIndex,
) -> anyhow::Result<()> {
    let UpdateAgent {
        agent_id,
        worker_id,
    } = agent;
    let loaded = executor
        .invoke_and_await_typed::<u32>(
            component,
            agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(loaded, 1);
    let accumulated = executor
        .invoke_and_await_typed::<u32>(component, agent_id, "accumulated_value", data_value!())
        .await?;
    assert_eq!(accumulated, 111);

    // The update succeeded once, automatically, from the selected record.
    let metadata = executor
        .wait_for_update_counts(worker_id, ONE_SUCCEEDED, SETTLE_TIMEOUT)
        .await?;
    let success = successful_updates(&metadata)
        .next()
        .expect("assisted update must record a successful terminal outcome");
    assert_eq!(success.mode, AgentUpdateMode::Automatic);
    let details = success
        .snapshot_assisted_details
        .as_ref()
        .expect("assisted success must expose snapshot provenance");
    assert_eq!(details.snapshot_index, selected_record);

    // The oplog holds one success and no failure or error.
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::SuccessfulUpdate(_))),
        1
    );
    assert!(!oplog.iter().any(|entry| matches!(
        entry.entry,
        PublicOplogEntry::FailedUpdate(_) | PublicOplogEntry::Error(_)
    )));
    Ok(())
}

/// A fork at the `SuccessfulUpdate` entry holds the state and the files of the replayed tail.
async fn assert_fork_at_the_success_keeps_the_state(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    worker_id: &OwnedAgentId,
    success_index: OplogIndex,
    files: &AgentFiles,
) -> anyhow::Result<()> {
    let fork = executor.fork_worker(worker_id, success_index).await?;
    let fork_value = crate::agent::invoke_and_await_agent_by_id(
        executor,
        component,
        &fork,
        None,
        "accumulated_value",
        data_value!(),
    )
    .await?;
    assert_eq!(fork_value.into_typed::<u32>()?, 111);
    files
        .assert_files(executor, component, &fork, &["/before.txt", "/tail.txt"])
        .await?;
    Ok(())
}

/// A later snapshot record that is empty fails to load, and the recovery falls back to the record
/// that the update promoted, with the same state and files.
async fn assert_an_empty_later_snapshot_falls_back_to_the_promoted_record(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &UpdateAgent,
    update: &InFlightTailUpdate,
    files: &AgentFiles,
) -> anyhow::Result<()> {
    let UpdateAgent {
        agent_id,
        worker_id,
    } = agent;
    let later_snapshot = executor
        .wait_for_snapshot_after(worker_id, update.success_index, SETTLE_TIMEOUT)
        .await?;
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, later_snapshot)
        .await?;
    executor.stop_when_idle(worker_id, STATUS_TIMEOUT).await?;
    let mut events = executor.capture_output(worker_id).await?;
    let recovered = executor
        .invoke_and_await_typed::<u32>(component, agent_id, "accumulated_value", data_value!())
        .await?;
    assert_eq!(recovered, 111);

    // The recovery rejects the empty later record, then loads the promoted one.
    within(
        RECOVERY_EVENTS_TIMEOUT,
        "the recovery to reject the later snapshot and load the promoted one",
        async {
            let mut rejected_later_snapshot = false;
            while let Some(event) = events.recv().await {
                match AgentEvent::try_from(event) {
                    Ok(AgentEvent::SnapshotRecoveryFailed {
                        snapshot_index,
                        error,
                        ..
                    }) if snapshot_index == later_snapshot => {
                        assert!(error.contains("Snapshot is empty"), "{error}");
                        rejected_later_snapshot = true;
                    }
                    Ok(AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. })
                        if rejected_later_snapshot && snapshot_index == update.selected_record =>
                    {
                        break;
                    }
                    _ => {}
                }
            }
            assert!(rejected_later_snapshot);
        },
    )
    .await?;
    files
        .assert_files(
            executor,
            component,
            &crate::agent::keyed_agent_id(component.environment_id, agent_id),
            &["/before.txt", "/tail.txt"],
        )
        .await?;
    Ok(())
}

#[test]
#[timeout("120s")]
async fn automatic_snapshot_assisted_rejects_agent_mode_change(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v3: &UpdateV3,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_automatic_update_rejects_agent_mode_change(
        last_unique_id,
        deps,
        agent_update_v1,
        v3,
        EVERY_INVOCATION,
    )
    .await
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn snapshot_assisted_replay_mismatch_fails_once_and_preserves_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_update_v1,
        EVERY_THIRD_INVOCATION,
    )
    .await?;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, HashMap::new()).await?;

    for _ in 0..2 {
        let stable = executor
            .invoke_and_await_typed::<u32>(&component, &agent_id, "stable_value", data_value!())
            .await?;
        assert_eq!(stable, 7);
    }
    let snapshot_index = executor
        .wait_for_snapshot_after(&worker_id, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;
    let source_value = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "pre_snapshot_value", data_value!())
        .await?;
    assert_eq!(source_value, 1);

    let updated_component = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    // The update fails once, without retries or an agent error, and keeps the source revision.
    let metadata = executor
        .wait_for_update_counts(&worker_id, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(metadata.retry_count, 0);
    assert_eq!(metadata.last_error, None);
    let failure = failed_updates(&metadata)
        .next()
        .expect("suffix mismatch must record one failed update");
    assert_eq!(failure.mode, AgentUpdateMode::Automatic);
    let details = failure
        .snapshot_assisted_details
        .as_ref()
        .expect("suffix replay failure must expose attempted provenance");
    assert_eq!(details.snapshot_index, snapshot_index);

    // The source agent stays healthy, with one failed update and no error in its oplog.
    let source = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "stable_value", data_value!())
        .await?;
    assert_eq!(source, 7);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::FailedUpdate(_))),
        1
    );
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
    );
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum SnapshotAssistedSuffixFailure {
    HostCallDivergence,
    Trap,
    Exit,
}

async fn assert_snapshot_assisted_suffix_failure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    failure: SnapshotAssistedSuffixFailure,
    files: AgentFiles,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = files.start(deps, &context, EVERY_SECOND_INVOCATION).await?;
    let http_server = TestHttpServer::start().await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, http_server.env()).await?;
    // Two writes keep the records where the agent without files has them.
    files
        .write(&executor, &component, &agent_id, "/before.txt")
        .await?;
    files
        .write(&executor, &component, &agent_id, "/before-2.txt")
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let snapshot_index = files
        .selected_record(&executor, &worker_id, OplogIndex::INITIAL, "stable_value")
        .await?;
    files
        .write(&executor, &component, &agent_id, "/tail.txt")
        .await?;

    // An exit is a lifecycle failure, not a failure of the target code.
    let (function, expected_cause, expected_class) = match failure {
        SnapshotAssistedSuffixFailure::HostCallDivergence => (
            "suffix_host_value",
            "unexpected oplog entry",
            UpdateFailureClass::Divergence,
        ),
        SnapshotAssistedSuffixFailure::Trap => (
            "suffix_trap",
            "component trapped",
            UpdateFailureClass::TargetTrap,
        ),
        SnapshotAssistedSuffixFailure::Exit => {
            ("suffix_exit", "exit", UpdateFailureClass::Interrupted)
        }
    };
    let source_result = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, function, data_value!())
        .await?;
    assert_eq!(source_result, 7);
    // The record after the tail write and the diverging call is rejected, so the update selects
    // the record before them and replays both.
    files
        .reject_record_after(&executor, &worker_id, function)
        .await?;

    let updated_component = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    // The update fails once, without retries or an agent error, and keeps the source revision.
    let metadata = executor
        .wait_for_update_counts(&worker_id, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(metadata.retry_count, 0);
    assert_eq!(metadata.last_error, None);

    // The failure names its cause and class, and the selected record.
    let failed = failed_updates(&metadata)
        .next()
        .expect("assisted suffix failure must record FailedUpdate");
    let details = failed
        .details
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        details.contains(expected_cause),
        "unexpected assisted failure: {details}"
    );
    assert_eq!(failed.failure_class, expected_class, "{details}");
    // The target code decides the divergence of an update replay, not the snapshot load.
    assert_eq!(
        failed
            .divergence
            .as_ref()
            .and_then(|divergence| divergence.replay_start.clone()),
        None,
        "{details}"
    );
    assert!(!details.contains("replay started"), "{details}");
    assert_eq!(
        failed
            .snapshot_assisted_details
            .as_ref()
            .map(|details| details.snapshot_index),
        Some(snapshot_index)
    );

    // The source agent stays healthy, with one failed update, no error and its files.
    let healthy = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "stable_value", data_value!())
        .await?;
    assert_eq!(healthy, 7);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::FailedUpdate(_))),
        1
    );
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
    );
    files
        .assert_files(
            &executor,
            &component,
            &crate::agent::keyed_agent_id(component.environment_id, &agent_id),
            &["/before.txt", "/before-2.txt", "/tail.txt"],
        )
        .await?;
    http_server.abort();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_host_call_divergence_preserves_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_snapshot_assisted_suffix_failure(
        last_unique_id,
        deps,
        agent_update_v1,
        v2,
        SnapshotAssistedSuffixFailure::HostCallDivergence,
        AgentFiles::Untouched,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_host_call_divergence_with_filesystem_snapshots_preserves_source_and_its_files(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        assert_snapshot_assisted_suffix_failure(
            last_unique_id,
            deps,
            agent_update_v1,
            v2,
            SnapshotAssistedSuffixFailure::HostCallDivergence,
            AgentFiles::Snapshotted(store),
        )
        .await
    })
    .await
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_guest_trap_preserves_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_snapshot_assisted_suffix_failure(
        last_unique_id,
        deps,
        agent_update_v1,
        v2,
        SnapshotAssistedSuffixFailure::Trap,
        AgentFiles::Untouched,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_guest_exit_preserves_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_snapshot_assisted_suffix_failure(
        last_unique_id,
        deps,
        agent_update_v1,
        v2,
        SnapshotAssistedSuffixFailure::Exit,
        AgentFiles::Untouched,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_schema_rejection_fails_once_and_allows_later_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    v4: &UpdateV4,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_update_v1,
        EVERY_SECOND_INVOCATION,
    )
    .await?;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, HashMap::new()).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    executor
        .wait_for_snapshot_after(&worker_id, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;

    // A target that rejects the snapshot fails the update once, at the source revision.
    let rejecting = executor.update_component(&component.id, v4.0).await?;
    executor
        .auto_update_worker(&worker_id, rejecting.revision, false)
        .await?;
    let failed = executor
        .wait_for_update_counts(&worker_id, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    assert_eq!(failed.component_revision, component.revision);
    let cause = failed_updates(&failed)
        .find_map(|update| update.details.as_deref())
        .unwrap_or_default();
    assert!(
        cause.contains("Invalid snapshot - simulating failure"),
        "{cause}"
    );

    // A later compatible update succeeds.
    let compatible = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(&worker_id, compatible.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, compatible.revision, SETTLE_TIMEOUT)
        .await?;
    let revision = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(revision, 2);
    Ok(())
}

/// A payload of the selected record that does not download once is a transient failure: the
/// frozen attempt runs again with the same record, and the update succeeds without a failed
/// update.
#[test]
#[timeout("120s")]
async fn snapshot_assisted_payload_download_failure_retries_the_same_record(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let config = OplogConfig {
        max_payload_size: 0,
        default_snapshotting: EVERY_SECOND_INVOCATION,
        ..Default::default()
    };
    let executor = start_with_oplog_config(deps, &context, Some(config)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("ExternalSnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let snapshot_index = executor
        .wait_for_snapshot_after(&worker_id, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;
    executor.fail_snapshot_download_once(&worker_id.agent_id, snapshot_index);
    let attempts_before =
        executor.oplog_service_call_count(&worker_id.agent_id, "read_automatic_snapshot");

    let updated_component = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, ONE_SUCCEEDED, SETTLE_TIMEOUT)
        .await?;
    let success = successful_updates(&metadata)
        .next()
        .expect("the update succeeds");

    assert!(
        executor.oplog_service_call_count(&worker_id.agent_id, "read_automatic_snapshot")
            >= attempts_before + 2,
        "the assisted update must retry the failed snapshot download"
    );
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(
        success
            .snapshot_assisted_details
            .as_ref()
            .unwrap()
            .snapshot_index,
        snapshot_index
    );
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    Ok(())
}

/// A payload of the selected record that is missing from its store is a lost record: the update
/// fails once with `UPDATE_SNAPSHOT_UNAVAILABLE`, and the agent runs on its source revision.
#[test]
#[timeout("120s")]
async fn snapshot_assisted_missing_payload_fails_the_update_once(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let config = OplogConfig {
        max_payload_size: 0,
        default_snapshotting: EVERY_SECOND_INVOCATION,
        ..Default::default()
    };
    let executor = start_with_oplog_config(deps, &context, Some(config)).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("ExternalSnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let snapshot_index = executor
        .wait_for_snapshot_after(&worker_id, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;
    executor.lose_snapshot_payload(&worker_id.agent_id, snapshot_index);

    let updated_component = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    let failed = failed_updates(&metadata).next().expect("the update fails");
    let details = failed.details.as_deref().unwrap_or_default();
    assert!(
        details.starts_with("UPDATE_SNAPSHOT_UNAVAILABLE"),
        "{details}"
    );
    assert_eq!(metadata.component_revision, component.revision);

    // A fresh start folds the failed update from the oplog: it never selects the lost record
    // again, also where its payload downloads, and replays the whole history.
    let executor = executor.restart(Teardown::Drop).await?;
    let loaded = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    assert_eq!(loaded, 0);
    assert_eq!(metadata.component_revision, component.revision);
    Ok(())
}

/// An automatic update of an agent with a snapshot record succeeds from that record.
#[test]
#[timeout("120s")]
async fn automatic_update_contract_is_strict(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_update_v1,
        EVERY_SECOND_INVOCATION,
    )
    .await?;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, HashMap::new()).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "pre_snapshot_value", data_value!())
        .await?;
    executor
        .wait_for_snapshot_after(&worker_id, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;

    let target = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, ONE_SUCCEEDED, SETTLE_TIMEOUT)
        .await?;

    // The update succeeds from the snapshot record.
    assert_eq!(metadata.component_revision, target.revision);
    let success = successful_updates(&metadata)
        .next()
        .expect("automatic update must complete");
    assert!(success.snapshot_assisted_details.is_some());
    Ok(())
}

/// A manual update stays pending while an invocation is in flight, and that invocation
/// completes at the source revision before the update.
#[test]
#[timeout("120s")]
async fn manual_update_contract_keeps_the_in_flight_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let mut http_server = TestHttpServer::start().await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, http_server.env()).await?;
    let target = executor.update_component(&component.id, v2.0).await?;

    let mut control = http_server.f1_control(700).await;
    let invocation = executor.spawn_invoke_and_await(
        &component,
        &agent_id,
        "blocking_stable",
        data_value!(700u64),
    );
    control.await_reached().await;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;

    // The update waits for the held invocation, at the source revision.
    let pending = executor
        .wait_for_update_counts(&worker_id, ONE_PENDING, SETTLE_TIMEOUT)
        .await?;
    assert_eq!(pending.component_revision, component.revision);
    assert!(!invocation.is_finished());

    // The held invocation completes, then the update succeeds.
    control.resume();
    assert_eq!(invocation.await??.into_typed::<u32>()?, 100);
    executor
        .wait_for_component_revision(&worker_id, target.revision, SETTLE_TIMEOUT)
        .await?;
    assert_eq!(
        UpdateCounts::of(&executor.get_worker_metadata(&worker_id).await?),
        ONE_SUCCEEDED
    );
    http_server.abort();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_restart_before_attempt_and_later_update_modes_succeed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    restart_before_attempt_and_later_update_modes_succeed(
        last_unique_id,
        deps,
        agent_update_v1,
        v2,
        AgentFiles::Untouched,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_restart_before_attempt_and_later_update_modes_with_filesystem_snapshots_keep_the_files(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        store.set_save_delay(Duration::from_secs(2));
        restart_before_attempt_and_later_update_modes_succeed(
            last_unique_id,
            deps,
            agent_update_v1,
            v2,
            AgentFiles::Snapshotted(store),
        )
        .await
    })
    .await
}

async fn restart_before_attempt_and_later_update_modes_succeed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    files: AgentFiles,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        agent_update_v1,
        files.overrides(EVERY_SECOND_INVOCATION),
    )
    .await?;
    let mut http_server = TestHttpServer::start().await;
    let agent = start_snapshot_update_agent(&executor, &component, http_server.env()).await?;
    let snapshot_index =
        write_files_around_the_selected_record(&executor, &component, &agent, &files).await?;

    let control = http_server.f1_control(901).await;
    let invocation = executor.spawn_invoke_and_await(
        &component,
        &agent.agent_id,
        "blocking_stable",
        data_value!(901u64),
    );
    interrupt_held_invocation(&executor, &agent.worker_id, control, invocation).await?;
    let assisted = admit_an_assisted_update(&executor, &component, &agent.worker_id, v2).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    assert_the_admitted_update_succeeds_after_the_restart(
        &executor,
        &agent.worker_id,
        &assisted,
        snapshot_index,
    )
    .await?;
    let manual = later_update_modes_succeed(&executor, &component, &agent, v2).await?;

    // The admission and the strategy entry of the first update, and the queued manual update
    // and its `PendingUpdate`, each name their own requester.
    let requesters = update_requesters(&executor, &agent.worker_id).await?;
    assert_requested_by(&requesters, assisted.attempt, &assisted.requester, 2);
    assert_requested_by(&requesters, manual.attempt, &manual.requester, 2);
    files
        .assert_files(
            &executor,
            &component,
            &crate::agent::keyed_agent_id(component.environment_id, &agent.agent_id),
            &["/before.txt", "/before-2.txt", "/tail.txt"],
        )
        .await?;
    http_server.abort();
    Ok(())
}

/// Writes files before and after the snapshot record that a later update selects, when the
/// agent writes files, and returns that record.
async fn write_files_around_the_selected_record(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &UpdateAgent,
    files: &AgentFiles,
) -> anyhow::Result<OplogIndex> {
    let UpdateAgent {
        agent_id,
        worker_id,
    } = agent;
    // Two writes keep the records where the agent without files has them.
    files
        .write(executor, component, agent_id, "/before.txt")
        .await?;
    if files.snapshotted() {
        // An upload still in flight would skip the next periodic snapshot boundary.
        crate::filesystem_snapshots::newest_snapshot_confirmed(executor, worker_id).await?;
    }
    files
        .write(executor, component, agent_id, "/before-2.txt")
        .await?;
    executor
        .invoke_and_await_agent(component, agent_id, "stable_value", data_value!())
        .await?;
    let snapshot_index = files
        .selected_record(executor, worker_id, OplogIndex::INITIAL, "stable_value")
        .await?;
    if files.snapshotted() {
        crate::filesystem_snapshots::newest_snapshot_confirmed(executor, worker_id).await?;
    }
    files
        .write(executor, component, agent_id, "/tail.txt")
        .await?;
    Ok(snapshot_index)
}

/// An update request that a caller made, and the update attempt that it belongs to.
struct AdmittedUpdate {
    target: ComponentDto,
    requester: Caller,
    attempt: OplogIndex,
}

/// Admits an automatic update of the interrupted agent as a new account, and checks that it
/// stays pending at the source revision.
async fn admit_an_assisted_update(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    worker_id: &OwnedAgentId,
    v2: &UpdateV2,
) -> anyhow::Result<AdmittedUpdate> {
    let target = executor.update_component(&component.id, v2.0).await?;
    // The strategy entry of this update is written after the restart: it must still name the
    // requester of the admission.
    let requester = callers::account(AccountId::new());
    let attempt = executor
        .update_worker_as_caller(
            worker_id,
            AgentUpdateMode::Automatic,
            target.revision,
            true,
            requester.clone(),
        )
        .await?;
    let pending = executor
        .wait_for_update_counts(worker_id, ONE_PENDING, SETTLE_TIMEOUT)
        .await?;
    assert_eq!(pending.component_revision, component.revision);
    Ok(AdmittedUpdate {
        target,
        requester,
        attempt,
    })
}

/// After the restart, the resumed agent completes the admitted update from the record before
/// the tail.
async fn assert_the_admitted_update_succeeds_after_the_restart(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    admitted: &AdmittedUpdate,
    snapshot_index: OplogIndex,
) -> anyhow::Result<()> {
    executor.resume(worker_id, true).await?;
    executor
        .wait_for_component_revision(worker_id, admitted.target.revision, SETTLE_TIMEOUT)
        .await?;
    let first_update = executor.get_worker_metadata(worker_id).await?;
    assert_eq!(UpdateCounts::of(&first_update), ONE_SUCCEEDED);
    assert_eq!(
        successful_updates(&first_update).find_map(|update| update
            .snapshot_assisted_details
            .as_ref()
            .map(|details| details.snapshot_index)),
        Some(snapshot_index),
        "the update after the restart restores the record before the tail"
    );
    executor
        .wait_for_status(worker_id, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    Ok(())
}

/// An automatic update without a new snapshot record, a manual update requested by a new
/// account, and an automatic update after a new record each succeed. Returns the manual update.
async fn later_update_modes_succeed(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &UpdateAgent,
    v2: &UpdateV2,
) -> anyhow::Result<AdmittedUpdate> {
    let UpdateAgent {
        agent_id,
        worker_id,
    } = agent;
    let automatic_without_new_snapshot = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(worker_id, automatic_without_new_snapshot.revision, false)
        .await?;
    executor
        .wait_for_component_revision(
            worker_id,
            automatic_without_new_snapshot.revision,
            SETTLE_TIMEOUT,
        )
        .await?;

    let manual = executor.update_component(&component.id, v2.0).await?;
    let manual_requester = callers::account(AccountId::new());
    let manual_attempt = executor
        .update_worker_as_caller(
            worker_id,
            AgentUpdateMode::Manual,
            manual.revision,
            false,
            manual_requester.clone(),
        )
        .await?;
    executor
        .wait_for_component_revision(worker_id, manual.revision, SETTLE_TIMEOUT)
        .await?;
    let before_snapshot = executor
        .get_oplog(worker_id, OplogIndex::INITIAL)
        .await?
        .last()
        .unwrap()
        .oplog_index;
    for _ in 0..2 {
        executor
            .invoke_and_await_agent(component, agent_id, "stable_value", data_value!())
            .await?;
    }
    executor
        .wait_for_snapshot_after(worker_id, before_snapshot, SETTLE_TIMEOUT)
        .await?;

    let assisted_again = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(worker_id, assisted_again.revision, false)
        .await?;
    executor
        .wait_for_component_revision(worker_id, assisted_again.revision, SETTLE_TIMEOUT)
        .await?;
    assert_eq!(
        UpdateCounts::of(&executor.get_worker_metadata(worker_id).await?),
        UpdateCounts::new(0, 4, 0)
    );
    Ok(AdmittedUpdate {
        target: manual,
        requester: manual_requester,
        attempt: manual_attempt,
    })
}

#[test]
#[timeout("120s")]
async fn queued_automatic_targets_select_strategy_when_each_reaches_queue_head(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_update_v1,
        EVERY_INVOCATION,
    )
    .await?;
    let mut http_server = TestHttpServer::start().await;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, http_server.env()).await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    executor
        .wait_for_snapshot_after(&worker_id, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;
    let control = http_server.f1_control(902).await;
    let invocation = executor.spawn_invoke_and_await(
        &component,
        &agent_id,
        "blocking_stable",
        data_value!(902u64),
    );
    interrupt_held_invocation(&executor, &worker_id, control, invocation).await?;

    let revision_two = executor.update_component(&component.id, v2.0).await?;
    let revision_three = executor.update_component(&component.id, v2.0).await?;
    // Two accounts each queue one update. The executor writes the strategy entry of each when it
    // reaches the head of the queue, with the requester of that update's own admission.
    let first_requester = callers::account(AccountId::new());
    let second_requester = callers::account(AccountId::new());
    let first_attempt = executor
        .update_worker_as_caller(
            &worker_id,
            AgentUpdateMode::Automatic,
            revision_two.revision,
            true,
            first_requester.clone(),
        )
        .await?;
    let second_attempt = executor
        .update_worker_as_caller(
            &worker_id,
            AgentUpdateMode::Automatic,
            revision_three.revision,
            true,
            second_requester.clone(),
        )
        .await?;

    // Both updates are pending at the source revision, each with its own attempt.
    let pending = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(2, 0, 0), SETTLE_TIMEOUT)
        .await?;
    assert_eq!(pending.component_revision, component.revision);
    let pending_attempts = pending
        .updates
        .iter()
        .filter_map(|record| match record {
            UpdateRecord::PendingUpdate(update) => update.pending_update_index,
            _ => None,
        })
        .collect::<HashSet<_>>();
    assert_eq!(pending_attempts.len(), 2);

    executor.resume(&worker_id, true).await?;
    executor
        .wait_for_component_revision(&worker_id, revision_three.revision, SETTLE_TIMEOUT)
        .await?;
    let completed = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 2, 0), SETTLE_TIMEOUT)
        .await?;

    // The first update uses the snapshot record, and the second, which reaches the head after
    // it, replays without one.
    assert_eq!(completed.component_revision, revision_three.revision);
    let successes = successful_updates(&completed).collect::<Vec<_>>();
    assert_eq!(successes.len(), 2);
    assert_eq!(successes[0].target_revision, revision_two.revision);
    assert_eq!(successes[1].target_revision, revision_three.revision);
    assert!(successes[0].snapshot_assisted_details.is_some());
    assert!(successes[1].snapshot_assisted_details.is_none());
    assert_eq!(
        successes
            .iter()
            .filter_map(|update| update.pending_update_index)
            .collect::<HashSet<_>>(),
        pending_attempts,
    );

    // Each attempt names its own requester.
    let requesters = update_requesters(&executor, &worker_id).await?;
    assert_requested_by(&requesters, first_attempt, &first_requester, 2);
    assert_requested_by(&requesters, second_attempt, &second_requester, 2);
    http_server.abort();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_revert_retries_retained_successful_and_failed_requests_after_a_success(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    revert_retries_the_retained_request(
        last_unique_id,
        deps,
        agent_update_v1,
        v2,
        AgentFiles::Untouched,
        true,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_revert_retries_retained_successful_and_failed_requests_after_a_failure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    revert_retries_the_retained_request(
        last_unique_id,
        deps,
        agent_update_v1,
        v2,
        AgentFiles::Untouched,
        false,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_revert_with_filesystem_snapshots_retries_retained_requests_with_the_files_after_a_success(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        revert_retries_the_retained_request(
            last_unique_id,
            deps,
            agent_update_v1,
            v2,
            AgentFiles::Snapshotted(store),
            true,
        )
        .await
    })
    .await
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_revert_with_filesystem_snapshots_retries_retained_requests_with_the_files_after_a_failure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        revert_retries_the_retained_request(
            last_unique_id,
            deps,
            agent_update_v1,
            v2,
            AgentFiles::Snapshotted(store),
            false,
        )
        .await
    })
    .await
}

/// A snapshot-assisted update that `succeeds` or fails, reverted to its strategy entry, runs
/// again with the same attempt and the same selected record.
async fn revert_retries_the_retained_request(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    files: AgentFiles,
    succeeds: bool,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        agent_update_v1,
        files.overrides(EVERY_THIRD_INVOCATION),
    )
    .await?;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, HashMap::new()).await?;
    // The write takes the place of one invocation, so the records stay where the agent without
    // files has them.
    files
        .write(&executor, &component, &agent_id, "/before.txt")
        .await?;
    let before_record = if files.snapshotted() { 1 } else { 2 };
    futures::stream::iter(0..before_record)
        .then(|_| {
            executor.invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        })
        .try_collect::<Vec<_>>()
        .await?;
    files
        .selected_record(&executor, &worker_id, OplogIndex::INITIAL, "stable_value")
        .await?;
    files
        .write(&executor, &component, &agent_id, "/tail.txt")
        .await?;
    if !succeeds {
        executor
            .invoke_and_await_agent(&component, &agent_id, "pre_snapshot_value", data_value!())
            .await?;
    }
    let target = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    let expected = if succeeds { ONE_SUCCEEDED } else { ONE_FAILED };
    let first_terminal = executor
        .wait_for_update_counts(&worker_id, expected, SETTLE_TIMEOUT)
        .await?;
    let (attempt_index, assisted_details) = first_terminal
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::SuccessfulUpdate(update) => Some((
                update.pending_update_index,
                update.snapshot_assisted_details.as_ref(),
            )),
            UpdateRecord::FailedUpdate(update) => Some((
                update.pending_update_index,
                update.snapshot_assisted_details.as_ref(),
            )),
            UpdateRecord::PendingUpdate(_) => None,
        })
        .map(|(attempt, details)| {
            (
                attempt.expect("terminal update must retain its admission identity"),
                details
                    .expect("terminal update must retain assisted provenance")
                    .clone(),
            )
        })
        .expect("update must have a terminal record");

    // The attempt wrote an automatic admission and a snapshot-assisted strategy entry.
    let pending_entries = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::PendingUpdate(params) => Some((
                entry.oplog_index,
                params.update_attempt_index,
                params.description.clone(),
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(pending_entries.len(), 2);
    assert!(matches!(
        pending_entries[0].2,
        PublicUpdateDescription::Automatic(_)
    ));
    assert!(matches!(
        pending_entries[1].2,
        PublicUpdateDescription::SnapshotAssistedAutomatic(_)
    ));
    assert_eq!(pending_entries[0].1, attempt_index);
    assert_eq!(pending_entries[1].1, attempt_index);
    let selection_index = pending_entries[1].0;

    executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: selection_index,
            }),
        )
        .await?;
    executor.resume(&worker_id, true).await?;
    let retried = executor
        .wait_for_update_counts(&worker_id, expected, SETTLE_TIMEOUT)
        .await?;

    // The retry reaches the same outcome with the same attempt and the same selected record.
    assert_eq!(
        retried.component_revision,
        if succeeds {
            target.revision
        } else {
            component.revision
        }
    );
    let (retried_attempt, retried_details) = retried
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::SuccessfulUpdate(update) => Some((
                update.pending_update_index,
                update.snapshot_assisted_details.as_ref(),
            )),
            UpdateRecord::FailedUpdate(update) => Some((
                update.pending_update_index,
                update.snapshot_assisted_details.as_ref(),
            )),
            UpdateRecord::PendingUpdate(_) => None,
        })
        .expect("retried update must have a terminal record");
    assert_eq!(retried_attempt, Some(attempt_index));
    assert_eq!(retried_details, Some(&assisted_details));

    // The retry writes no new strategy entry and no error, and keeps the files.
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::PendingUpdate(_))),
        2,
        "outcome-only revert must reuse the persisted strategy"
    );
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))),
        0
    );
    files
        .assert_files(
            &executor,
            &component,
            &crate::agent::keyed_agent_id(component.environment_id, &agent_id),
            &["/before.txt", "/tail.txt"],
        )
        .await?;
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn automatic_update_does_not_fallback_after_selected_snapshot_is_rejected(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    v4: &UpdateV4,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_update_v1,
        EVERY_INVOCATION,
    )
    .await?;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, HashMap::new()).await?;

    let revision_two = executor.update_component(&component.id, v2.0).await?;
    executor
        .manual_update_worker(&worker_id, revision_two.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, revision_two.revision, SETTLE_TIMEOUT)
        .await?;

    // The first invocation after the manual update writes one periodic snapshot record.
    let snapshots_before_invocation = snapshot_records(&executor, &worker_id).await?;
    let loaded_manual_snapshot = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(loaded_manual_snapshot, 1);
    let snapshots_after_invocation = executor
        .wait_for_oplog(
            &worker_id,
            SETTLE_TIMEOUT,
            "a snapshot record after the invocation",
            |oplog| {
                oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Snapshot(_)))
                    > snapshots_before_invocation
            },
        )
        .await?
        .count_of(|entry| matches!(entry, PublicOplogEntry::Snapshot(_)));
    assert_eq!(snapshots_after_invocation, snapshots_before_invocation + 1);

    let revision_four = executor.update_component(&component.id, v4.0).await?;
    executor
        .auto_update_worker(&worker_id, revision_four.revision, false)
        .await?;
    let failed = executor
        .wait_for_update_counts(&worker_id, ONE_SUCCEEDED_ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    failed_updates(&failed)
        .filter(|update| update.target_revision == revision_four.revision)
        .find_map(|update| update.snapshot_assisted_details.as_ref())
        .expect("selected snapshot rejection must record assisted failure provenance");

    let loaded_snapshot_revision = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    // Once Automatic selects the periodic snapshot, target rejection fails that update without
    // falling back to full replay or an older snapshot. The source remains healthy.
    assert_eq!(loaded_snapshot_revision, 2);
    assert_eq!(metadata.component_revision, revision_two.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED_ONE_FAILED);
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

/// A `SnapshotUpdateTest` agent of agent-updates v1 that wrote the file `/before.txt`.
struct AgentWithAWrittenFile {
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
}

/// Stores agent-updates v1 and starts its `SnapshotUpdateTest` agent with the port of
/// `http_server`. The agent writes `/before.txt` with its path as its content before its first
/// snapshot boundary, so an executor without filesystem snapshots writes no snapshot record for
/// it.
async fn agent_with_a_written_file(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    agent_update_v1: &PrecompiledComponent,
    http_server: &TestHttpServer,
) -> anyhow::Result<AgentWithAWrittenFile> {
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(executor, &component, http_server.env()).await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "write_file",
            data_value!("/before.txt".to_string(), "/before.txt".to_string()),
        )
        .await?;
    Ok(AgentWithAWrittenFile {
        component,
        agent_id,
        worker_id,
    })
}

/// The content of the file `/before.txt` of the agent.
async fn written_file(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
) -> anyhow::Result<Option<String>> {
    executor
        .invoke_and_await_typed::<Option<String>>(
            component,
            agent_id,
            "read_file",
            data_value!("/before.txt".to_string()),
        )
        .await
}

#[test]
#[timeout("120s")]
async fn an_automatic_update_after_a_file_write_without_filesystem_snapshots_replays_the_full_history_and_keeps_the_file(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = crate::fork::start_with_local_resume_and_snapshot_policy(
        deps,
        &context,
        EVERY_SECOND_INVOCATION,
    )
    .await?;
    let http_server = TestHttpServer::start().await;
    let AgentWithAWrittenFile {
        component,
        agent_id,
        worker_id,
    } = agent_with_a_written_file(&executor, &context, agent_update_v1, &http_server).await?;
    futures::stream::iter(0..2)
        .then(|_| {
            executor.invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        })
        .try_collect::<Vec<_>>()
        .await?;
    let updated = executor.update_component(&component.id, v2.0).await?;

    executor
        .auto_update_worker(&worker_id, updated.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, updated.revision, SETTLE_TIMEOUT)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, ONE_SUCCEEDED, SETTLE_TIMEOUT)
        .await?;
    let UpdateEntries {
        descriptions,
        has_snapshot_record,
    } = update_entries(&executor, &worker_id).await?;
    let file_after_update = written_file(&executor, &component, &agent_id).await?;
    let accumulated_after_update = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    // Each start creates its own emulated worker service, so the restart starts the executor
    // again instead of calling `restart`.
    drop(executor);
    let restarted = crate::fork::start_with_local_resume_and_snapshot_policy(
        deps,
        &context,
        EVERY_SECOND_INVOCATION,
    )
    .await?;
    let file_after_restart = written_file(&restarted, &component, &agent_id).await?;

    // Without a snapshot record, the update is a plain automatic full replay.
    assert!(!has_snapshot_record);
    assert_eq!(descriptions.len(), 2, "{descriptions:?}");
    assert!(all_automatic(&descriptions), "{descriptions:?}");
    assert!(successful_updates(&metadata).all(|update| update.snapshot_assisted_details.is_none()));

    // The replay keeps the state and the file, also after a restart.
    assert_eq!(accumulated_after_update, 20);
    assert_eq!(file_after_update, Some("/before.txt".to_string()));
    assert_eq!(file_after_restart, Some("/before.txt".to_string()));
    http_server.abort();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn a_host_call_divergence_of_an_automatic_update_after_a_file_write_without_filesystem_snapshots_fails_the_full_replay_and_keeps_the_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(deps, &context, EVERY_SECOND_INVOCATION).await?;
    let http_server = TestHttpServer::start().await;
    let AgentWithAWrittenFile {
        component,
        agent_id,
        worker_id,
    } = agent_with_a_written_file(&executor, &context, agent_update_v1, &http_server).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "suffix_host_value", data_value!())
        .await?;
    let updated = executor.update_component(&component.id, v2.0).await?;

    executor
        .auto_update_worker(&worker_id, updated.revision, false)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    let failed = failed_updates(&metadata).next().expect("the update fails");
    let UpdateEntries {
        descriptions,
        has_snapshot_record,
    } = update_entries(&executor, &worker_id).await?;
    let healthy = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let file = written_file(&executor, &component, &agent_id).await?;

    // Without a snapshot record, the update is a plain automatic full replay, and it fails.
    assert!(!has_snapshot_record);
    assert!(all_automatic(&descriptions), "{descriptions:?}");
    assert!(
        failed
            .details
            .as_deref()
            .is_some_and(|details| details.starts_with("UPDATE_REPLAY_FAILED")),
        "{:?}",
        failed.details
    );
    assert!(failed.snapshot_assisted_details.is_none());

    // The source agent keeps its revision, its state and the file.
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(healthy, 7);
    assert_eq!(file, Some("/before.txt".to_string()));
    http_server.abort();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn an_automatic_update_after_a_file_write_without_filesystem_snapshots_survives_a_restart_before_its_attempt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(deps, &context, EVERY_SECOND_INVOCATION).await?;
    let mut http_server = TestHttpServer::start().await;
    let AgentWithAWrittenFile {
        component,
        agent_id,
        worker_id,
    } = agent_with_a_written_file(&executor, &context, agent_update_v1, &http_server).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let mut control = http_server.f1_control(902).await;
    let invocation = executor.spawn_invoke_and_await(
        &component,
        &agent_id,
        "blocking_stable",
        data_value!(902u64),
    );
    control.await_reached().await;
    executor.interrupt(&worker_id).await?;
    control.resume();
    let _ = invocation.await?;
    executor
        .wait_for_status(&worker_id, AgentStatus::Interrupted, STATUS_TIMEOUT)
        .await?;
    let updated = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(&worker_id, updated.revision, true)
        .await?;
    let pending = executor
        .wait_for_update_counts(&worker_id, ONE_PENDING, SETTLE_TIMEOUT)
        .await?;

    let executor = executor.restart(Teardown::Drop).await?;
    executor.resume(&worker_id, true).await?;
    executor
        .wait_for_component_revision(&worker_id, updated.revision, SETTLE_TIMEOUT)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, ONE_SUCCEEDED, SETTLE_TIMEOUT)
        .await?;
    let UpdateEntries {
        descriptions,
        has_snapshot_record,
    } = update_entries(&executor, &worker_id).await?;
    let file = written_file(&executor, &component, &agent_id).await?;

    // The update stayed pending until the restart, then ran as a plain automatic full replay.
    assert_eq!(pending.component_revision, component.revision);
    assert!(!has_snapshot_record);
    assert!(all_automatic(&descriptions), "{descriptions:?}");
    assert_eq!(metadata.component_revision, updated.revision);
    assert_eq!(file, Some("/before.txt".to_string()));
    http_server.abort();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn a_revert_of_an_automatic_update_after_a_file_write_without_filesystem_snapshots_retries_the_full_replay_after_a_success(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    revert_after_a_file_write_retries_the_full_replay(
        last_unique_id,
        deps,
        agent_update_v1,
        v2,
        true,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn a_revert_of_an_automatic_update_after_a_file_write_without_filesystem_snapshots_retries_the_full_replay_after_a_failure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    revert_after_a_file_write_retries_the_full_replay(
        last_unique_id,
        deps,
        agent_update_v1,
        v2,
        false,
    )
    .await
}

/// An automatic update after a file write without filesystem snapshots that `succeeds` or
/// fails, reverted to its strategy entry, runs the full replay again with the same outcome.
async fn revert_after_a_file_write_retries_the_full_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    succeeds: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(deps, &context, EVERY_THIRD_INVOCATION).await?;
    let http_server = TestHttpServer::start().await;
    let AgentWithAWrittenFile {
        component,
        agent_id,
        worker_id,
    } = agent_with_a_written_file(&executor, &context, agent_update_v1, &http_server).await?;
    futures::stream::iter(0..2)
        .then(|_| {
            executor.invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        })
        .try_collect::<Vec<_>>()
        .await?;
    if !succeeds {
        executor
            .invoke_and_await_agent(&component, &agent_id, "pre_snapshot_value", data_value!())
            .await?;
    }
    let target = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    let expected = if succeeds { ONE_SUCCEEDED } else { ONE_FAILED };
    executor
        .wait_for_update_counts(&worker_id, expected, SETTLE_TIMEOUT)
        .await?;
    let strategy_index = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::PendingUpdate(_)))
        .ok_or_else(|| anyhow::anyhow!("the update has no strategy entry"))?;
    executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: strategy_index,
            }),
        )
        .await?;
    executor.resume(&worker_id, true).await?;
    let retried = executor
        .wait_for_update_counts(&worker_id, expected, SETTLE_TIMEOUT)
        .await?;
    let UpdateEntries {
        descriptions,
        has_snapshot_record,
    } = update_entries(&executor, &worker_id).await?;
    let file = written_file(&executor, &component, &agent_id).await?;

    // The retry reuses the plain automatic strategy entry and writes no new one.
    assert!(!has_snapshot_record);
    assert_eq!(descriptions.len(), 2, "{descriptions:?}");
    assert!(all_automatic(&descriptions), "{descriptions:?}");

    // The retry reaches the same outcome as a full replay, and keeps the file.
    assert_eq!(
        retried.component_revision,
        if succeeds {
            target.revision
        } else {
            component.revision
        }
    );
    assert!(successful_updates(&retried).all(|update| update.snapshot_assisted_details.is_none()));
    assert!(failed_updates(&retried).all(|update| update.snapshot_assisted_details.is_none()));
    assert_eq!(file, Some("/before.txt".to_string()));
    http_server.abort();
    Ok(())
}

/// The failed updates and the strategy entries of an agent's oplog.
struct FailuresAndStrategies {
    /// The details of each `FailedUpdate` entry, in oplog order.
    failures: Vec<String>,
    /// The description of each `PendingUpdate` entry, in oplog order.
    strategies: Vec<PublicUpdateDescription>,
}

async fn failures_and_strategies(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<FailuresAndStrategies> {
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    Ok(FailuresAndStrategies {
        failures: oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::FailedUpdate(params) => {
                    Some(params.details.clone().unwrap_or_default())
                }
                _ => None,
            })
            .collect(),
        strategies: oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::PendingUpdate(params) => Some(params.description.clone()),
                _ => None,
            })
            .collect(),
    })
}

#[test]
#[timeout("120s")]
async fn a_snapshot_the_target_cannot_load_makes_the_next_request_of_the_same_update_a_full_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_update_v1,
        EVERY_SECOND_INVOCATION,
    )
    .await?;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, HashMap::new()).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let snapshot_index = executor
        .wait_for_snapshot_after(&worker_id, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;
    // The target cannot load an empty snapshot; a full replay does not read it.
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, snapshot_index)
        .await?;
    let target = executor.update_component(&component.id, v2.0).await?;

    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_update_counts(&worker_id, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, ONE_SUCCEEDED_ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    let FailuresAndStrategies {
        failures,
        strategies,
    } = failures_and_strategies(&executor, &worker_id).await?;
    let accumulated = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "accumulated_value", data_value!())
        .await?;

    // The first request fails on the snapshot, and the second replays the full history.
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(
        failures[0].starts_with("UPDATE_SNAPSHOT_INCOMPATIBLE"),
        "{failures:?}"
    );
    assert_eq!(strategies.len(), 4, "{strategies:?}");
    assert!(matches!(
        strategies[1],
        PublicUpdateDescription::SnapshotAssistedAutomatic(_)
    ));
    assert!(matches!(
        strategies[3],
        PublicUpdateDescription::Automatic(_)
    ));
    assert!(successful_updates(&metadata).all(|update| update.snapshot_assisted_details.is_none()));

    // The full replay reaches the target revision with the source state.
    assert_eq!(metadata.component_revision, target.revision);
    assert_eq!(accumulated, 10);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn an_automatic_update_from_a_promoted_snapshot_that_the_target_cannot_load_fails_at_once_and_keeps_the_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    v4: &UpdateV4,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_update_v1,
        EVERY_SECOND_INVOCATION,
    )
    .await?;
    let UpdateAgent {
        agent_id,
        worker_id,
    } = start_snapshot_update_agent(&executor, &component, HashMap::new()).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    executor
        .wait_for_snapshot_after(&worker_id, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;
    let assisted = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(&worker_id, assisted.revision, false)
        .await?;
    executor
        .wait_for_update_counts(&worker_id, ONE_SUCCEEDED, SETTLE_TIMEOUT)
        .await?;
    let rejecting = executor.update_component(&component.id, v4.0).await?;

    executor
        .auto_update_worker(&worker_id, rejecting.revision, false)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, ONE_SUCCEEDED_ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    let FailuresAndStrategies {
        failures,
        strategies,
    } = failures_and_strategies(&executor, &worker_id).await?;
    let accumulated = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "accumulated_value", data_value!())
        .await?;

    // The rejecting update fails its full replay at once, without a snapshot attempt.
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(
        failures[0].starts_with("UPDATE_REPLAY_FAILED"),
        "{failures:?}"
    );
    assert_eq!(strategies.len(), 4, "{strategies:?}");
    assert!(matches!(
        strategies[1],
        PublicUpdateDescription::SnapshotAssistedAutomatic(_)
    ));
    assert!(matches!(
        strategies[3],
        PublicUpdateDescription::Automatic(_)
    ));

    // The source agent keeps the revision and the state of the first update.
    assert_eq!(metadata.component_revision, assisted.revision);
    assert_eq!(accumulated, 10);
    Ok(())
}

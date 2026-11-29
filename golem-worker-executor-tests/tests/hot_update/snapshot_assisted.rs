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
use pretty_assertions::assert_eq;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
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

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn automatic_update_promotes_snapshot_from_previous_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 1 },
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let initial = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(initial.into_typed::<u32>()?, 0);

    // Invocation completion does not wait for its queued automatic snapshot.
    let invocation_start = last_start_of(&executor, &worker_id, "loaded_snapshot_revision").await?;
    executor
        .wait_for_snapshot_after(&worker_id, invocation_start, SETTLE_TIMEOUT)
        .await?;

    let snapshots_before_update = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Snapshot(_)))
        .count();
    assert!(snapshots_before_update > 0);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            Duration::from_secs(30),
        )
        .await?;

    let snapshots_after_update = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Snapshot(_)))
        .count();
    assert_eq!(snapshots_after_update, snapshots_before_update);

    drop(executor);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 1 },
    )
    .await?;

    let loaded_snapshot_revision = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    assert_eq!(loaded_snapshot_revision.into_typed::<u32>()?, 1);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 1 },
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            Duration::from_secs(30),
        )
        .await?;

    let revision_before_snapshot = executor
        .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(revision_before_snapshot.into_typed::<u32>()?, 2);

    // Automatic snapshot creation is queued after the invocation result is published.
    let invocation_start = last_start_of(&executor, &worker_id, "revision_two_only").await?;
    executor
        .wait_for_snapshot_after(&worker_id, invocation_start, SETTLE_TIMEOUT)
        .await?;

    drop(executor);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 1 },
    )
    .await?;
    let mut events = executor.capture_output(&worker_id).await?;

    let revision = executor
        .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_snapshot_recovery_loaded(&mut events).await;
    let loaded_snapshot_revision = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    assert_eq!(revision.into_typed::<u32>()?, 2);
    assert_eq!(loaded_snapshot_revision.into_typed::<u32>()?, 2);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    skips_pre_snapshot_history_and_replays_in_flight_tail(
        last_unique_id,
        deps,
        agent_update_v1,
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        skips_pre_snapshot_history_and_replays_in_flight_tail(
            last_unique_id,
            deps,
            agent_update_v1,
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
    files: AgentFiles,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = files
        .start_with_local_resume(
            deps,
            &context,
            SnapshotPolicy::EveryNInvocation { count: 2 },
        )
        .await?;
    let mut http_server = TestHttpServer::start().await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
    files
        .write(&executor, &component, &agent_id, "/before.txt")
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "pre_snapshot_value", data_value!())
        .await?;
    assert_eq!(result.into_typed::<u32>()?, 1);
    let untouched_snapshot = if files.snapshotted() {
        None
    } else {
        Some(
            executor
                .wait_for_snapshot_after(&worker_id, OplogIndex::INITIAL, SETTLE_TIMEOUT)
                .await?,
        )
    };
    let post_snapshot = executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    assert_eq!(post_snapshot.into_typed::<u32>()?, 7);
    let snapshot_index = match untouched_snapshot {
        Some(snapshot_index) => snapshot_index,
        None => {
            files
                .selected_record(&executor, &worker_id, OplogIndex::INITIAL, "stable_value")
                .await?
        }
    };
    files
        .write(&executor, &component, &agent_id, "/tail.txt")
        .await?;
    if files.snapshotted() {
        assert!(snapshot_index < last_start_of(&executor, &worker_id, "write_file").await?);
    }
    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    let mut control = http_server.f1_control(900).await;
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let invocation = spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(
                    &component_clone,
                    &agent_id_clone,
                    "blocking_stable",
                    data_value!(900u64),
                )
                .await
        }
        .in_current_span(),
    );
    control.await_reached().await;

    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let pending_index = executor
        .get_oplog(&worker_id, snapshot_index.next())
        .await?
        .into_iter()
        .find_map(|entry| {
            matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)).then_some(entry.oplog_index)
        })
        .expect("assisted update must append PendingUpdate before source work completes");

    assert!(!invocation.is_finished());
    control.resume();
    assert_eq!(invocation.await??.into_typed::<u32>()?, 111);
    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            Duration::from_secs(30),
        )
        .await?;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let invocation_start = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params)
                if matches!(
                    &params.invocation,
                    PublicAgentInvocation::AgentMethodInvocation(method)
                        if method.method_name == "blocking_stable"
                ) =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("blocking agent invocation must have a start");
    let success_index = oplog
        .iter()
        .find_map(|entry| {
            matches!(entry.entry, PublicOplogEntry::SuccessfulUpdate(_))
                .then_some(entry.oplog_index)
        })
        .expect("assisted update must record SuccessfulUpdate");
    let invocation_end = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationFinished(params)
                if params.method_name.as_deref() == Some("blocking_stable") =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("blocking invocation must finish after the update handoff");
    assert!(
        invocation_start < pending_index
            && pending_index < success_index
            && success_index < invocation_end,
        "blocking invocation must span P and finish only after U: start={invocation_start}, P={pending_index}, U={success_index}, end={invocation_end}"
    );
    drop(executor);

    let executor = files
        .start_with_local_resume(
            deps,
            &context,
            SnapshotPolicy::EveryNInvocation { count: 2 },
        )
        .await?;
    let loaded = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(loaded.into_typed::<u32>()?, 1);
    let accumulated = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    assert_eq!(accumulated.into_typed::<u32>()?, 111);

    let metadata = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 1, 0), SETTLE_TIMEOUT)
        .await?;
    let success = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::SuccessfulUpdate(update) => Some(update),
            _ => None,
        })
        .expect("assisted update must record a successful terminal outcome");
    assert_eq!(success.mode, AgentUpdateMode::Automatic);
    let details = success
        .snapshot_assisted_details
        .as_ref()
        .expect("assisted success must expose snapshot provenance");
    assert_eq!(details.snapshot_index, snapshot_index);

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::SuccessfulUpdate(_)))
            .count(),
        1
    );
    assert!(!oplog.iter().any(|entry| matches!(
        entry.entry,
        PublicOplogEntry::FailedUpdate(_) | PublicOplogEntry::Error(_)
    )));

    let fork = executor.fork_worker(&worker_id, success_index).await?;
    let fork_value = crate::agent::invoke_and_await_agent_by_id(
        &executor,
        &component,
        &fork,
        None,
        "accumulated_value",
        data_value!(),
    )
    .await?;
    assert_eq!(fork_value.into_typed::<u32>()?, 111);
    files
        .assert_files(&executor, &component, &fork, &["/before.txt", "/tail.txt"])
        .await?;

    let later_snapshot = executor
        .wait_for_snapshot_after(&worker_id, success_index, SETTLE_TIMEOUT)
        .await?;
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, later_snapshot)
        .await?;
    let owned = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !executor.stop_worker_if_idle(&owned).await? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    let mut events = executor.capture_output(&worker_id).await?;
    let recovered = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?;
    assert_eq!(recovered.into_typed::<u32>()?, 111);
    tokio::time::timeout(Duration::from_secs(10), async {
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
                Ok(AgentEvent::SnapshotRecoverySucceeded {
                    snapshot_index: recovered_index,
                    ..
                }) if rejected_later_snapshot && recovered_index == snapshot_index => break,
                _ => {}
            }
        }
        assert!(rejected_later_snapshot);
    })
    .await?;
    files
        .assert_files(
            &executor,
            &component,
            &crate::agent::keyed_agent_id(component.environment_id, &agent_id),
            &["/before.txt", "/tail.txt"],
        )
        .await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    http_server.abort();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn automatic_snapshot_assisted_rejects_agent_mode_change(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_automatic_update_rejects_agent_mode_change(
        last_unique_id,
        deps,
        agent_update_v1,
        SnapshotPolicy::EveryNInvocation { count: 1 },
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 3 },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    for _ in 0..2 {
        let stable = executor
            .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
            .await?;
        assert_eq!(stable.into_typed::<u32>()?, 7);
    }
    let snapshot_index = executor
        .wait_for_snapshot_after(&worker_id, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;
    let source_value = executor
        .invoke_and_await_agent(&component, &agent_id, "pre_snapshot_value", data_value!())
        .await?;
    assert_eq!(source_value.into_typed::<u32>()?, 1);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;

    let metadata = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
        .await?;
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(metadata.retry_count, 0);
    assert_eq!(metadata.last_error, None);
    let failure = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => Some(update),
            _ => None,
        })
        .expect("suffix mismatch must record one failed update");
    assert_eq!(failure.mode, AgentUpdateMode::Automatic);
    let details = failure
        .snapshot_assisted_details
        .as_ref()
        .expect("suffix replay failure must expose attempted provenance");
    assert_eq!(details.snapshot_index, snapshot_index);

    let source = executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    assert_eq!(source.into_typed::<u32>()?, 7);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::FailedUpdate(_)))
            .count(),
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
    failure: SnapshotAssistedSuffixFailure,
    files: AgentFiles,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = files
        .start(
            deps,
            &context,
            SnapshotPolicy::EveryNInvocation { count: 2 },
        )
        .await?;
    let http_server = TestHttpServer::start().await;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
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
    let (function, input, expected_cause, expected_class) = match failure {
        SnapshotAssistedSuffixFailure::HostCallDivergence => (
            "suffix_host_value",
            data_value!(),
            "unexpected oplog entry",
            UpdateFailureClass::Divergence,
        ),
        SnapshotAssistedSuffixFailure::Trap => (
            "suffix_trap",
            data_value!(),
            "component trapped",
            UpdateFailureClass::TargetTrap,
        ),
        SnapshotAssistedSuffixFailure::Exit => (
            "suffix_exit",
            data_value!(),
            "exit",
            UpdateFailureClass::Interrupted,
        ),
    };
    let source_result = executor
        .invoke_and_await_agent(&component, &agent_id, function, input)
        .await?;
    assert_eq!(source_result.into_typed::<u32>()?, 7);
    // The record after the tail write and the diverging call is rejected, so the update selects
    // the record before them and replays both.
    files
        .reject_record_after(&executor, &worker_id, function)
        .await?;

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
        .await?;
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(metadata.retry_count, 0);
    assert_eq!(metadata.last_error, None);
    let failed = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => Some(update),
            _ => None,
        })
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

    let healthy = executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    assert_eq!(healthy.into_typed::<u32>()?, 7);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::FailedUpdate(_)))
            .count(),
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_snapshot_assisted_suffix_failure(
        last_unique_id,
        deps,
        agent_update_v1,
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        assert_snapshot_assisted_suffix_failure(
            last_unique_id,
            deps,
            agent_update_v1,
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_snapshot_assisted_suffix_failure(
        last_unique_id,
        deps,
        agent_update_v1,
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_snapshot_assisted_suffix_failure(
        last_unique_id,
        deps,
        agent_update_v1,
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 2 },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    executor
        .wait_for_snapshot_after(&worker_id, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;

    let rejecting = executor
        .update_component(&component.id, "it_agent_update_v4_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, rejecting.revision, false)
        .await?;
    let failed = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
        .await?;
    assert_eq!(failed.component_revision, component.revision);
    let cause = failed
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => update.details.as_deref(),
            _ => None,
        })
        .unwrap_or_default();
    assert!(
        cause.contains("Invalid snapshot - simulating failure"),
        "{cause}"
    );

    let compatible = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, compatible.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, compatible.revision, Duration::from_secs(30))
        .await?;
    let revision = executor
        .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(revision.into_typed::<u32>()?, 2);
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let config = OplogConfig {
        max_payload_size: 0,
        default_snapshotting: SnapshotPolicy::EveryNInvocation { count: 2 },
        ..Default::default()
    };
    let executor = start_customized(deps, &context, None, None, None, None, Some(config)).await?;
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

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 1, 0), SETTLE_TIMEOUT)
        .await?;
    let success = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::SuccessfulUpdate(update) => Some(update),
            _ => None,
        })
        .expect("the update succeeds");

    assert_eq!(metadata.component_revision, updated_component.revision);
    assert!(success.snapshot_assisted_details.is_some());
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let config = OplogConfig {
        max_payload_size: 0,
        default_snapshotting: SnapshotPolicy::EveryNInvocation { count: 2 },
        ..Default::default()
    };
    let executor = start_customized(deps, &context, None, None, None, None, Some(config)).await?;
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

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
        .await?;
    let failed = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => Some(update),
            _ => None,
        })
        .expect("the update fails");
    let details = failed.details.as_deref().unwrap_or_default();
    assert!(
        details.starts_with("UPDATE_SNAPSHOT_UNAVAILABLE"),
        "{details}"
    );
    assert_eq!(metadata.component_revision, component.revision);
    drop(executor);

    // A fresh start folds the failed update from the oplog: it never selects the lost record
    // again, also where its payload downloads, and replays the whole history.
    let executor = start_customized(
        deps,
        &context,
        None,
        None,
        None,
        None,
        Some(OplogConfig {
            max_payload_size: 0,
            default_snapshotting: SnapshotPolicy::EveryNInvocation { count: 2 },
            ..Default::default()
        }),
    )
    .await?;
    let loaded = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?
        .into_typed::<u32>()?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
        .await?;
    assert_eq!(loaded, 0);
    assert_eq!(metadata.component_revision, component.revision);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn automatic_and_manual_update_contracts_remain_distinct(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let strict_context = TestContext::new(last_unique_id);
    let strict = start_with_snapshot_policy(
        deps,
        &strict_context,
        SnapshotPolicy::EveryNInvocation { count: 2 },
    )
    .await?;
    let strict_component = strict
        .component_dep(&strict_context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let strict_worker = strict
        .start_agent(&strict_component.id, agent_id.clone())
        .await?;
    strict
        .invoke_and_await_agent(
            &strict_component,
            &agent_id,
            "pre_snapshot_value",
            data_value!(),
        )
        .await?;
    strict
        .wait_for_snapshot_after(&strict_worker, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;
    let strict_target = strict
        .update_component(&strict_component.id, "it_agent_update_v2_release")
        .await?;
    strict
        .auto_update_worker(&strict_worker, strict_target.revision, false)
        .await?;
    let automatic_metadata = strict
        .wait_for_update_counts(&strict_worker, UpdateCounts::new(0, 1, 0), SETTLE_TIMEOUT)
        .await?;
    assert_eq!(
        automatic_metadata.component_revision,
        strict_target.revision
    );
    let automatic_success = automatic_metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::SuccessfulUpdate(update) => Some(update),
            _ => None,
        })
        .expect("automatic update must complete");
    assert!(automatic_success.snapshot_assisted_details.is_some());
    drop(strict);

    let manual_context = TestContext::new(last_unique_id);
    let manual = start(deps, &manual_context).await?;
    let mut http_server = TestHttpServer::start().await;
    let manual_component = manual
        .component_dep(&manual_context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let manual_worker = manual
        .start_agent_with(
            &manual_component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
    let manual_target = manual
        .update_component(&manual_component.id, "it_agent_update_v2_release")
        .await?;
    let mut control = http_server.f1_control(700).await;
    let manual_clone = manual.clone();
    let component_clone = manual_component.clone();
    let agent_clone = agent_id.clone();
    let invocation = spawn(async move {
        manual_clone
            .invoke_and_await_agent(
                &component_clone,
                &agent_clone,
                "blocking_stable",
                data_value!(700u64),
            )
            .await
    });
    control.await_reached().await;
    manual
        .manual_update_worker(&manual_worker, manual_target.revision, false)
        .await?;
    let pending = manual
        .wait_for_update_counts(&manual_worker, UpdateCounts::new(1, 0, 0), SETTLE_TIMEOUT)
        .await?;
    assert_eq!(pending.component_revision, manual_component.revision);
    assert!(!invocation.is_finished());
    control.resume();
    assert_eq!(invocation.await??.into_typed::<u32>()?, 100);
    manual
        .wait_for_component_revision(
            &manual_worker,
            manual_target.revision,
            Duration::from_secs(30),
        )
        .await?;
    assert_eq!(
        UpdateCounts::of(&manual.get_worker_metadata(&manual_worker).await?),
        UpdateCounts::new(0, 1, 0)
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    restart_before_attempt_and_later_update_modes_succeed(
        last_unique_id,
        deps,
        agent_update_v1,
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        store.set_save_delay(Duration::from_secs(2));
        restart_before_attempt_and_later_update_modes_succeed(
            last_unique_id,
            deps,
            agent_update_v1,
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
    files: AgentFiles,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let policy = SnapshotPolicy::EveryNInvocation { count: 2 };
    let executor = files.start(deps, &context, policy.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let mut http_server = TestHttpServer::start().await;
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
    // Two writes keep the records where the agent without files has them.
    files
        .write(&executor, &component, &agent_id, "/before.txt")
        .await?;
    if files.snapshotted() {
        // An upload still in flight would skip the next periodic snapshot boundary.
        crate::filesystem_snapshots::newest_snapshot_confirmed(&executor, &worker_id).await?;
    }
    files
        .write(&executor, &component, &agent_id, "/before-2.txt")
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let snapshot_index = files
        .selected_record(&executor, &worker_id, OplogIndex::INITIAL, "stable_value")
        .await?;
    if files.snapshotted() {
        crate::filesystem_snapshots::newest_snapshot_confirmed(&executor, &worker_id).await?;
    }
    files
        .write(&executor, &component, &agent_id, "/tail.txt")
        .await?;

    let mut control = http_server.f1_control(901).await;
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let invocation = spawn(async move {
        executor_clone
            .invoke_and_await_agent(
                &component_clone,
                &agent_id_clone,
                "blocking_stable",
                data_value!(901u64),
            )
            .await
    });
    control.await_reached().await;
    let executor_clone = executor.clone();
    let worker_id_clone = worker_id.clone();
    let interrupt = spawn(async move { executor_clone.interrupt(&worker_id_clone).await });
    control.resume();
    interrupt.await??;
    let _ = invocation.await?;
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Interrupted,
            Duration::from_secs(10),
        )
        .await?;
    let assisted = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    // The strategy entry of this update is written after the restart: it must still name the
    // requester of the admission.
    let assisted_requester = callers::account(AccountId::new());
    let assisted_attempt = executor
        .update_worker_as_caller(
            &worker_id,
            AgentUpdateMode::Automatic,
            assisted.revision,
            true,
            assisted_requester.clone(),
        )
        .await?;
    let pending = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(1, 0, 0), SETTLE_TIMEOUT)
        .await?;
    assert_eq!(pending.component_revision, component.revision);
    drop(executor);

    let executor = files.start(deps, &context, policy).await?;
    executor.resume(&worker_id, true).await?;
    executor
        .wait_for_component_revision(&worker_id, assisted.revision, Duration::from_secs(30))
        .await?;
    let first_update = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(UpdateCounts::of(&first_update), UpdateCounts::new(0, 1, 0));
    assert_eq!(
        first_update.updates.iter().find_map(|record| match record {
            UpdateRecord::SuccessfulUpdate(update) => update
                .snapshot_assisted_details
                .as_ref()
                .map(|details| details.snapshot_index),
            _ => None,
        }),
        Some(snapshot_index),
        "the update after the restart restores the record before the tail"
    );
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(30))
        .await?;

    let automatic_without_new_snapshot = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, automatic_without_new_snapshot.revision, false)
        .await?;
    executor
        .wait_for_component_revision(
            &worker_id,
            automatic_without_new_snapshot.revision,
            Duration::from_secs(30),
        )
        .await?;

    let manual = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    let manual_requester = callers::account(AccountId::new());
    let manual_attempt = executor
        .update_worker_as_caller(
            &worker_id,
            AgentUpdateMode::Manual,
            manual.revision,
            false,
            manual_requester.clone(),
        )
        .await?;
    executor
        .wait_for_component_revision(&worker_id, manual.revision, Duration::from_secs(30))
        .await?;
    let before_snapshot = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .last()
        .unwrap()
        .oplog_index;
    for _ in 0..2 {
        executor
            .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
            .await?;
    }
    executor
        .wait_for_snapshot_after(&worker_id, before_snapshot, SETTLE_TIMEOUT)
        .await?;

    let assisted_again = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, assisted_again.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, assisted_again.revision, Duration::from_secs(30))
        .await?;
    assert_eq!(
        UpdateCounts::of(&executor.get_worker_metadata(&worker_id).await?),
        UpdateCounts::new(0, 4, 0)
    );
    // The admission and the strategy entry of the first update, and the queued manual update
    // and its `PendingUpdate`, each name their own requester.
    let requesters = update_requesters(&executor, &worker_id).await?;
    assert_requested_by(&requesters, assisted_attempt, &assisted_requester, 2);
    assert_requested_by(&requesters, manual_attempt, &manual_requester, 2);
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
async fn queued_automatic_targets_select_strategy_when_each_reaches_queue_head(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 1 },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let mut http_server = TestHttpServer::start().await;
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    executor
        .wait_for_snapshot_after(&worker_id, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;
    let mut control = http_server.f1_control(902).await;
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let invocation = spawn(async move {
        executor_clone
            .invoke_and_await_agent(
                &component_clone,
                &agent_id_clone,
                "blocking_stable",
                data_value!(902u64),
            )
            .await
    });
    control.await_reached().await;
    let executor_clone = executor.clone();
    let worker_id_clone = worker_id.clone();
    let interrupt = spawn(async move { executor_clone.interrupt(&worker_id_clone).await });
    control.resume();
    interrupt.await??;
    let _ = invocation.await?;
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Interrupted,
            Duration::from_secs(10),
        )
        .await?;

    let revision_two = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    let revision_three = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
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
        .wait_for_component_revision(&worker_id, revision_three.revision, Duration::from_secs(30))
        .await?;
    let completed = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 2, 0), SETTLE_TIMEOUT)
        .await?;
    assert_eq!(completed.component_revision, revision_three.revision);
    let successes = completed
        .updates
        .iter()
        .filter_map(|record| match record {
            UpdateRecord::SuccessfulUpdate(update) => Some(update),
            _ => None,
        })
        .collect::<Vec<_>>();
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
    let requesters = update_requesters(&executor, &worker_id).await?;
    assert_requested_by(&requesters, first_attempt, &first_requester, 2);
    assert_requested_by(&requesters, second_attempt, &second_requester, 2);
    http_server.abort();
    Ok(())
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_revert_retries_retained_successful_and_failed_requests(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    revert_retries_retained_successful_and_failed_requests(
        last_unique_id,
        deps,
        agent_update_v1,
        AgentFiles::Untouched,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn snapshot_assisted_revert_with_filesystem_snapshots_retries_retained_requests_with_the_files(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        revert_retries_retained_successful_and_failed_requests(
            last_unique_id,
            deps,
            agent_update_v1,
            AgentFiles::Snapshotted(store),
        )
        .await
    })
    .await
}

async fn revert_retries_retained_successful_and_failed_requests(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    files: AgentFiles,
) -> anyhow::Result<()> {
    for succeeds in [true, false] {
        let context = TestContext::new(last_unique_id);
        let executor = files
            .start(
                deps,
                &context,
                SnapshotPolicy::EveryNInvocation { count: 3 },
            )
            .await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_update_v1)
            .store()
            .await?;
        let agent_id = agent_key!("SnapshotUpdateTest");
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        // The write takes the place of one invocation, so the records stay where the agent
        // without files has them.
        files
            .write(&executor, &component, &agent_id, "/before.txt")
            .await?;
        let before_record = if files.snapshotted() { 1 } else { 2 };
        futures::stream::iter(0..before_record)
            .then(|_| {
                executor.invoke_and_await_agent(
                    &component,
                    &agent_id,
                    "stable_value",
                    data_value!(),
                )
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
        let target = executor
            .update_component(&component.id, "it_agent_update_v2_release")
            .await?;
        executor
            .auto_update_worker(&worker_id, target.revision, false)
            .await?;
        let expected = if succeeds {
            UpdateCounts::new(0, 1, 0)
        } else {
            UpdateCounts::new(0, 0, 1)
        };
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
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)))
                .count(),
            2,
            "outcome-only revert must reuse the persisted strategy"
        );
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
                .count(),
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
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn automatic_update_does_not_fallback_after_selected_snapshot_is_rejected(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 1 },
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let revision_two = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, revision_two.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, revision_two.revision, Duration::from_secs(30))
        .await?;

    let snapshots_before_invocation = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Snapshot(_)))
        .count();
    let loaded_manual_snapshot = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(loaded_manual_snapshot.into_typed::<u32>()?, 1);
    let snapshots_after_invocation = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let count = executor
                .get_oplog(&worker_id, OplogIndex::INITIAL)
                .await?
                .iter()
                .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Snapshot(_)))
                .count();
            if count > snapshots_before_invocation {
                break Ok::<_, anyhow::Error>(count);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    assert_eq!(snapshots_after_invocation, snapshots_before_invocation + 1);

    let revision_four = executor
        .update_component(&component.id, "it_agent_update_v4_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, revision_four.revision, false)
        .await?;
    let failed = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 1, 1), SETTLE_TIMEOUT)
        .await?;
    failed
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update)
                if update.target_revision == revision_four.revision =>
            {
                update.snapshot_assisted_details.as_ref()
            }
            _ => None,
        })
        .expect("selected snapshot rejection must record assisted failure provenance");

    let loaded_snapshot_revision = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    // Once Automatic selects the periodic snapshot, target rejection fails that update without
    // falling back to full replay or an older snapshot. The source remains healthy.
    assert_eq!(loaded_snapshot_revision.into_typed::<u32>()?, 2);
    assert_eq!(metadata.component_revision, revision_two.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 1));
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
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
) -> anyhow::Result<(
    ComponentDto,
    golem_common::model::agent::ParsedAgentKey,
    OwnedAgentId,
)> {
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            HashMap::from([("PORT".to_string(), http_server.port().to_string())]),
            Vec::new(),
        )
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "write_file",
            data_value!("/before.txt".to_string(), "/before.txt".to_string()),
        )
        .await?;
    Ok((component, agent_id, worker_id))
}

/// The content of the file `/before.txt` of the agent.
async fn written_file(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &golem_common::model::agent::ParsedAgentKey,
) -> anyhow::Result<Option<String>> {
    executor
        .invoke_and_await_agent(
            component,
            agent_id,
            "read_file",
            data_value!("/before.txt".to_string()),
        )
        .await?
        .into_typed::<Option<String>>()
}

#[test]
#[timeout("120s")]
async fn an_automatic_update_after_a_file_write_without_filesystem_snapshots_replays_the_full_history_and_keeps_the_file(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let policy = SnapshotPolicy::EveryNInvocation { count: 2 };
    let executor =
        crate::fork::start_with_local_resume_and_snapshot_policy(deps, &context, policy.clone())
            .await?;
    let http_server = TestHttpServer::start().await;
    let (component, agent_id, worker_id) =
        agent_with_a_written_file(&executor, &context, agent_update_v1, &http_server).await?;
    futures::stream::iter(0..2)
        .then(|_| {
            executor.invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        })
        .try_collect::<Vec<_>>()
        .await?;
    let updated = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    executor
        .auto_update_worker(&worker_id, updated.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, updated.revision, Duration::from_secs(30))
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 1, 0), SETTLE_TIMEOUT)
        .await?;
    let (descriptions, has_snapshot_record) = update_entries(&executor, &worker_id).await?;
    let file_after_update = written_file(&executor, &component, &agent_id).await?;
    let accumulated_after_update = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?
        .into_typed::<u32>()?;
    drop(executor);
    let restarted =
        crate::fork::start_with_local_resume_and_snapshot_policy(deps, &context, policy).await?;
    let file_after_restart = written_file(&restarted, &component, &agent_id).await?;

    assert!(!has_snapshot_record);
    assert_eq!(descriptions.len(), 2, "{descriptions:?}");
    assert!(all_automatic(&descriptions), "{descriptions:?}");
    assert!(metadata.updates.iter().all(|record| match record {
        UpdateRecord::SuccessfulUpdate(update) => update.snapshot_assisted_details.is_none(),
        _ => true,
    }));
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 2 },
    )
    .await?;
    let http_server = TestHttpServer::start().await;
    let (component, agent_id, worker_id) =
        agent_with_a_written_file(&executor, &context, agent_update_v1, &http_server).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "suffix_host_value", data_value!())
        .await?;
    let updated = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    executor
        .auto_update_worker(&worker_id, updated.revision, false)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
        .await?;
    let failed = metadata
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => Some(update),
            _ => None,
        })
        .expect("the update fails");
    let (descriptions, has_snapshot_record) = update_entries(&executor, &worker_id).await?;
    let healthy = executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?
        .into_typed::<u32>()?;
    let file = written_file(&executor, &component, &agent_id).await?;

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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let policy = SnapshotPolicy::EveryNInvocation { count: 2 };
    let executor = start_with_snapshot_policy(deps, &context, policy.clone()).await?;
    let mut http_server = TestHttpServer::start().await;
    let (component, agent_id, worker_id) =
        agent_with_a_written_file(&executor, &context, agent_update_v1, &http_server).await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    let mut control = http_server.f1_control(902).await;
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let agent_id_clone = agent_id.clone();
    let invocation = spawn(async move {
        executor_clone
            .invoke_and_await_agent(
                &component_clone,
                &agent_id_clone,
                "blocking_stable",
                data_value!(902u64),
            )
            .await
    });
    control.await_reached().await;
    executor.interrupt(&worker_id).await?;
    control.resume();
    let _ = invocation.await?;
    executor
        .wait_for_status(
            &worker_id,
            AgentStatus::Interrupted,
            Duration::from_secs(10),
        )
        .await?;
    let updated = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated.revision, true)
        .await?;
    let pending = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(1, 0, 0), SETTLE_TIMEOUT)
        .await?;
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, policy).await?;
    executor.resume(&worker_id, true).await?;
    executor
        .wait_for_component_revision(&worker_id, updated.revision, Duration::from_secs(30))
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 1, 0), SETTLE_TIMEOUT)
        .await?;
    let (descriptions, has_snapshot_record) = update_entries(&executor, &worker_id).await?;
    let file = written_file(&executor, &component, &agent_id).await?;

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
async fn a_revert_of_an_automatic_update_after_a_file_write_without_filesystem_snapshots_retries_the_full_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    futures::stream::iter([true, false])
        .then(|succeeds| async move {
            let context = TestContext::new(last_unique_id);
            let executor = start_with_snapshot_policy(
                deps,
                &context,
                SnapshotPolicy::EveryNInvocation { count: 3 },
            )
            .await?;
            let http_server = TestHttpServer::start().await;
            let (component, agent_id, worker_id) =
                agent_with_a_written_file(&executor, &context, agent_update_v1, &http_server)
                    .await?;
            futures::stream::iter(0..2)
                .then(|_| {
                    executor.invoke_and_await_agent(
                        &component,
                        &agent_id,
                        "stable_value",
                        data_value!(),
                    )
                })
                .try_collect::<Vec<_>>()
                .await?;
            if !succeeds {
                executor
                    .invoke_and_await_agent(
                        &component,
                        &agent_id,
                        "pre_snapshot_value",
                        data_value!(),
                    )
                    .await?;
            }
            let target = executor
                .update_component(&component.id, "it_agent_update_v2_release")
                .await?;
            executor
                .auto_update_worker(&worker_id, target.revision, false)
                .await?;
            let expected = if succeeds {
                UpdateCounts::new(0, 1, 0)
            } else {
                UpdateCounts::new(0, 0, 1)
            };
            executor
                .wait_for_update_counts(&worker_id, expected, SETTLE_TIMEOUT)
                .await?;
            let strategy_index = executor
                .get_oplog(&worker_id, OplogIndex::INITIAL)
                .await?
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)))
                .map(|entry| entry.oplog_index)
                .next_back()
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
            let (descriptions, has_snapshot_record) = update_entries(&executor, &worker_id).await?;
            let file = written_file(&executor, &component, &agent_id).await?;

            assert!(!has_snapshot_record);
            assert_eq!(descriptions.len(), 2, "{descriptions:?}");
            assert!(all_automatic(&descriptions), "{descriptions:?}");
            assert_eq!(
                retried.component_revision,
                if succeeds {
                    target.revision
                } else {
                    component.revision
                }
            );
            assert!(retried.updates.iter().all(|record| match record {
                UpdateRecord::SuccessfulUpdate(update) =>
                    update.snapshot_assisted_details.is_none(),
                UpdateRecord::FailedUpdate(update) => update.snapshot_assisted_details.is_none(),
                UpdateRecord::PendingUpdate(_) => true,
            }));
            assert_eq!(file, Some("/before.txt".to_string()));
            http_server.abort();
            anyhow::Ok(())
        })
        .try_collect::<Vec<_>>()
        .await?;
    Ok(())
}

/// The details of each failed update of the agent, and the description of each `PendingUpdate`
/// entry, in oplog order.
async fn failures_and_strategies(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<(Vec<String>, Vec<PublicUpdateDescription>)> {
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    Ok((
        oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::FailedUpdate(params) => {
                    Some(params.details.clone().unwrap_or_default())
                }
                _ => None,
            })
            .collect(),
        oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::PendingUpdate(params) => Some(params.description.clone()),
                _ => None,
            })
            .collect(),
    ))
}

#[test]
#[timeout("120s")]
async fn a_snapshot_the_target_cannot_load_makes_the_next_request_of_the_same_update_a_full_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 2 },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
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
    let target = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;

    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
        .await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 1, 1), SETTLE_TIMEOUT)
        .await?;
    let (failures, strategies) = failures_and_strategies(&executor, &worker_id).await?;
    let accumulated = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?
        .into_typed::<u32>()?;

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
    assert!(metadata.updates.iter().all(|record| match record {
        UpdateRecord::SuccessfulUpdate(update) => update.snapshot_assisted_details.is_none(),
        _ => true,
    }));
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 2 },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "stable_value", data_value!())
        .await?;
    executor
        .wait_for_snapshot_after(&worker_id, OplogIndex::INITIAL, SETTLE_TIMEOUT)
        .await?;
    let assisted = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, assisted.revision, false)
        .await?;
    executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 1, 0), SETTLE_TIMEOUT)
        .await?;
    let rejecting = executor
        .update_component(&component.id, "it_agent_update_v4_release")
        .await?;

    executor
        .auto_update_worker(&worker_id, rejecting.revision, false)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 1, 1), SETTLE_TIMEOUT)
        .await?;
    let (failures, strategies) = failures_and_strategies(&executor, &worker_id).await?;
    let accumulated = executor
        .invoke_and_await_agent(&component, &agent_id, "accumulated_value", data_value!())
        .await?
        .into_typed::<u32>()?;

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
    assert_eq!(metadata.component_revision, assisted.revision);
    assert_eq!(accumulated, 10);
    Ok(())
}

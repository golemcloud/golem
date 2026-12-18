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

/// How long a test waits for captured agent events after the invocation that caused them.
const EVENT_TIMEOUT: Duration = Duration::from_secs(10);

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_valid_tail_recovers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(deps, &context, EVERY_SECOND_INVOCATION).await?;
    let PeriodicSnapshotAfterUpdate {
        component,
        agent_id,
        worker_id,
        snapshot_index,
    } = manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1, v2).await?;
    let tail = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(tail, 2);

    // The tail after the periodic snapshot finished, and wrote no newer snapshot.
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .last_index_of(|entry| matches!(entry, PublicOplogEntry::Snapshot(_)))
            .unwrap(),
        snapshot_index
    );
    assert!(oplog.iter().any(|entry| entry.oplog_index > snapshot_index
        && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))));
    let executor = executor.restart(Teardown::Drop).await?;

    // The recovery loads the periodic snapshot and keeps the updated revision.
    let mut events = executor.capture_output(&worker_id).await?;
    let result = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(result, 2);
    assert_snapshot_recovery_loaded(&mut events).await;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_result_divergence_uses_manual_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(deps, &context, EVERY_SECOND_INVOCATION).await?;
    let PeriodicSnapshotAfterUpdate {
        component,
        agent_id,
        worker_id,
        snapshot_index,
    } = manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1, v2).await?;
    let tail = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(tail, 1);

    // The tail after the periodic snapshot finished, and wrote no newer snapshot.
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .last_index_of(|entry| matches!(entry, PublicOplogEntry::Snapshot(_)))
            .unwrap(),
        snapshot_index
    );
    assert!(oplog.iter().any(|entry| entry.oplog_index > snapshot_index
        && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))));
    let executor = executor.restart(Teardown::Drop).await?;

    // The periodic snapshot loads, its replayed result diverges, and the recovery retries from
    // the manual baseline.
    let mut events = executor.capture_output(&worker_id).await?;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await;
    assert_eq!(
        recovered_snapshot(&mut events).await?,
        Ok(snapshot_index),
        "The periodic snapshot must load before its result diverges"
    );
    assert!(
        result.is_ok(),
        "Result divergence after snapshot {snapshot_index} must retry the valid manual baseline: {result:?}"
    );
    assert_eq!(result?.into_typed::<u32>()?, 1);
    let failed_index = within(EVENT_TIMEOUT, "the periodic snapshot rejection", async {
        while let Some(event) = events.recv().await {
            if let Ok(AgentEvent::SnapshotRecoveryFailed {
                snapshot_index,
                error,
                ..
            }) = AgentEvent::try_from(event)
            {
                assert!(error.contains("loaded_snapshot_revision"), "{error}");
                return snapshot_index;
            }
        }
        panic!("Missing periodic snapshot rejection");
    })
    .await?;
    assert_eq!(failed_index, snapshot_index);
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);
    Ok(())
}

async fn assert_manual_periodic_snapshot_rejection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    newer_snapshot: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let config = OplogConfig {
        default_snapshotting: EVERY_SECOND_INVOCATION,
        ..Default::default()
    };
    let executor = start_with_oplog_config(deps, &context, Some(config)).await?;
    let PeriodicSnapshotAfterUpdate {
        component,
        agent_id,
        worker_id,
        snapshot_index: rejected_index,
    } = manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1, v2).await?;
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, rejected_index)
        .await?;
    executor.stop_when_idle(&worker_id, STOP_TIMEOUT).await?;

    // The next start rejects the periodic snapshot and falls back to live execution.
    let mut events = executor.capture_output(&worker_id).await?;
    let result = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(result, 2);
    assert_snapshot_recovery_failed(&mut events, "load-snapshot returned error").await;
    within(
        EVENT_TIMEOUT,
        "the live invocation after the fallback",
        async {
            while let Some(event) = events.recv().await {
                if let Ok(AgentEvent::InvocationFinished { function, .. }) =
                    AgentEvent::try_from(event)
                    && function == "revision_two_only"
                {
                    return;
                }
            }
            panic!("Missing live invocation completion after fallback");
        },
    )
    .await?;

    let expected_snapshot = if newer_snapshot {
        let result = executor
            .invoke_and_await_typed::<u32>(
                &component,
                &agent_id,
                "revision_two_only",
                data_value!(),
            )
            .await?;
        assert_eq!(result, 2);
        let new_index = executor
            .wait_for_snapshot_after(&worker_id, rejected_index, SNAPSHOT_TIMEOUT)
            .await?;
        executor.stop_when_idle(&worker_id, STOP_TIMEOUT).await?;
        Some(new_index)
    } else {
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let rejection_index = oplog
            .last_index_of(|entry| {
                matches!(entry, PublicOplogEntry::PeriodicSnapshotRejections(rejections)
                    if rejections.indexes == [rejected_index])
            })
            .expect("successful fallback must commit the exact rejected index");
        assert!(rejection_index > rejected_index);
        assert_eq!(
            oplog
                .last_index_of(|entry| matches!(entry, PublicOplogEntry::Snapshot(_)))
                .unwrap(),
            rejected_index
        );
        None
    };
    let executor = if newer_snapshot {
        executor
    } else {
        let executor = executor.restart(Teardown::Drop).await?;
        executor.evict_cached_status(&worker_id.agent_id).await?;
        executor
    };
    let mut events = if newer_snapshot {
        events
    } else {
        drop(events);
        executor.capture_output(&worker_id).await?
    };
    let result = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(result, 2);

    // The next start selects the newer snapshot, or any snapshot but the rejected one.
    let selected = recovered_snapshot(&mut events).await?;
    match expected_snapshot {
        Some(expected) => assert_eq!(
            selected,
            Ok(expected),
            "A newer snapshot must be eligible after successful live execution and unload"
        ),
        None => assert_ne!(
            selected.expect("Unexpected recovery failure"),
            rejected_index,
            "Executor restart selected the rejected periodic snapshot again"
        ),
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_rejection_survives_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_manual_periodic_snapshot_rejection(last_unique_id, deps, agent_update_v1, v2, false)
        .await
}

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_rejection_allows_newer_snapshot_after_unload(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_manual_periodic_snapshot_rejection(last_unique_id, deps, agent_update_v1, v2, true).await
}

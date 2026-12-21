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

/// The start reads the update entry for its filesystem baseline, and context initialization
/// reads the snapshot boundary, before recovery loads it.
const MANUAL_SNAPSHOT_READS_BEFORE_LOAD: usize = 2;

/// How the manual-update snapshot is made unreadable on restart.
enum ManualSnapshotLoadFailure {
    /// The oplog entry at the snapshot index is not the update that wrote it.
    InvalidEntry,
    /// The snapshot payload's download fails. `ExternalSnapshotUpdateTest` writes a snapshot
    /// larger than the default `max_payload_size`, so it is stored outside the oplog.
    PayloadDownload,
}

/// A manual-update snapshot that cannot be read on restart. The oplog before
/// that update was recorded against a build the current one is incompatible
/// with, so there is no full replay to fall back to: the start attempt has to
/// fail and leave the baseline in place for the next one.
async fn assert_manual_snapshot_load_failure_fails_the_start_and_keeps_the_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    failure: ManualSnapshotLoadFailure,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let agent_id = agent_key!("ExternalSnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let initial = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(initial, 0);

    let updated_component = executor.update_component(&component.id, v2.0).await?;
    executor
        .manual_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, updated_component.revision, SETTLE_TIMEOUT)
        .await?;

    // Committed before the restart, so the update is complete and not re-run on recovery.
    let after_update = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(after_update, 1);
    let snapshot_index =
        manual_snapshot_index(&executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?)
            .expect("Expected the manual update's pending-update entry");

    let executor = executor.restart(Teardown::Drop).await?;

    let expected_error = match failure {
        ManualSnapshotLoadFailure::InvalidEntry => {
            executor.return_non_snapshot_after_oplog_reads(
                &worker_id.agent_id,
                snapshot_index,
                MANUAL_SNAPSHOT_READS_BEFORE_LOAD,
            );
            "Expected Snapshot entry"
        }
        ManualSnapshotLoadFailure::PayloadDownload => {
            executor.fail_next_oplog_download(&worker_id.agent_id);
            "Failed to download snapshot payload"
        }
    };
    let mut events = executor.capture_output(&worker_id).await?;

    // The start whose snapshot cannot be read fails, and the agent records the recovery error.
    let failed_start = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await;
    assert!(
        failed_start.is_err(),
        "the start whose snapshot could not be read must not succeed: {failed_start:?}"
    );
    assert_snapshot_recovery_failed(&mut events, expected_error).await;

    let failed_metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(failed_metadata.status, AgentStatus::Failed);
    assert_eq!(
        failed_metadata.last_error_kind,
        Some(OplogErrorKind::Recovery)
    );
    assert!(
        failed_metadata
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains(expected_error)),
        "recovery failure metadata must retain the actionable cause: {failed_metadata:?}"
    );

    // The listed metadata agrees with the agent's own metadata.
    let (_, listed) = executor
        .get_workers_metadata(
            &component.environment_id,
            failed_metadata
                .agent_type_name
                .as_ref()
                .expect("a component agent has an agent type"),
            None,
            ScanCursor::default(),
            100,
            true,
        )
        .await?;
    let listed = listed
        .iter()
        .find(|metadata| metadata.agent_id == failed_metadata.agent_id)
        .expect("failed agent must be present in list metadata");
    assert_eq!(listed.status, AgentStatus::Failed);
    assert_eq!(listed.last_error_kind, failed_metadata.last_error_kind);
    assert_eq!(listed.last_error, failed_metadata.last_error);

    // An unresolved recovery failure rejects the next invocation.
    let repeated_failure = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await
        .expect_err("an unresolved recovery failure must reject invocation");
    assert_worker_error!(
        repeated_failure,
        WorkerExecutorError::FailedToResumeAgent { reason, .. }
            if matches!(
                reason.as_ref(),
                WorkerExecutorError::Runtime { details } if details.contains(expected_error)
            ),
        "the next invocation fails to resume the agent with the same recovery error"
    );

    // A failed start stays on the worker until it is resumed or unloaded, like any other
    // instance-creation failure; the resume is the next start attempt.
    executor.resume(&worker_id, true).await?;
    // Loading can still expose the cached idle status before recovery completes.
    executor
        .wait_for_oplog(&worker_id, SETTLE_TIMEOUT, "a recovery success", |oplog| {
            oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::RecoverySucceeded(_)))
        })
        .await?;
    let recovered_metadata = executor
        .wait_for_status(&worker_id, AgentStatus::Idle, SETTLE_TIMEOUT)
        .await?;
    assert_eq!(recovered_metadata.status, AgentStatus::Idle);
    assert_eq!(recovered_metadata.last_error_kind, None);
    assert_eq!(recovered_metadata.last_error, None);

    let after_retry = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    // The retried start keeps the manual baseline and the updated revision, and clears the
    // recovery error once.
    assert_eq!(after_retry.into_typed::<u32>()?, 1);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);
    assert_eq!(metadata.last_error_kind, None);
    assert_eq!(metadata.last_error, None);
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::RecoverySucceeded(_))),
        1,
        "successful recovery must append exactly one clearing marker"
    );

    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn manual_snapshot_invalid_entry_fails_the_start_and_keeps_the_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_manual_snapshot_load_failure_fails_the_start_and_keeps_the_baseline(
        last_unique_id,
        deps,
        agent_update_v1,
        v2,
        ManualSnapshotLoadFailure::InvalidEntry,
    )
    .await
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn manual_snapshot_download_failure_fails_the_start_and_keeps_the_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_manual_snapshot_load_failure_fails_the_start_and_keeps_the_baseline(
        last_unique_id,
        deps,
        agent_update_v1,
        v2,
        ManualSnapshotLoadFailure::PayloadDownload,
    )
    .await
}

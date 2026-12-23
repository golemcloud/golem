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

/// Context initialization reads the snapshot boundary once before recovery loads it.
const AUTOMATIC_SNAPSHOT_READS_BEFORE_LOAD: usize = 1;

#[derive(Clone, Copy)]
enum AutomaticSnapshotLoadFailure {
    InvalidEntry,
    PayloadDownload,
}

async fn assert_promoted_automatic_snapshot_load_failure_retries_required_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    failure: AutomaticSnapshotLoadFailure,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let oplog_config = OplogConfig {
        max_payload_size: 0,
        default_snapshotting: EVERY_INVOCATION,
        ..Default::default()
    };
    let executor = start_with_oplog_config(deps, &context, Some(oplog_config)).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Complete construction on the original revision before admitting the automatic update.
    let initial_revision = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "replay_revision", data_value!())
        .await?;
    assert_eq!(initial_revision, 0);

    let updated_component = executor.update_component(&component.id, v2.0).await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, updated_component.revision, SETTLE_TIMEOUT)
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let snapshot_index = within(
        SNAPSHOT_TIMEOUT,
        "a snapshot after the last invocation",
        async {
            loop {
                let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                let last_finished = oplog
                    .iter()
                    .rev()
                    .find(|entry| {
                        matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
                    })
                    .expect("The invocation completed")
                    .oplog_index;
                if let Some(snapshot) = oplog.iter().find(|entry| {
                    entry.oplog_index > last_finished
                        && matches!(entry.entry, PublicOplogEntry::Snapshot(_))
                }) {
                    break anyhow::Ok(snapshot.oplog_index);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        },
    )
    .await??;
    executor.stop_when_idle(&worker_id, STOP_TIMEOUT).await?;

    let expected_error = match failure {
        AutomaticSnapshotLoadFailure::InvalidEntry => {
            executor.return_non_snapshot_after_oplog_reads(
                &worker_id.agent_id,
                snapshot_index,
                AUTOMATIC_SNAPSHOT_READS_BEFORE_LOAD,
            );
            "Expected Snapshot entry"
        }
        AutomaticSnapshotLoadFailure::PayloadDownload => {
            executor.fail_snapshot_download_once(&worker_id.agent_id, snapshot_index);
            "Failed to download snapshot payload"
        }
    };
    let mut events = executor.capture_output(&worker_id).await?;

    let replay_revision = executor
        .invoke_and_await_agent(&component, &agent_id, "replay_revision", data_value!())
        .await?;
    assert_snapshot_recovery_failed(&mut events, expected_error).await;
    let revision_two_only = executor
        .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    // The start from the promoted record replays its tail with the source revision, as the
    // update attempt did, and moves to the target at the replayed update.
    assert_eq!(replay_revision.into_typed::<u32>()?, 0);
    assert_eq!(revision_two_only.into_typed::<u32>()?, 2);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn automatic_snapshot_invalid_entry_retries_promoted_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_promoted_automatic_snapshot_load_failure_retries_required_baseline(
        last_unique_id,
        deps,
        agent_update_v1,
        v2,
        AutomaticSnapshotLoadFailure::InvalidEntry,
    )
    .await
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn automatic_snapshot_download_failure_retries_promoted_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_promoted_automatic_snapshot_load_failure_retries_required_baseline(
        last_unique_id,
        deps,
        agent_update_v1,
        v2,
        AutomaticSnapshotLoadFailure::PayloadDownload,
    )
    .await
}

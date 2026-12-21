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

/// How long a start whose two snapshot loads fail may take to report both failures and return.
const BOTH_LOAD_FAILURES_TIMEOUT: Duration = Duration::from_secs(15);

/// Asserts that the start failed to resume because the manual snapshot at `manual_index`
/// loaded an empty payload.
fn assert_manual_snapshot_load_failed(error: &anyhow::Error, manual_index: OplogIndex) {
    assert_worker_error!(
        *error,
        WorkerExecutorError::FailedToResumeAgent { reason, .. }
            if matches!(
                reason.as_ref(),
                WorkerExecutorError::InvocationFailed {
                    error: AgentError::InternalError(message),
                    ..
                } if message.contains("Snapshot is empty")
                    && message.contains(&manual_index.to_string())
            ),
        "the start fails with the load failure of the manual snapshot at {manual_index}"
    );
}

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_failed_manual_baseline_returns_error_without_looping(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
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
        snapshot_index: periodic_index,
    } = manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1, v2).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let manual_index = manual_snapshot_index(&oplog).unwrap();
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, periodic_index)
        .await?;
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, manual_index)
        .await?;
    executor.stop_when_idle(&worker_id, STOP_TIMEOUT).await?;

    let mut events = executor.capture_output(&worker_id).await?;
    let invocation =
        executor.invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!());
    tokio::pin!(invocation);
    let mut manual_failures = 0;
    let mut periodic_failures = 0;
    let outcome = tokio::time::timeout(BOTH_LOAD_FAILURES_TIMEOUT, async {
        let mut outcome = None;
        loop {
            // Invocation responses and captured events use independent transports.
            if periodic_failures > 0 && manual_failures > 0
                && let Some(result) = outcome.take()
            {
                break result;
            }
            tokio::select! {
                biased;
                event = events.recv() => {
                    let event = event.expect("Recovery event stream ended before both failures arrived");
                    if let Ok(AgentEvent::SnapshotRecoveryFailed { snapshot_index, error, .. }) = AgentEvent::try_from(event) {
                        if snapshot_index == periodic_index {
                            periodic_failures += 1;
                        } else {
                            assert_eq!(snapshot_index, manual_index);
                            manual_failures += 1;
                            assert!(manual_failures <= 1, "Manual baseline {manual_index} was retried after its load failed: {error}");
                        }
                    }
                }
                result = &mut invocation, if outcome.is_none() => outcome = Some(result),
            }
        }
    }).await.expect("Recovery must return the manual snapshot load failure rather than retry forever");

    // The invocation fails with the manual snapshot's load failure, after one attempt of each
    // snapshot.
    let error = outcome.expect_err("Both snapshot payloads are invalid");
    assert_manual_snapshot_load_failed(&error, manual_index);
    let details = format!("{error:#}");
    assert!(
        !details.contains("PreviousInvocationFailed"),
        "the first start must not report an earlier failure: {details}"
    );
    assert_eq!(periodic_failures, 1);
    assert_eq!(manual_failures, 1);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_temporary_download_failure_is_retryable_on_cached_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(deps, &context, EVERY_SECOND_INVOCATION).await?;
    let agent =
        manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1, v2).await?;
    let oplog = executor
        .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
        .await?;
    let manual_index = manual_snapshot_index(&oplog).unwrap();
    executor
        .return_empty_snapshot_payload(&agent.worker_id.agent_id, manual_index)
        .await?;
    executor.fail_snapshot_download_once(&agent.worker_id.agent_id, agent.snapshot_index);
    executor
        .stop_when_idle(&agent.worker_id, STOP_TIMEOUT)
        .await?;

    let mut events = executor.capture_output(&agent.worker_id).await?;
    first_start_fails_on_both_snapshots(&executor, &agent, manual_index, &mut events).await?;
    forced_retry_loads_the_periodic_snapshot(&executor, &agent, &mut events).await
}

/// The periodic snapshot's download fails once and the manual baseline is invalid, so the first
/// start fails with one durable recovery error and keeps the worker cached.
async fn first_start_fails_on_both_snapshots(
    executor: &TestWorkerExecutor,
    agent: &PeriodicSnapshotAfterUpdate,
    manual_index: OplogIndex,
    events: &mut UnboundedReceiver<LogEvent>,
) -> anyhow::Result<()> {
    let first = executor
        .invoke_and_await_agent(
            &agent.component,
            &agent.agent_id,
            "revision_two_only",
            data_value!(),
        )
        .await;
    let error = first.expect_err("The periodic download and manual snapshot load must both fail");
    assert_manual_snapshot_load_failed(&error, manual_index);
    assert_snapshot_recovery_failed(events, "Failed to download snapshot payload").await;
    assert_snapshot_recovery_failed(events, "load-snapshot returned error").await;

    let oplog = executor
        .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        oplog.count_of(|entry| matches!(
            entry,
            PublicOplogEntry::Error(params) if params.kind == OplogErrorKind::Recovery
        )),
        1,
        "The failed startup must append one durable recovery error"
    );
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::RecoverySucceeded(_))),
        0,
        "Recovery must remain unresolved until a startup succeeds"
    );
    assert!(
        executor.worker_is_cached(&agent.worker_id).await,
        "The second logical startup must reuse the same cached Worker"
    );
    Ok(())
}

/// After the failed start unloads, a forced resume retries the periodic snapshot, which now
/// loads, and resolves the durable recovery error.
async fn forced_retry_loads_the_periodic_snapshot(
    executor: &TestWorkerExecutor,
    agent: &PeriodicSnapshotAfterUpdate,
    events: &mut UnboundedReceiver<LogEvent>,
) -> anyhow::Result<()> {
    within(STOP_TIMEOUT, "the failed worker to unload", async {
        while executor.worker_is_loaded(&agent.worker_id).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    // The unavailable periodic snapshot is retryable, but this startup ultimately failed on the
    // invalid manual baseline, so explicitly force the next attempt after fixing that baseline.
    executor.resume(&agent.worker_id, true).await?;

    let result = executor
        .invoke_and_await_typed::<u32>(
            &agent.component,
            &agent.agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(result, 2);
    assert_eq!(
        recovered_snapshot(events).await?,
        Ok(agent.snapshot_index),
        "The healthy periodic snapshot must be retried"
    );

    let oplog = executor
        .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        oplog.count_of(|entry| matches!(
            entry,
            PublicOplogEntry::Error(params) if params.kind == OplogErrorKind::Recovery
        )),
        1,
        "Successful recovery must retain the failure history"
    );
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::RecoverySucceeded(_))),
        1,
        "Successful startup must resolve the durable recovery error"
    );
    Ok(())
}

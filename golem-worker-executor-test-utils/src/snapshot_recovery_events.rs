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

//! Checks on the snapshot-recovery events of a worker's captured output.

use golem_api_grpc::proto::golem::worker::LogEvent;
use golem_common::model::AgentEvent;
use golem_common::model::oplog::OplogIndex;
use golem_test_framework::dsl::within;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

/// How long each check waits for the recovery events it reads.
pub const SNAPSHOT_RECOVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// The snapshot record that the next recovery reported by `events` loaded: `Ok` with its index, or
/// `Err` with the index and the error of a failed load, or with a note that the events ended.
pub async fn recovered_snapshot(
    events: &mut UnboundedReceiver<LogEvent>,
) -> anyhow::Result<Result<OplogIndex, String>> {
    within(
        SNAPSHOT_RECOVERY_TIMEOUT,
        "the snapshot recovery event",
        async {
            while let Some(event) = events.recv().await {
                match AgentEvent::try_from(event) {
                    Ok(AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. }) => {
                        return Ok(snapshot_index);
                    }
                    Ok(AgentEvent::SnapshotRecoveryFailed {
                        snapshot_index,
                        error,
                        ..
                    }) => return Err(format!("{snapshot_index}: {error}")),
                    _ => {}
                }
            }
            Err("the event stream ended".to_string())
        },
    )
    .await
}

/// Expects the snapshot to be loaded and kept during recovery. Must be called after the first
/// invocation on the recovered worker completed: the events are read up to that invocation's
/// `InvocationFinished`, so a snapshot that was loaded but abandoned afterwards because its replayed
/// tail diverged fails the assertion too.
pub async fn assert_snapshot_recovery_loaded(events: &mut UnboundedReceiver<LogEvent>) {
    within(
        SNAPSHOT_RECOVERY_TIMEOUT,
        "the snapshot recovery event",
        async {
            let mut loaded = false;
            while let Some(event) = events.recv().await {
                match AgentEvent::try_from(event) {
                    Ok(AgentEvent::SnapshotRecoverySucceeded { .. }) => loaded = true,
                    Ok(AgentEvent::SnapshotRecoveryFailed {
                        snapshot_index,
                        error,
                        ..
                    }) => {
                        panic!("Snapshot recovery from {snapshot_index} failed: {error}");
                    }
                    Ok(AgentEvent::InvocationFinished { .. }) => {
                        assert!(
                            loaded,
                            "Invocation finished without a snapshot recovery event"
                        );
                        return;
                    }
                    _ => {}
                }
            }
            panic!("Worker event stream ended before snapshot recovery event");
        },
    )
    .await
    .expect("Timed out waiting for snapshot recovery event");
}

/// Expects the next recovery reported by `events` to fail with an error that contains
/// `expected_error`.
pub async fn assert_snapshot_recovery_failed(
    events: &mut UnboundedReceiver<LogEvent>,
    expected_error: &str,
) {
    within(
        SNAPSHOT_RECOVERY_TIMEOUT,
        "the snapshot recovery event",
        async {
            while let Some(event) = events.recv().await {
                match AgentEvent::try_from(event) {
                    Ok(AgentEvent::SnapshotRecoveryFailed { error, .. }) => {
                        assert!(
                            error.contains(expected_error),
                            "Snapshot recovery failed with unexpected error: {error}"
                        );
                        return;
                    }
                    Ok(AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. }) => {
                        panic!("Snapshot recovery from {snapshot_index} unexpectedly succeeded");
                    }
                    _ => {}
                }
            }
            panic!("Worker event stream ended before snapshot recovery event");
        },
    )
    .await
    .expect("Timed out waiting for snapshot recovery event");
}

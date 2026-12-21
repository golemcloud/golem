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
use golem_api_grpc::proto::golem::worker::LogEvent;
use golem_common::model::oplog::{AgentError, PublicOplogEntryWithIndex};
use golem_test_framework::dsl::within;
use golem_test_framework::oplog::{Count, OplogRules};
use golem_worker_executor_test_utils::recovered_snapshot;
use golem_worker_executor_test_utils::{Teardown, assert_worker_error};
use pretty_assertions::{assert_eq, assert_ne};
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::mpsc::UnboundedReceiver;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(UpdateV2);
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

const ONE_SUCCEEDED: UpdateCounts = UpdateCounts::new(0, 1, 0);

/// How long a test waits for a periodic snapshot record after an invocation.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a test waits for an idle agent to stop or unload.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// A `SnapshotUpdateTest` agent that a manual update moved to the next revision on an executor
/// with periodic snapshots, and the first periodic snapshot after that update.
struct PeriodicSnapshotAfterUpdate {
    /// The target revision of the update.
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    snapshot_index: OplogIndex,
}

async fn manual_update_with_periodic_snapshot(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
) -> anyhow::Result<PeriodicSnapshotAfterUpdate> {
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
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

    // The manual snapshot contains v1's marker, even though the new component saves marker 2.
    let restored = executor
        .invoke_and_await_typed::<u32>(
            &updated_component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(restored, 1);
    let result = executor
        .invoke_and_await_typed::<u32>(
            &updated_component,
            &agent_id,
            "revision_two_only",
            data_value!(),
        )
        .await?;
    assert_eq!(result, 2);

    let snapshot_index = within(
        SNAPSHOT_TIMEOUT,
        "a periodic snapshot after the update",
        async {
            loop {
                let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                let update_position = oplog
                    .iter()
                    .rposition(|entry| matches!(entry.entry, PublicOplogEntry::SuccessfulUpdate(_)))
                    .unwrap();
                if let Some(snapshot) = oplog[update_position + 1..]
                    .iter()
                    .find(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
                {
                    return anyhow::Ok(snapshot.oplog_index);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        },
    )
    .await??;
    Ok(PeriodicSnapshotAfterUpdate {
        component: updated_component,
        agent_id,
        worker_id,
        snapshot_index,
    })
}

/// The index of the manual update's `PendingUpdate` entry, which holds its snapshot.
fn manual_snapshot_index(oplog: &[PublicOplogEntryWithIndex]) -> Option<OplogIndex> {
    oplog.first_index_of(|entry| matches!(entry, PublicOplogEntry::PendingUpdate(_)))
}

// Keep the test-r paths and inherited dependencies in the snapshot_recovery module.
include!("snapshot_recovery/memory_growth.rs");
include!("snapshot_recovery/periodic_replay.rs");
include!("snapshot_recovery/fallback_failure.rs");
include!("snapshot_recovery/promoted_baseline.rs");
include!("snapshot_recovery/manual_baseline.rs");

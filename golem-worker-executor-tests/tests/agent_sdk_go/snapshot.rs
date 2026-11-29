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

//! The Go SDK's custom snapshot support (`golem.Snapshotter`). The agent keeps its
//! counter in an UNEXPORTED field, which the SDK's default reflective snapshot
//! cannot see — so state surviving a snapshot-based recovery proves the SDK
//! actually called the type's Save/Load.

use crate::Tracing;
use golem_common::model::oplog::{OplogIndex, PublicOplogEntry};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::TestDsl;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor_test_utils::assert_snapshot_recovery_loaded;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, WorkerExecutorTestDependencies,
    start_with_snapshot_policy,
};
use std::collections::HashMap;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_sdk_go")]
    PrecompiledComponent
);

/// With a snapshot taken every 2nd invocation, snapshots are recorded in the
/// oplog; after a restart the worker recovers from a snapshot and the counter —
/// held in an unexported field, so only reachable through the SDK's Save/Load —
/// is intact. The restore does not run the constructor: the state starts from
/// its zero value and the `OnRestore` hook rebuilds the runtime-only field.
///
/// The Go runtime's scheduling-latency sampler used to make this diverge: its
/// clock reads are placed by a per-goroutine lifetime transition counter that
/// snapshot recovery cannot reproduce. Golem's Go toolchain has the sampler off
/// on wasip1, so the reads are gone; see `golemcloud/go`.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn go_custom_snapshot_round_trips_unexported_state(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let policy = SnapshotPolicy::EveryNInvocation { count: 2 };
    let executor = start_with_snapshot_policy(deps, &context, policy.clone()).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_go)
        .store()
        .await?;
    let agent_id = agent_key!("SnapAgent", "go-snapshot-1");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), HashMap::new(), Vec::new())
        .await?;

    // Before the bumps, so a later snapshot covers it: a call after the last
    // snapshot is replayed on the restored state and must return the same.
    let origin = executor
        .invoke_and_await_agent(&component, &agent_id, "origin", data_value!())
        .await?
        .into_typed::<String>()?;
    assert_eq!(origin, "constructed;");

    for _ in 0..9 {
        executor
            .invoke_and_await_agent(&component, &agent_id, "bump", data_value!())
            .await?;
    }

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let snapshot_count = oplog
        .iter()
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Snapshot(_)))
        .count();

    assert_eq!(snapshot_count, 5, "expected a snapshot every 2 invocations");

    drop(executor);
    let executor = start_with_snapshot_policy(deps, &context, policy).await?;
    let mut events = executor.capture_output(&worker_id).await?;

    let value = executor
        .invoke_and_await_agent(&component, &agent_id, "value", data_value!())
        .await?
        .into_typed::<i64>()?;
    assert_snapshot_recovery_loaded(&mut events).await;
    let origin = executor
        .invoke_and_await_agent(&component, &agent_id, "origin", data_value!())
        .await?
        .into_typed::<String>()?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    assert_eq!(
        value, 9,
        "unexported counter must survive snapshot recovery"
    );
    assert_eq!(
        origin, "restored",
        "a snapshot restore runs the OnRestore hook, not the constructor"
    );
    Ok(())
}

/// An agent whose state has exported fields and no Snapshotter is saved as JSON
/// by default: after a restart the state comes back from the snapshot (the
/// restore hook ran, not the constructor), with the items in order.
#[test]
#[ignore = "after a snapshot load, the Go runtime makes monotonic clock reads in the replayed tail that the original run did not make"]
#[tracing::instrument]
#[timeout("2m")]
async fn go_default_json_snapshot_recovers_exported_state(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_go")] agent_sdk_go: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let policy = SnapshotPolicy::EveryNInvocation { count: 2 };
    let executor = start_with_snapshot_policy(deps, &context, policy.clone()).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_go)
        .store()
        .await?;
    let agent_id = agent_key!("JSONSnapAgent", "go-json-snapshot-1");
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), HashMap::new(), Vec::new())
        .await?;

    for item in ["a", "b", "c", "d"] {
        executor
            .invoke_and_await_agent(&component, &agent_id, "add", data_value!(item))
            .await?;
    }

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        oplog
            .iter()
            .any(|entry| matches!(&entry.entry, PublicOplogEntry::Snapshot(_))),
        "expected an automatic snapshot"
    );

    drop(executor);
    let executor = start_with_snapshot_policy(deps, &context, policy).await?;
    let mut events = executor.capture_output(&worker_id).await?;

    let items = executor
        .invoke_and_await_agent(&component, &agent_id, "items", data_value!())
        .await?
        .into_typed::<Vec<String>>()?;
    assert_snapshot_recovery_loaded(&mut events).await;
    let origin = executor
        .invoke_and_await_agent(&component, &agent_id, "origin", data_value!())
        .await?
        .into_typed::<String>()?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    assert_eq!(items, vec!["a", "b", "c", "d"]);
    assert_eq!(
        origin, "restored",
        "the default snapshot restores through the restore hook, not the constructor"
    );
    Ok(())
}

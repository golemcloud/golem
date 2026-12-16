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

use super::go_agent;
use crate::Tracing;
use golem_common::data_value;
use golem_common::model::oplog::OplogIndex;
use golem_test_framework::dsl::TestDsl;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, Teardown, WorkerExecutorTestDependencies,
    assert_snapshot_recovery_loaded,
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

/// The executor takes a snapshot after every second invocation.
const SNAPSHOT_POLICY: SnapshotPolicy = SnapshotPolicy::EveryNInvocation { count: 2 };
/// The `bump` invocations after `origin`; the counter ends at this value.
const BUMPS: i64 = 9;
/// The snapshots that the oplog holds after `origin` and the bumps under [`SNAPSHOT_POLICY`].
const EXPECTED_SNAPSHOTS: usize = 5;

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
    let test = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_sdk_go,
        SNAPSHOT_POLICY,
    )
    .await?;
    let snap = go_agent(&test, "SnapAgent", "go-snapshot-1", HashMap::new()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    // Before the bumps, so a later snapshot covers it: a call after the last
    // snapshot is replayed on the restored state and must return the same.
    let origin = executor
        .invoke_and_await_typed::<String>(&component, &snap.key, "origin", data_value!())
        .await?;
    assert_eq!(origin, "constructed;");

    for _ in 0..BUMPS {
        executor
            .invoke_and_await_agent(&component, &snap.key, "bump", data_value!())
            .await?;
    }

    let oplog = executor.get_oplog(&snap.id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.snapshot_indexes().len(),
        EXPECTED_SNAPSHOTS,
        "expected a snapshot every 2 invocations"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&snap.id).await?;

    let value = executor
        .invoke_and_await_typed::<i64>(&component, &snap.key, "value", data_value!())
        .await?;
    assert_snapshot_recovery_loaded(&mut events).await;
    let origin = executor
        .invoke_and_await_typed::<String>(&component, &snap.key, "origin", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&snap.id).await?;
    drop(executor);

    assert_eq!(
        value, BUMPS,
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
    let test = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_sdk_go,
        SNAPSHOT_POLICY,
    )
    .await?;
    let snap = go_agent(&test, "JSONSnapAgent", "go-json-snapshot-1", HashMap::new()).await?;
    let ExecutorTest {
        executor,
        component,
        ..
    } = test;

    for item in ["a", "b", "c", "d"] {
        executor
            .invoke_and_await_agent(&component, &snap.key, "add", data_value!(item))
            .await?;
    }

    let oplog = executor.get_oplog(&snap.id, OplogIndex::INITIAL).await?;
    assert!(
        !oplog.snapshot_indexes().is_empty(),
        "expected an automatic snapshot"
    );

    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&snap.id).await?;

    let items = executor
        .invoke_and_await_typed::<Vec<String>>(&component, &snap.key, "items", data_value!())
        .await?;
    assert_snapshot_recovery_loaded(&mut events).await;
    let origin = executor
        .invoke_and_await_typed::<String>(&component, &snap.key, "origin", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&snap.id).await?;
    drop(executor);

    assert_eq!(items, vec!["a", "b", "c", "d"]);
    assert_eq!(
        origin, "restored",
        "the default snapshot restores through the restore hook, not the constructor"
    );
    Ok(())
}

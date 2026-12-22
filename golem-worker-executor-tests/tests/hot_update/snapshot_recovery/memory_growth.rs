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

/// The size of the input that the first write of the memory test allocates.
const LARGE_INPUT_BYTES: usize = 8 * 1024 * 1024;
/// The size of the input that the write after the snapshot recovery allocates.
const LARGER_INPUT_BYTES: usize = 16 * 1024 * 1024;

/// The large input that the first phase of the memory test wrote, and its snapshot.
struct SnapshottedInput {
    snapshot_index: OplogIndex,
    /// The linear memory size of the agent when the snapshot was written.
    saved: u64,
}

/// The growth that the agent recorded after its snapshot recovery.
struct FreshGrowth {
    /// The first invocation after the recovery.
    fresh_start: OplogIndex,
    /// The sum of the `GrowMemory` deltas after `fresh_start`.
    growth: u64,
}

/// The sum of the `GrowMemory` deltas after `after` in `oplog`.
fn growth_after(oplog: &[PublicOplogEntryWithIndex], after: OplogIndex) -> u64 {
    oplog
        .iter()
        .filter(|entry| entry.oplog_index > after)
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::GrowMemory(params) => Some(params.delta),
            _ => None,
        })
        .sum()
}

#[test]
#[timeout("120s")]
async fn snapshot_only_recovery_reconciles_memory_before_subsequent_growth(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        let files = AgentFiles::Snapshotted(store);
        let context = TestContext::new(last_unique_id);
        let executor = files.start(deps, &context, EVERY_INVOCATION).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_update_v1)
            .store()
            .await?;
        let agent_id = agent_key!("SnapshotUpdateTest");
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;

        let snapshot = snapshot_a_large_input(&executor, &component, &agent_id, &worker_id).await?;

        // Disable new snapshots so that the second restart exercises the ordinary replay suffix.
        let executor = executor
            .restart_with(Teardown::Drop, files.overrides(SnapshotPolicy::Disabled))
            .await?;
        let growth = recover_from_the_snapshot_and_grow(
            &executor, &component, &agent_id, &worker_id, &snapshot,
        )
        .await?;

        let executor = executor
            .restart_with(Teardown::Drop, files.overrides(SnapshotPolicy::Disabled))
            .await?;
        replay_without_additive_growth(&executor, &component, &agent_id, &worker_id, &growth).await
    })
    .await
}

/// Writes a large file, whose transient input allocation grows the linear memory, and waits for
/// the snapshot after it.
async fn snapshot_a_large_input(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<SnapshottedInput> {
    // The file survives in the filesystem snapshot, but its transient input allocation does
    // not belong to the application snapshot. Recovery must replace this larger requirement.
    executor
        .invoke_and_await_agent(
            component,
            agent_id,
            "write_file",
            data_value!("/large-input".to_string(), "a".repeat(LARGE_INPUT_BYTES)),
        )
        .await?;
    let write_start = last_start_of(executor, worker_id, "write_file").await?;
    let snapshot_index = executor
        .wait_for_snapshot_after(worker_id, write_start, SETTLE_TIMEOUT)
        .await?;
    let before = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    OplogRules::of(&before)
        .count_indexed(
            "AgentInvocationStarted after the snapshot",
            Count::exactly(0),
            move |entry| {
                entry.oplog_index > snapshot_index
                    && matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_))
            },
        )
        .check();
    let saved = executor
        .get_worker_metadata(worker_id)
        .await?
        .total_linear_memory_size;
    assert!(saved >= LARGE_INPUT_BYTES as u64);
    Ok(SnapshottedInput {
        snapshot_index,
        saved,
    })
}

/// Recovers from the snapshot, checks that the recovery reconciled the memory size to the
/// snapshot's baseline, then writes a larger file and checks that the new allocation is
/// recorded as growth over that baseline.
async fn recover_from_the_snapshot_and_grow(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
    snapshot: &SnapshottedInput,
) -> anyhow::Result<FreshGrowth> {
    let SnapshottedInput {
        snapshot_index,
        saved,
    } = *snapshot;
    let mut events = executor.capture_output(worker_id).await?;
    let restored = executor
        .invoke_and_await_typed::<u32>(
            component,
            agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(restored, 1);
    assert_snapshot_recovery_loaded(&mut events).await;

    // The recovery persists the snapshot's allocation before fresh work starts.
    let fresh_start = last_start_of(executor, worker_id, "loaded_snapshot_revision").await?;
    let recovered = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    let baseline = recovered
        .iter()
        .filter(|entry| entry.oplog_index > snapshot_index && entry.oplog_index < fresh_start)
        .rev()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::MemorySizeReconciled(params) => Some(params.bytes),
            _ => None,
        })
        .expect("snapshot reconstruction must persist its allocation before fresh work starts");
    assert!(
        baseline > 0 && baseline < saved,
        "baseline={baseline}, saved={saved}"
    );
    assert_eq!(
        executor
            .get_worker_metadata(worker_id)
            .await?
            .total_linear_memory_size,
        baseline
    );

    // A fresh allocation is recorded as growth over the baseline.
    executor
        .invoke_and_await_agent(
            component,
            agent_id,
            "write_file",
            data_value!("/large-input".to_string(), "b".repeat(LARGER_INPUT_BYTES)),
        )
        .await?;
    let grown = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    let growth = growth_after(&grown, fresh_start);
    assert!(
        growth > 0,
        "fresh allocation must record growth after the snapshot baseline"
    );
    assert_eq!(
        executor
            .get_worker_metadata(worker_id)
            .await?
            .total_linear_memory_size,
        baseline + growth
    );
    Ok(FreshGrowth {
        fresh_start,
        growth,
    })
}

/// Recovers again with snapshots disabled, and checks that the replay of the fresh work records
/// no additive growth and restores the larger file.
async fn replay_without_additive_growth(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
    growth: &FreshGrowth,
) -> anyhow::Result<()> {
    let mut events = executor.capture_output(worker_id).await?;
    let restored = executor
        .invoke_and_await_typed::<u32>(
            component,
            agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(restored, 1);
    assert_snapshot_recovery_loaded(&mut events).await;
    let replayed = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        growth_after(&replayed, growth.fresh_start),
        growth.growth,
        "replay must not record additive growth for old work"
    );
    let file = executor
        .invoke_and_await_typed::<Option<String>>(
            component,
            agent_id,
            "read_file",
            data_value!("/large-input".to_string()),
        )
        .await?;
    assert_eq!(file, Some("b".repeat(LARGER_INPUT_BYTES)));
    Ok(())
}

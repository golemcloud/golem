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
use golem_common::model::agent::AgentMetadataDto;
use golem_common::model::oplog::PublicOplogEntryWithIndex;
use golem_common::model::regions::OplogRegion;
use golem_test_framework::dsl::within;
use golem_test_framework::oplog::{Count, OplogRules};
use golem_worker_executor_test_utils::recovered_snapshot;
use golem_worker_executor_test_utils::{AgentInitializationEnqueueGateHandle, Teardown};
use pretty_assertions::assert_eq;
use std::ops::RangeInclusive;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(CountersV2);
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
const ONE_FAILED: UpdateCounts = UpdateCounts::new(0, 0, 1);

/// The increments that the generation of an update runs after its first read, so that it takes
/// a periodic snapshot under [`EVERY_SECOND_INVOCATION`].
const GENERATION_INCREMENTS: usize = 4;

/// The durable calls of the core initializer of agent-counters, in the order the constructors
/// make them. The core initializer runs every constructor of the component. The first agent
/// registration draws the keys of `RandomState`, and the memory-growth constructor reads the
/// environment; the standard library keeps both, so the initializer witness reads only the clock.
const INITIALIZER_CALLS: [&str; 3] = [
    "random::insecure_seed::insecure_seed",
    "cli::environment::get-environment",
    "monotonic_clock::now",
];

/// The last durable call of the core initializer of agent-counters.
const LAST_INITIALIZER_CALL: &str = INITIALIZER_CALLS[INITIALIZER_CALLS.len() - 1];

/// The function names of the durable calls whose `Start` entries are in `range` of `oplog`.
fn starts_in(
    oplog: &[PublicOplogEntryWithIndex],
    range: RangeInclusive<OplogIndex>,
) -> Vec<String> {
    oplog
        .iter()
        .filter(|entry| range.contains(&entry.oplog_index))
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(params) => Some(params.function_name.clone()),
            _ => None,
        })
        .collect()
}

/// Whether the entry at `index` of `oplog` is the `Start` of a durable call of `function_name`.
fn is_start_of(
    oplog: &[PublicOplogEntryWithIndex],
    index: OplogIndex,
    function_name: &str,
) -> bool {
    oplog.iter().any(|entry| {
        entry.oplog_index == index
            && matches!(&entry.entry, PublicOplogEntry::Start(params)
                if params.function_name == function_name)
    })
}

/// The `SuccessfulUpdate` entry of an oplog.
struct SuccessfulUpdateEntry {
    index: OplogIndex,
    bootstrap: Option<OplogRegion>,
}

/// The index and the bootstrap range of the `SuccessfulUpdate` entry of `oplog`.
fn successful_update_with_bootstrap(oplog: &[PublicOplogEntryWithIndex]) -> SuccessfulUpdateEntry {
    oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::SuccessfulUpdate(params) => Some(SuccessfulUpdateEntry {
                index: entry.oplog_index,
                bootstrap: params.bootstrap.clone(),
            }),
            _ => None,
        })
        .expect("the update succeeded")
}

/// An agent held at the End of a durable call, and the oplog read when the hold was accepted.
struct HeldCallEnd {
    gate: AgentInitializationEnqueueGateHandle,
    start: OplogIndex,
    oplog: Vec<PublicOplogEntryWithIndex>,
}

/// Arms a gate on the next call End of `worker_id`, requests a manual update to
/// `target_revision`, and holds the update at the first call End that `accept` accepts. `accept`
/// gets the oplog and the index of the `Start` of the held call; each rejected hold is replaced
/// by a gate on the next call End before it is released.
async fn hold_call_end_where(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    target_revision: ComponentRevision,
    accept: impl Fn(&[PublicOplogEntryWithIndex], OplogIndex) -> bool,
) -> anyhow::Result<HeldCallEnd> {
    let mut gate = executor.gate_next_call_end(&worker_id.agent_id, true).await;
    executor
        .manual_update_worker(worker_id, target_revision, false)
        .await?;
    loop {
        within(SETTLE_TIMEOUT, "the next held call End", gate.entered()).await?;
        let start = gate.start_index();
        let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
        if accept(&oplog, start) {
            return Ok(HeldCallEnd { gate, start, oplog });
        }
        let next = executor.gate_next_call_end(&worker_id.agent_id, true).await;
        drop(gate);
        gate = next;
    }
}

/// A snapshot-based update to a target whose core initializer makes durable calls, the
/// environment read among them. The update appends the calls of the target's initializer after
/// its `PendingUpdate` entry and names them in the bootstrap range of its `SuccessfulUpdate`
/// entry; a restart replays them from that range and reproduces the state that the initializer
/// derived from them.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_snapshot_based_update_runs_a_target_initializer_that_makes_durable_calls(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    counters_v2: &CountersV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_counters).await?;
    let agent_id = agent_key!("SnapshotCounter", "initializer-calls");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    let target = executor
        .update_component(&component.id, counters_v2.0)
        .await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, SETTLE_TIMEOUT)
        .await?;
    let version = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "component_version", data_value!())
        .await?;
    let count = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "increment", data_value!())
        .await?;
    let environment_size = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "initializer_environment_size",
            data_value!(),
        )
        .await?;
    let seed_hash = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let seed_hash_after_restart = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    let count_after_restart = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "get", data_value!())
        .await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    // The update recorded the calls of the target initializer as its bootstrap range.
    let pending_update = oplog
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::PendingUpdate(_)))
        .expect("the update is pending in the oplog");
    let successful_update = successful_update_with_bootstrap(&oplog);
    let bootstrap = successful_update
        .bootstrap
        .expect("the target initializer made durable calls");
    assert!(
        pending_update < bootstrap.start && bootstrap.end < successful_update.index,
        "the bootstrap range {bootstrap} lies between the update entries {pending_update} and {}",
        successful_update.index
    );
    assert_eq!(
        starts_in(&oplog, bootstrap.start..=bootstrap.end),
        INITIALIZER_CALLS
    );

    // The target runs with the state of its initializer.
    assert_eq!(version, 2);
    assert_eq!(count, 2);
    assert!(environment_size > 0);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);

    // The restart reproduces the initializer state from the bootstrap range.
    assert_eq!(seed_hash_after_restart, seed_hash);
    assert_eq!(count_after_restart, 2);

    Ok(())
}

/// A restart after a snapshot-based update and before the first invocation on the target
/// recovers from the promoted baseline, and every later recovery reproduces the state that the
/// target's core initializer derived.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_restart_right_after_a_snapshot_based_update_recovers_the_target_initializer_state(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    counters_v2: &CountersV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_counters).await?;
    let agent_id = agent_key!("SnapshotCounter", "restart-after-update");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let target = executor
        .update_component(&component.id, counters_v2.0)
        .await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, SETTLE_TIMEOUT)
        .await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let version = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "component_version", data_value!())
        .await?;
    let count = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "get", data_value!())
        .await?;
    let seed_hash = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let seed_hash_after_second_restart = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    // The first recovery runs the target from the promoted baseline.
    assert_eq!(version, 2);
    assert_eq!(count, 1);
    // A later recovery reproduces the same initializer state.
    assert_eq!(seed_hash_after_second_restart, seed_hash);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);

    Ok(())
}

/// A periodic snapshot that the generation of a snapshot-based update takes names the bootstrap
/// range of the target's core initializer, so a recovery loads that snapshot rather than the
/// baseline of the update, and reproduces the initializer state of the update.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_periodic_snapshot_after_a_snapshot_based_update_recovers_from_that_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    counters_v2: &CountersV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_counters,
        EVERY_SECOND_INVOCATION,
    )
    .await?;
    let agent_id = agent_key!("SnapshotCounter", "periodic-after-manual");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    let target = executor
        .update_component(&component.id, counters_v2.0)
        .await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, SETTLE_TIMEOUT)
        .await?;
    let seed_hash = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    for _ in 0..GENERATION_INCREMENTS {
        executor
            .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
            .await?;
    }
    let successful_update = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::SuccessfulUpdate(_)))
        .expect("the update succeeded");
    executor
        .wait_for_snapshot_after(&worker_id, successful_update, SETTLE_TIMEOUT)
        .await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let last_snapshot = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::Snapshot(_)))
        .expect("the generation of the update took a periodic snapshot");
    let mut events = executor.capture_output(&worker_id).await?;
    let count = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "get", data_value!())
        .await?;
    let recovery = recovered_snapshot(&mut events).await?;
    let seed_hash_after_restart = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    // The recovery loaded the periodic snapshot of the generation of the update.
    assert!(last_snapshot > successful_update);
    assert_eq!(recovery, Ok(last_snapshot));
    // It reproduced the state of the update, initializer state included.
    assert_eq!(count, 5);
    assert_eq!(seed_hash_after_restart, seed_hash);

    Ok(())
}

/// A snapshot-based update whose snapshot cannot be loaded fails after the target's core
/// initializer appended its durable calls. The source replays its history without those calls,
/// before and after a restart, and keeps the state that its own initializer derived.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_failed_snapshot_based_update_keeps_the_source_and_its_initializer_state(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    counters_v2: &CountersV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let outage = Arc::new(ComponentServiceOutage::default());
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        agent_counters,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| config.oplog.max_payload_size = 1)),
            ..Default::default()
        }
        .with_component_service_outage(&outage),
    )
    .await?;
    let agent_id = agent_key!("SnapshotCounter", "failed-update");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let seed_hash = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;

    let target = executor
        .update_component(&component.id, counters_v2.0)
        .await?;
    // The start of the update loads the target only after the update entry is committed. The
    // entry then gives an empty snapshot, which the load of the update refuses after the
    // target's core initializer ran.
    let FetchGate {
        entered: fetch_entered,
        release: release_fetch,
    } = outage.gate_component(target.revision);
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    fetch_entered.await?;
    let pending_update = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::PendingUpdate(_)))
        .expect("the update is pending in the oplog");
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, pending_update)
        .await?;
    release_fetch.send(()).unwrap();
    let failed = executor
        .wait_for_update_counts(&worker_id, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    let version = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "component_version", data_value!())
        .await?;
    let seed_hash_after_failure = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    // The restart uses the plain executor, without the component service outage.
    let executor = start(deps, &context).await?;
    let count_after_restart = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "get", data_value!())
        .await?;
    let seed_hash_after_restart = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    let version_after_restart = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "component_version", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    // The snapshot load failed the update after the target initializer recorded its calls.
    let failed_update = oplog
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::FailedUpdate(_)))
        .expect("the update failed in the oplog");
    let details = failed_updates(&failed)
        .find_map(|update| update.details.clone())
        .unwrap_or_default();
    assert_eq!(
        details,
        "Manual update failed to load snapshot: Snapshot is empty"
    );
    assert_eq!(
        starts_in(&oplog, pending_update.next()..=failed_update.previous()),
        INITIALIZER_CALLS,
        "the attempt recorded the durable calls of the target initializer"
    );

    // The source keeps its own initializer state, before and after a restart.
    assert_eq!(version, 1);
    assert_eq!(seed_hash_after_failure, seed_hash);
    assert_eq!(count_after_restart, 1);
    assert_eq!(seed_hash_after_restart, seed_hash);
    assert_eq!(version_after_restart, 1);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_FAILED);

    Ok(())
}

/// The first attempt of an update, held at the End of the last durable call of the target
/// initializer.
struct HeldFirstAttempt {
    gate: AgentInitializationEnqueueGateHandle,
    last_call_start: OplogIndex,
    oplog: Vec<PublicOplogEntryWithIndex>,
}

/// Requests a manual update to `target_revision` and holds its first attempt at the End of the
/// last durable call of the target initializer, after the gate committed the prefix and that
/// End, and before the snapshot load.
async fn hold_at_last_initializer_call(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    target_revision: ComponentRevision,
) -> anyhow::Result<HeldFirstAttempt> {
    let held = hold_call_end_where(executor, worker_id, target_revision, |oplog, start| {
        is_start_of(oplog, start, LAST_INITIALIZER_CALL)
    })
    .await?;
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    Ok(HeldFirstAttempt {
        gate: held.gate,
        last_call_start: held.start,
        oplog,
    })
}

/// What the executor that restarted after the crash of the first attempt observes.
struct CompletedNextAttempt {
    version: u32,
    count: u32,
    seed_hash: u64,
    oplog: Vec<PublicOplogEntryWithIndex>,
    metadata: AgentMetadataDto,
}

/// Waits until the next attempt of the update brings the agent to `target_revision`, and reads
/// its state, oplog and metadata.
async fn complete_next_attempt(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
    target_revision: ComponentRevision,
) -> anyhow::Result<CompletedNextAttempt> {
    executor
        .wait_for_component_revision(worker_id, target_revision, SETTLE_TIMEOUT)
        .await?;
    let version = executor
        .invoke_and_await_typed::<u32>(component, agent_id, "component_version", data_value!())
        .await?;
    let count = executor
        .invoke_and_await_typed::<u32>(component, agent_id, "get", data_value!())
        .await?;
    let seed_hash = executor
        .invoke_and_await_typed::<u64>(component, agent_id, "initializer_seed_hash", data_value!())
        .await?;
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    let metadata = executor.get_worker_metadata(worker_id).await?;
    executor.check_oplog_is_queryable(worker_id).await?;
    Ok(CompletedNextAttempt {
        version,
        count,
        seed_hash,
        oplog,
        metadata,
    })
}

/// An executor restart interrupts a snapshot-based update after the target's core initializer
/// committed its durable calls and before the update succeeded. The next attempt replays those
/// calls instead of recording new ones, and the bootstrap range of its `SuccessfulUpdate` entry
/// names the calls of the interrupted attempt.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn an_interrupted_snapshot_based_update_attempt_replays_its_initializer_calls_on_the_next_attempt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    counters_v2: &CountersV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_counters).await?;
    let agent_id = agent_key!("SnapshotCounter", "interrupted-update");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let target = executor
        .update_component(&component.id, counters_v2.0)
        .await?;

    let first_attempt =
        hold_at_last_initializer_call(&executor, &worker_id, target.revision).await?;
    let executor = executor.crash_at_gate(first_attempt.gate).await?;
    let next_attempt = complete_next_attempt(
        &executor,
        &component,
        &agent_id,
        &worker_id,
        target.revision,
    )
    .await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let seed_hash_after_restart = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    // The first attempt committed the initializer calls and was interrupted before its outcome.
    let first_oplog = &first_attempt.oplog;
    let pending_update = first_oplog
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::PendingUpdate(_)))
        .expect("the first attempt is pending in the oplog");
    let first_attempt_tip = first_oplog
        .last()
        .expect("the oplog is not empty")
        .oplog_index;
    let last_call_end = first_oplog
        .first_index_of(|entry| match entry {
            PublicOplogEntry::End(params) => params.start_index == first_attempt.last_call_start,
            _ => false,
        })
        .expect("the first attempt committed the End of the last initializer call");
    let first_attempt_first_call_start = first_oplog
        .iter()
        .find(|entry| {
            entry.oplog_index > pending_update
                && matches!(&entry.entry, PublicOplogEntry::Start(params)
                    if params.function_name == INITIALIZER_CALLS[0])
        })
        .expect("the first attempt made the first initializer call")
        .oplog_index;
    assert_eq!(
        starts_in(first_oplog, pending_update.next()..=first_attempt_tip),
        INITIALIZER_CALLS,
        "the first attempt committed the durable calls of the target initializer"
    );
    assert!(
        !first_oplog.iter().any(|entry| matches!(
            entry.entry,
            PublicOplogEntry::SuccessfulUpdate(_) | PublicOplogEntry::FailedUpdate(_)
        )),
        "the first attempt was interrupted before its outcome"
    );
    assert!(pending_update < first_attempt_first_call_start);
    assert_eq!(last_call_end, first_attempt_tip);

    // The next attempt succeeded by replaying the calls of the interrupted attempt.
    let oplog = &next_attempt.oplog;
    let successful_update = successful_update_with_bootstrap(oplog);
    let bootstrap = successful_update
        .bootstrap
        .expect("the target initializer made durable calls");
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::FailedUpdate(_))),
        "no attempt of the update failed"
    );
    assert_eq!(
        bootstrap.start, first_attempt_first_call_start,
        "the bootstrap range starts at the first durable call of the interrupted attempt"
    );
    assert!(
        last_call_end <= bootstrap.end && bootstrap.end < successful_update.index,
        "the bootstrap range {bootstrap} covers every entry of the interrupted attempt up to {last_call_end}"
    );
    assert_eq!(
        starts_in(
            oplog,
            pending_update.next()..=successful_update.index.previous()
        ),
        INITIALIZER_CALLS,
        "the next attempt replayed the calls of the interrupted attempt instead of recording new ones"
    );
    assert_eq!(
        starts_in(oplog, bootstrap.start..=bootstrap.end),
        INITIALIZER_CALLS
    );

    // The target runs with the initializer state, before and after a restart.
    assert_eq!(next_attempt.version, 2);
    assert_eq!(next_attempt.count, 1);
    assert_eq!(next_attempt.metadata.component_revision, target.revision);
    assert_eq!(UpdateCounts::of(&next_attempt.metadata), ONE_SUCCEEDED);
    assert_eq!(seed_hash_after_restart, next_attempt.seed_hash);

    Ok(())
}

/// The first attempt of an update, held at the End of the first durable call of the target
/// initializer, with a foreign durable call committed after it.
struct DivergedFirstAttempt {
    gate: AgentInitializationEnqueueGateHandle,
    pending_update: OplogIndex,
    foreign: OplogIndex,
}

/// Requests a manual update to `target_revision`, holds its first attempt at the End of the
/// first durable call of the target initializer, and commits a `Start` of a call that the
/// initializer does not make.
async fn diverge_at_first_initializer_call(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    target_revision: ComponentRevision,
) -> anyhow::Result<DivergedFirstAttempt> {
    let held = hold_call_end_where(executor, worker_id, target_revision, |oplog, start| {
        oplog
            .first_index_of(|entry| matches!(entry, PublicOplogEntry::PendingUpdate(_)))
            .is_some_and(|pending_update| {
                start > pending_update && is_start_of(oplog, start, INITIALIZER_CALLS[0])
            })
    })
    .await?;
    let pending_update = held
        .oplog
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::PendingUpdate(_)))
        .expect("the accepted hold follows the PendingUpdate entry");
    // A forged durable call that the target initializer does not make.
    let foreign = executor
        .add_and_commit_oplog_entry(
            &worker_id.agent_id,
            OplogEntry::Start {
                timestamp: Timestamp::now_utc(),
                parent_start_index: None,
                function_name: HostFunctionName::WallClockNow,
                invocation_id: None,
                observational_owner: None,
                request: None,
                durable_function_type: DurableFunctionType::ReadLocal,
                span_started: None,
                denial: None,
                creation_record: None,
                tool_contract: None,
            },
        )
        .await?;
    Ok(DivergedFirstAttempt {
        gate: held.gate,
        pending_update,
        foreign,
    })
}

/// What the executor that restarted after the crash of the first attempt observes.
struct FailedNextAttempt {
    failed: AgentMetadataDto,
    version: u32,
    seed_hash: u64,
    oplog: Vec<PublicOplogEntryWithIndex>,
}

/// Waits until the next attempt of the update fails, and reads the state and the oplog of the
/// source.
async fn fail_next_attempt(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<FailedNextAttempt> {
    let failed = executor
        .wait_for_update_counts(worker_id, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    let version = executor
        .invoke_and_await_typed::<u32>(component, agent_id, "component_version", data_value!())
        .await?;
    let seed_hash = executor
        .invoke_and_await_typed::<u64>(component, agent_id, "initializer_seed_hash", data_value!())
        .await?;
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(worker_id).await?;
    Ok(FailedNextAttempt {
        failed,
        version,
        seed_hash,
        oplog,
    })
}

/// The next attempt of an interrupted snapshot-based update finds a durable call after the first
/// call of the target initializer that the initializer does not make. The replay of the bootstrap
/// block diverges, which fails the manual update; the source replays its history without the
/// attempt and keeps the state that its own initializer derived.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_divergent_bootstrap_block_fails_the_snapshot_based_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    counters_v2: &CountersV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_counters).await?;
    let agent_id = agent_key!("SnapshotCounter", "divergent-update");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let seed_hash = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    let target = executor
        .update_component(&component.id, counters_v2.0)
        .await?;

    let first_attempt =
        diverge_at_first_initializer_call(&executor, &worker_id, target.revision).await?;
    let executor = executor.crash_at_gate(first_attempt.gate).await?;
    let next_attempt = fail_next_attempt(&executor, &component, &agent_id, &worker_id).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let count_after_restart = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "get", data_value!())
        .await?;
    let seed_hash_after_restart = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    // The divergence after the first initializer call failed the manual update.
    let failed_update = next_attempt
        .oplog
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::FailedUpdate(_)))
        .expect("the update failed in the oplog");
    let details = failed_updates(&next_attempt.failed)
        .find_map(|update| update.details.clone())
        .unwrap_or_default();
    assert!(
        details.starts_with("Manual update failed: "),
        "the divergence failed the manual update: {details}"
    );
    assert!(
        first_attempt.pending_update < first_attempt.foreign
            && first_attempt.foreign < failed_update
    );

    // The source keeps its own initializer state, before and after a restart.
    assert_eq!(next_attempt.version, 1);
    assert_eq!(next_attempt.seed_hash, seed_hash);
    assert_eq!(count_after_restart, 1);
    assert_eq!(seed_hash_after_restart, seed_hash);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_FAILED);

    Ok(())
}

/// The source agent of a snapshot-assisted update test.
struct AssistedSource {
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    /// The index of the periodic record that the update selects.
    record: OplogIndex,
}

/// Stores agent-counters v1 and starts its `SnapshotCounter` agent `name` on `executor`, whose
/// snapshot policy is `EveryNInvocation { count: increments + 1 }`. The agent initialization and
/// `increments` increments end with the periodic record that a snapshot-assisted update selects.
async fn assisted_update_source(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    agent_counters: &PrecompiledComponent,
    name: &str,
    increments: usize,
) -> anyhow::Result<AssistedSource> {
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", name);
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    for _ in 0..increments {
        executor
            .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
            .await?;
    }
    let increment = last_start_of(executor, &worker_id, "increment").await?;
    let record = executor
        .wait_for_snapshot_after(&worker_id, increment, SETTLE_TIMEOUT)
        .await?;
    Ok(AssistedSource {
        component,
        agent_id,
        worker_id,
        record,
    })
}

/// The index of the strategy entry of the snapshot-assisted update in `oplog`.
fn assisted_strategy_entry(oplog: &[PublicOplogEntryWithIndex]) -> OplogIndex {
    oplog
        .first_index_of(|entry| {
            matches!(entry, PublicOplogEntry::PendingUpdate(params)
                if matches!(params.description, PublicUpdateDescription::SnapshotAssistedAutomatic(_)))
        })
        .expect("the oplog has the strategy entry of the snapshot-assisted update")
}

/// The bootstrap range that the `Snapshot` entry at `record` of `oplog` names.
fn record_bootstrap(
    oplog: &[PublicOplogEntryWithIndex],
    record: OplogIndex,
) -> Option<OplogRegion> {
    oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Snapshot(params) if entry.oplog_index == record => {
                Some(params.bootstrap.clone())
            }
            _ => None,
        })
        .expect("the record is a Snapshot entry")
}

/// A snapshot-assisted update to a target whose core initializer makes the durable calls of the
/// source's, the environment read among them. The source tail after the selected record was
/// recorded with the inputs of the record's bootstrap block, so the target's initializer replays
/// that block: it gets the source's seed and appends no call, and the bootstrap range of the
/// `SuccessfulUpdate` entry is the record's. A restart from the promoted baseline of the update
/// replays that block, and so does a restart from a later periodic record.
#[test]
#[timeout("180s")]
#[tracing::instrument]
async fn a_snapshot_assisted_update_replays_the_source_initializer_block_for_its_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    counters_v2: &CountersV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    // The periodic count runs from the selected record across the update and the restarts, and
    // a recovery from the promoted baseline replays the source tail and the first invocation of
    // the target. Every third invocation lets both run before the next periodic record.
    let executor = start_with_snapshot_policy(deps, &context, EVERY_THIRD_INVOCATION).await?;
    let AssistedSource {
        component,
        agent_id,
        worker_id,
        record,
    } = assisted_update_source(
        &executor,
        &context,
        agent_counters,
        "assisted-initializer",
        2,
    )
    .await?;
    // The source tail after the record.
    let source_seed_hash = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;

    let target = executor
        .update_component(&component.id, counters_v2.0)
        .await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, SETTLE_TIMEOUT)
        .await?;
    // The second invocation since the record, so it takes no periodic record and a restart
    // recovers from the promoted baseline of the update.
    let seed_hash = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    // The third invocation since the record: it takes the later periodic record.
    let seed_hash_from_promoted_baseline = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    let promoted_recovery = recovered_snapshot(&mut events).await?;
    let version = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "component_version", data_value!())
        .await?;
    let environment_size = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "initializer_environment_size",
            data_value!(),
        )
        .await?;
    let successful_update = successful_update_with_bootstrap(&oplog);
    let later_record = executor
        .wait_for_snapshot_after(&worker_id, successful_update.index, SETTLE_TIMEOUT)
        .await?;
    let oplog_after_promoted_recovery = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    let count = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "get", data_value!())
        .await?;
    let recovery = recovered_snapshot(&mut events).await?;
    let seed_hash_from_later_record = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    // The update names the bootstrap block of its record and records no initializer call.
    let strategy = assisted_strategy_entry(&oplog);
    let bootstrap = successful_update
        .bootstrap
        .expect("the target initializer made durable calls");
    assert_eq!(
        Some(bootstrap.clone()),
        record_bootstrap(&oplog, record),
        "the update names the bootstrap range of its selected record"
    );
    assert!(bootstrap.end < record && record < strategy);
    assert_eq!(
        starts_in(&oplog, bootstrap.start..=bootstrap.end),
        INITIALIZER_CALLS
    );
    assert_eq!(
        starts_in(&oplog, strategy.next()..=successful_update.index.previous()),
        Vec::<String>::new(),
        "the target initializer replayed the block of the record instead of recording one"
    );
    assert_eq!(
        starts_in(
            &oplog_after_promoted_recovery,
            successful_update.index.next()..=later_record
        ),
        Vec::<String>::new(),
        "the recovery from the promoted baseline replayed the target initializer's calls"
    );

    // The target runs with the source's initializer state, from every recovery point.
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);
    assert_eq!(metadata.component_revision, target.revision);
    assert_eq!(version, 2);
    assert!(environment_size > 0);
    assert_eq!(count, 2);
    assert_eq!(seed_hash, source_seed_hash);
    assert_eq!(
        promoted_recovery,
        Ok(record),
        "the first restart recovers from the promoted baseline of the update"
    );
    assert_eq!(seed_hash_from_promoted_baseline, seed_hash);
    assert_eq!(recovery, Ok(later_record));
    assert_eq!(seed_hash_from_later_record, seed_hash);

    Ok(())
}

/// A snapshot-assisted update requested right after its record: only hints lie between the
/// record and the strategy entry, so the source tail that the target replays is empty.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_snapshot_assisted_update_requested_right_after_its_record_recovers_the_target_initializer_state(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    counters_v2: &CountersV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(deps, &context, EVERY_SECOND_INVOCATION).await?;
    let AssistedSource {
        component,
        agent_id,
        worker_id,
        record,
    } = assisted_update_source(
        &executor,
        &context,
        agent_counters,
        "assisted-right-after",
        1,
    )
    .await?;

    let target = executor
        .update_component(&component.id, counters_v2.0)
        .await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, SETTLE_TIMEOUT)
        .await?;
    let seed_hash = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let seed_hash_after_restart = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    let count = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "get", data_value!())
        .await?;
    let version = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "component_version", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    // The source tail is empty, and the target replays the block of the record.
    let strategy = assisted_strategy_entry(&oplog);
    let successful_update = successful_update_with_bootstrap(&oplog);
    assert_eq!(
        successful_update.bootstrap,
        record_bootstrap(&oplog, record)
    );
    let bootstrap = successful_update
        .bootstrap
        .expect("the target initializer made durable calls");
    // No invocation and no durable call lies between the record and the strategy entry.
    OplogRules::of(&oplog)
        .count_indexed(
            "AgentInvocationStarted or Start between the record and the strategy",
            Count::exactly(0),
            move |entry| {
                record < entry.oplog_index
                    && entry.oplog_index < strategy
                    && matches!(
                        entry.entry,
                        PublicOplogEntry::AgentInvocationStarted(_) | PublicOplogEntry::Start(_)
                    )
            },
        )
        .check();
    assert_eq!(
        starts_in(&oplog, bootstrap.start..=bootstrap.end),
        INITIALIZER_CALLS
    );
    assert_eq!(
        starts_in(&oplog, strategy.next()..=successful_update.index.previous()),
        Vec::<String>::new()
    );

    // The target recovers with the initializer state of the update.
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);
    assert_eq!(version, 2);
    assert_eq!(count, 1);
    assert_eq!(seed_hash_after_restart, seed_hash);

    Ok(())
}

/// A snapshot-assisted update whose record the target cannot load fails after the target's core
/// initializer replayed the block of the record. The attempt appends no durable call, and the
/// source keeps the state that its own initializer derived, before and after a restart.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_failed_snapshot_assisted_update_keeps_the_source_and_its_initializer_state(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    counters_v2: &CountersV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(deps, &context, EVERY_SECOND_INVOCATION).await?;
    let AssistedSource {
        component,
        agent_id,
        worker_id,
        record,
    } = assisted_update_source(&executor, &context, agent_counters, "assisted-failed", 1).await?;
    let seed_hash = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    // The target cannot load an empty snapshot.
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, record)
        .await?;

    let target = executor
        .update_component(&component.id, counters_v2.0)
        .await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_update_counts(&worker_id, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    let version = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "component_version", data_value!())
        .await?;
    let seed_hash_after_failure = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let count_after_restart = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "get", data_value!())
        .await?;
    let seed_hash_after_restart = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    let version_after_restart = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "component_version", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    // The record load failed the update, which appended no durable call.
    let strategy = assisted_strategy_entry(&oplog);
    let (failed_update, details) = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::FailedUpdate(params) => Some((
                entry.oplog_index,
                params.details.clone().unwrap_or_default(),
            )),
            _ => None,
        })
        .expect("the update failed");
    assert!(
        details.starts_with("UPDATE_SNAPSHOT_INCOMPATIBLE"),
        "{details}"
    );
    assert_eq!(
        starts_in(&oplog, strategy.next()..=failed_update.previous()),
        Vec::<String>::new(),
        "the attempt appended no durable call"
    );

    // The source keeps its own initializer state, before and after a restart.
    assert_eq!(version, 1);
    assert_eq!(seed_hash_after_failure, seed_hash);
    assert_eq!(count_after_restart, 1);
    assert_eq!(seed_hash_after_restart, seed_hash);
    assert_eq!(version_after_restart, 1);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_FAILED);

    Ok(())
}

/// A snapshot-assisted update to the same component bytes, whose source tail after the selected
/// record holds an invocation that makes a durable call only when the initializer seed differs.
/// The target replays that invocation with the seed of the record's bootstrap block, so it takes
/// the same branch and the update succeeds.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_snapshot_assisted_update_replays_a_source_tail_that_depends_on_the_initializer_seed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_counters,
        EVERY_SECOND_INVOCATION,
    )
    .await?;
    let agent_id = agent_key!("SnapshotCounter", "assisted-seed-tail");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    // The agent initialization and this read end with the record that the update selects.
    let seed_hash = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    let read = last_start_of(&executor, &worker_id, "initializer_seed_hash").await?;
    let record = executor
        .wait_for_snapshot_after(&worker_id, read, SETTLE_TIMEOUT)
        .await?;
    let matched = executor
        .invoke_and_await_typed::<bool>(
            &component,
            &agent_id,
            "check_initializer_seed",
            data_value!(seed_hash),
        )
        .await?;
    let check = last_start_of(&executor, &worker_id, "check_initializer_seed").await?;

    let target = executor.update_component(&component.id, COUNTERS).await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, ONE_SUCCEEDED, SETTLE_TIMEOUT)
        .await?;
    let seed_hash_after_update = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let seed_hash_after_restart = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    // The update selected the record, and the seed-dependent check lies in the source tail.
    let strategy = assisted_strategy_entry(&oplog);
    let selected = oplog.iter().find_map(|entry| match &entry.entry {
        PublicOplogEntry::SuccessfulUpdate(params) => params
            .snapshot_assisted_details
            .as_ref()
            .map(|details| details.snapshot_index),
        _ => None,
    });
    assert!(matched);
    assert_eq!(selected, Some(record), "the update selected the record");
    assert!(
        record < check && check < strategy,
        "the source tail between the record {record} and the strategy entry {strategy} holds the check at {check}"
    );

    // The target keeps the seed of the record's bootstrap block, also after a restart.
    assert_eq!(metadata.component_revision, target.revision);
    assert_eq!(seed_hash_after_update, seed_hash);
    assert_eq!(seed_hash_after_restart, seed_hash);

    Ok(())
}

/// A snapshot-based update whose target's core initializer makes a durable call that is not a
/// read fails: every later start from the update would replay the target's bootstrap block on a
/// strict cursor, which admits only direct reads. The source keeps running with the state that
/// its own initializer derived.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_manual_update_whose_target_initializer_makes_a_write_fails_and_keeps_the_source(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .with_env(
            "SnapshotCounter",
            vec![(
                "INITIALIZER_GENERATES_IDEMPOTENCY_KEY".to_string(),
                "1".to_string(),
            )],
        )
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", "manual-initializer-write");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let seed_hash = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;

    let target = executor.update_component(&component.id, COUNTERS).await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    let failed = executor
        .wait_for_update_counts(&worker_id, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    let count = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "get", data_value!())
        .await?;
    let seed_hash_after_failure = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let count_after_restart = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "get", data_value!())
        .await?;
    let seed_hash_after_restart = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_id,
            "initializer_seed_hash",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    // The write of the target initializer failed the manual update.
    let details = failed_updates(&failed)
        .find_map(|update| update.details.clone())
        .unwrap_or_default();
    assert!(
        details.starts_with("Manual update failed: ")
            && details.contains("may make only direct reads")
            && details.contains("golem::api::generate_idempotency-key"),
        "the write of the target initializer failed the manual update: {details}"
    );
    assert_eq!(failed.component_revision, component.revision);

    // The source keeps its own initializer state, before and after a restart.
    assert_eq!(count, 1);
    assert_eq!(seed_hash_after_failure, seed_hash);
    assert_eq!(count_after_restart, 1);
    assert_eq!(seed_hash_after_restart, seed_hash);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_FAILED);

    Ok(())
}

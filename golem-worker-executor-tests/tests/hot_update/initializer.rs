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
use pretty_assertions::assert_eq;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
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

/// The `u64` answer of `method` of the `SnapshotCounter` agent `agent_id`.
async fn snapshot_counter_u64(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &golem_common::model::agent::ParsedAgentKey,
    method: &str,
) -> anyhow::Result<u64> {
    executor
        .invoke_and_await_agent(component, agent_id, method, data_value!())
        .await?
        .into_typed::<u64>()
}

/// The `u32` answer of `method` of the `SnapshotCounter` agent `agent_id`.
async fn snapshot_counter_u32(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &golem_common::model::agent::ParsedAgentKey,
    method: &str,
) -> anyhow::Result<u32> {
    executor
        .invoke_and_await_agent(component, agent_id, method, data_value!())
        .await?
        .into_typed::<u32>()
}

/// The function names of the durable calls whose `Start` entries are in `range` of `oplog`.
fn starts_in(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
    range: std::ops::RangeInclusive<OplogIndex>,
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

/// The index of the first entry of `oplog` that `matches` accepts.
fn first_index_of(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
    matches: impl Fn(&PublicOplogEntry) -> bool,
) -> OplogIndex {
    oplog
        .iter()
        .find(|entry| matches(&entry.entry))
        .expect("the oplog has the entry")
        .oplog_index
}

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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", "initializer-calls");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;
    let version =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let count = snapshot_counter_u32(&executor, &component, &agent_id, "increment").await?;
    let environment_size = snapshot_counter_u32(
        &executor,
        &component,
        &agent_id,
        "initializer_environment_size",
    )
    .await?;
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let count_after_restart = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let pending_update = first_index_of(&oplog, |entry| {
        matches!(entry, PublicOplogEntry::PendingUpdate(_))
    });
    let (successful_update, bootstrap) = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::SuccessfulUpdate(params) => {
                Some((entry.oplog_index, params.bootstrap.clone()))
            }
            _ => None,
        })
        .expect("the update succeeded");
    let bootstrap = bootstrap.expect("the target initializer made durable calls");
    assert!(
        pending_update < bootstrap.start && bootstrap.end < successful_update,
        "the bootstrap range {bootstrap} lies between the update entries {pending_update} and {successful_update}"
    );
    assert_eq!(
        starts_in(&oplog, bootstrap.start..=bootstrap.end),
        INITIALIZER_CALLS
    );
    assert_eq!(version, 2);
    assert_eq!(count, 2);
    assert!(environment_size > 0);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", "restart-after-update");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let version =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let count = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let seed_hash_after_second_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    assert_eq!(version, 2);
    assert_eq!(count, 1);
    assert_eq!(seed_hash_after_second_restart, seed_hash);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));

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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let policy = SnapshotPolicy::EveryNInvocation { count: 2 };
    let executor = start_with_snapshot_policy(deps, &context, policy.clone()).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", "periodic-after-manual");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    for _ in 0..4 {
        executor
            .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
            .await?;
    }
    let successful_update = first_index_of(
        &executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?,
        |entry| matches!(entry, PublicOplogEntry::SuccessfulUpdate(_)),
    );
    executor
        .wait_for_snapshot_after(&worker_id, successful_update, SETTLE_TIMEOUT)
        .await?;
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, policy).await?;
    let last_snapshot = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .rfind(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
        .expect("the generation of the update took a periodic snapshot")
        .oplog_index;
    let mut events = executor.capture_output(&worker_id).await?;
    let count = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let recovery = tokio::time::timeout(Duration::from_secs(10), async {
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
    })
    .await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    assert!(last_snapshot > successful_update);
    assert_eq!(recovery, Ok(last_snapshot));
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(ComponentServiceOutage::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides::default().with_component_service_outage(&outage),
    )
    .await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", "failed-update");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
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
    let pending_update = first_index_of(
        &executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?,
        |entry| matches!(entry, PublicOplogEntry::PendingUpdate(_)),
    );
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, pending_update)
        .await?;
    release_fetch.send(()).unwrap();
    let failed = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
        .await?;
    let version =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let seed_hash_after_failure =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let count_after_restart = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let version_after_restart =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let failed_update = first_index_of(&oplog, |entry| {
        matches!(entry, PublicOplogEntry::FailedUpdate(_))
    });
    let details = failed
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => update.details.clone(),
            _ => None,
        })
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
    assert_eq!(version, 1);
    assert_eq!(seed_hash_after_failure, seed_hash);
    assert_eq!(count_after_restart, 1);
    assert_eq!(seed_hash_after_restart, seed_hash);
    assert_eq!(version_after_restart, 1);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 0, 1));

    Ok(())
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", "interrupted-update");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    // Holds the first attempt at the End of the last durable call of the target initializer,
    // after the gate committed the prefix and that End, and before the snapshot load.
    let mut gate = executor.gate_next_call_end(&worker_id.agent_id, true).await;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    let last_call_start = loop {
        tokio::time::timeout(Duration::from_secs(30), gate.entered()).await?;
        let start = gate.start_index();
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        if oplog.iter().any(|entry| {
            entry.oplog_index == start
                && matches!(&entry.entry, PublicOplogEntry::Start(params)
                    if params.function_name == LAST_INITIALIZER_CALL)
        }) {
            break start;
        }
        let next = executor.gate_next_call_end(&worker_id.agent_id, true).await;
        drop(gate);
        gate = next;
    };
    let first_attempt = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    gate.abort();
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(gate);
    drop(executor);

    let executor = start(deps, &context).await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;
    let version =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let count = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let pending_update = first_index_of(&first_attempt, |entry| {
        matches!(entry, PublicOplogEntry::PendingUpdate(_))
    });
    let first_attempt_tip = first_attempt
        .last()
        .expect("the oplog is not empty")
        .oplog_index;
    let last_call_end = first_index_of(&first_attempt, |entry| match entry {
        PublicOplogEntry::End(params) => params.start_index == last_call_start,
        _ => false,
    });
    let first_attempt_first_call_start = first_attempt
        .iter()
        .find(|entry| {
            entry.oplog_index > pending_update
                && matches!(&entry.entry, PublicOplogEntry::Start(params)
                    if params.function_name == INITIALIZER_CALLS[0])
        })
        .expect("the first attempt made the first initializer call")
        .oplog_index;
    assert_eq!(
        starts_in(&first_attempt, pending_update.next()..=first_attempt_tip),
        INITIALIZER_CALLS,
        "the first attempt committed the durable calls of the target initializer"
    );
    assert!(
        !first_attempt.iter().any(|entry| matches!(
            entry.entry,
            PublicOplogEntry::SuccessfulUpdate(_) | PublicOplogEntry::FailedUpdate(_)
        )),
        "the first attempt was interrupted before its outcome"
    );
    assert!(pending_update < first_attempt_first_call_start);
    assert_eq!(last_call_end, first_attempt_tip);

    let (successful_update, bootstrap) = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::SuccessfulUpdate(params) => {
                Some((entry.oplog_index, params.bootstrap.clone()))
            }
            _ => None,
        })
        .expect("the update succeeded");
    let bootstrap = bootstrap.expect("the target initializer made durable calls");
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
        last_call_end <= bootstrap.end && bootstrap.end < successful_update,
        "the bootstrap range {bootstrap} covers every entry of the interrupted attempt up to {last_call_end}"
    );
    assert_eq!(
        starts_in(&oplog, pending_update.next()..=successful_update.previous()),
        INITIALIZER_CALLS,
        "the next attempt replayed the calls of the interrupted attempt instead of recording new ones"
    );
    assert_eq!(
        starts_in(&oplog, bootstrap.start..=bootstrap.end),
        INITIALIZER_CALLS
    );
    assert_eq!(version, 2);
    assert_eq!(count, 1);
    assert_eq!(metadata.component_revision, target.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));
    assert_eq!(seed_hash_after_restart, seed_hash);

    Ok(())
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", "divergent-update");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    // Holds the first attempt at the End of the first durable call of the target initializer.
    let mut gate = executor.gate_next_call_end(&worker_id.agent_id, true).await;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    let pending_update = loop {
        tokio::time::timeout(Duration::from_secs(30), gate.entered()).await?;
        let start = gate.start_index();
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let pending_update = oplog
            .iter()
            .find(|entry| matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)))
            .map(|entry| entry.oplog_index);
        if let Some(pending_update) = pending_update
            && start > pending_update
            && oplog.iter().any(|entry| {
                entry.oplog_index == start
                    && matches!(&entry.entry, PublicOplogEntry::Start(params)
                        if params.function_name == INITIALIZER_CALLS[0])
            })
        {
            break pending_update;
        }
        let next = executor.gate_next_call_end(&worker_id.agent_id, true).await;
        drop(gate);
        gate = next;
    };
    let foreign = executor
        .add_and_commit_oplog_entry(
            &worker_id.agent_id,
            OplogEntry::Start {
                timestamp: Timestamp::now_utc(),
                parent_start_index: None,
                function_name: HostFunctionName::WallClockNow,
                invocation_id: None,
                observational_owner: None,
                driver: None,
                request: None,
                durable_function_type: DurableFunctionType::ReadLocal,
                span_started: None,
                denial: None,
            },
        )
        .await?;
    gate.abort();
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(gate);
    drop(executor);

    let executor = start(deps, &context).await?;
    let failed = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
        .await?;
    let version =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let seed_hash_after_failure =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let count_after_restart = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let failed_update = first_index_of(&oplog, |entry| {
        matches!(entry, PublicOplogEntry::FailedUpdate(_))
    });
    let details = failed
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => update.details.clone(),
            _ => None,
        })
        .unwrap_or_default();
    assert!(
        details.starts_with("Manual update failed: "),
        "the divergence failed the manual update: {details}"
    );
    assert!(pending_update < foreign && foreign < failed_update);
    assert_eq!(version, 1);
    assert_eq!(seed_hash_after_failure, seed_hash);
    assert_eq!(count_after_restart, 1);
    assert_eq!(seed_hash_after_restart, seed_hash);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 0, 1));

    Ok(())
}

/// The snapshot policy of the snapshot-assisted update tests of agent-counters: a generation
/// takes a periodic record after every second invocation that it runs.
const ASSISTED_POLICY: SnapshotPolicy = SnapshotPolicy::EveryNInvocation { count: 2 };

/// Stores agent-counters v1 and starts its `SnapshotCounter` agent `name` on `executor`, whose
/// snapshot policy is [`ASSISTED_POLICY`]. The agent initialization and one increment end with the
/// periodic record that a snapshot-assisted update selects. Gives the component, the agent, its
/// id and the index of that record.
async fn assisted_update_source(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    agent_counters: &PrecompiledComponent,
    name: &str,
) -> anyhow::Result<(
    ComponentDto,
    golem_common::model::agent::ParsedAgentKey,
    OwnedAgentId,
    OplogIndex,
)> {
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", name);
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;
    let increment = last_start_of(executor, &worker_id, "increment").await?;
    let record = executor
        .wait_for_snapshot_after(&worker_id, increment, SETTLE_TIMEOUT)
        .await?;
    Ok((component, agent_id, worker_id, record))
}

/// The index of the strategy entry of the snapshot-assisted update in `oplog`.
fn assisted_strategy_entry(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
) -> OplogIndex {
    first_index_of(oplog, |entry| {
        matches!(entry, PublicOplogEntry::PendingUpdate(params)
            if matches!(params.description, PublicUpdateDescription::SnapshotAssistedAutomatic(_)))
    })
}

/// The index and the bootstrap range of the `SuccessfulUpdate` entry of `oplog`.
fn successful_update_with_bootstrap(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
) -> (
    OplogIndex,
    Option<golem_common::model::regions::OplogRegion>,
) {
    oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::SuccessfulUpdate(params) => {
                Some((entry.oplog_index, params.bootstrap.clone()))
            }
            _ => None,
        })
        .expect("the update succeeded")
}

/// The bootstrap range that the `Snapshot` entry at `record` of `oplog` names.
fn record_bootstrap(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
    record: OplogIndex,
) -> Option<golem_common::model::regions::OplogRegion> {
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

/// The index of the periodic record that the recovery reported by `events` loaded.
async fn recovered_record(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<
        golem_api_grpc::proto::golem::worker::LogEvent,
    >,
) -> anyhow::Result<Result<OplogIndex, String>> {
    Ok(tokio::time::timeout(Duration::from_secs(10), async {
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
    })
    .await?)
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let (component, agent_id, worker_id, record) =
        assisted_update_source(&executor, &context, agent_counters, "assisted-initializer").await?;
    // The source tail after the record.
    let source_seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;
    // One invocation of the generation of the update, so it takes no periodic record and a
    // restart recovers from the promoted baseline of the update.
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let seed_hash_from_promoted_baseline =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let version =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let environment_size = snapshot_counter_u32(
        &executor,
        &component,
        &agent_id,
        "initializer_environment_size",
    )
    .await?;
    let (successful_update, _) = successful_update_with_bootstrap(&oplog);
    let later_record = executor
        .wait_for_snapshot_after(&worker_id, successful_update, SETTLE_TIMEOUT)
        .await?;
    let oplog_after_promoted_recovery = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    let count = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let recovery = recovered_record(&mut events).await?;
    let seed_hash_from_later_record =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let strategy = assisted_strategy_entry(&oplog);
    let (successful_update, bootstrap) = successful_update_with_bootstrap(&oplog);
    let bootstrap = bootstrap.expect("the target initializer made durable calls");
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
        starts_in(&oplog, strategy.next()..=successful_update.previous()),
        Vec::<String>::new(),
        "the target initializer replayed the block of the record instead of recording one"
    );
    assert_eq!(
        starts_in(
            &oplog_after_promoted_recovery,
            successful_update.next()..=later_record
        ),
        Vec::<String>::new(),
        "the recovery from the promoted baseline replayed the target initializer's calls"
    );
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));
    assert_eq!(metadata.component_revision, target.revision);
    assert_eq!(version, 2);
    assert!(environment_size > 0);
    assert_eq!(count, 1);
    assert_eq!(seed_hash, source_seed_hash);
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let (component, agent_id, worker_id, record) =
        assisted_update_source(&executor, &context, agent_counters, "assisted-right-after").await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, target.revision, Duration::from_secs(30))
        .await?;
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let count = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let version =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let strategy = assisted_strategy_entry(&oplog);
    let (successful_update, bootstrap) = successful_update_with_bootstrap(&oplog);
    assert_eq!(bootstrap, record_bootstrap(&oplog, record));
    let bootstrap = bootstrap.expect("the target initializer made durable calls");
    assert!(
        !oplog.iter().any(|entry| {
            record < entry.oplog_index
                && entry.oplog_index < strategy
                && matches!(
                    entry.entry,
                    PublicOplogEntry::AgentInvocationStarted(_) | PublicOplogEntry::Start(_)
                )
        }),
        "no invocation and no durable call lies between the record {record} and the strategy entry {strategy}"
    );
    assert_eq!(
        starts_in(&oplog, bootstrap.start..=bootstrap.end),
        INITIALIZER_CALLS
    );
    assert_eq!(
        starts_in(&oplog, strategy.next()..=successful_update.previous()),
        Vec::<String>::new()
    );
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));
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
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let (component, agent_id, worker_id, record) =
        assisted_update_source(&executor, &context, agent_counters, "assisted-failed").await?;
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    // The target cannot load an empty snapshot.
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, record)
        .await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
        .await?;
    let version =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let seed_hash_after_failure =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let count_after_restart = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let version_after_restart =
        snapshot_counter_u32(&executor, &component, &agent_id, "component_version").await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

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
    assert_eq!(version, 1);
    assert_eq!(seed_hash_after_failure, seed_hash);
    assert_eq!(count_after_restart, 1);
    assert_eq!(seed_hash_after_restart, seed_hash);
    assert_eq!(version_after_restart, 1);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 0, 1));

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
    let context = TestContext::new(last_unique_id);
    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotCounter", "assisted-seed-tail");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    // The agent initialization and this read end with the record that the update selects.
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let read = last_start_of(&executor, &worker_id, "initializer_seed_hash").await?;
    let record = executor
        .wait_for_snapshot_after(&worker_id, read, SETTLE_TIMEOUT)
        .await?;
    let matched = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "check_initializer_seed",
            data_value!(seed_hash),
        )
        .await?
        .into_typed::<bool>()?;
    let check = last_start_of(&executor, &worker_id, "check_initializer_seed").await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, target.revision, false)
        .await?;
    let metadata = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 1, 0), SETTLE_TIMEOUT)
        .await?;
    let seed_hash_after_update =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, ASSISTED_POLICY).await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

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
    let seed_hash =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;

    let target = executor
        .update_component(&component.id, "it_agent_counters_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    let failed = executor
        .wait_for_update_counts(&worker_id, UpdateCounts::new(0, 0, 1), SETTLE_TIMEOUT)
        .await?;
    let count = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let seed_hash_after_failure =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let count_after_restart = snapshot_counter_u32(&executor, &component, &agent_id, "get").await?;
    let seed_hash_after_restart =
        snapshot_counter_u64(&executor, &component, &agent_id, "initializer_seed_hash").await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let details = failed
        .updates
        .iter()
        .find_map(|record| match record {
            UpdateRecord::FailedUpdate(update) => update.details.clone(),
            _ => None,
        })
        .unwrap_or_default();
    assert!(
        details.starts_with("Manual update failed: ")
            && details.contains("may make only direct reads")
            && details.contains("golem::api::generate_idempotency-key"),
        "the write of the target initializer failed the manual update: {details}"
    );
    assert_eq!(failed.component_revision, component.revision);
    assert_eq!(count, 1);
    assert_eq!(seed_hash_after_failure, seed_hash);
    assert_eq!(count_after_restart, 1);
    assert_eq!(seed_hash_after_restart, seed_hash);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 0, 1));

    Ok(())
}

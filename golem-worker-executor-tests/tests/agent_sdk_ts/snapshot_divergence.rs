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

//! Recovery of `SnapshotMismatchAgent`, whose custom snapshot load derives a value differently
//! from the live code. Once the agent runs live from such a load, the results it records cannot
//! be reproduced by a replay from an older restore point, and recovery fails with a divergence.

use crate::Tracing;
use golem_common::model::agent::{AgentMetadataDto, ParsedAgentKey};
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{OplogEntry, OplogErrorKind, OplogIndex, PublicOplogEntry};
use golem_common::model::{AgentStatus, OwnedAgentId};
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{SETTLE_TIMEOUT, TestDsl, poll_until};
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start,
};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_sdk_ts")]
    PrecompiledComponent
);

/// How long `snapshot_at_tail` looks for a snapshot after the last finished invocation, and how
/// often it reads the oplog.
const SNAPSHOT_POLL_TOTAL: Duration = Duration::from_millis(2000);
const SNAPSHOT_POLL_INTERVAL: Duration = Duration::from_millis(40);

const SNAPSHOT_HINT: &str = "a snapshot load that differs from the live state is a common cause";

/// Calls `add` with `len` characters.
async fn add(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    len: usize,
) -> anyhow::Result<f64> {
    executor
        .invoke_and_await_agent(component, agent_id, "add", data_value!("x".repeat(len)))
        .await?
        .into_typed::<f64>()
}

/// The latest snapshot, when it follows the last finished invocation within
/// `SNAPSHOT_POLL_TOTAL`; `None` when no such snapshot appears.
async fn snapshot_at_tail(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<Option<OplogIndex>> {
    // A failed oplog read ends the poll as a value, so that only the timeout becomes `None`.
    let polled = poll_until(
        SNAPSHOT_POLL_TOTAL,
        SNAPSHOT_POLL_INTERVAL,
        "a snapshot after the last finished invocation",
        || async {
            let oplog = match executor.get_oplog(worker_id, OplogIndex::INITIAL).await {
                Ok(oplog) => oplog,
                Err(error) => return Ok(Ok(Err(error))),
            };
            let last = |snapshot: bool| {
                oplog
                    .iter()
                    .rfind(|entry| match &entry.entry {
                        PublicOplogEntry::Snapshot(_) => snapshot,
                        PublicOplogEntry::AgentInvocationFinished(_) => !snapshot,
                        _ => false,
                    })
                    .map(|entry| entry.oplog_index)
            };
            match (last(true), last(false)) {
                (Some(snapshot), Some(finished)) if snapshot > finished => Ok(Ok(Ok(snapshot))),
                (snapshot, finished) => Ok(Err(format!(
                    "last snapshot {snapshot:?}, last finished invocation {finished:?}"
                ))),
            }
        },
    )
    .await;
    match polled {
        Ok(snapshot) => Ok(Some(snapshot?)),
        Err(_) => Ok(None),
    }
}

/// Calls `add` until the agent takes `count` new snapshots, and returns the length of the last
/// added string.
async fn add_until_snapshots(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
    mut len: usize,
    count: usize,
) -> anyhow::Result<usize> {
    let mut seen = snapshot_at_tail(executor, worker_id).await?;
    let mut taken = 0;
    while taken < count {
        len += 1;
        add(executor, component, agent_id, len).await?;
        let latest = snapshot_at_tail(executor, worker_id).await?;
        if latest.is_some() && latest != seen {
            seen = latest;
            taken += 1;
        }
    }
    Ok(len)
}

/// The executor stops after the last invocation recorded its result and before it settled. The
/// newest snapshot loads a different sum, so the replay from it diverges at the last entry of the
/// oplog. Recovery then rejects the snapshot and replays the full oplog, which gives the sum of
/// the live agent.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn ts_divergence_of_an_unsettled_last_invocation_rejects_the_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_ts)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotMismatchAgent", "unsettled-tail");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let len = add_until_snapshots(&executor, &component, &agent_id, &worker_id, 0, 1).await?;

    let mut settlement = executor
        .gate_before_next_append(&worker_id.agent_id, |entry| {
            matches!(entry, OplogEntry::AgentInvocationSettled { .. })
        })
        .await;
    let last_len = len + 1;
    let sum = add(&executor, &component, &agent_id, last_len).await?;
    assert_eq!(sum, (1..=last_len).sum::<usize>() as f64);
    settlement.entered().await;
    let executor = executor.crash_at_gate(settlement).await?;

    assert_eq!(
        add(&executor, &component, &agent_id, 1).await?,
        sum + 1.0,
        "the recovered agent continues from the recorded sum"
    );
    Ok(())
}

/// The terminal of a method whose declared result holds a stream is recorded after the method's own
/// work, and it is the last entry of the oplog. The newest snapshot loads a different sum, so the
/// replay from it ends with another error. Recovery then rejects the snapshot and replays the full
/// oplog, which gives the sum of the live agent.
#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn ts_divergence_of_a_last_terminal_after_the_own_work_rejects_the_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_ts)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotMismatchAgent", "stream-tail");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let len = add_until_snapshots(&executor, &component, &agent_id, &worker_id, 0, 1).await?;
    let sum = (1..=len).sum::<usize>() as f64;

    let refused = executor
        .invoke_agent_session(
            executor
                .invocation(&component, "refuseStream")
                .on_agent(&worker_id)
                .with_component_id()
                .allow_streams()
                .fresh_attempt()
                .input(data_value!())?
                .with_request_key()
                .build()?,
        )
        .await
        .expect_err("the method throws");
    assert!(
        format!("{refused:?}").contains(&format!("the sum is {sum}")),
        "{refused:?}"
    );
    let executor = executor.restart(Teardown::Drop).await?;

    assert_eq!(
        add(&executor, &component, &agent_id, 1).await?,
        sum + 1.0,
        "the recovered agent continues from the recorded sum"
    );
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let failures = oplog
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFailed(_)))
        .count();
    assert_eq!(failures, 1, "the recorded error stays the only terminal");
    Ok(())
}

/// The agent after its recovery failed.
struct FailedRecovery {
    metadata: AgentMetadataDto,
    /// The oplog indexes of its snapshots.
    snapshots: Vec<OplogIndex>,
    /// The oplog indexes of its finished invocations.
    finished: Vec<OplogIndex>,
}

/// Runs the agent live from a snapshot whose load differs from the live state, then takes two
/// newer snapshots and one more invocation, and restarts the executor. Recovery rejects both
/// newer snapshots and replays from the authoritative baseline of the agent, which diverges at
/// the first result that the live agent computed from the faulty load.
async fn fail_recovery_after_a_live_restore(
    executor: TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
    len: usize,
) -> anyhow::Result<FailedRecovery> {
    let len = add_until_snapshots(&executor, component, agent_id, worker_id, len, 1).await?;
    let executor = executor.restart(Teardown::Drop).await?;

    let len = add_until_snapshots(&executor, component, agent_id, worker_id, len, 2).await?;
    add(&executor, component, agent_id, len + 1).await?;
    let executor = executor.restart(Teardown::Drop).await?;

    let resumed = executor
        .invoke_and_await_agent(component, agent_id, "add", data_value!("y"))
        .await;
    assert!(
        resumed.is_err(),
        "a replay that diverges must not resume the agent: {resumed:?}"
    );
    let metadata = executor.get_worker_metadata(worker_id).await?;
    assert_eq!(metadata.status, AgentStatus::Failed);
    assert_eq!(metadata.last_error_kind, Some(OplogErrorKind::Recovery));
    let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    let indexes_of = |is_kind: fn(&PublicOplogEntry) -> bool| {
        oplog
            .iter()
            .filter(|entry| is_kind(&entry.entry))
            .map(|entry| entry.oplog_index)
            .collect()
    };
    let snapshots = indexes_of(|entry| matches!(entry, PublicOplogEntry::Snapshot(_)));
    let finished =
        indexes_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)));
    Ok(FailedRecovery {
        metadata,
        snapshots,
        finished,
    })
}

/// Splits the text of a replay divergence into the oplog index that it names and the text after
/// the index.
fn divergence_at(error: &str) -> (OplogIndex, &str) {
    let (index, rest) = error
        .strip_prefix("Unexpected oplog entry at ")
        .and_then(|rest| rest.split_once(": "))
        .unwrap_or_else(|| panic!("not a replay divergence: {error}"));
    let index = index
        .parse()
        .unwrap_or_else(|_| panic!("no oplog index in the divergence: {error}"));
    (OplogIndex::from_u64(index), rest)
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn ts_full_replay_after_rejected_snapshots_names_them(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_ts)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotMismatchAgent", "full-replay");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // The first snapshot follows `add("x")`; its load sets approx to the length of `["x"]`, 5,
    // so the live agent then returns 5 + 2 = 7 for `add("xx")`, where a replay returns 1 + 2 = 3.
    let FailedRecovery {
        metadata,
        snapshots,
        finished,
    } = fail_recovery_after_a_live_restore(executor, &component, &agent_id, &worker_id, 0).await?;

    // Recovery rejects the two newest snapshots, the candidates of its start, and then replays
    // without a snapshot.
    let [.., older, newer] = snapshots[..] else {
        panic!("the agent has at least two snapshots: {snapshots:?}");
    };
    let error = metadata.last_error.expect("a failed agent has an error");
    let (index, rest) = divergence_at(&error);
    assert!(finished.contains(&index), "{error}");
    assert_eq!(
        rest,
        format!(
            "expected add => AgentMethod {{ output: F64(7.0) }}, got add => AgentMethod {{ output: F64(3.0) }}; replay started without a snapshot after the snapshots at oplog indexes {older}, {newer} were rejected; {SNAPSHOT_HINT}"
        )
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn ts_divergence_after_a_snapshot_names_the_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_sdk_ts")] agent_sdk_ts: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_ts)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotMismatchAgent", "update-baseline");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    add(&executor, &component, &agent_id, 1).await?;

    // A snapshot-based manual update makes its snapshot the authoritative baseline: recovery
    // never replays the history before it.
    let updated = executor
        .update_component(&component.id, "golem_it_agent_sdk_ts")
        .await?;
    executor
        .manual_update_worker(&worker_id, updated.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, updated.revision, SETTLE_TIMEOUT)
        .await?;
    let baseline = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .find_map(|entry| {
            matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)).then_some(entry.oplog_index)
        })
        .expect("the manual update has a pending-update entry");

    let FailedRecovery {
        metadata,
        snapshots,
        finished,
    } = fail_recovery_after_a_live_restore(executor, &updated, &agent_id, &worker_id, 1).await?;

    // Recovery rejects the two newest snapshots, whose loads differ from the live state, and
    // then replays from the baseline, which the live agent also ran from.
    let [.., older, newer] = snapshots[..] else {
        panic!("the agent has at least two snapshots: {snapshots:?}");
    };
    let error = metadata.last_error.expect("a failed agent has an error");
    let (index, rest) = divergence_at(&error);
    assert!(finished.contains(&index), "{error}");
    assert!(rest.starts_with("expected add => AgentMethod"), "{error}");
    assert!(
        error.ends_with(&format!(
            "; replay started from the snapshot at oplog index {baseline} after the snapshots at oplog indexes {older}, {newer} were rejected; {SNAPSHOT_HINT}"
        )),
        "{error}"
    );
    Ok(())
}

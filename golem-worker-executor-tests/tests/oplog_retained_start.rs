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

//! An agent oplog whose retained start is after index 1. The start is written to the storage
//! that the executor reads at startup while no executor runs, and every check runs after a real
//! restart.

use crate::Tracing;

use futures::{StreamExt, TryStreamExt};
use golem_common::model::agent::{
    AgentMetadataDto, ParsedAgentKey, RevertLastInvocations, RevertWorkerTarget,
};
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::public_oplog_entry::AgentInvocationStartedParams;
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{AgentStatus, IdempotencyKey, InvocationId, OwnedAgentId, RetryConfig};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::{OplogFailure, WorkerExecutorError};
use golem_test_framework::dsl::{CALL_TIMEOUT, SETTLE_TIMEOUT, TestDsl};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
use golem_worker_executor::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, corrupt_primary_oplog_entry,
    force_oplog_retained_start, remove_cached_status_and_result_index, remove_status_checkpoint,
    start_with_overrides, start_with_snapshot_policy, stored_primary_oplog_entries,
};
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

const EVERY_SECOND_INVOCATION: SnapshotPolicy = SnapshotPolicy::EveryNInvocation { count: 2 };
/// The calls of `increment` before the retained start moves.
const INCREMENTS: usize = 3;
/// The retained start of the agent without a snapshot.
const START_WITHOUT_SNAPSHOT: OplogIndex = OplogIndex::from_u64(3);
/// The retained start of the agent whose initialization is at or after it.
const START_BEFORE_INITIALIZATION: OplogIndex = OplogIndex::from_u64(2);
/// More invocations than the oplog after the start keeps.
const MORE_INVOCATIONS_THAN_KEPT: u64 = 100;
const PROMISE_REFUSAL: &str = "the promise storage refuses the promise";

/// A `JsonSnapshotCounter` agent that called `increment` [`INCREMENTS`] times.
struct CountedAgent {
    agent: ParsedAgentKey,
    agent_id: OwnedAgentId,
}

/// Starts the `JsonSnapshotCounter` agent `name` and calls `increment` on it [`INCREMENTS`]
/// times, one call after the other.
async fn counted_agent(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    name: &str,
) -> anyhow::Result<CountedAgent> {
    let agent = agent_key!("JsonSnapshotCounter", name);
    let agent_id = executor.start_agent(&component.id, agent.clone()).await?;
    futures::stream::iter(0..INCREMENTS)
        .then(|_| executor.invoke_and_await_agent(component, &agent, "increment", data_value!()))
        .try_for_each(|_| async { Ok(()) })
        .await?;
    Ok(CountedAgent { agent, agent_id })
}

fn entries_from(
    entries: &[PublicOplogEntryWithIndex],
    start: OplogIndex,
) -> Vec<PublicOplogEntryWithIndex> {
    entries
        .iter()
        .filter(|entry| entry.oplog_index >= start)
        .cloned()
        .collect()
}

/// Whether `text` names `retained_start` as the start of an expired oplog: the expired text of
/// the agent error, or the `retained_start` field of the gRPC error. A start with more digits,
/// such as 40 for 4, does not match.
fn names_expired_start(text: &str, retained_start: OplogIndex) -> bool {
    [
        format!("expired: it starts at index {retained_start}"),
        format!("retained_start: {}", retained_start.as_u64()),
    ]
    .iter()
    .any(|needle| {
        text.match_indices(needle.as_str())
            .any(|(at, _)| !text[at + needle.len()..].starts_with(|c: char| c.is_ascii_digit()))
    })
}

/// The invocations of `increment` that some entries start and finish.
#[derive(Debug, PartialEq)]
struct Increments {
    started: Vec<InvocationId>,
    finished: Vec<InvocationId>,
}

fn increments(entries: &[PublicOplogEntryWithIndex]) -> Increments {
    let started = entries
        .method_starts("increment")
        .into_iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
                invocation: PublicAgentInvocation::AgentMethodInvocation(method),
                ..
            }) => Some(method.invocation_id),
            _ => None,
        })
        .collect();
    let finished = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationFinished(finished)
                if finished.method_name.as_deref() == Some("increment") =>
            {
                Some(finished.invocation_id)
            }
            _ => None,
        })
        .collect();
    Increments { started, finished }
}

/// The index of the first durable call of the agent: the start of the bootstrap range of its
/// snapshots.
fn first_start(entries: &[PublicOplogEntryWithIndex]) -> anyhow::Result<OplogIndex> {
    entries
        .first_index_of(|entry| matches!(entry, PublicOplogEntry::Start(_)))
        .ok_or_else(|| anyhow::anyhow!("the agent made no durable call"))
}

/// An agent whose oplog starts at the bootstrap range of its snapshot recovers from the snapshot
/// after a real restart. The test removes the cached status and the invocation result index
/// before the restart, so the executor answers the status and the repeated call by idempotency
/// key from the oplog after the start. The agent answers pages from the start with their original
/// indexes, the `Create` entry alone, and search. The executor refuses a page before the start as
/// expired with the start. The repeated call by key runs nothing: each call of `increment` has one
/// start and one finish. The executor refuses a fork of the agent as expired. A revert of more
/// invocations than the oplog keeps stops at the start. A revert of the last invocation reads the
/// whole history, so the executor refuses it as expired. An agent whose oplog starts at index 1
/// reverts its last call in the same executor.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn an_agent_whose_oplog_starts_at_its_snapshot_recovers_and_answers_reads(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_counters,
        EVERY_SECOND_INVOCATION,
    )
    .await?;
    let counted = counted_agent(&executor, &component, "retained-start").await?;
    let snapshot = executor
        .wait_for_snapshot_after(&counted.agent_id, OplogIndex::NONE, SETTLE_TIMEOUT)
        .await?;
    let retained_start = first_start(
        &executor
            .get_oplog(&counted.agent_id, OplogIndex::INITIAL)
            .await?,
    )?;
    assert!(
        OplogIndex::INITIAL < retained_start && retained_start < snapshot,
        "start {retained_start}, snapshot {snapshot}"
    );
    let key = IdempotencyKey::fresh();
    let keyed = executor
        .invoke_and_await_agent_with_key(
            &component,
            &counted.agent,
            &key,
            "increment",
            data_value!(),
        )
        .await?
        .into_typed::<u32>()?;
    assert_eq!(keyed, 4);
    let history = executor
        .get_oplog(&counted.agent_id, OplogIndex::INITIAL)
        .await?;
    let before = executor.get_worker_metadata(&counted.agent_id).await?;
    // The release waits until the executor stopped, so it writes no cached status after the
    // removal below.
    executor.release().await?;

    force_oplog_retained_start(deps, &context, &counted.agent_id, retained_start).await?;
    let (status_keys, _) = remove_cached_status_and_result_index(
        deps,
        &context,
        &counted.agent_id,
        before.fingerprint,
    )
    .await?;
    assert!(
        status_keys > 0,
        "the cached status is removed before the restart"
    );
    let executor = start_with_snapshot_policy(deps, &context, EVERY_SECOND_INVOCATION).await?;

    the_status_and_the_keyed_call_come_from_the_retained_oplog(
        &executor,
        &component,
        &counted,
        &key,
        &before,
        retained_start,
    )
    .await?;
    let page = the_reads_answer_from_the_retained_start(
        &executor,
        &context,
        &counted,
        &history,
        retained_start,
    )
    .await?;
    let page_end = page
        .last()
        .map(|entry| entry.oplog_index)
        .unwrap_or(retained_start);
    the_changes_that_read_below_the_start_are_refused(
        &executor,
        &component,
        &counted,
        page_end,
        retained_start,
    )
    .await?;
    an_agent_whose_oplog_starts_at_index_1_reverts_its_last_call(&executor, &component).await
}

/// The status comes from the fold of the checkpoint and the oplog after the start, and the
/// repeated call by key answers from its stored result.
async fn the_status_and_the_keyed_call_come_from_the_retained_oplog(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    counted: &CountedAgent,
    key: &IdempotencyKey,
    before: &AgentMetadataDto,
    retained_start: OplogIndex,
) -> anyhow::Result<()> {
    let after = executor.get_worker_metadata(&counted.agent_id).await?;
    let repeated = executor
        .invoke_and_await_agent_with_key(component, &counted.agent, key, "increment", data_value!())
        .await?
        .into_typed::<u32>()?;
    let value = executor
        .invoke_and_await_agent(component, &counted.agent, "get", data_value!())
        .await?
        .into_typed::<u32>()?;

    // The status is folded from the oplog after the start: the last oplog index after the start
    // is a value that no default status gives.
    assert_eq!(after.status, AgentStatus::Idle);
    assert_eq!(after.last_oplog_index, before.last_oplog_index);
    assert!(after.last_oplog_index > retained_start);
    assert_eq!(
        after.total_linear_memory_size,
        before.total_linear_memory_size
    );
    assert!(after.total_linear_memory_size > 0);

    // The repeated call by key runs nothing.
    assert_eq!(
        repeated, 4,
        "the call by key answers from its stored result"
    );
    assert_eq!(value, 4, "the repeated call by key ran no second increment");
    Ok(())
}

/// Pages from the start keep their original indexes, the `Create` entry is served alone, a read
/// before the start is refused as expired with the start, and search reads from the start.
/// Returns the page from the start.
async fn the_reads_answer_from_the_retained_start(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    counted: &CountedAgent,
    history: &[PublicOplogEntryWithIndex],
    retained_start: OplogIndex,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    let page = executor
        .get_oplog(&counted.agent_id, retained_start)
        .await?;
    let create = executor
        .get_oplog_entry(
            &counted.agent_id.agent_id,
            context.default_environment_id,
            OplogIndex::INITIAL,
            None,
        )
        .await?;
    let expired_page = executor
        .get_oplog(&counted.agent_id, OplogIndex::INITIAL)
        .await
        .expect_err("a page before the start is refused");
    let expired_entry = executor
        .get_oplog_entry(
            &counted.agent_id.agent_id,
            context.default_environment_id,
            retained_start.previous(),
            None,
        )
        .await
        .expect_err("a single entry before the start is refused");
    let found = executor
        .search_oplog(&counted.agent_id, "increment")
        .await?;

    // The page from the start keeps the original entries, and the repeated call by key started
    // no invocation.
    let retained = entries_from(history, retained_start);
    assert_eq!(
        page.first().map(|entry| entry.oplog_index),
        Some(retained_start)
    );
    assert_eq!(
        page[..retained.len()],
        retained[..],
        "the entries keep their original indexes"
    );
    let page_increments = increments(&page);
    assert_eq!(
        page_increments,
        increments(&retained),
        "the repeated call by key started no invocation"
    );
    assert_eq!(
        page_increments.started, page_increments.finished,
        "each started increment finished once"
    );

    // The `Create` entry is served alone.
    assert_eq!(create, history[0], "the `Create` entry is served alone");

    // A read before the start is refused as expired with the start. The oplog reads of the DSL
    // give the gRPC failure only as text, so the check reads the start from that text.
    for expired in [expired_page, expired_entry] {
        let expired = format!("{expired:#}");
        assert!(
            expired.contains("OplogExpired") && names_expired_start(&expired, retained_start),
            "{expired}"
        );
    }

    // Search reads from the start.
    assert!(!found.is_empty());
    assert!(
        found
            .iter()
            .all(|entry| entry.oplog_index >= retained_start),
        "{found:?}"
    );
    Ok(page)
}

/// A fork and a revert of the last invocation read the history from index 1, so they are refused
/// as expired; a revert of more invocations than the oplog keeps stops at the start. The refused
/// revert changes nothing.
async fn the_changes_that_read_below_the_start_are_refused(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    counted: &CountedAgent,
    page_end: OplogIndex,
    retained_start: OplogIndex,
) -> anyhow::Result<()> {
    let refused_fork = executor
        .fork_worker(&counted.agent_id, page_end)
        .await
        .expect_err("a fork copies the history from index 1");
    let too_far = executor
        .revert(
            &counted.agent_id,
            RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
                number_of_invocations: MORE_INVOCATIONS_THAN_KEPT,
            }),
        )
        .await
        .expect_err("the revert walk stops at the start");
    let refused_revert = executor
        .revert(
            &counted.agent_id,
            RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
                number_of_invocations: 1,
            }),
        )
        .await
        .expect_err("the revert reads the whole history from index 1");
    let value = executor
        .invoke_and_await_agent(component, &counted.agent, "get", data_value!())
        .await?
        .into_typed::<u32>()?;

    // The fork is refused as expired at the start.
    assert!(
        matches!(
            refused_fork.downcast_ref::<WorkerExecutorError>(),
            Some(WorkerExecutorError::OplogFailed {
                failure: OplogFailure::Expired { retained_start: start },
                ..
            }) if *start == retained_start
        ),
        "{refused_fork:#}"
    );

    // The reverts stop at the start. The DSL gives the failure of the revert resolution only as
    // text, so the checks read the reason and the start from that text.
    let too_far = format!("{too_far:#}");
    assert!(
        too_far.contains(&format!(
            "Could not find {MORE_INVOCATIONS_THAN_KEPT} invocations to revert"
        )),
        "{too_far}"
    );
    let refused_revert = format!("{refused_revert:#}");
    assert!(
        names_expired_start(&refused_revert, retained_start),
        "{refused_revert}"
    );
    assert_eq!(value, 4, "the refused revert changed nothing");
    Ok(())
}

/// An agent whose oplog starts at index 1 reverts its last call in the same executor.
async fn an_agent_whose_oplog_starts_at_index_1_reverts_its_last_call(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
) -> anyhow::Result<()> {
    let control = agent_key!("FailingCounter", "retained-start-control");
    let control_id = executor.start_agent(&component.id, control.clone()).await?;
    executor
        .invoke_and_await_agent(component, &control, "add", data_value!(5u64))
        .await?;
    executor
        .invoke_and_await_agent(component, &control, "add", data_value!(7u64))
        .await?;

    executor
        .revert(
            &control_id,
            RevertWorkerTarget::RevertLastInvocations(RevertLastInvocations {
                number_of_invocations: 1,
            }),
        )
        .await?;

    let reverted = executor.get_oplog(&control_id, OplogIndex::INITIAL).await?;
    assert!(
        matches!(
            reverted.last().map(|entry| &entry.entry),
            Some(PublicOplogEntry::Revert(_))
        ),
        "{:?}",
        reverted.last()
    );
    let total = executor
        .invoke_and_await_agent(component, &control, "get", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(total, 5, "the revert removed the last `add`");
    Ok(())
}

/// The retry count and the last error of an agent whose oplog starts after index 1 come from the
/// entries after the start. The agent recovers from its snapshot after a real restart. The storage
/// refuses the promise of three calls of `create_promise`. The retry policy allows three attempts,
/// so the executor retries the call twice and then gives up: the oplog has three `Error` entries
/// after the start, the retry count is 2 and the last error names the refused promise, not the
/// expired error. Another real restart gives the same answers.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn the_retry_count_and_the_last_error_read_from_the_retained_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_counters,
        EVERY_SECOND_INVOCATION,
    )
    .await?;
    let counted = counted_agent(&executor, &component, "retained-start-retry").await?;
    let snapshot = executor
        .wait_for_snapshot_after(&counted.agent_id, OplogIndex::NONE, SETTLE_TIMEOUT)
        .await?;
    let retained_start = first_start(
        &executor
            .get_oplog(&counted.agent_id, OplogIndex::INITIAL)
            .await?,
    )?;
    assert!(
        OplogIndex::INITIAL < retained_start && retained_start < snapshot,
        "start {retained_start}, snapshot {snapshot}"
    );
    // The release waits until the executor stopped, so it writes nothing after the storage edit
    // below.
    executor.release().await?;

    force_oplog_retained_start(deps, &context, &counted.agent_id, retained_start).await?;
    let faults = KeyValueStorageFaults::default();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                config.oplog.default_snapshotting = EVERY_SECOND_INVOCATION;
                // Each failure falls back to a trap, which the retry policy counts.
                config.max_in_function_retry_delay = Duration::ZERO;
                config.retry = RetryConfig {
                    max_attempts: 3,
                    min_delay: Duration::from_millis(10),
                    max_delay: Duration::from_millis(10),
                    multiplier: 1.0,
                    max_jitter_factor: None,
                };
            })),
            wrap_key_value_storage: Some(Arc::new({
                let faults = faults.clone();
                move |storage| Arc::new(FaultInjectingKeyValueStorage::new(storage, faults.clone()))
            })),
            ..Default::default()
        },
    )
    .await?;
    faults.fail("create", 3, KeyValueStorageError::other(PROMISE_REFUSAL));

    let failure = executor
        .invoke_and_await_agent(&component, &counted.agent, "create_promise", data_value!())
        .await
        .expect_err("the executor gives up after three attempts");
    executor
        .wait_for_status(&counted.agent_id, AgentStatus::Failed, CALL_TIMEOUT)
        .await?;

    // The invocation fails with the fault that the test injected into the promise storage.
    let failure = format!("{failure:#}");
    assert!(failure.contains(PROMISE_REFUSAL), "{failure}");

    // The retry count and the last error come from the entries after the start.
    let errors = executor
        .get_oplog(&counted.agent_id, retained_start)
        .await?
        .count_of(|entry| matches!(entry, PublicOplogEntry::Error(_)));
    assert_eq!(errors, 3, "an error for each attempt");
    let check = |metadata: AgentMetadataDto| {
        assert_eq!(metadata.status, AgentStatus::Failed);
        assert_eq!(
            metadata.retry_count, 2,
            "the executor retried the call twice"
        );
        let last_error = metadata.last_error.unwrap_or_default();
        assert!(
            last_error.contains(PROMISE_REFUSAL)
                && !names_expired_start(&last_error, retained_start),
            "{last_error}"
        );
    };
    check(executor.get_worker_metadata(&counted.agent_id).await?);
    drop(executor);

    // Another real restart, without the faults, gives the same answers.
    let executor = start_with_snapshot_policy(deps, &context, EVERY_SECOND_INVOCATION).await?;
    check(executor.get_worker_metadata(&counted.agent_id).await?);
    Ok(())
}

/// Runs an agent with `policy`, moves the retained start of its oplog to the index that
/// `retained_start` picks from its history, and restarts the executor. The recovery has no usable
/// restore source, so it fails with the expired error that names the start. The oplog is kept:
/// every retained entry is unchanged, and the only new entries are the pending call that started
/// the recovery and the errors that recovery records. The error history of the agent reads from
/// the start and reports the failure.
async fn a_recovery_without_a_usable_restore_source_keeps_the_oplog(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_counters: &PrecompiledComponent,
    policy: SnapshotPolicy,
    name: &str,
    retained_start: impl FnOnce(&[PublicOplogEntryWithIndex]) -> anyhow::Result<OplogIndex>,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_counters,
        policy.clone(),
    )
    .await?;
    let counted = counted_agent(&executor, &component, name).await?;
    if !matches!(policy, SnapshotPolicy::Disabled) {
        executor
            .wait_for_snapshot_after(&counted.agent_id, OplogIndex::NONE, SETTLE_TIMEOUT)
            .await?;
    }
    let history = executor
        .get_oplog(&counted.agent_id, OplogIndex::INITIAL)
        .await?;
    drop(executor);

    let retained_start = retained_start(&history)?;
    let stored_below_start = || {
        stored_primary_oplog_entries(
            deps,
            &context,
            &counted.agent_id,
            OplogIndex::INITIAL,
            retained_start.previous(),
        )
    };
    let below_start = stored_below_start().await?;
    assert_eq!(
        below_start
            .iter()
            .map(|(index, _)| *index)
            .collect::<Vec<_>>(),
        history
            .iter()
            .map(|entry| entry.oplog_index)
            .take_while(|index| *index < retained_start)
            .collect::<Vec<_>>()
    );
    force_oplog_retained_start(deps, &context, &counted.agent_id, retained_start).await?;
    let executor = start_with_snapshot_policy(deps, &context, policy).await?;

    let failure = executor
        .invoke_and_await_agent(&component, &counted.agent, "get", data_value!())
        .await
        .expect_err("the recovery has no usable restore source");
    let create = executor
        .get_oplog_entry(
            &counted.agent_id.agent_id,
            context.default_environment_id,
            OplogIndex::INITIAL,
            None,
        )
        .await?;
    let kept = executor
        .get_oplog(&counted.agent_id, retained_start)
        .await?;
    let metadata = executor.get_worker_metadata(&counted.agent_id).await?;
    drop(executor);
    let stored_after = stored_below_start().await?;

    // The recovery fails as expired at the start. The recovery folds the expired error into the
    // text of an agent error, so the check reads the start from that text.
    let failure = format!("{failure:#}");
    assert!(names_expired_start(&failure, retained_start), "{failure}");

    // The oplog is kept: the `Create` entry, every retained entry, and only the pending call and
    // the errors of the recovery after them.
    assert_eq!(create, history[0], "the `Create` entry is kept");
    let retained = entries_from(&history, retained_start);
    assert_eq!(kept[..retained.len()], retained[..]);
    assert!(
        kept[retained.len()..].iter().all(|entry| matches!(
            entry.entry,
            PublicOplogEntry::Error(_) | PublicOplogEntry::PendingAgentInvocation(_)
        )),
        "{:?}",
        &kept[retained.len()..]
    );
    assert_eq!(
        stored_after, below_start,
        "the stored entries below the start are kept"
    );

    // The error history reads from the start and reports the failure.
    assert_eq!(metadata.status, AgentStatus::Failed);
    let last_error = metadata.last_error.unwrap_or_default();
    assert!(
        names_expired_start(&last_error, retained_start),
        "{last_error}"
    );
    Ok(())
}

/// No snapshot is at or after the retained start.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_recovery_without_a_snapshot_fails_and_keeps_the_oplog(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    a_recovery_without_a_usable_restore_source_keeps_the_oplog(
        last_unique_id,
        deps,
        agent_counters,
        SnapshotPolicy::Disabled,
        "no-snapshot",
        |_| Ok(START_WITHOUT_SNAPSHOT),
    )
    .await
}

/// A snapshot is after the retained start, but the start is inside its bootstrap range, so the
/// snapshot is not usable.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_recovery_with_an_unusable_snapshot_fails_and_keeps_the_oplog(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    a_recovery_without_a_usable_restore_source_keeps_the_oplog(
        last_unique_id,
        deps,
        agent_counters,
        EVERY_SECOND_INVOCATION,
        "unusable-snapshot",
        |history| {
            let retained_start = first_start(history)?.next();
            anyhow::ensure!(
                history
                    .snapshot_indexes()
                    .into_iter()
                    .any(|snapshot| snapshot > retained_start),
                "no snapshot after the start {retained_start}"
            );
            Ok(retained_start)
        },
    )
    .await
}

/// The indexes of the entries that start an initialization of the agent.
fn initializations(entries: &[PublicOplogEntryWithIndex]) -> Vec<OplogIndex> {
    entries
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(AgentInvocationStartedParams {
                    invocation: PublicAgentInvocation::AgentInitialization(_),
                    ..
                })
            )
        })
        .map(|entry| entry.oplog_index)
        .collect()
}

/// A create of an existing agent after a real restart waits until the agent is initialized. The
/// initialization of the agent is at or after the retained start of 2, so the executor finds it
/// in the retained oplog. The create succeeds without a second initialization, and the agent
/// keeps its state. The agent recovers from a snapshot after the start, because a recovery with a
/// start above 1 and no usable snapshot fails as expired.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_create_after_the_retained_start_finds_the_initialization(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_counters,
        EVERY_SECOND_INVOCATION,
    )
    .await?;
    let counted = counted_agent(&executor, &component, "initialized-after-the-start").await?;
    let snapshot = executor
        .wait_for_snapshot_after(&counted.agent_id, OplogIndex::NONE, SETTLE_TIMEOUT)
        .await?;
    let history = executor
        .get_oplog(&counted.agent_id, OplogIndex::INITIAL)
        .await?;
    let initialized = initializations(&history);
    let retained_start = START_BEFORE_INITIALIZATION;
    assert_eq!(initialized.len(), 1, "{initialized:?}");
    assert!(initialized[0] >= retained_start, "{initialized:?}");
    // The start is at or before the bootstrap range of the snapshot, so the snapshot is usable.
    assert!(
        retained_start <= first_start(&history)? && retained_start < snapshot,
        "start {retained_start}, snapshot {snapshot}"
    );
    // The release waits until the executor stopped, so it writes nothing after the storage edit
    // below.
    executor.release().await?;
    force_oplog_retained_start(deps, &context, &counted.agent_id, retained_start).await?;
    let executor = start_with_snapshot_policy(deps, &context, EVERY_SECOND_INVOCATION).await?;

    let created = executor
        .start_agent(&component.id, counted.agent.clone())
        .await?;
    let value = executor
        .invoke_and_await_agent(&component, &counted.agent, "get", data_value!())
        .await?
        .into_typed::<u32>()?;
    let initialized_after = initializations(
        &executor
            .get_oplog(&counted.agent_id, retained_start)
            .await?,
    );

    assert_eq!(
        created, counted.agent_id,
        "the create of the existing agent waits for its initialization"
    );
    assert_eq!(value, 3, "the agent keeps its state");
    assert_eq!(
        initialized_after, initialized,
        "the create initializes the agent once"
    );
    Ok(())
}

/// A read of one entry without a component revision answers when the executor has neither the
/// cached status nor the status checkpoint of the agent, and the retained start is after index 1.
/// No status recompute reads below the start: the read of the `Create` entry and the read of each
/// retained entry give the entry that a page of the oplog gave before the start moved.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_single_entry_read_answers_without_a_cached_status_from_the_retained_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_counters,
        SnapshotPolicy::Disabled,
    )
    .await?;
    let counted = counted_agent(&executor, &component, "single-entry-without-status").await?;
    let history = executor
        .get_oplog(&counted.agent_id, OplogIndex::INITIAL)
        .await?;
    let before = executor.get_worker_metadata(&counted.agent_id).await?;
    // The release waits until the executor stopped, so it writes no status after the removal
    // below.
    executor.release().await?;
    force_oplog_retained_start(deps, &context, &counted.agent_id, START_WITHOUT_SNAPSHOT).await?;
    let (status_keys, _) = remove_cached_status_and_result_index(
        deps,
        &context,
        &counted.agent_id,
        before.fingerprint,
    )
    .await?;
    remove_status_checkpoint(deps, &context, &counted.agent_id, before.fingerprint).await?;
    assert!(
        status_keys > 0,
        "the cached status is removed before the restart"
    );
    let executor = start_with_snapshot_policy(deps, &context, SnapshotPolicy::Disabled).await?;

    let mut expected = vec![history[0].clone()];
    expected.extend(entries_from(&history, START_WITHOUT_SNAPSHOT));
    let mut read = Vec::new();
    for entry in &expected {
        read.push(
            executor
                .get_oplog_entry(
                    &counted.agent_id.agent_id,
                    context.default_environment_id,
                    entry.oplog_index,
                    None,
                )
                .await?,
        );
    }

    assert_eq!(read, expected);
    Ok(())
}

/// A read of one entry past the end of the oplog, without a component revision, fails as an
/// invalid index before it reads any other entry. The entry at index 2 does not decode, so a read
/// of the entries before the requested index would fail as unreadable instead. The check runs with
/// a cached status that does not cover the entries before the requested index, and with no cached
/// status and no status checkpoint.
#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn a_single_entry_read_past_the_end_fails_before_it_reads_the_oplog(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_snapshot_policy(
        deps,
        last_unique_id,
        agent_counters,
        SnapshotPolicy::Disabled,
    )
    .await?;
    let counted = counted_agent(&executor, &component, "single-entry-past-the-end").await?;
    let before = executor.get_worker_metadata(&counted.agent_id).await?;
    let past_the_end = before.last_oplog_index.next().next();
    executor.release().await?;
    corrupt_primary_oplog_entry(deps, &context, &counted.agent_id, OplogIndex::from_u64(2)).await?;

    let read_past_the_end = async || {
        let executor = start_with_snapshot_policy(deps, &context, SnapshotPolicy::Disabled).await?;
        let error = executor
            .get_oplog_entry(
                &counted.agent_id.agent_id,
                context.default_environment_id,
                past_the_end,
                None,
            )
            .await
            .expect_err("no entry is past the end of the oplog");
        executor.release().await?;
        anyhow::Ok(format!("{error:#}"))
    };
    let with_cached_status = read_past_the_end().await?;
    remove_cached_status_and_result_index(deps, &context, &counted.agent_id, before.fingerprint)
        .await?;
    remove_status_checkpoint(deps, &context, &counted.agent_id, before.fingerprint).await?;
    let without_cached_status = read_past_the_end().await?;

    let invalid_index = format!("has no oplog entry at index {past_the_end}");
    assert!(
        with_cached_status.contains(&invalid_index),
        "{with_cached_status}"
    );
    assert!(
        without_cached_status.contains(&invalid_index),
        "{without_cached_status}"
    );
    Ok(())
}

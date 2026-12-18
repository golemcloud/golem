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

//! Read-only method tests — issue #3393.
//!
//! Exercises the `ReadonlyAgent` / `ReadonlyCaller` agents in the shared
//! `agent_sdk_rust` test component. Covers caching, side-effect traps and
//! oplog effects of `#[read_only]` methods, both over the executor API and
//! over RPC.

use crate::Tracing;
use crate::background_work::start_flaky_http_server;
use golem_common::model::account::AccountId;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::caller::Caller;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{IdempotencyKey, InvocationId, OwnedAgentId, PromiseId};
use golem_common::schema::validation::value::validate_value;
use golem_common::schema::{SchemaValue, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::model::auth::AuthCtx;
use golem_test_framework::dsl::{
    CALL_TIMEOUT, GATE_TIMEOUT, SETTLE_TIMEOUT, TestDsl, count_agent_invocation_pair_since,
    original_native_method_input, poll_until, within,
};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::worker::EvictionClass;
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, callers, start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

const AGENT_TYPE: &str = "ReadonlyAgent";
const CALLER_TYPE: &str = "ReadonlyCaller";

/// How often the waits of this file read the oplog again.
const OPLOG_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long [`wait_for_cache_hit`] repeats a read until the read-only cache serves it.
const CACHE_HIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Longer than the 2 s TTL of `read_only_with_ttl`.
const TTL_EXPIRY_WAIT: Duration = Duration::from_millis(2500);
/// How long a worker gets to reach an eviction class or to be unloaded, and how often the test
/// checks it.
const EVICTION_TIMEOUT: Duration = Duration::from_secs(5);
const EVICTION_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// How long the first `slow_read` gets to become the coalescing owner, and how often the test
/// checks it.
const COALESCING_OWNER_TIMEOUT: Duration = Duration::from_secs(5);
const COALESCING_OWNER_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// How often the test reads again until the reads see the background work's change.
const BACKGROUND_CHANGE_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How long `slow_then_read` may take when the target's cache serves its embedded read.
const CACHED_RPC_READ_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the test reads the target's oplog until a triggered invocation finished.
const INVOCATION_FINISHED_POLL_INTERVAL: Duration = Duration::from_millis(25);

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// True if the error chain mentions a `ReadOnlyViolation` for the given
/// agent-method name. We match on the rendered string because the executor
/// API surfaces the typed error through `Debug` on `WorkerExecutorError`.
fn is_read_only_violation(err: &anyhow::Error, method: &str) -> bool {
    let s = format!("{err:?}");
    s.contains("ReadOnlyViolation") && s.contains(method)
}

/// The `AgentInvocationStarted` and `AgentInvocationFinished` entries of an oplog after a
/// baseline index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InvocationCount {
    started: usize,
    finished: usize,
}

impl InvocationCount {
    fn since(entries: &[PublicOplogEntryWithIndex], before: OplogIndex) -> Self {
        let (started, finished) = count_agent_invocation_pair_since(entries, before);
        Self { started, finished }
    }
}

/// Runs `call` and counts the `AgentInvocationStarted` and `AgentInvocationFinished` entries
/// that the worker's oplog gained after its last index before the call.
async fn starts_during<E: TestDsl + Sync, T>(
    executor: &E,
    worker_id: &OwnedAgentId,
    call: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<(T, InvocationCount)> {
    let before = executor.oplog_max_index(worker_id).await?;
    let value = call.await?;
    let entries = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    Ok((value, InvocationCount::since(&entries, before)))
}

/// Repeats `invoke` until one call adds no `AgentInvocationStarted` entry to the oplog of
/// `worker_id`, i.e. until the read-only cache serves it.
async fn wait_for_cache_hit<E, T, F, Fut>(
    executor: &E,
    worker_id: &OwnedAgentId,
    mut invoke: F,
) -> anyhow::Result<()>
where
    E: TestDsl + Sync,
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    poll_until(
        CACHE_HIT_TIMEOUT,
        OPLOG_POLL_INTERVAL,
        format!("a read-only cache hit on {worker_id}"),
        || {
            let call = invoke();
            async move {
                let (_, count) = starts_during(executor, worker_id, call).await?;
                Ok(if count.started == 0 {
                    Ok(())
                } else {
                    Err(format!(
                        "the last call still recorded a new AgentInvocationStarted: {count:?}"
                    ))
                })
            }
        },
    )
    .await
}

/// Wait until the worker's oplog has a matching number of
/// `AgentInvocationStarted` and `AgentInvocationFinished` entries.
///
/// `start_agent` returns once the agent constructor has been enqueued, but the
/// `AgentInvocationStarted/Finished` pair for the initialization invocation
/// may still be in the process of being persisted to the oplog. Subsequent
/// `oplog_max_index()` snapshots can therefore land *between* the Started and
/// Finished entries of initialization, which leads to spurious off-by-one
/// errors in tests that count Started/Finished pairs after a baseline. Call
/// this helper before snapshotting to make those tests deterministic.
async fn wait_oplog_settled<E: TestDsl + Sync>(
    executor: &E,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    poll_until(
        GATE_TIMEOUT,
        OPLOG_POLL_INTERVAL,
        "at least one matched Started/Finished pair from initialization",
        || async {
            let entries = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
            let count = InvocationCount::since(&entries, OplogIndex::INITIAL);
            Ok(if count.started >= 1 && count.started == count.finished {
                Ok(())
            } else {
                Err(format!("{count:?}"))
            })
        },
    )
    .await
}

/// Waits until the oplog of `worker_id` holds exactly one `AgentInvocationStarted` and no
/// `AgentInvocationFinished` after `before`: one invocation is running.
async fn wait_until_one_runs<E: TestDsl + Sync>(
    executor: &E,
    worker_id: &OwnedAgentId,
    before: OplogIndex,
    timeout: Duration,
    interval: Duration,
    what: &str,
) -> anyhow::Result<()> {
    poll_until(timeout, interval, what, || async {
        let entries = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
        let count = InvocationCount::since(&entries, before);
        Ok(if count.started == 1 && count.finished == 0 {
            Ok(())
        } else {
            Err(format!("{count:?}"))
        })
    })
    .await
}

/// Types of the oplog entries after `since`, in oplog order, without
/// `GrowMemory` entries.
///
/// The worker persists `GrowMemory` hints asynchronously and merges them, so
/// their number and their position relative to a baseline depend on
/// scheduling.
fn entry_types_since(
    entries: &[PublicOplogEntryWithIndex],
    since: OplogIndex,
) -> Vec<&'static str> {
    entries
        .iter()
        .filter(|entry| entry.oplog_index > since)
        .filter(|entry| !matches!(&entry.entry, PublicOplogEntry::GrowMemory(_)))
        .map(|entry| entry.entry.entry_type())
        .collect()
}

// ---------------------------------------------------------------------------
// T1 — read-only on a fresh agent returns the correct value
// ---------------------------------------------------------------------------

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t1_read_only_returns_value_on_fresh_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t1-{unique_id}"));
    let _worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
        .await?
        .into_typed::<u64>()?;

    assert_eq!(result, 0);

    Ok(())
}

// ---------------------------------------------------------------------------
// T2 — back-to-back read-only calls: second one is a cache hit
// ---------------------------------------------------------------------------

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t2_read_only_caches_until_write(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t2-{unique_id}"));
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // First read: cache miss, fills cache via the detached observer.
    let first = executor
        .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(first, 0);

    // Give the observer task a moment to populate the cache; the observer
    // runs in a detached `tokio::spawn` after invocation completion.
    wait_for_cache_hit(&executor, &worker_id, || {
        executor.invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
    })
    .await?;

    Ok(())
}

// ---------------------------------------------------------------------------
// T3 — write between reads invalidates the cache
// ---------------------------------------------------------------------------

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t3_read_only_invalidates_after_write(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t3-{unique_id}"));
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Warm the read-only cache.
    let _ = executor
        .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
        .await?;
    wait_for_cache_hit(&executor, &worker_id, || {
        executor.invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
    })
    .await?;

    // Mutating call — bumps the read-only cache epoch.
    let after_increment = executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(after_increment, 1);

    // Read again; the post-write read must miss the cache and produce exactly
    // one Started/Finished pair on the oplog.
    let (result, count) = starts_during(&executor, &worker_id, async {
        executor
            .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
            .await?
            .into_typed::<u64>()
    })
    .await?;
    assert_eq!(result, 1);
    assert_eq!(count.started, 1, "expected exactly one new Started entry");
    assert_eq!(count.finished, 1, "expected exactly one new Finished entry");

    Ok(())
}

// ---------------------------------------------------------------------------
// T4 — read-only bypasses queue during slow_increment (HEADLINE)
// ---------------------------------------------------------------------------

/// Headline test from issue #3393: a slow non-readonly call holds the queue
/// while a read-only call returns immediately from cache.
///
/// The read-only cache epoch is bumped on *successful completion* of a
/// mutating invocation rather than on enqueue (see
/// [`DurableWorkerCtx::on_agent_invocation_success`] in
/// `golem-worker-executor/src/durable_host/mod.rs`), so a previously-warmed
/// cache entry stays serviceable while a slow `slow_increment(2000)` is
/// queued/running. Foreground `get_count` is then served from the cache without
/// recording another invocation in the worker's oplog.
#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t4_read_only_bypasses_queue_during_slow_write(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t4-{unique_id}"));
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Warm the read-only cache so a later cache lookup would hit if the
    // mutating enqueue did not invalidate it.
    let _ = executor
        .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
        .await?;
    wait_for_cache_hit(&executor, &worker_id, || {
        executor.invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
    })
    .await?;

    let before_mutation = executor.oplog_max_index(&worker_id).await?;

    // Background slow mutation.
    let mutator = executor.spawn_invoke_and_await(
        &component,
        &agent_id,
        "slow_increment",
        data_value!(2000u64),
    );

    wait_until_one_runs(
        &executor,
        &worker_id,
        before_mutation,
        GATE_TIMEOUT,
        OPLOG_POLL_INTERVAL,
        "slow_increment to start",
    )
    .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(result, 0, "must return pre-write value");

    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let count = InvocationCount::since(&entries, before_mutation);
    assert_eq!(
        count.started, 1,
        "the read-only call must be served from cache without entering the invocation queue"
    );

    let _ = mutator.await;

    Ok(())
}

// ---------------------------------------------------------------------------
// T4 on an agent that is not serial — a miss runs alongside writers
// ---------------------------------------------------------------------------

const SHARED_TALLY_TYPE: &str = "SharedTally";

/// The `read_total` invocations the agent started: the misses of the read-only cache.
async fn read_total_misses<E: TestDsl + Sync>(
    executor: &E,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<usize> {
    read_only_misses(executor, worker_id, "read_total").await
}

/// The invocations of the read-only `method` that the agent started: the misses of the
/// read-only cache.
async fn read_only_misses<E: TestDsl + Sync>(
    executor: &E,
    worker_id: &OwnedAgentId,
    method: &str,
) -> anyhow::Result<usize> {
    let entries = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    Ok(entries.method_starts(method).len())
}

/// Waits until every invocation that started has settled, so nothing runs alongside the next
/// one. Every `SharedTally` method these tests call records its result at the export's return.
async fn wait_until_settled<E: TestDsl + Sync>(
    executor: &E,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    poll_until(
        GATE_TIMEOUT,
        OPLOG_POLL_INTERVAL,
        "the agent to settle",
        || async {
            let entries = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
            let started = entries
                .count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_)));
            let settled = entries
                .count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationSettled(_)));
            Ok(if started == settled {
                Ok(())
            } else {
                Err(format!("{started} started, {settled} settled"))
            })
        },
    )
    .await
}

async fn read_total<E: TestDsl + Sync>(
    executor: &E,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
) -> anyhow::Result<u64> {
    within(
        GATE_TIMEOUT,
        "read_total to return",
        executor.invoke_and_await_agent(component, agent_id, "read_total", data_value!()),
    )
    .await??
    .into_typed::<u64>()
}

/// On an agent that is not serial, a read-only miss runs while a slow writer is in flight: it
/// returns at once, and its result is not cached, because the writer's changes reach the epoch
/// only when it records its result. The next read is another miss.
#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t4_read_only_miss_alongside_a_slow_writer_returns_at_once_and_is_not_cached(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let agent_id = agent_key!(SHARED_TALLY_TYPE, context.redis_prefix());
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let release = executor
        .invoke_and_await_agent(&component, &agent_id, "create_release", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    wait_until_settled(&executor, &worker_id).await?;

    let writer = executor.spawn_invoke_and_await(
        &component,
        &agent_id,
        "add_when_released",
        data_value!(Some(release.clone()), 5u64),
    );
    poll_until(
        GATE_TIMEOUT,
        OPLOG_POLL_INTERVAL,
        "add_when_released to start",
        || async {
            let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            Ok(if entries.method_starts("add_when_released").is_empty() {
                Err("no AgentInvocationStarted of add_when_released".to_string())
            } else {
                Ok(())
            })
        },
    )
    .await?;

    assert_eq!(read_total(&executor, &component, &agent_id).await?, 0);
    assert_eq!(read_total(&executor, &component, &agent_id).await?, 0);
    assert_eq!(
        read_total_misses(&executor, &worker_id).await?,
        2,
        "a miss that ran alongside the writer must not be cached"
    );
    assert!(
        !writer.is_finished(),
        "the writer still waits for its release"
    );

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    assert_eq!(writer.await??.into_typed::<u64>()?, 5);
    wait_until_settled(&executor, &worker_id).await?;
    assert_eq!(read_total(&executor, &component, &agent_id).await?, 5);

    Ok(())
}

/// On an agent that is not serial, a read-only miss that runs with nothing alongside is cached:
/// the next read is served from the cache.
#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t4_read_only_miss_without_overlap_is_cached(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let agent_id = agent_key!(SHARED_TALLY_TYPE, context.redis_prefix());
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    wait_until_settled(&executor, &worker_id).await?;

    assert_eq!(read_total(&executor, &component, &agent_id).await?, 0);
    wait_until_settled(&executor, &worker_id).await?;
    assert_eq!(read_total(&executor, &component, &agent_id).await?, 0);
    assert_eq!(
        read_total_misses(&executor, &worker_id).await?,
        1,
        "the second read must be served from the cache"
    );

    Ok(())
}

/// On an agent that is not serial, a read-only miss that runs while the background work of an
/// earlier writer is alive is not cached: the background work changes the state after the
/// writer bumped the epoch, and nothing bumps it again. The reads after the background work
/// ended see its change.
#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t4_read_only_miss_during_background_work_is_not_cached(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let agent_id = agent_key!(SHARED_TALLY_TYPE, context.redis_prefix());
    executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let release = executor
        .invoke_and_await_agent(&component, &agent_id, "create_release", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let returned = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "add_in_background",
            data_value!(release.clone(), 5u64),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(returned, "returned");

    assert_eq!(read_total(&executor, &component, &agent_id).await?, 0);

    executor
        .complete_promise(&component.environment_id, &release, vec![1])
        .await?;
    // A cached first read would answer 0 from here on.
    poll_until(
        CALL_TIMEOUT,
        BACKGROUND_CHANGE_POLL_INTERVAL,
        "the reads to see the background work's change",
        || async {
            let total = read_total(&executor, &component, &agent_id).await?;
            Ok(if total == 5 {
                Ok(())
            } else {
                Err(format!("read_total returned {total}"))
            })
        },
    )
    .await?;

    Ok(())
}

/// On a serial agent, a task that an earlier invocation left waiting on in-guest state is not
/// background work (D8): the agent is idle, and a read-only miss after it is cached. Until
/// `wake_waiters` runs, nothing can change what the read returns.
#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t4_read_only_miss_beside_a_parked_task_of_a_serial_agent_is_cached(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let agent_id = agent_key!("BackgroundWork", context.redis_prefix());
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let returned = executor
        .invoke_and_await_agent(&component, &agent_id, "leave_waiter", data_value!())
        .await?
        .into_typed::<String>()?;
    assert_eq!(returned, "returned");
    wait_until_settled(&executor, &worker_id).await?;

    for _ in 0..3 {
        let completions = executor
            .invoke_and_await_agent(&component, &agent_id, "read_completions", data_value!())
            .await?
            .into_typed::<u64>()?;
        assert_eq!(completions, 0);
        wait_until_settled(&executor, &worker_id).await?;
    }
    assert_eq!(
        read_only_misses(&executor, &worker_id, "read_completions").await?,
        1,
        "the reads after the first one must be served from the cache"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// T5 — read-only cache survives wasmtime instance eviction
// ---------------------------------------------------------------------------

/// Issue #3393 §10 "Bypassing agent loading on cache hit":
///
/// > The cache lives on `Worker`, which exists independently of whether the
/// > wasmtime instance is loaded. If the agent is currently evicted but a
/// > `Worker` shell remains with a populated cache, a read-only call
/// > returning a cache hit must **not** trigger instance loading.
///
/// Instead of using a test-only forced-eviction hook, we drive the
/// **production memory-pressure eviction path**: the executor is started with
/// a tight worker-memory budget so that loading a second worker forces the
/// first one to be unloaded by `ActiveAgents::try_free_up_memory`. The
/// `Worker` shell (and its read-only cache) stays alive in `ActiveAgents`.
/// Then we issue another `get_count` on the evicted worker and assert:
///   1. it returns the cached value without recording a new
///      `AgentInvocationStarted/Finished` pair on the oplog (cache hit), and
///   2. the wasmtime instance is **not** reloaded — `worker_is_loaded(R)`
///      remains `false`.
#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t5_read_only_bypasses_agent_loading(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // Tight memory budget: enough for one agent_sdk_rust worker, not two.
    //
    // Under the measured-headroom admission gate, the first resident worker of a
    // component reserves *two* things against the budget: its own linear-memory
    // requirement (`Worker::memory_requirement()`, ~`r_req`) and its component's
    // shared compiled-module charge (`component_size_coefficient * component_size`,
    // paid once per resident component). R and Q here are the *same* component, so
    // the module charge is paid once and Q adds only another `r_req`. The eviction
    // regime is therefore `module + r_req <= budget < module + 2*r_req`: R loads
    // standalone, but loading Q would exceed the budget and must evict R.
    //
    // - `worker_memory_ratio = 1.0` makes the usable worker pool == the budget so
    //   the math is easy to reason about.
    // - `component_size_coefficient` is pinned so the assertions below can recompute
    //   the module charge deterministically from `component_size`.
    // - The budget is derived from the current fixture: an executor without a memory
    //   limit loads and warms one worker the same way, and the budget is the middle of
    //   the window, `module + 1.5 * r_req`. The assertions below check that the
    //   constrained worker still falls inside it.
    const COMPONENT_SIZE_COEFFICIENT: f64 = 2.0;
    let system_memory = {
        let ExecutorTest {
            context: calibration_context,
            executor,
            component,
        } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
        let agent_id = agent_key!(
            AGENT_TYPE,
            format!("t5-calibration-{}", calibration_context.redis_prefix())
        );
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        let _ = executor
            .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
            .await?;
        let owned = OwnedAgentId::new(
            calibration_context.default_environment_id,
            &worker_id.agent_id,
        );
        let r_req = executor.worker_memory_requirement(&owned).await?;
        let module_charge = (COMPONENT_SIZE_COEFFICIENT * component.component_size as f64) as u64;
        anyhow::ensure!(r_req > 0, "calibration worker reports no linear memory");
        let system_memory = module_charge + r_req + r_req / 2;
        tracing::info!(
            module_charge,
            r_req,
            system_memory,
            "Calibrated the read-only eviction memory budget"
        );
        system_memory
    };
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(move |config| {
            config.memory.system_memory_override = Some(system_memory);
            config.memory.worker_memory_ratio = 1.0;
            config.memory.component_size_coefficient = COMPONENT_SIZE_COEFFICIENT;
            // Tight `acquire_retry_delay` so Q's permit-wait doesn't hang the
            // test if memory pressure eviction takes a moment to settle.
            config.memory.acquire_retry_delay = Duration::from_millis(25);
        })),
        ..Default::default()
    };
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_overrides(deps, last_unique_id, agent_sdk_rust, overrides).await?;

    // R: the worker whose read-only cache we want to keep alive across eviction.
    let unique_id = context.redis_prefix();
    let r_agent_id = agent_key!(AGENT_TYPE, format!("t5-r-{unique_id}"));
    let r_worker_id = within(
        GATE_TIMEOUT,
        "the first worker to load: the calibrated budget must cover the component's module \
         charge and startup linear memory",
        executor.start_agent(&component.id, r_agent_id.clone()),
    )
    .await??;
    let r_owned = OwnedAgentId::new(context.default_environment_id, &r_worker_id.agent_id);

    // Warm R's read-only cache: cache miss + populate via the detached observer.
    let _ = executor
        .invoke_and_await_agent(&component, &r_agent_id, "get_count", data_value!())
        .await?;
    wait_for_cache_hit(&executor, &r_worker_id, || {
        executor.invoke_and_await_agent(&component, &r_agent_id, "get_count", data_value!())
    })
    .await?;

    // Sanity-check the memory budget. The test only makes sense in the regime
    // `module + r_req <= budget < module + 2*r_req`, which forces Q's load to
    // evict R but lets R load standalone. `module` is the shared compiled-module
    // charge the gate reserves for the first resident worker of the component;
    // R and Q share it, so the second worker only adds another `r_req`.
    let r_req = executor.worker_memory_requirement(&r_owned).await?;
    let module_charge = (COMPONENT_SIZE_COEFFICIENT * component.component_size as f64) as u64;
    let one_worker = module_charge + r_req;
    let two_workers = module_charge + 2 * r_req;
    assert!(
        one_worker <= system_memory,
        "memory budget too tight: budget={system_memory} but R needs module {module_charge} + r_req {r_req} = {one_worker}; the calibration worker needed less than this worker."
    );
    assert!(
        two_workers > system_memory,
        "memory budget too generous: budget={system_memory}, but module {module_charge} + 2*r_req {} = {two_workers} fits inside budget so loading Q would not evict R; the calibration worker needed more than this worker.",
        2 * r_req
    );

    // Wait until R is `LoadedIdle` — only then will `try_free_up_memory`
    // pick it as an eviction candidate.
    wait_for_eviction_class(&executor, &r_owned, EvictionClass::LoadedIdle).await?;
    assert!(executor.worker_is_loaded(&r_owned).await);

    // Q: a second worker of the same agent type. Loading Q reserves another
    // `r_req` against the budget (Q shares R's already-charged module), which
    // forces eviction of R.
    let q_agent_id = agent_key!(AGENT_TYPE, format!("t5-q-{unique_id}"));
    let q_worker_id = executor
        .start_agent(&component.id, q_agent_id.clone())
        .await?;
    let q_owned = OwnedAgentId::new(context.default_environment_id, &q_worker_id.agent_id);

    // Trigger Q's instance load. The invocation forces the worker out of
    // `Unloaded`, which acquires memory from `ActiveAgents` and runs
    // `try_free_up_memory` if necessary.
    let q_result = within(
        GATE_TIMEOUT,
        format!(
            "Q startup to complete. Likely cause: memory budget miscalibrated (R never \
             evicted) — check that `R req = {r_req}` plus the second copy actually exceeds \
             budget {system_memory}, and that R reached `LoadedIdle` before Q started"
        ),
        executor.invoke_and_await_agent(&component, &q_agent_id, "get_count", data_value!()),
    )
    .await??
    .into_typed::<u64>()?;
    assert_eq!(q_result, 0);

    // The production eviction path should have unloaded R while keeping its
    // `Worker` shell (and read-only cache) resident. Poll briefly because
    // unloading is best-effort with respect to scheduling.
    poll_until(
        EVICTION_TIMEOUT,
        EVICTION_POLL_INTERVAL,
        "R to be unloaded by the production memory-pressure path after Q started. Eviction \
         candidate selection may have changed, or another loaded worker absorbed the eviction",
        || async {
            Ok(if executor.worker_is_loaded(&r_owned).await {
                Err("R is still loaded".to_string())
            } else {
                Ok(())
            })
        },
    )
    .await?;
    assert!(!executor.worker_is_loaded(&r_owned).await);
    assert!(executor.worker_is_loaded(&q_owned).await);

    // Cache-hit invariant: a `get_count` on R after eviction must not produce
    // a new Started/Finished pair on the oplog ...
    let (result, count) = starts_during(&executor, &r_worker_id, async {
        executor
            .invoke_and_await_agent(&component, &r_agent_id, "get_count", data_value!())
            .await?
            .into_typed::<u64>()
    })
    .await?;
    assert_eq!(result, 0);
    assert_eq!(
        count.started, 0,
        "post-eviction read-only call must be served from cache (no new Started entry, \
         got {} started / {} finished)",
        count.started, count.finished
    );

    // ... and the wasmtime instance must not have been reloaded.
    assert!(
        !executor.worker_is_loaded(&r_owned).await,
        "post-eviction read-only cache hit must not trigger a new wasmtime instance load"
    );

    Ok(())
}

/// Poll until `worker_eviction_class(owned)` matches `expected`, or fail
/// after 5s. The window between "start_agent returned" and the worker
/// becoming `LoadedIdle` covers instance startup and the initial invocation
/// settling.
async fn wait_for_eviction_class(
    executor: &TestWorkerExecutor,
    owned: &OwnedAgentId,
    expected: EvictionClass,
) -> anyhow::Result<()> {
    poll_until(
        EVICTION_TIMEOUT,
        EVICTION_POLL_INTERVAL,
        format!("worker {owned} to reach EvictionClass::{expected:?}"),
        || async {
            let current = executor.worker_eviction_class(owned).await;
            Ok(if current == Some(expected) {
                Ok(())
            } else {
                Err(format!("current class: {current:?}"))
            })
        },
    )
    .await
}

// ---------------------------------------------------------------------------
// T6 — per-caller cache partitioning
// ---------------------------------------------------------------------------

/// Two callers never share a cached result, whether or not the method reads the caller.
///
/// The agent exposes:
///   - `get_count_for(ctx: InvocationContext) -> u64`, a `#[read_only]` method that reads the
///     caller.
///   - `get_count() -> u64`, a `#[read_only]` method that never reads the caller.
///
/// Both return the same counter, so the test asserts on oplog deltas: a cache
/// miss writes one `AgentInvocationStarted/Finished` pair; a cache hit writes
/// nothing.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn t6_two_callers_never_share_a_cached_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t6-{unique_id}"));
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    wait_oplog_settled(&executor, &worker_id).await?;

    // Two distinct callers: same shape, different account IDs.
    let caller_a = callers::account(AccountId::new());
    let caller_b = callers::account(AccountId::new());
    assert_ne!(
        caller_a, caller_b,
        "test bug: callers must differ to exercise per-caller partitioning"
    );
    let read_as = |caller: &Caller, method: &'static str| {
        executor.invoke_and_await_agent_as_caller(
            &component,
            &agent_id,
            caller.clone(),
            method,
            data_value!(),
        )
    };

    // -- get_count_for: a method that reads the caller ---------------------

    // First read as A: cache miss → one Started/Finished pair.
    let (_, count_a) =
        starts_during(&executor, &worker_id, read_as(&caller_a, "get_count_for")).await?;
    assert_eq!(
        count_a.started, 1,
        "first read as caller A must miss the cache (got {} started)",
        count_a.started
    );
    assert_eq!(count_a.finished, 1);

    // Wait for the detached observer to populate the cache for caller A.
    wait_for_cache_hit(&executor, &worker_id, || {
        read_as(&caller_a, "get_count_for")
    })
    .await?;

    // First read as B: must also miss because the cache key is partitioned
    // by the caller digest (see `ResultCacheKey`).
    let (_, count_b) =
        starts_during(&executor, &worker_id, read_as(&caller_b, "get_count_for")).await?;
    assert_eq!(
        count_b.started, 1,
        "first read as caller B must miss the cache (got {} started)",
        count_b.started
    );
    assert_eq!(count_b.finished, 1);

    // Wait for the cache to populate for caller B.
    wait_for_cache_hit(&executor, &worker_id, || {
        read_as(&caller_b, "get_count_for")
    })
    .await?;

    // Second read as A must hit the cache (still partitioned, not evicted).
    let (_, count_a2) =
        starts_during(&executor, &worker_id, read_as(&caller_a, "get_count_for")).await?;
    assert_eq!(
        count_a2.started, 0,
        "second read as caller A must hit the cache (got {} started)",
        count_a2.started
    );

    // -- get_count: a method that never reads the caller ---------------------

    // The key still holds the caller, so each caller has its own entry.
    for (label, caller) in [("A", &caller_a), ("B", &caller_b)] {
        let (_, count) = starts_during(&executor, &worker_id, read_as(caller, "get_count")).await?;
        assert_eq!(
            count.started, 1,
            "first `get_count` as caller {label} must miss the cache (got {} started)",
            count.started
        );
        wait_for_cache_hit(&executor, &worker_id, || read_as(caller, "get_count")).await?;
    }
    for (label, caller) in [("A", &caller_a), ("B", &caller_b)] {
        let (_, count) = starts_during(&executor, &worker_id, read_as(caller, "get_count")).await?;
        assert_eq!(
            count.started, 0,
            "a repeated `get_count` as caller {label} must hit the cache (got {} started)",
            count.started
        );
    }

    Ok(())
}

/// The same caller with other permissions does not get the result of an earlier read, and gets
/// its own result again when its permissions are the earlier ones.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn t6c_one_caller_with_two_authorities_never_shares_a_cached_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let agent_id = agent_key!(AGENT_TYPE, format!("t6c-{}", context.redis_prefix()));
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    wait_oplog_settled(&executor, &worker_id).await?;

    let caller = callers::account(AccountId::new());
    let as_system = executor.as_caller(AuthCtx::system());
    let read = |executor: &TestWorkerExecutor| {
        let executor = executor.clone();
        let (component, agent_id, caller) = (component.clone(), agent_id.clone(), caller.clone());
        async move {
            executor
                .invoke_and_await_agent_as_caller(
                    &component,
                    &agent_id,
                    caller,
                    "get_count",
                    data_value!(),
                )
                .await
        }
    };

    wait_for_cache_hit(&executor, &worker_id, || read(&executor)).await?;

    let (_, other_authority) = starts_during(&executor, &worker_id, read(&as_system)).await?;
    assert_eq!(
        other_authority.started, 1,
        "a read with another authority must run"
    );

    let (_, first_authority) = starts_during(&executor, &worker_id, read(&executor)).await?;
    assert_eq!(
        first_authority.started, 0,
        "a read with the first authority must still hit the cache"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// T6b — public oplog input for a method that reads the caller is well-formed
// ---------------------------------------------------------------------------

/// `get_count_for(ctx: InvocationContext) -> u64` declares no parameter besides the context, which
/// is not part of its signature, so its original request contains an empty record. The public
/// oplog preserves that request without injecting the execution context into it.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn t6b_caller_method_public_oplog_input_is_well_formed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t6b-{unique_id}"));
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    wait_oplog_settled(&executor, &worker_id).await?;

    let caller = callers::account(AccountId::new());
    executor
        .invoke_and_await_agent_as_caller(
            &component,
            &agent_id,
            caller,
            "get_count_for",
            data_value!(),
        )
        .await?;

    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let function_input = method_invocation_input(&entries, "get_count_for")
        .expect("expected an AgentMethodInvocation oplog entry for get_count_for");

    validate_value(
        function_input.graph(),
        function_input.root_type(),
        function_input.value(),
    )
    .unwrap();

    // `get_count_for` declares no parameter, so the input is an empty record.
    assert_eq!(
        original_native_method_input(&function_input)?,
        data_value!().into_parts().1,
        "the context must not be part of the public oplog input"
    );

    Ok(())
}

/// Find the `function_input` of the first `AgentMethodInvocation` oplog entry
/// for `method_name`.
fn method_invocation_input(
    entries: &[PublicOplogEntryWithIndex],
    method_name: &str,
) -> Option<TypedSchemaValue> {
    entries
        .method_starts(method_name)
        .first()
        .and_then(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
                PublicAgentInvocation::AgentMethodInvocation(call) => {
                    Some(call.function_input.clone())
                }
                _ => None,
            },
            _ => None,
        })
}

// ---------------------------------------------------------------------------
// T7 — TTL cache entries expire
// ---------------------------------------------------------------------------

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t7_ttl_expires_cache_entry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t7-{unique_id}"));
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // First read: miss + populate cache (TTL = 2s).
    let _ = executor
        .invoke_and_await_agent(&component, &agent_id, "read_only_with_ttl", data_value!())
        .await?;

    // Wait until the cache has been populated by polling for a cache hit
    // (a no-Started-entry second call).
    wait_for_cache_hit(&executor, &worker_id, || {
        executor.invoke_and_await_agent(&component, &agent_id, "read_only_with_ttl", data_value!())
    })
    .await?;

    tokio::time::sleep(TTL_EXPIRY_WAIT).await;

    // After TTL expiry, the next call must miss again — verified via the
    // oplog growing by exactly one Started/Finished pair.
    let (_, count) = starts_during(
        &executor,
        &worker_id,
        executor.invoke_and_await_agent(&component, &agent_id, "read_only_with_ttl", data_value!()),
    )
    .await?;
    assert!(
        count.started >= 1,
        "TTL-expired entry must re-run: expected >= 1 Started entry, got {}",
        count.started
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// T8 — no_cache runs every time
// ---------------------------------------------------------------------------

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t8_no_cache_runs_every_time(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t8-{unique_id}"));
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    wait_oplog_settled(&executor, &worker_id).await?;

    let ((), count) = starts_during(&executor, &worker_id, async {
        for _ in 0..2 {
            let r = executor
                .invoke_and_await_agent(
                    &component,
                    &agent_id,
                    "pure_compute",
                    data_value!(2u32, 3u32),
                )
                .await?
                .into_typed::<u32>()?;
            assert_eq!(r, (2u32.wrapping_add(3)).wrapping_mul(3));
        }
        anyhow::Ok(())
    })
    .await?;

    assert_eq!(
        count.started, 2,
        "no_cache: expected 2 Started entries, got {}",
        count.started
    );
    assert_eq!(
        count.finished, 2,
        "no_cache: expected 2 Finished entries, got {}",
        count.finished
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// T9 — read-only violations trap with `ReadOnlyViolation`
// ---------------------------------------------------------------------------

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t9_bad_write_traps(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t9w-{unique_id}"));
    let _worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "bad_write", data_value!())
        .await;

    let err = result.expect_err("bad_write must trap");
    assert!(
        is_read_only_violation(&err, "bad_write"),
        "expected ReadOnlyViolation for `bad_write`, got: {err:?}"
    );

    Ok(())
}

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t9_bad_remote_read_traps(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t9r-{unique_id}"));
    let _worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "bad_remote_read", data_value!())
        .await;

    let err = result.expect_err("bad_remote_read must trap");
    assert!(
        is_read_only_violation(&err, "bad_remote_read"),
        "expected ReadOnlyViolation for `bad_remote_read`, got: {err:?}"
    );

    Ok(())
}

/// An ordinary invocation leaves a task and settles; a read-only method wakes it and waits for it.
/// The task still belongs to the ordinary invocation (1.2 Rules 8 and 18), so it may write.
#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t9_a_task_of_a_settled_writer_writes_while_a_read_only_method_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let peer = start_flaky_http_server(0).await;
    let agent_id = agent_key!(SHARED_TALLY_TYPE, context.redis_prefix());
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "leave_worker",
            data_value!("http", peer.url.clone()),
        )
        .await?;
    wait_until_settled(&executor, &worker_id).await?;

    let woken = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "read_until_woken_work",
            data_value!(),
        )
        .await?
        .into_typed::<u64>()?;
    assert_eq!(woken, 1);
    assert_eq!(peer.answered.load(Ordering::SeqCst), 1);

    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        read_total(&executor, &component, &agent_id).await?,
        1,
        "the replayed task adds once"
    );
    assert_eq!(
        peer.connections.load(Ordering::SeqCst),
        1,
        "the replay sends no request again"
    );
    Ok(())
}

/// A read-only method leaves a task and settles; an ordinary invocation wakes it and waits for it.
/// The task stays read-only, so its write is a violation of the method that left it.
#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t9_a_task_of_a_settled_read_only_method_stays_read_only_while_a_writer_runs(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let peer = start_flaky_http_server(0).await;
    let agent_id = agent_key!(SHARED_TALLY_TYPE, context.redis_prefix());
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "read_and_leave_worker",
            data_value!("http", peer.url.clone()),
        )
        .await?;
    wait_until_settled(&executor, &worker_id).await?;

    let err = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "wake_until_woken_line",
            data_value!(),
        )
        .await
        .expect_err("the write of the read-only method's task stops the agent");
    assert!(
        is_read_only_violation(&err, "read_and_leave_worker"),
        "expected ReadOnlyViolation for `read_and_leave_worker`, got: {err:?}"
    );
    assert_eq!(peer.connections.load(Ordering::SeqCst), 0);
    Ok(())
}

// ---------------------------------------------------------------------------
// T10 — cache miss writes one Started/Finished pair; cache hit writes none
// ---------------------------------------------------------------------------

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t10_read_only_oplog_markers_present_when_executed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t10-{unique_id}"));
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    wait_oplog_settled(&executor, &worker_id).await?;
    let get_count =
        || executor.invoke_and_await_agent(&component, &agent_id, "get_count", data_value!());

    // Miss: must produce exactly one Started/Finished pair on the oplog.
    let (_, miss) = starts_during(&executor, &worker_id, get_count()).await?;
    assert_eq!(miss.started, 1, "miss must produce one Started entry");
    assert_eq!(miss.finished, 1, "miss must produce one Finished entry");

    // Wait for the cache observer to populate, then verify a subsequent
    // cache-hit invocation writes nothing to the oplog.
    wait_for_cache_hit(&executor, &worker_id, get_count).await?;

    let (_, hit) = starts_during(&executor, &worker_id, get_count()).await?;
    assert_eq!(hit.started, 0, "hit must NOT produce a Started entry");
    assert_eq!(hit.finished, 0, "hit must NOT produce a Finished entry");

    Ok(())
}

// ---------------------------------------------------------------------------
// T11 — concurrent first-time Await misses coalesce
// ---------------------------------------------------------------------------
//
// Issue #3393 T11 (and §14.7 of `read-only-agent-methods.md`): N concurrent
// identical first-time read-only Await calls share a single pending entry
// inside `Worker::invoke_and_await` and therefore produce exactly one
// `AgentInvocationStarted/Finished` pair on the oplog.
//
// Coalescing is implemented via
// `golem_service_support::cache::Cache::get_or_insert_simple` on the per-worker
// `read_only_cache`: the first caller runs the underlying invocation and
// every concurrent caller awaiting the same `ReadOnlyCacheKey` receives the
// same result.

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn t11_concurrent_misses_coalesce(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t11-{unique_id}"));
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    wait_oplog_settled(&executor, &worker_id).await?;

    const N: usize = 8;

    let (results, count) = starts_during(&executor, &worker_id, async {
        let handles = (0..N)
            .map(|_| {
                executor.spawn_invoke_and_await(&component, &agent_id, "get_count", data_value!())
            })
            .collect::<Vec<_>>();
        let mut results = Vec::with_capacity(N);
        for h in handles {
            results.push(h.await??.into_typed::<u64>()?);
        }
        anyhow::Ok(results)
    })
    .await?;

    for r in &results {
        assert_eq!(*r, 0, "all concurrent reads must return the same value");
    }
    assert_eq!(
        count.started, 1,
        "expected exactly 1 Started entry (concurrent Await misses coalesce); got {}",
        count.started
    );
    assert_eq!(
        count.finished, 1,
        "expected exactly 1 Finished entry (concurrent Await misses coalesce); got {}",
        count.finished
    );

    // A subsequent read must also be served from the cache.
    wait_for_cache_hit(&executor, &worker_id, || {
        executor.invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
    })
    .await?;

    Ok(())
}

// ---------------------------------------------------------------------------
// T11b — coalesced owner survives caller cancellation (regression)
// ---------------------------------------------------------------------------
//
// Issue #3393 T11/R3 coalescing uses
// `Cache::get_or_insert_simple_spawned`, which spawns the owner future via
// `tokio::task::spawn`. If the original Await caller drops mid-flight
// (e.g. its gRPC request is cancelled), the spawned owner must continue and
// resolve the pending cache entry — otherwise the key would be stuck
// Pending forever, blocking all subsequent Await callers.
//
// To make the test exercise the spawned cancellation path deterministically
// instead of relying on lucky timing, we use the read-only `slow_read(ms)`
// method, which sleeps for the requested number of milliseconds inside the
// agent before returning. That way the coalesced owner is guaranteed to
// still be pending when the original caller is aborted, and we can prove
// that a second Await — joining as a waiter on the same pending entry —
// still receives the value after the abort.
#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t11b_coalesced_owner_survives_caller_cancellation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t11b-{unique_id}"));
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    wait_oplog_settled(&executor, &worker_id).await?;

    // Read-only call that takes ~2 s on the guest. The coalesced owner
    // future is spawned by `Cache::get_or_insert_simple_spawned`, so when
    // we abort the caller below the owner future is still pending.
    let slow_ms: u64 = 2_000;
    let before = executor.oplog_max_index(&worker_id).await?;
    let cancelled =
        executor.spawn_invoke_and_await(&component, &agent_id, "slow_read", data_value!(slow_ms));

    // Wait deterministically until the first request became the
    // coalescing owner: the oplog must show exactly one new
    // `AgentInvocationStarted` since the baseline and zero `Finished`.
    // Without this poll, a slow test machine could abort before the
    // request reached the coalescer and the second call would become the
    // actual owner — the test would still pass, but it would not be
    // exercising the cancellation path.
    wait_until_one_runs(
        &executor,
        &worker_id,
        before,
        COALESCING_OWNER_TIMEOUT,
        COALESCING_OWNER_POLL_INTERVAL,
        "the first slow_read to become the coalescing owner",
    )
    .await?;
    cancelled.abort();
    let _ = cancelled.await;

    // A second Await with the same (method, args, caller, epoch) must
    // join the pending cache entry as a waiter and successfully receive
    // the value from the spawned owner — proving the spawned owner kept
    // running past caller abort. The timeout must comfortably exceed the
    // remaining `slow_ms` sleep, but a hung pending entry would block
    // forever without the cancellation-safe spawned owner.
    let result = within(
        GATE_TIMEOUT,
        "the second slow_read to join the pending cache entry",
        executor.invoke_and_await_agent(&component, &agent_id, "slow_read", data_value!(slow_ms)),
    )
    .await?
    .expect("second Await must not hang on an abandoned pending cache entry")
    .into_typed::<u64>()?;
    // The agent's counter hasn't been touched, so `slow_read` returns 0.
    assert_eq!(result, 0);

    // After both calls settle, the oplog must show exactly one Started /
    // Finished pair — the second call must have joined the pending cache
    // entry as a waiter instead of enqueueing a second invocation. This
    // is the coalescing invariant exercised under cancellation.
    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let count = InvocationCount::since(&entries, before);
    assert_eq!(
        count.started, 1,
        "exactly one slow_read invocation must reach the queue; the second \
         caller must coalesce as a waiter (got {} Started)",
        count.started
    );
    assert_eq!(
        count.finished, 1,
        "the spawned owner must complete the queued invocation even after \
         the original caller is aborted (got {} Finished)",
        count.finished
    );

    // And the cache must work normally afterwards.
    wait_for_cache_hit(&executor, &worker_id, || {
        executor.invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
    })
    .await?;

    Ok(())
}

// ---------------------------------------------------------------------------
// T11c — coalescing must NOT cache an idempotency replay (regression)
// ---------------------------------------------------------------------------
//
// `Worker::invoke_and_await` coalesces Await misses by spawning a single
// owner future per `ReadOnlyCacheKey`. The owner stores the resulting
// `AgentInvocationOutput` in the read-only cache under the current epoch.
// If the underlying `invoke_and_await_uncoalesced` returns an idempotency
// replay (a result recorded under a previous epoch), caching that under the
// current epoch key would poison future reads — fresh callers would receive
// the stale replayed value forever, even though subsequent mutations have
// changed the state.
//
// This regression test:
//   1. Runs `get_count` with idempotency key `K1` → 0; cache populated.
//   2. Triggers `increment` — bumps the per-worker read-only cache epoch.
//   3. Re-runs `get_count` with the SAME key `K1` — this is an idempotency
//      replay; it must return the originally recorded 0 *without* poisoning
//      the new epoch's read-only cache.
//   4. Runs `get_count` with a fresh key — must return the current value 1.
#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn t11c_coalescing_does_not_cache_idempotency_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t11c-{unique_id}"));
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    wait_oplog_settled(&executor, &worker_id).await?;

    // 1. Initial read with a stable idempotency key — count is 0.
    let key = IdempotencyKey::fresh();
    let r1 = executor
        .invoke_and_await_agent_with_key(&component, &agent_id, &key, "get_count", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(r1, 0);

    // 2. Mutation bumps the read-only cache epoch.
    let _ = executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    // 3. Replay the original read with the SAME idempotency key.
    //    Idempotency replay must return the originally recorded 0 — and
    //    must NOT poison the post-mutation read-only cache.
    let r2 = executor
        .invoke_and_await_agent_with_key(&component, &agent_id, &key, "get_count", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(
        r2, 0,
        "replay of the original idempotency key must return the originally \
         recorded read-only value"
    );

    // 4. A fresh `get_count` call must observe the post-mutation value (1).
    //    If the coalescing path had inserted the replayed 0 under the new
    //    epoch's key, this read would hit that poisoned entry and return 0.
    let r3 = executor
        .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(
        r3, 1,
        "post-mutation read must reflect the new state (1); a poisoned \
         cache entry would have returned the stale replayed value (0)"
    );

    // 5. Warm the current-epoch read-only cache with the new value.
    wait_for_cache_hit(&executor, &worker_id, || {
        executor.invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
    })
    .await?;

    // 6. Replay the original idempotency key again, this time with a warm
    //    current-epoch cache. The replay must still return the originally
    //    recorded 0, not the cached current value 1 — i.e. the read-only
    //    cache HIT fast path must not shadow the recorded idempotency
    //    result.
    let r4 = executor
        .invoke_and_await_agent_with_key(&component, &agent_id, &key, "get_count", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(
        r4, 0,
        "idempotency replay must bypass the read-only cache fast path even \
         when the current epoch cache is warm"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// R1 — RPC read-only fast path
// ---------------------------------------------------------------------------

/// Calls `read_via_rpc` on the caller agent, which reads `get_count` of `target` over RPC.
async fn read_via_rpc(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    caller_agent_id: &ParsedAgentKey,
    target: &str,
) -> anyhow::Result<u64> {
    executor
        .invoke_and_await_agent(
            component,
            caller_agent_id,
            "read_via_rpc",
            data_value!(target.to_string()),
        )
        .await?
        .into_typed::<u64>()
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn r1_rpc_read_only_uses_cache_fast_path(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let target_str = format!("r1-target-{unique_id}");
    let target_agent_id = agent_key!(AGENT_TYPE, target_str.clone());
    let target_worker_id = executor
        .start_agent(&component.id, target_agent_id.clone())
        .await?;

    let caller_agent_id = agent_key!(CALLER_TYPE, format!("r1-caller-{unique_id}"));
    let _caller_worker_id = executor
        .start_agent(&component.id, caller_agent_id.clone())
        .await?;

    // First RPC read — populates target cache.
    let r1 = read_via_rpc(&executor, &component, &caller_agent_id, &target_str).await?;
    assert_eq!(r1, 0);

    // Wait for cache to populate on the target.
    wait_for_cache_hit(&executor, &target_worker_id, || {
        executor.invoke_and_await_agent(&component, &target_agent_id, "get_count", data_value!())
    })
    .await?;

    // Second RPC read must hit the target's cache: no new Started entry.
    let (r2, count) = starts_during(
        &executor,
        &target_worker_id,
        read_via_rpc(&executor, &component, &caller_agent_id, &target_str),
    )
    .await?;
    assert_eq!(r2, 0);
    assert_eq!(
        count.started, 0,
        "second RPC read must be served from target cache (no new Started entry)"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// R2 — RPC read-only during slow target invocation (HEADLINE)
// ---------------------------------------------------------------------------

/// With the issue #3393 fix in place (epoch bumped on *successful completion*
/// of a mutating invocation, not on enqueue), the target's cached `get_count`
/// stays serviceable during the queued/running `slow_increment`, so the
/// embedded RPC read returns immediately from cache via the caller's
/// `slow_then_read` flow.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn r2_rpc_read_only_during_slow_target_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let target_str = format!("r2-target-{unique_id}");
    let target_agent_id = agent_key!(AGENT_TYPE, target_str.clone());
    let target_worker_id = executor
        .start_agent(&component.id, target_agent_id.clone())
        .await?;

    let caller_agent_id = agent_key!(CALLER_TYPE, format!("r2-caller-{unique_id}"));
    let _caller_worker_id = executor
        .start_agent(&component.id, caller_agent_id.clone())
        .await?;

    // Warm the target cache as the same caller that reads over RPC later: a cached result is
    // served only to the caller it was computed for. The embedded get_count then hits the cache
    // without the slow_increment enqueue invalidating it.
    wait_for_cache_hit(&executor, &target_worker_id, || async {
        let warm = read_via_rpc(&executor, &component, &caller_agent_id, &target_str).await?;
        assert_eq!(warm, 0);
        anyhow::Ok(())
    })
    .await?;

    let result = within(
        CACHED_RPC_READ_TIMEOUT,
        "slow_then_read to return the cached read",
        executor.invoke_and_await_agent(
            &component,
            &caller_agent_id,
            "slow_then_read",
            data_value!(target_str.clone(), 2000u64),
        ),
    )
    .await??
    .into_typed::<u64>()?;

    assert_eq!(result, 0, "must return pre-write value");

    Ok(())
}

// ---------------------------------------------------------------------------
// R3 — RPC parallel reads coalesce on the target's read-only cache
// ---------------------------------------------------------------------------
//
// Issue #3393 R3 (and §14.7 of `read-only-agent-methods.md`): N concurrent
// identical RPC read-only Await calls to the same target agent share a single
// pending entry inside the target worker's `invoke_and_await` and therefore
// produce exactly one `AgentInvocationStarted/Finished` pair on the target
// oplog. Each RPC invocation funnels through the target worker's
// `Worker::invoke_and_await`, which coalesces via
// `golem_service_support::cache::Cache::get_or_insert_simple`.

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn r3_rpc_parallel_reads_coalesce(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let target_str = format!("r3-target-{unique_id}");
    let target_agent_id = agent_key!(AGENT_TYPE, target_str.clone());
    let target_worker_id = executor
        .start_agent(&component.id, target_agent_id.clone())
        .await?;
    wait_oplog_settled(&executor, &target_worker_id).await?;

    let caller_agent_id = agent_key!(CALLER_TYPE, format!("r3-caller-{unique_id}"));
    let _caller_worker_id = executor
        .start_agent(&component.id, caller_agent_id.clone())
        .await?;

    // Count how many Started/Finished pairs the parallel batch lands on the target's oplog.
    let (values, count) = starts_during(&executor, &target_worker_id, async {
        executor
            .invoke_and_await_agent(
                &component,
                &caller_agent_id,
                "parallel_reads",
                data_value!(target_str.clone(), 8u32),
            )
            .await?
            .into_typed::<Vec<u64>>()
    })
    .await?;

    assert!(!values.is_empty());
    for v in &values {
        assert_eq!(*v, 0);
    }
    assert_eq!(
        count.started, 1,
        "expected exactly 1 Started entry on the target (concurrent RPC Await misses coalesce); \
         got {}",
        count.started
    );
    assert_eq!(
        count.finished, 1,
        "expected exactly 1 Finished entry on the target; got {}",
        count.finished
    );

    // A subsequent RPC read must also be served from the target's cache.
    let (r, count) = starts_during(
        &executor,
        &target_worker_id,
        read_via_rpc(&executor, &component, &caller_agent_id, &target_str),
    )
    .await?;
    assert_eq!(r, 0);
    assert_eq!(
        count.started, 0,
        "follow-up RPC read must hit the target's read-only cache (got {} new Started)",
        count.started
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// R4 — read-only method cannot make RPC
// ---------------------------------------------------------------------------

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn r4_rpc_read_only_method_cannot_make_rpc(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;

    let unique_id = context.redis_prefix();
    let target_str = format!("r4-target-{unique_id}");
    let _target_agent_id = agent_key!(AGENT_TYPE, target_str.clone());
    let caller_agent_id = agent_key!(CALLER_TYPE, format!("r4-caller-{unique_id}"));
    let _caller_worker_id = executor
        .start_agent(&component.id, caller_agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &caller_agent_id,
            "bad_rpc",
            data_value!(target_str.clone()),
        )
        .await;

    let err = result.expect_err("bad_rpc must trap");
    assert!(
        is_read_only_violation(&err, "bad_rpc"),
        "expected ReadOnlyViolation for `bad_rpc`, got: {err:?}"
    );

    Ok(())
}

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn settled_read_only_cache_hit_persists_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let agent_id = agent_key!(
        AGENT_TYPE,
        format!("no-persistence-{}", context.redis_prefix())
    );
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    wait_oplog_settled(&executor, &worker_id).await?;

    executor
        .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
        .await?;
    wait_for_cache_hit(&executor, &worker_id, || {
        executor.invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
    })
    .await?;
    wait_oplog_settled(&executor, &worker_id).await?;

    let before = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let before_max_index = executor.oplog_max_index(&worker_id).await?;
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(result, 0);
    let after = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        after.len(),
        before.len(),
        "a settled cache hit must not persist Store, startup, queue, alias, or follower entries"
    );
    assert_eq!(
        executor.oplog_max_index(&worker_id).await?,
        before_max_index
    );

    Ok(())
}

/// Prints every entry of `history`, and whether it is after `baseline`, for the diagnosis of a
/// failed comparison of the appended entry types.
fn print_entries(label: &str, baseline: OplogIndex, history: &[PublicOplogEntryWithIndex]) {
    eprintln!(
        "READONLY_ENTRY_BOUNDARY worker={label} baseline={baseline} entries={}",
        history.len()
    );
    for entry in history {
        match serde_json::to_value(&entry.entry) {
            Ok(record) => eprintln!(
                "READONLY_ENTRY worker={label} index={} suffix={} kind={:?} timestamp={:?} key={:?} growth_bytes={:?} function={:?} parent_start={:?} start={:?} invocation_id={:?} method={:?}",
                entry.oplog_index,
                entry.oplog_index > baseline,
                record.get("type"),
                record.get("timestamp"),
                record
                    .get("invocation")
                    .and_then(|invocation| invocation.get("idempotencyKey")),
                record.get("delta"),
                record.get("functionName"),
                record.get("parentStartIndex"),
                record.get("startIndex"),
                record.get("invocationId"),
                record.get("methodName"),
            ),
            Err(_) => eprintln!(
                "READONLY_ENTRY worker={label} index={} suffix={} diagnostic_serialization_failed=true",
                entry.oplog_index,
                entry.oplog_index > baseline,
            ),
        }
    }
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn coalesced_read_only_followers_persist_no_durable_entries(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let control_agent_id = agent_key!(
        AGENT_TYPE,
        format!("no-followers-control-{}", context.redis_prefix())
    );
    let control_worker_id = executor
        .start_agent(&component.id, control_agent_id.clone())
        .await?;
    wait_oplog_settled(&executor, &control_worker_id).await?;
    let control_before = executor.oplog_max_index(&control_worker_id).await?;
    executor
        .invoke_and_await_agent(
            &component,
            &control_agent_id,
            "slow_read",
            data_value!(500u64),
        )
        .await?;
    wait_oplog_settled(&executor, &control_worker_id).await?;
    let control_entries = executor
        .get_oplog(&control_worker_id, OplogIndex::INITIAL)
        .await?;
    let single_invocation_entries = entry_types_since(&control_entries, control_before);

    let agent_id = agent_key!(
        AGENT_TYPE,
        format!("no-followers-{}", context.redis_prefix())
    );
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    wait_oplog_settled(&executor, &worker_id).await?;
    let before = executor.oplog_max_index(&worker_id).await?;

    let calls = (0..8)
        .map(|_| {
            executor.spawn_invoke_and_await(&component, &agent_id, "slow_read", data_value!(500u64))
        })
        .collect::<Vec<_>>();
    for call in calls {
        assert_eq!(call.await??.into_typed::<u64>()?, 0);
    }
    wait_oplog_settled(&executor, &worker_id).await?;

    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let appended = entry_types_since(&entries, before);
    let count = InvocationCount::since(&entries, before);
    print_entries("control", control_before, &control_entries);
    print_entries("coalesced", before, &entries);
    eprintln!(
        "READONLY_ENTRY_TYPES control={single_invocation_entries:?} coalesced={appended:?} started={} finished={}",
        count.started, count.finished
    );
    assert_eq!((count.started, count.finished), (1, 1));
    assert_eq!(
        appended, single_invocation_entries,
        "coalesced followers must not persist durable aliases, keys, or queue entries"
    );

    Ok(())
}

/// The ID of the invocation that a guest invocation ID names.
fn invocation_id(id: &str) -> InvocationId {
    let (_, invocation) = id.split_once('.').expect("an invocation ID");
    InvocationId(invocation.parse().expect("an invocation UUID"))
}

#[derive(Debug)]
struct SlowReadRun {
    invocation: InvocationId,
    started: OplogIndex,
    finished: OplogIndex,
}

/// The `slow_read` invocations the target ran, with the indexes of their `AgentInvocationStarted`
/// and `AgentInvocationFinished` entries.
fn slow_read_runs(entries: &[PublicOplogEntryWithIndex]) -> Vec<SlowReadRun> {
    let mut runs: Vec<SlowReadRun> = Vec::new();
    for entry in entries {
        match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => {
                if let PublicAgentInvocation::AgentMethodInvocation(call) = &started.invocation
                    && call.method_name == "slow_read"
                {
                    runs.push(SlowReadRun {
                        invocation: call.invocation_id,
                        started: entry.oplog_index,
                        finished: OplogIndex::NONE,
                    });
                }
            }
            PublicOplogEntry::AgentInvocationFinished(_) => {
                if let Some(run) = runs.last_mut()
                    && run.finished == OplogIndex::NONE
                {
                    run.finished = entry.oplog_index;
                }
            }
            _ => {}
        }
    }
    runs
}

/// The target's oplog once the invocation `invocation` has finished. A trigger returns when
/// the target accepts the invocation, before the target runs it.
async fn oplog_after_invocation_finished(
    executor: &TestWorkerExecutor,
    target: &OwnedAgentId,
    invocation: &InvocationId,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    poll_until(
        SETTLE_TIMEOUT,
        INVOCATION_FINISHED_POLL_INTERVAL,
        format!("invocation {invocation} to finish on {target}"),
        || async {
            let entries = executor.get_oplog(target, OplogIndex::INITIAL).await?;
            let started = entries
                .invocation(invocation)
                .started
                .first()
                .map(|entry| entry.oplog_index);
            let finished_after_start = started.is_some_and(|started| {
                entries.iter().any(|entry| {
                    entry.oplog_index >= started
                        && matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
                })
            });
            Ok(if finished_after_start {
                Ok(entries)
            } else {
                Err(format!("started at {started:?}, no Finished after it"))
            })
        },
    )
    .await
}

/// After a restart of the executor, the caller rebuilds the handle of the triggered read from
/// its ID: it awaits the read's own result and then sees it completed.
async fn assert_triggered_read_is_reachable_after_a_restart(
    executor: TestWorkerExecutor,
    component: &ComponentDto,
    caller_agent_id: &ParsedAgentKey,
    id: &str,
) -> anyhow::Result<TestWorkerExecutor> {
    let executor = executor.restart(Teardown::Drop).await?;
    let value = executor
        .invoke_and_await_agent(component, caller_agent_id, "await_read", data_value!(id))
        .await?
        .into_typed::<u64>()?;
    assert_eq!(value, 0, "the triggered read answers its own result");
    let status = executor
        .invoke_and_await_agent(component, caller_agent_id, "read_status", data_value!(id))
        .await?
        .into_typed::<String>()?;
    assert_eq!(status, "Completed");
    Ok(executor)
}

/// A trigger of a read-only method gets its own durable invocation on the target even when the
/// target's read-only cache holds a result for the same caller and input, so its ID stays
/// reachable after the caller and the target are reconstructed.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn read_only_trigger_on_a_warm_cache_records_its_own_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let unique_id = context.redis_prefix();
    let target_str = format!("trigger-warm-target-{unique_id}");
    let target_worker_id = executor
        .start_agent(&component.id, agent_key!(AGENT_TYPE, target_str.clone()))
        .await?;
    let caller_agent_id = agent_key!(CALLER_TYPE, format!("trigger-warm-caller-{unique_id}"));
    executor
        .start_agent(&component.id, caller_agent_id.clone())
        .await?;

    // Warm the target's cache for this caller: an awaited read is answered without a new
    // `AgentInvocationStarted`.
    wait_for_cache_hit(&executor, &target_worker_id, || async {
        let warm = read_via_rpc(&executor, &component, &caller_agent_id, &target_str).await?;
        assert_eq!(warm, 0);
        anyhow::Ok(())
    })
    .await?;

    let id = executor
        .invoke_and_await_agent(
            &component,
            &caller_agent_id,
            "trigger_read",
            data_value!(target_str.clone()),
        )
        .await?
        .into_typed::<String>()?;
    let triggered = invocation_id(&id);
    let entries = oplog_after_invocation_finished(&executor, &target_worker_id, &triggered).await?;
    assert_eq!(
        entries.invocation(&triggered).started.len(),
        1,
        "the triggered read runs as its own invocation instead of the cached result"
    );

    assert_triggered_read_is_reachable_after_a_restart(executor, &component, &caller_agent_id, &id)
        .await?;
    Ok(())
}

/// A triggered read-only invocation fills the target's cache for the calling agent. The cache is
/// filled just after the result is recorded, so an awaited read can come too early. An awaited
/// read also fills the cache, so each attempt uses a new target.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn a_triggered_read_answers_a_later_awaited_read_of_the_same_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let unique_id = context.redis_prefix();
    let caller_agent_id = agent_key!(CALLER_TYPE, format!("trigger-fills-caller-{unique_id}"));
    executor
        .start_agent(&component.id, caller_agent_id.clone())
        .await?;

    poll_until(
        SETTLE_TIMEOUT,
        OPLOG_POLL_INTERVAL,
        "an awaited read that a triggered read answers",
        || async {
            let target = format!("trigger-fills-target-{}", IdempotencyKey::fresh());
            let target_worker_id = executor
                .start_agent(&component.id, agent_key!(AGENT_TYPE, target.clone()))
                .await?;
            let id = executor
                .invoke_and_await_agent(
                    &component,
                    &caller_agent_id,
                    "trigger_read",
                    data_value!(target.clone()),
                )
                .await?
                .into_typed::<String>()?;
            oplog_after_invocation_finished(&executor, &target_worker_id, &invocation_id(&id))
                .await?;

            let (value, count) = starts_during(
                &executor,
                &target_worker_id,
                read_via_rpc(&executor, &component, &caller_agent_id, &target),
            )
            .await?;
            assert_eq!(value, 0);
            Ok(if count.started == 0 {
                Ok(())
            } else {
                Err(format!("the awaited read ran: {count:?}"))
            })
        },
    )
    .await
}

#[test]
#[timeout("4m")]
async fn awaited_read_only_follower_and_cache_hit_cancellation_serializes_with_observation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::{
        AwaitedRpcRelayRequest, DroppedRpcCancelDisposition, awaited_rpc_relay_request::Operation,
        awaited_rpc_relay_response::Result as RelayResult,
    };
    use golem_common::model::agent::InvocationFreshnessDisposition;
    use golem_common::model::invocation_context::InvocationContextStack;
    use golem_common::model::oplog::payload::host_functions::HostFunctionName;
    use golem_common::model::oplog::{
        AwaitedRpcBinding, AwaitedRpcProof, AwaitedRpcRecord, AwaitedRpcSource,
        DroppedRpcCancelProof, DurableFunctionType, HostRequest, HostRequestGolemRpcInvoke,
        OplogEntry, OplogPayload,
    };
    use golem_common::model::{
        IdempotencyKey, InvocationRequestKey, StoredAgentInvocationPayload, Timestamp,
    };
    use golem_service_base::model::auth::AuthCtx;
    use golem_worker_executor::services::{HasOplog, rpc::Rpc};
    use golem_worker_executor::worker::target::ResolvedTarget;
    use std::sync::OnceLock;

    for (cancel_first, cached) in [(true, false), (false, false), (true, true), (false, true)] {
        let context = TestContext::new(last_unique_id);
        let captured = Arc::new(OnceLock::<Arc<dyn Rpc>>::new());
        let overrides = TestExecutorOverrides {
            wrap_rpc: Some(Arc::new({
                let captured = captured.clone();
                move |rpc| {
                    assert!(captured.set(rpc.clone()).is_ok());
                    rpc
                }
            })),
            ..Default::default()
        };
        let executor = start_with_overrides(deps, &context, overrides).await?;
        let component = executor
            .component_dep(&context.default_environment_id, fixture)
            .store()
            .await?;
        let target_key = agent_key!(
            AGENT_TYPE,
            format!("observer-target-{}-{cancel_first}", context.redis_prefix())
        );
        let source_key = agent_key!(
            CALLER_TYPE,
            format!("observer-source-{}-{cancel_first}", context.redis_prefix())
        );
        let target = executor
            .start_agent(&component.id, target_key.clone())
            .await?;
        let source = executor.start_agent(&component.id, source_key).await?;
        wait_oplog_settled(&executor, &target).await?;
        wait_oplog_settled(&executor, &source).await?;
        executor
            .invoke_and_await_agent(&component, &target_key, "increment", data_value!())
            .await?;
        let target_fingerprint = executor
            .active_agent(&target)
            .await
            .unwrap()
            .primary()
            .get_initial_worker_metadata()
            .fingerprint;
        let source_worker = executor.active_agent(&source).await.unwrap().primary();
        let source_fingerprint = source_worker.get_initial_worker_metadata().fingerprint;
        let source_epoch = source_worker.oplog().shard_epoch().unwrap();
        drop(source_worker);
        let rpc = captured.get().unwrap().clone();
        let input = SchemaValue::Record { fields: vec![] };
        let method = "get_count";
        let caller = callers::anonymous();
        let stack = InvocationContextStack::fresh_rounded();
        let key = IdempotencyKey::fresh();
        let request_key = InvocationRequestKey::Internal(key.clone());
        // Only the receiver is under test here; sender reconstruction is covered by RPC tests.
        let request = HostRequest::GolemRpcInvoke(HostRequestGolemRpcInvoke {
            remote_agent_id: target.agent_id,
            request_key: request_key.clone(),
            method_name: method.into(),
            input: input.clone(),
            logical_streaming_origin: None,
            remote_agent_type: None,
            remote_agent_parameters: None,
            scope_card: None,
            ancestors: Default::default(),
        });
        let start_index = executor
            .add_and_commit_oplog_entry(
                &source.agent_id,
                OplogEntry::Start {
                    timestamp: Timestamp::now_utc(),
                    parent_start_index: None,
                    function_name: HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult,
                    invocation_id: None,
                    observational_owner: None,
                    request: Some(OplogPayload::Inline(Box::new(request.clone()))),
                    durable_function_type: DurableFunctionType::WriteRemote,
                    span_started: None,
                    denial: None,
                    creation_record: None,
                    tool_contract: None,
                },
            )
            .await?;
        let parent = golem_common::base_model::ParentInvocation::AgentWork(source.agent_id);
        let binding = Box::new(AwaitedRpcBinding {
            source: AwaitedRpcSource {
                owner: source.clone(),
                fingerprint: source_fingerprint,
                start_index,
            },
            target: target.clone(),
            target_fingerprint,
            request_key,
            method_name: method.into(),
            payload: StoredAgentInvocationPayload::AgentMethod {
                input: input.clone().try_into().unwrap(),
                allow_streams: false,
                caller: caller.clone(),
                parent_invocation: Some(parent.clone()),
                scope_card: None,
            },
            source_request_digest: AwaitedRpcBinding::request_digest(&request).unwrap(),
            logical_streaming_origin: None,
        });
        let binding_index = executor
            .add_and_commit_oplog_entry(
                &source.agent_id,
                OplogEntry::awaited_rpc(OplogPayload::Inline(Box::new(AwaitedRpcRecord::Bound {
                    binding: binding.clone(),
                }))),
            )
            .await?;
        let proof = AwaitedRpcProof {
            binding: binding.clone(),
            binding_index,
            source_epoch,
        };
        let reserve = rpc
            .relay_awaited_rpc(AwaitedRpcRelayRequest {
                environment_id: Some(target.environment_id.into()),
                agent_id: Some(target.agent_id.into()),
                operation: Some(Operation::Reserve(proof.clone().into())),
            })
            .await?;
        assert!(matches!(reserve, RelayResult::Reserved(_)));
        let invoke = |key: IdempotencyKey, proof: Option<AwaitedRpcProof>| {
            let rpc = rpc.clone();
            let target = target.clone();
            let caller = caller.clone();
            let parent = parent.clone();
            let stack = stack.clone();
            let input = input.clone();
            let account = context.account_id;
            let source_id = source.agent_id;
            async move {
                rpc.invoke_and_await(
                    ResolvedTarget::existing(target),
                    Some(key),
                    InvocationFreshnessDisposition::MayExist,
                    Some(target_fingerprint),
                    method.into(),
                    input,
                    account,
                    &source_id,
                    &[],
                    stack,
                    &caller,
                    &Default::default(),
                    &parent,
                    vec![],
                    &AuthCtx::System,
                    None,
                    proof,
                )
                .await
            }
        };
        let mut success =
            (!cached).then(|| executor.gate_next_agent_function_success(&target.agent_id, method));
        let owner_key = IdempotencyKey::fresh();
        let owner_id = InvocationRequestKey::Internal(owner_key.clone())
            .finalize(target.agent_id, target_fingerprint, method)
            .id();
        let owner = if let Some(success) = &mut success {
            let mut owner = tokio::spawn(invoke(owner_key, None));
            tokio::select! {
                entered = tokio::time::timeout(Duration::from_secs(30), success.entered()) => entered?,
                result = &mut owner => anyhow::bail!("owner returned before the success gate: {result:?}"),
            }
            Some(owner)
        } else {
            assert_eq!(invoke(owner_key, None).await?, SchemaValue::U64(1));
            None
        };
        let follower = if !cached {
            let mut joined =
                crate::invocation_waits::read_only_join(&target.agent_id, &binding.invocation_id());
            let mut follower = tokio::spawn(invoke(key.clone(), Some(proof.clone())));
            tokio::select! {
                entered = tokio::time::timeout(Duration::from_secs(30), joined.entered()) => entered??,
                result = &mut follower => anyhow::bail!("follower returned before joining the shared owner: {result:?}"),
            }
            Some(follower)
        } else {
            None
        };
        let cancelled_index = executor
            .add_and_commit_oplog_entry(
                &source.agent_id,
                OplogEntry::cancelled(start_index, None, None, Some(binding_index)),
            )
            .await?;
        let cancellation = AwaitedRpcRelayRequest {
            environment_id: Some(target.environment_id.into()),
            agent_id: Some(target.agent_id.into()),
            operation: Some(Operation::Cancel(
                DroppedRpcCancelProof {
                    binding: binding.clone(),
                    cancelled_index,
                    source_epoch,
                }
                .into(),
            )),
        };
        if cancel_first {
            assert!(matches!(rpc.relay_awaited_rpc(cancellation).await?,
                RelayResult::Cancelled(value) if value == DroppedRpcCancelDisposition::Fenced as i32));
            if let Some(success) = &mut success {
                success.release();
            }
            let result = match follower {
                Some(follower) => follower.await?,
                None => invoke(key.clone(), Some(proof.clone())).await,
            };
            assert!(
                result.is_err(),
                "a fence invalidates the follower's previously acquired admission"
            );
        } else {
            if let Some(success) = &mut success {
                success.release();
            }
            let result = match follower {
                Some(follower) => follower.await?,
                None => invoke(key.clone(), Some(proof.clone())).await,
            };
            assert_eq!(result?, SchemaValue::U64(1));
            assert!(matches!(rpc.relay_awaited_rpc(cancellation).await?,
                RelayResult::Cancelled(value) if value == DroppedRpcCancelDisposition::ObserverDetached as i32));
            assert_eq!(
                invoke(key.clone(), Some(proof.clone())).await?,
                SchemaValue::U64(1)
            );
        }
        if let Some(owner) = owner {
            assert_eq!(
                owner.await??,
                SchemaValue::U64(1),
                "observer cancellation must not cancel the shared owner"
            );
        }
        let golem_worker_executor::model::LookupResult::Complete(Ok(owner_output)) = executor
            .active_agent(&target)
            .await
            .unwrap()
            .primary()
            .lookup_invocation_result(&owner_id)
            .await?
        else {
            anyhow::bail!("the shared execution owner must retain its result");
        };
        let records = executor.stored_oplog(&target.agent_id).await;
        let mut observed = 0;
        let mut reservation = None;
        for (position, entry) in records.iter().enumerate() {
            if let OplogEntry::AwaitedRpc { record, .. } = entry {
                match executor
                    .stored_payload(&target.agent_id, record.clone())
                    .await?
                {
                    AwaitedRpcRecord::Reserved {
                        binding: recorded, ..
                    } if recorded == binding => {
                        reservation = Some(OplogIndex::from_u64(position as u64 + 1));
                    }
                    AwaitedRpcRecord::Observed {
                        invocation_id,
                        reservation_index,
                        output,
                    } if invocation_id == binding.invocation_id() => {
                        assert_eq!(Some(reservation_index), reservation);
                        assert_eq!(*output, owner_output);
                        observed += 1;
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(observed, usize::from(!cancel_first));
        assert!(!records.iter().any(|entry| matches!(entry,
            OplogEntry::PendingAgentInvocation { invocation_id, .. } if *invocation_id == binding.invocation_id())),
            "a follower must never be admitted as an independent execution");
        assert!(
            !records
                .iter()
                .any(|entry| matches!(entry, OplogEntry::InvocationCancelRequested { .. })),
            "the unrelated owner must receive no cancellation"
        );
        drop(rpc);
        drop(captured);
        drop(executor);
        let captured = Arc::new(OnceLock::<Arc<dyn Rpc>>::new());
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                wrap_rpc: Some(Arc::new({
                    let captured = captured.clone();
                    move |rpc| {
                        assert!(captured.set(rpc.clone()).is_ok());
                        rpc
                    }
                })),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &target_key, "increment", data_value!())
                .await?
                .into_typed::<u64>()?,
            2
        );
        let result = captured
            .get()
            .unwrap()
            .invoke_and_await(
                ResolvedTarget::existing(target.clone()),
                Some(key),
                InvocationFreshnessDisposition::MayExist,
                Some(target_fingerprint),
                method.into(),
                input,
                context.account_id,
                &source.agent_id,
                &[],
                stack,
                &caller,
                &Default::default(),
                &parent,
                vec![],
                &AuthCtx::System,
                None,
                Some(proof),
            )
            .await;
        if cancel_first {
            assert!(
                result.is_err(),
                "a restart must not reopen a fenced follower"
            );
        } else {
            assert_eq!(
                result?,
                SchemaValue::U64(1),
                "the retained observer answer survives cache loss and a later write"
            );
        }
    }
    Ok(())
}

/// A trigger of a read-only method gets its own durable invocation on the target even while an
/// equivalent awaited call of the same caller is in flight there. Only awaited calls coalesce, so
/// this guards against a trigger joining the in-flight awaited call.
#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn read_only_trigger_beside_an_in_flight_equivalent_call_records_its_own_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_sdk_rust).await?;
    let unique_id = context.redis_prefix();
    let target_str = format!("trigger-in-flight-target-{unique_id}");
    let target_worker_id = executor
        .start_agent(&component.id, agent_key!(AGENT_TYPE, target_str.clone()))
        .await?;
    let caller_agent_id = agent_key!(CALLER_TYPE, format!("trigger-in-flight-caller-{unique_id}"));
    executor
        .start_agent(&component.id, caller_agent_id.clone())
        .await?;

    let (awaited, id) = executor
        .invoke_and_await_agent(
            &component,
            &caller_agent_id,
            "trigger_read_beside_slow_read",
            data_value!(target_str.clone(), 1500u64),
        )
        .await?
        .into_typed::<(u64, String)>()?;
    assert_eq!(awaited, 0);
    let triggered = invocation_id(&id);
    let entries = oplog_after_invocation_finished(&executor, &target_worker_id, &triggered).await?;
    let accepted_at = entries
        .first_index_of(|entry| {
            matches!(entry, PublicOplogEntry::PendingAgentInvocation(pending)
                if matches!(&pending.invocation, PublicAgentInvocation::AgentMethodInvocation(call)
                    if call.invocation_id == triggered))
        })
        .expect("the triggered read is accepted by the target");
    let awaited_run = slow_read_runs(&entries)
        .into_iter()
        .find(|run| run.invocation != triggered)
        .expect("the awaited read ran on the target");
    assert!(
        awaited_run.started < accepted_at && accepted_at < awaited_run.finished,
        "the trigger is accepted while the equivalent awaited read is in flight: {awaited_run:?}, accepted at {accepted_at}"
    );
    assert_eq!(
        entries.invocation(&triggered).started.len(),
        1,
        "the triggered read runs as its own invocation instead of joining the awaited one"
    );

    assert_triggered_read_is_reachable_after_a_restart(executor, &component, &caller_agent_id, &id)
        .await?;
    Ok(())
}

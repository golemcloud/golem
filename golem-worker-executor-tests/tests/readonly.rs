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
use golem_common::model::OwnedAgentId;
use golem_common::model::PromiseId;
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::schema::SchemaValue;
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{TestDsl, count_agent_invocation_pair_since};
use golem_worker_executor::worker::EvictionClass;
use golem_worker_executor_test_utils::callers;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides,
    WorkerExecutorTestDependencies, start, start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::time::{Duration, Instant};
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

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn as_u64(value: &SchemaValue) -> u64 {
    match value {
        SchemaValue::U64(v) => *v,
        other => panic!("expected u64, got {other:?}"),
    }
}

/// True if the error chain mentions a `ReadOnlyViolation` for the given
/// agent-method name. We match on the rendered string because the executor
/// API surfaces the typed error through `Debug` on `WorkerExecutorError`.
fn is_read_only_violation(err: &anyhow::Error, method: &str) -> bool {
    let s = format!("{err:?}");
    s.contains("ReadOnlyViolation") && s.contains(method)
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
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let entries = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
        let (started, finished) = count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL);
        if started >= 1 && started == finished {
            return Ok(());
        }
        if Instant::now() > deadline {
            panic!(
                "agent did not settle within 10s: started={started} finished={finished} \
                 (expected at least one matched Started/Finished pair from initialization)"
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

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
    wait_for_cache_hit(&executor, &component, &agent_id, &worker_id).await?;

    Ok(())
}

/// Polls `get_count` until two back-to-back reads cause the oplog to grow by
/// zero `AgentInvocationStarted` entries — i.e. the second read was served
/// from the read-only cache.
async fn wait_for_cache_hit<E: TestDsl + Sync>(
    executor: &E,
    component: &golem_common::model::component::ComponentDto,
    agent_id: &golem_common::model::agent::ParsedAgentKey,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let before = executor.oplog_max_index(worker_id).await?;
        let _ = executor
            .invoke_and_await_agent(component, agent_id, "get_count", data_value!())
            .await?;
        let entries = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
        let (started, _) = count_agent_invocation_pair_since(&entries, before);
        if started == 0 {
            return Ok(());
        }
        if Instant::now() > deadline {
            panic!(
                "expected a read-only cache hit within 5s; last `get_count` still recorded a new \
                 AgentInvocationStarted entry"
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t3-{unique_id}"));
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Warm the read-only cache.
    let _ = executor
        .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
        .await?;
    wait_for_cache_hit(&executor, &component, &agent_id, &worker_id).await?;

    // Mutating call — bumps the read-only cache epoch.
    let after_increment = executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(after_increment, 1);

    // Snapshot the oplog and read again; the post-write read must miss the
    // cache and produce exactly one Started/Finished pair on the oplog.
    let before = executor.oplog_max_index(&worker_id).await?;
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(result, 1);

    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let (started, finished) = count_agent_invocation_pair_since(&entries, before);
    assert_eq!(started, 1, "expected exactly one new Started entry");
    assert_eq!(finished, 1, "expected exactly one new Finished entry");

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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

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
    wait_for_cache_hit(&executor, &component, &agent_id, &worker_id).await?;

    let before_mutation = executor.oplog_max_index(&worker_id).await?;

    // Background slow mutation.
    let mutator = {
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &agent_id,
                    "slow_increment",
                    data_value!(2000u64),
                )
                .await
        })
    };

    let mutation_started_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let (started, finished) = count_agent_invocation_pair_since(&entries, before_mutation);
        if started == 1 && finished == 0 {
            break;
        }
        assert!(
            Instant::now() <= mutation_started_deadline,
            "slow_increment did not start within 10s: started={started} finished={finished}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(result, 0, "must return pre-write value");

    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let (started, _) = count_agent_invocation_pair_since(&entries, before_mutation);
    assert_eq!(
        started, 1,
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
    Ok(entries
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(params)
                    if matches!(
                        &params.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(call)
                            if call.method_name == method
                    )
            )
        })
        .count())
}

/// Waits until every invocation that started has settled, so nothing runs alongside the next
/// one. Every `SharedTally` method these tests call records its result at the export's return.
async fn wait_until_settled<E: TestDsl + Sync>(
    executor: &E,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let entries = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
        let count = |settled: bool| {
            entries
                .iter()
                .filter(|entry| match &entry.entry {
                    PublicOplogEntry::AgentInvocationStarted(_) => !settled,
                    PublicOplogEntry::AgentInvocationSettled(_) => settled,
                    _ => false,
                })
                .count()
        };
        if count(false) == count(true) {
            return Ok(());
        }
        assert!(
            Instant::now() <= deadline,
            "the agent did not settle within 10s"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn read_total<E: TestDsl + Sync>(
    executor: &E,
    component: &golem_common::model::component::ComponentDto,
    agent_id: &golem_common::model::agent::ParsedAgentKey,
) -> anyhow::Result<u64> {
    tokio::time::timeout(
        Duration::from_secs(10),
        executor.invoke_and_await_agent(component, agent_id, "read_total", data_value!()),
    )
    .await
    .map_err(|_| anyhow::anyhow!("read_total did not return within 10s"))??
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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
    let agent_id = agent_key!(SHARED_TALLY_TYPE, context.redis_prefix());
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let release = executor
        .invoke_and_await_agent(&component, &agent_id, "create_release", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    wait_until_settled(&executor, &worker_id).await?;

    let writer = {
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        let release = release.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &agent_id,
                    "add_when_released",
                    data_value!(Some(release), 5u64),
                )
                .await?
                .into_typed::<u64>()
        })
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let writer_started = entries.iter().any(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(params)
                    if matches!(
                        &params.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(call)
                            if call.method_name == "add_when_released"
                    )
            )
        });
        if writer_started {
            break;
        }
        assert!(
            Instant::now() <= deadline,
            "add_when_released did not start within 10s"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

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
    assert_eq!(writer.await??, 5);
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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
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
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if read_total(&executor, &component, &agent_id).await? == 5 {
            break;
        }
        assert!(
            Instant::now() <= deadline,
            "the reads did not see the background work's change within 20s"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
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
    let context = TestContext::new(last_unique_id);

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
        let calibration_context = TestContext::new(last_unique_id);
        let executor = start(deps, &calibration_context).await?;
        let component = executor
            .component_dep(&calibration_context.default_environment_id, agent_sdk_rust)
            .store()
            .await?;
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
    let executor = start_with_overrides(deps, &context, overrides).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

    // R: the worker whose read-only cache we want to keep alive across eviction.
    let unique_id = context.redis_prefix();
    let r_agent_id = agent_key!(AGENT_TYPE, format!("t5-r-{unique_id}"));
    let r_worker_id = tokio::time::timeout(
        Duration::from_secs(10),
        executor.start_agent(&component.id, r_agent_id.clone()),
    )
    .await
    .expect("first worker failed to load: the calibrated budget does not cover the component's module charge and startup linear memory")?;
    let r_owned = OwnedAgentId::new(context.default_environment_id, &r_worker_id.agent_id);

    // Warm R's read-only cache: cache miss + populate via the detached observer.
    let _ = executor
        .invoke_and_await_agent(&component, &r_agent_id, "get_count", data_value!())
        .await?;
    wait_for_cache_hit(&executor, &component, &r_agent_id, &r_worker_id).await?;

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
    let q_result = tokio::time::timeout(
        Duration::from_secs(10),
        executor.invoke_and_await_agent(&component, &q_agent_id, "get_count", data_value!()),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "Q startup did not complete within 10s. Likely cause: memory budget miscalibrated \
             (R never evicted) — check that `R req = {r_req}` plus the second copy actually \
             exceeds budget {system_memory}, and that R reached `LoadedIdle` before Q started."
        )
    })??
    .into_typed::<u64>()?;
    assert_eq!(q_result, 0);

    // The production eviction path should have unloaded R while keeping its
    // `Worker` shell (and read-only cache) resident. Poll briefly because
    // unloading is best-effort with respect to scheduling.
    wait_until(Duration::from_secs(5), || async {
        !executor.worker_is_loaded(&r_owned).await
    })
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "R was not unloaded by the production memory-pressure path after Q started. \
             Eviction candidate selection may have changed, or another loaded worker \
             absorbed the eviction."
        )
    })?;
    assert!(!executor.worker_is_loaded(&r_owned).await);
    assert!(executor.worker_is_loaded(&q_owned).await);

    // Cache-hit invariant: a `get_count` on R after eviction must not produce
    // a new Started/Finished pair on the oplog ...
    let before = executor.oplog_max_index(&r_worker_id).await?;
    let result = executor
        .invoke_and_await_agent(&component, &r_agent_id, "get_count", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(result, 0);

    let entries = executor
        .get_oplog(&r_worker_id, OplogIndex::INITIAL)
        .await?;
    let (started, finished) = count_agent_invocation_pair_since(&entries, before);
    assert_eq!(
        started, 0,
        "post-eviction read-only call must be served from cache (no new Started entry, \
         got {started} started / {finished} finished)"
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
    executor: &golem_worker_executor_test_utils::TestWorkerExecutor,
    owned: &OwnedAgentId,
    expected: EvictionClass,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if executor.worker_eviction_class(owned).await == Some(expected) {
            return Ok(());
        }
        if Instant::now() > deadline {
            anyhow::bail!(
                "worker {owned} did not reach EvictionClass::{expected:?} within 5s \
                 (current class: {:?})",
                executor.worker_eviction_class(owned).await
            );
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Poll `predicate` every 25ms until it returns `true`, or fail after `timeout`.
async fn wait_until<F, Fut>(timeout: Duration, mut predicate: F) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if predicate().await {
            return Ok(());
        }
        if Instant::now() > deadline {
            anyhow::bail!("predicate did not become true within {timeout:?}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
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
    use golem_common::model::account::AccountId;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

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

    // -- get_count_for: a method that reads the caller ---------------------

    // First read as A: cache miss → one Started/Finished pair.
    let before = executor.oplog_max_index(&worker_id).await?;
    let _ = executor
        .invoke_and_await_agent_as_caller(
            &component,
            &agent_id,
            caller_a.clone(),
            "get_count_for",
            data_value!(),
        )
        .await?;
    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let (started_a, finished_a) = count_agent_invocation_pair_since(&entries, before);
    assert_eq!(
        started_a, 1,
        "first read as caller A must miss the cache (got {started_a} started)"
    );
    assert_eq!(finished_a, 1);

    // Wait for the detached observer to populate the cache for caller A.
    wait_for_caller_cache_hit(
        &executor,
        &component,
        &agent_id,
        &worker_id,
        "get_count_for",
        &caller_a,
    )
    .await?;

    // First read as B: must also miss because the cache key is partitioned
    // by the caller digest (see `build_read_only_cache_key`).
    let before = executor.oplog_max_index(&worker_id).await?;
    let _ = executor
        .invoke_and_await_agent_as_caller(
            &component,
            &agent_id,
            caller_b.clone(),
            "get_count_for",
            data_value!(),
        )
        .await?;
    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let (started_b, finished_b) = count_agent_invocation_pair_since(&entries, before);
    assert_eq!(
        started_b, 1,
        "first read as caller B must miss the cache (got {started_b} started)"
    );
    assert_eq!(finished_b, 1);

    // Wait for the cache to populate for caller B.
    wait_for_caller_cache_hit(
        &executor,
        &component,
        &agent_id,
        &worker_id,
        "get_count_for",
        &caller_b,
    )
    .await?;

    // Second read as A must hit the cache (still partitioned, not evicted).
    let before = executor.oplog_max_index(&worker_id).await?;
    let _ = executor
        .invoke_and_await_agent_as_caller(
            &component,
            &agent_id,
            caller_a.clone(),
            "get_count_for",
            data_value!(),
        )
        .await?;
    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let (started_a2, _) = count_agent_invocation_pair_since(&entries, before);
    assert_eq!(
        started_a2, 0,
        "second read as caller A must hit the cache (got {started_a2} started)"
    );

    // -- get_count: a method that never reads the caller ---------------------

    // The key still holds the caller, so each caller has its own entry.
    for (label, caller) in [("A", &caller_a), ("B", &caller_b)] {
        let before = executor.oplog_max_index(&worker_id).await?;
        let _ = executor
            .invoke_and_await_agent_as_caller(
                &component,
                &agent_id,
                caller.clone(),
                "get_count",
                data_value!(),
            )
            .await?;
        let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let (started, _) = count_agent_invocation_pair_since(&entries, before);
        assert_eq!(
            started, 1,
            "first `get_count` as caller {label} must miss the cache (got {started} started)"
        );
        wait_for_caller_cache_hit(
            &executor,
            &component,
            &agent_id,
            &worker_id,
            "get_count",
            caller,
        )
        .await?;
    }
    for (label, caller) in [("A", &caller_a), ("B", &caller_b)] {
        let before = executor.oplog_max_index(&worker_id).await?;
        let _ = executor
            .invoke_and_await_agent_as_caller(
                &component,
                &agent_id,
                caller.clone(),
                "get_count",
                data_value!(),
            )
            .await?;
        let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let (started, _) = count_agent_invocation_pair_since(&entries, before);
        assert_eq!(
            started, 0,
            "a repeated `get_count` as caller {label} must hit the cache (got {started} started)"
        );
    }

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
    use golem_common::model::account::AccountId;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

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

    golem_common::schema::validation::value::validate_value(
        function_input.graph(),
        function_input.root_type(),
        function_input.value(),
    )
    .unwrap();

    // `get_count_for` declares no parameter, so the input is an empty record.
    assert_eq!(
        golem_test_framework::dsl::original_native_method_input(&function_input)?,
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
) -> Option<golem_common::schema::TypedSchemaValue> {
    entries.iter().find_map(|e| match &e.entry {
        PublicOplogEntry::AgentInvocationStarted(params) => match &params.invocation {
            PublicAgentInvocation::AgentMethodInvocation(p) if p.method_name == method_name => {
                Some(p.function_input.clone())
            }
            _ => None,
        },
        _ => None,
    })
}

/// Polls until `method` as `caller` is served from the per-caller
/// read-only cache (no new `AgentInvocationStarted` entries on the oplog).
async fn wait_for_caller_cache_hit<E: TestDsl + Sync>(
    executor: &E,
    component: &golem_common::model::component::ComponentDto,
    agent_id: &golem_common::model::agent::ParsedAgentKey,
    worker_id: &OwnedAgentId,
    method: &str,
    caller: &golem_common::model::caller::Caller,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let before = executor.oplog_max_index(worker_id).await?;
        let _ = executor
            .invoke_and_await_agent_as_caller(
                component,
                agent_id,
                caller.clone(),
                method,
                data_value!(),
            )
            .await?;
        let entries = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
        let (started, _) = count_agent_invocation_pair_since(&entries, before);
        if started == 0 {
            return Ok(());
        }
        if Instant::now() > deadline {
            panic!("expected a per-caller read-only cache hit within 5s for caller {caller:?}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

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
    wait_for_ttl_cache_hit(&executor, &component, &agent_id, &worker_id).await?;

    // Wait beyond the TTL.
    tokio::time::sleep(Duration::from_millis(2500)).await;

    // After TTL expiry, the next call must miss again — verified via the
    // oplog growing by exactly one Started/Finished pair.
    let before = executor.oplog_max_index(&worker_id).await?;
    let _ = executor
        .invoke_and_await_agent(&component, &agent_id, "read_only_with_ttl", data_value!())
        .await?;
    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let (started, _) = count_agent_invocation_pair_since(&entries, before);
    assert!(
        started >= 1,
        "TTL-expired entry must re-run: expected >= 1 Started entry, got {started}"
    );

    Ok(())
}

async fn wait_for_ttl_cache_hit<E: TestDsl + Sync>(
    executor: &E,
    component: &golem_common::model::component::ComponentDto,
    agent_id: &golem_common::model::agent::ParsedAgentKey,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let before = executor.oplog_max_index(worker_id).await?;
        let _ = executor
            .invoke_and_await_agent(component, agent_id, "read_only_with_ttl", data_value!())
            .await?;
        let entries = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
        let (started, _) = count_agent_invocation_pair_since(&entries, before);
        if started == 0 {
            return Ok(());
        }
        if Instant::now() > deadline {
            panic!("TTL cache did not populate within 5s");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t8-{unique_id}"));
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    wait_oplog_settled(&executor, &worker_id).await?;

    let before = executor.oplog_max_index(&worker_id).await?;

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

    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let (started, finished) = count_agent_invocation_pair_since(&entries, before);
    assert_eq!(
        started, 2,
        "no_cache: expected 2 Started entries, got {started}"
    );
    assert_eq!(
        finished, 2,
        "no_cache: expected 2 Finished entries, got {finished}"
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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t10-{unique_id}"));
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    wait_oplog_settled(&executor, &worker_id).await?;

    // Miss: must produce exactly one Started/Finished pair on the oplog.
    let before_miss = executor.oplog_max_index(&worker_id).await?;
    let _ = executor
        .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
        .await?;
    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let (miss_started, miss_finished) = count_agent_invocation_pair_since(&entries, before_miss);
    assert_eq!(miss_started, 1, "miss must produce one Started entry");
    assert_eq!(miss_finished, 1, "miss must produce one Finished entry");

    // Wait for the cache observer to populate, then verify a subsequent
    // cache-hit invocation writes nothing to the oplog.
    wait_for_cache_hit(&executor, &component, &agent_id, &worker_id).await?;

    let before_hit = executor.oplog_max_index(&worker_id).await?;
    let _ = executor
        .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
        .await?;
    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let (hit_started, hit_finished) = count_agent_invocation_pair_since(&entries, before_hit);
    assert_eq!(hit_started, 0, "hit must NOT produce a Started entry");
    assert_eq!(hit_finished, 0, "hit must NOT produce a Finished entry");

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
// `golem_common::cache::Cache::get_or_insert_simple` on the per-worker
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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

    let unique_id = context.redis_prefix();
    let agent_id = agent_key!(AGENT_TYPE, format!("t11-{unique_id}"));
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    wait_oplog_settled(&executor, &worker_id).await?;

    const N: usize = 8;

    let before = executor.oplog_max_index(&worker_id).await?;

    let mut handles = Vec::with_capacity(N);
    for _ in 0..N {
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        handles.push(tokio::spawn(async move {
            executor
                .invoke_and_await_agent(&component, &agent_id, "get_count", data_value!())
                .await
        }));
    }
    let mut results = Vec::with_capacity(N);
    for h in handles {
        let dv = h.await??.into_typed::<u64>()?;
        results.push(dv);
    }

    for r in &results {
        assert_eq!(*r, 0, "all concurrent reads must return the same value");
    }

    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let (started, finished) = count_agent_invocation_pair_since(&entries, before);
    assert_eq!(
        started, 1,
        "expected exactly 1 Started entry (concurrent Await misses coalesce); got {started}"
    );
    assert_eq!(
        finished, 1,
        "expected exactly 1 Finished entry (concurrent Await misses coalesce); got {finished}"
    );

    // A subsequent read must also be served from the cache.
    wait_for_cache_hit(&executor, &component, &agent_id, &worker_id).await?;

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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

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
    let cancelled = {
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(&component, &agent_id, "slow_read", data_value!(slow_ms))
                .await
        })
    };

    // Wait deterministically until the first request became the
    // coalescing owner: the oplog must show exactly one new
    // `AgentInvocationStarted` since the baseline and zero `Finished`.
    // Without this poll, a slow test machine could abort before the
    // request reached the coalescer and the second call would become the
    // actual owner — the test would still pass, but it would not be
    // exercising the cancellation path.
    let poll_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let (started, finished) = count_agent_invocation_pair_since(&entries, before);
        if started == 1 && finished == 0 {
            break;
        }
        if Instant::now() > poll_deadline {
            panic!(
                "first slow_read did not become coalescing owner within 5s: \
                 started={started}, finished={finished}"
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    cancelled.abort();
    let _ = cancelled.await;

    // A second Await with the same (method, args, caller, epoch) must
    // join the pending cache entry as a waiter and successfully receive
    // the value from the spawned owner — proving the spawned owner kept
    // running past caller abort. The timeout must comfortably exceed the
    // remaining `slow_ms` sleep, but a hung pending entry would block
    // forever without the cancellation-safe spawned owner.
    let result = tokio::time::timeout(
        Duration::from_secs(10),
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
    let (started, finished) = count_agent_invocation_pair_since(&entries, before);
    assert_eq!(
        started, 1,
        "exactly one slow_read invocation must reach the queue; the second \
         caller must coalesce as a waiter (got {started} Started)"
    );
    assert_eq!(
        finished, 1,
        "the spawned owner must complete the queued invocation even after \
         the original caller is aborted (got {finished} Finished)"
    );

    // And the cache must work normally afterwards.
    wait_for_cache_hit(&executor, &component, &agent_id, &worker_id).await?;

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
    use golem_common::model::IdempotencyKey;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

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
    wait_for_cache_hit(&executor, &component, &agent_id, &worker_id).await?;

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

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn r1_rpc_read_only_uses_cache_fast_path(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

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
    let r1 = executor
        .invoke_and_await_agent(
            &component,
            &caller_agent_id,
            "read_via_rpc",
            data_value!(target_str.clone()),
        )
        .await?
        .into_typed::<u64>()?;
    assert_eq!(r1, 0);

    // Wait for cache to populate on the target.
    wait_for_cache_hit(&executor, &component, &target_agent_id, &target_worker_id).await?;

    // Second RPC read must hit the target's cache: no new Started entry.
    let before = executor.oplog_max_index(&target_worker_id).await?;
    let r2 = executor
        .invoke_and_await_agent(
            &component,
            &caller_agent_id,
            "read_via_rpc",
            data_value!(target_str.clone()),
        )
        .await?
        .into_typed::<u64>()?;
    assert_eq!(r2, 0);
    let entries = executor
        .get_oplog(&target_worker_id, OplogIndex::INITIAL)
        .await?;
    let (started, _) = count_agent_invocation_pair_since(&entries, before);
    assert_eq!(
        started, 0,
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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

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
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let before = executor.oplog_max_index(&target_worker_id).await?;
        let warm = executor
            .invoke_and_await_agent(
                &component,
                &caller_agent_id,
                "read_via_rpc",
                data_value!(target_str.clone()),
            )
            .await?
            .into_typed::<u64>()?;
        assert_eq!(warm, 0);
        let entries = executor
            .get_oplog(&target_worker_id, OplogIndex::INITIAL)
            .await?;
        let (started, _) = count_agent_invocation_pair_since(&entries, before);
        if started == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "expected an RPC read-only cache hit within 5s for the calling agent"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let result = tokio::time::timeout(
        Duration::from_secs(5),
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
// `golem_common::cache::Cache::get_or_insert_simple`.

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn r3_rpc_parallel_reads_coalesce(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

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

    // Snapshot the target's oplog before triggering the parallel batch so we
    // can count exactly how many Started/Finished pairs landed on it.
    let before_target = executor.oplog_max_index(&target_worker_id).await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &caller_agent_id,
            "parallel_reads",
            data_value!(target_str.clone(), 8u32),
        )
        .await?
        .into_return_value()
        .expect("expected return value");

    let values = match &result {
        SchemaValue::List { elements } => elements.iter().map(as_u64).collect::<Vec<_>>(),
        other => panic!("expected a list, got {other:?}"),
    };
    assert!(!values.is_empty());
    for v in &values {
        assert_eq!(*v, 0);
    }

    let entries = executor
        .get_oplog(&target_worker_id, OplogIndex::INITIAL)
        .await?;
    let (started, finished) = count_agent_invocation_pair_since(&entries, before_target);
    assert_eq!(
        started, 1,
        "expected exactly 1 Started entry on the target (concurrent RPC Await misses coalesce); \
         got {started}"
    );
    assert_eq!(
        finished, 1,
        "expected exactly 1 Finished entry on the target; got {finished}"
    );

    // A subsequent RPC read must also be served from the target's cache.
    let before = executor.oplog_max_index(&target_worker_id).await?;
    let r = executor
        .invoke_and_await_agent(
            &component,
            &caller_agent_id,
            "read_via_rpc",
            data_value!(target_str.clone()),
        )
        .await?
        .into_typed::<u64>()?;
    assert_eq!(r, 0);
    let entries = executor
        .get_oplog(&target_worker_id, OplogIndex::INITIAL)
        .await?;
    let (started, _) = count_agent_invocation_pair_since(&entries, before);
    assert_eq!(
        started, 0,
        "follow-up RPC read must hit the target's read-only cache (got {started} new Started)"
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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;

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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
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
    wait_for_cache_hit(&executor, &component, &agent_id, &worker_id).await?;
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

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn coalesced_read_only_followers_persist_no_durable_entries(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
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

    let mut calls = Vec::new();
    for _ in 0..8 {
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        calls.push(tokio::spawn(async move {
            executor
                .invoke_and_await_agent(&component, &agent_id, "slow_read", data_value!(500u64))
                .await
        }));
    }
    for call in calls {
        assert_eq!(call.await??.into_typed::<u64>()?, 0);
    }
    wait_oplog_settled(&executor, &worker_id).await?;

    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let appended = entry_types_since(&entries, before);
    let (started, finished) = count_agent_invocation_pair_since(&entries, before);
    for (label, baseline, history) in [
        ("control", control_before, &control_entries),
        ("coalesced", before, &entries),
    ] {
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
    eprintln!(
        "READONLY_ENTRY_TYPES control={single_invocation_entries:?} coalesced={appended:?} started={started} finished={finished}"
    );
    assert_eq!((started, finished), (1, 1));
    assert_eq!(
        appended, single_invocation_entries,
        "coalesced followers must not persist durable aliases, keys, or queue entries"
    );

    Ok(())
}

/// The UUID of the invocation that a guest invocation ID names.
fn invocation_uuid(id: &str) -> uuid::Uuid {
    let (_, invocation) = id.split_once('.').expect("an invocation ID");
    invocation.parse().expect("an invocation UUID")
}

#[derive(Debug)]
struct SlowReadRun {
    invocation: uuid::Uuid,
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
                        invocation: call.invocation_id.0,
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

/// The number of `AgentInvocationStarted` entries of the invocation with this UUID.
fn starts_of_invocation(entries: &[PublicOplogEntryWithIndex], invocation: uuid::Uuid) -> usize {
    entries
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(started)
                if matches!(&started.invocation, PublicAgentInvocation::AgentMethodInvocation(call)
                    if call.invocation_id.0 == invocation))
        })
        .count()
}

/// The target's oplog once the invocation with this UUID has finished. A trigger returns when
/// the target accepts the invocation, before the target runs it.
async fn oplog_after_invocation_finished(
    executor: &golem_worker_executor_test_utils::TestWorkerExecutor,
    target: &OwnedAgentId,
    invocation: uuid::Uuid,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let entries = executor.get_oplog(target, OplogIndex::INITIAL).await?;
        let started = entries.iter().position(|entry| {
            matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(started)
                if matches!(&started.invocation, PublicAgentInvocation::AgentMethodInvocation(call)
                    if call.invocation_id.0 == invocation))
        });
        if let Some(started) = started
            && entries[started..]
                .iter()
                .any(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        {
            return Ok(entries);
        }
        if Instant::now() > deadline {
            anyhow::bail!("invocation {invocation} did not finish on {target} within 30s");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// After a restart of the executor, the caller rebuilds the handle of the triggered read from
/// its ID: it awaits the read's own result and then sees it completed.
async fn assert_triggered_read_is_reachable_after_a_restart(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    component: &golem_common::model::component::ComponentDto,
    caller_agent_id: &golem_common::model::agent::ParsedAgentKey,
    id: &str,
) -> anyhow::Result<()> {
    let executor = start(deps, context).await?;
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
    Ok(())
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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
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
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let before = executor.oplog_max_index(&target_worker_id).await?;
        let warm = executor
            .invoke_and_await_agent(
                &component,
                &caller_agent_id,
                "read_via_rpc",
                data_value!(target_str.clone()),
            )
            .await?
            .into_typed::<u64>()?;
        assert_eq!(warm, 0);
        let entries = executor
            .get_oplog(&target_worker_id, OplogIndex::INITIAL)
            .await?;
        if count_agent_invocation_pair_since(&entries, before).0 == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "expected an RPC read-only cache hit within 5s for the calling agent"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let id = executor
        .invoke_and_await_agent(
            &component,
            &caller_agent_id,
            "trigger_read",
            data_value!(target_str.clone()),
        )
        .await?
        .into_typed::<String>()?;
    let entries =
        oplog_after_invocation_finished(&executor, &target_worker_id, invocation_uuid(&id)).await?;
    assert_eq!(
        starts_of_invocation(&entries, invocation_uuid(&id)),
        1,
        "the triggered read runs as its own invocation instead of the cached result"
    );

    drop(executor);
    assert_triggered_read_is_reachable_after_a_restart(
        deps,
        &context,
        &component,
        &caller_agent_id,
        &id,
    )
    .await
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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_sdk_rust)
        .store()
        .await?;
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
    let triggered = invocation_uuid(&id);
    let entries = oplog_after_invocation_finished(&executor, &target_worker_id, triggered).await?;
    let accepted_at = entries
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::PendingAgentInvocation(pending)
                if matches!(&pending.invocation, PublicAgentInvocation::AgentMethodInvocation(call)
                    if call.invocation_id.0 == triggered) =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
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
        starts_of_invocation(&entries, triggered),
        1,
        "the triggered read runs as its own invocation instead of joining the awaited one"
    );

    drop(executor);
    assert_triggered_read_is_reachable_after_a_restart(
        deps,
        &context,
        &component,
        &caller_agent_id,
        &id,
    )
    .await
}

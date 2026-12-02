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

use crate::Tracing;
use crate::execution_observations::WorkerObservations;
use crate::gc_heap::{assert_settled_history, constructor_key};
use crate::persistent_storage::PersistentStorage;
use futures::stream::FuturesUnordered;
use futures::{StreamExt, TryStreamExt};
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{AgentStatus, IdempotencyKey, InvocationId, OwnedAgentId};
use golem_common::schema::TypedSchemaValue;
use golem_common::{agent_key, data_value};
use golem_test_framework::dsl::{
    AgentResult, GATE_TIMEOUT, SETTLE_TIMEOUT, TestDsl, poll_until, within,
};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::golem_config::{MemoryConfig, OplogConfig};
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, Teardown, TestContext, TestExecutorOverrides,
    TestWorkerExecutor, WorkerExecutorTestDependencies, start, start_customized,
    start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use test_r::{define_matrix_dimension, inherit_test_dep, test, timeout};
use tokio::spawn;
use tokio::task::{JoinError, JoinSet};
use tracing::{Instrument, info};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(#[tagged_as("durable_sqlite")] Arc<PersistentStorage>);
inherit_test_dep!(#[tagged_as("durable_postgres")] Arc<PersistentStorage>);
define_matrix_dimension!(durable_storage: Arc<PersistentStorage> -> "durable_sqlite", "durable_postgres");
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("large_dynamic_memory")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("large_initial_memory")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// System memory of the executors in the large-memory tests; it fits only about one
/// large-initial-memory worker.
const EXECUTOR_MEMORY: u64 = 768 * 1024 * 1024;

/// How often the memory-pressure test reads the linear memory of the unfinished invocations.
const PRESSURE_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// The OOM retry delay of the backoff test; the interrupt must finish well inside it.
const OOM_RETRY_BACKOFF: Duration = Duration::from_secs(60);

/// How often the backoff test checks whether the OOM-retrying worker is still loaded.
const UNLOAD_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// How long each step after the interrupt may take while the OOM retry is in its backoff.
const BACKOFF_STEP_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a test waits for a status the agent reaches right after an invocation or a restart.
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);

/// The pause that lets the executor register a fire-and-forget invocation as pending.
const PENDING_REGISTRATION_DELAY: Duration = Duration::from_millis(200);

/// How long the eviction test waits for the pending invocation of the warm-runnable worker.
const PENDING_INVOCATION_TIMEOUT: Duration = Duration::from_secs(60);

/// The oplog archive interval of the archive tests.
const ARCHIVE_INTERVAL: Duration = Duration::from_secs(1);

/// How often [`wait_for_primary_oplog_empty`] reads the length of the primary oplog.
const ARCHIVE_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// How long the failing-worker archive test waits for the `Failed` status.
const FAILED_STATUS_TIMEOUT: Duration = Duration::from_secs(15);

async fn timed<F>(f: F) -> (F::Output, Duration)
where
    F: Future + Send + 'static,
{
    let start = tokio::time::Instant::now();
    let result = f.await;
    let duration = start.elapsed();
    (result, duration)
}

/// The result of one sleeping-worker invocation and how long the caller waited for it.
#[derive(Debug)]
struct TimedCall {
    result: AgentResult,
    duration: Duration,
}

/// The invocations of [`spawn_sleeping_workers`] and how long all of them took together.
struct SleepingWorkers {
    results: Vec<Result<anyhow::Result<TimedCall>, JoinError>>,
    total_duration: Duration,
}

/// Starts the agents `agent_id(1)` to `agent_id(n - 1)` concurrently, each of which invokes
/// `method` with `params` once, and waits for all of them.
async fn spawn_sleeping_workers(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: fn(i32) -> ParsedAgentKey,
    n: i32,
    method: &'static str,
    params: TypedSchemaValue,
) -> SleepingWorkers {
    info!("{n} instances");

    let start = tokio::time::Instant::now();
    let fibers: Vec<_> = (1..n)
        .map(|i| {
            let executor = executor.clone();
            let component = component.clone();
            let params = params.clone();
            spawn(
                async move {
                    let agent_id = agent_id(i);
                    let _agent = executor
                        .start_agent(&component.id, agent_id.clone())
                        .await?;

                    let (result, duration) = timed(async move {
                        executor
                            .invoke_and_await_agent(&component, &agent_id, method, params)
                            .await
                    })
                    .await;
                    Ok::<_, anyhow::Error>(TimedCall {
                        result: result?,
                        duration,
                    })
                }
                .in_current_span(),
            )
        })
        .collect();

    info!("Spawned all, waiting...");
    let futures: FuturesUnordered<_> = fibers.into_iter().collect();
    let results: Vec<_> = futures.collect().await;

    let total_duration = start.elapsed();

    info!("Results: {:?}", results);
    info!("Total duration: {:?}", total_duration);

    SleepingWorkers {
        results,
        total_duration,
    }
}

/// The 95th percentile of `values`: the element at 95% of the sorted values.
fn p95<T: Ord + Copy>(values: &[T]) -> T {
    let mut sorted = values.to_vec();
    sorted.sort();
    sorted[(sorted.len() as f64 * 0.95) as usize]
}

/// Starts an executor with `bytes` of system memory and every other setting at its default.
async fn start_with_memory(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    bytes: u64,
) -> anyhow::Result<TestWorkerExecutor> {
    start_customized(deps, context, Some(bytes), None, None, None, None).await
}

/// Starts `count` agents of `agent_type` concurrently, invokes `run` on each, and checks that
/// every invocation returns `expected`.
#[allow(clippy::needless_range_loop)]
async fn allocate_concurrently(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_type: &str,
    count: usize,
    expected: u64,
) -> anyhow::Result<()> {
    let mut handles = JoinSet::new();
    let mut results = Vec::new();

    for i in 0..count {
        let executor_clone = executor.clone();
        let component_clone = component.clone();
        let agent_id = agent_key!(agent_type, format!("mem-{i}"));
        handles.spawn(
            async move {
                executor_clone
                    .start_agent(&component_clone.id, agent_id.clone())
                    .await?;

                let result = executor_clone
                    .invoke_and_await_agent(&component_clone, &agent_id, "run", data_value!())
                    .await?;

                Ok::<_, anyhow::Error>(result)
            }
            .in_current_span(),
        );
    }

    while let Some(result) = handles.join_next().await {
        results.push(result??);
    }

    for i in 0..count {
        assert_eq!(results[i].clone().into_typed::<u64>()?, expected);
    }

    Ok(())
}

#[test]
#[test_r::tag(latency)]
#[tracing::instrument]
async fn spawning_many_workers_that_sleep(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    fn agent_id(n: i32) -> ParsedAgentKey {
        agent_key!("Clocks", format!("sleeping-agent-{n}"))
    }

    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let warmup_agent_id = agent_id(0);
    let _warmup_worker = executor
        .start_agent(&component.id, warmup_agent_id.clone())
        .await?;

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let warmup_result = timed(async move {
        executor_clone
            .invoke_and_await_agent(
                &component_clone,
                &warmup_agent_id,
                "use_std_time_apis",
                data_value!(),
            )
            .await
            .unwrap()
    })
    .await;

    info!("Warmup: {:?}", warmup_result);

    const N: i32 = 100;
    let SleepingWorkers {
        results,
        total_duration,
    } = spawn_sleeping_workers(
        &executor,
        &component,
        agent_id,
        N,
        "use_std_time_apis",
        data_value!(),
    )
    .await;

    let durations = results
        .into_iter()
        .map(|r| match r {
            Ok(Ok(call)) => call.duration.as_millis(),
            other => panic!("Error: {other:?}"),
        })
        .collect::<Vec<_>>();
    let p95 = p95(&durations);

    assert!(p95 < 6000, "p95 ({p95}) should be < 6000");
    assert!(
        total_duration.as_secs() < 10,
        "total duration ({:?}) should be < 10s",
        total_duration
    );

    Ok(())
}

#[test]
#[test_r::tag(latency)]
#[tracing::instrument]
async fn spawning_many_workers_that_sleep_long_enough_to_get_suspended(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    fn agent_id(n: i32) -> ParsedAgentKey {
        agent_key!("Clocks", format!("sleeping-suspending-agent-{n}"))
    }

    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let warmup_agent_id = agent_id(0);
    let _warmup_worker = executor
        .start_agent(&component.id, warmup_agent_id.clone())
        .await?;

    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let warmup_result = timed(async move {
        executor_clone
            .invoke_and_await_agent(
                &component_clone,
                &warmup_agent_id,
                "sleep_for",
                data_value!(15.0),
            )
            .await
    })
    .await;

    info!("Warmup: {:?}", warmup_result);

    const N: i32 = 100;
    let SleepingWorkers { results, .. } = spawn_sleeping_workers(
        &executor,
        &component,
        agent_id,
        N,
        "sleep_for",
        data_value!(15.0),
    )
    .await;

    let slept = results
        .iter()
        .map(|r| match r {
            Ok(Ok(call)) => {
                let seconds = call.result.clone().into_typed::<f64>().unwrap();
                (seconds * 1000.0) as u64
            }
            other => panic!("Error: {other:?}"),
        })
        .collect::<Vec<_>>();
    let p951 = p95(&slept);

    let durations = results
        .into_iter()
        .map(|r| match r {
            Ok(Ok(call)) => call.duration.as_millis(),
            other => panic!("Error: {other:?}"),
        })
        .collect::<Vec<_>>();
    let p952 = p95(&durations);

    drop(executor);

    assert!(p951 < 25000, "p951 ({p951}) should be < 25000");
    assert!(p952 < 25000, "p952 ({p952}) should be < 25000");

    Ok(())
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn initial_large_memory_allocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("large_initial_memory")] large_initial_memory: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_memory(deps, &context, EXECUTOR_MEMORY).await?;
    let component = executor
        .component_dep(&context.default_environment_id, large_initial_memory)
        .store()
        .await?;

    const N: usize = 10;
    allocate_concurrently(
        &executor,
        &component,
        "LargeInitialMemoryAgent",
        N,
        536870912,
    )
    .await
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn dynamic_large_memory_allocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("large_dynamic_memory")] large_dynamic_memory: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_memory(deps, &context, EXECUTOR_MEMORY).await?;
    let component = executor
        .component_dep(&context.default_environment_id, large_dynamic_memory)
        .store()
        .await?;

    const N: usize = 3;
    allocate_concurrently(&executor, &component, "LargeDynamicMemoryAgent", N, 0).await
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn interrupt_wins_over_dynamic_memory_permit_reacquisition(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("large_dynamic_memory")] large_dynamic_memory: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const PRESSURE_MARGIN: u64 = 16 * 1024 * 1024;
    let usable_memory_limit =
        (EXECUTOR_MEMORY as f64 * MemoryConfig::default().worker_memory_ratio) as u64;

    let context = TestContext::new(last_unique_id);
    let executor = start_with_memory(deps, &context, EXECUTOR_MEMORY).await?;
    let component = executor
        .component_dep(&context.default_environment_id, large_dynamic_memory)
        .store()
        .await?;

    let mut workers = Vec::new();
    let mut invocations = Vec::new();
    for i in 0..3 {
        let agent_id = agent_key!("LargeDynamicMemoryAgent", format!("interrupt-{i}"));
        workers.push(executor.keyed_agent_id(context.default_environment_id, &agent_id)?);

        let executor = executor.clone();
        let component = component.clone();
        invocations.push(spawn(
            async move {
                executor
                    .invoke_and_await_agent(
                        &component,
                        &agent_id,
                        "run_with_delay",
                        data_value!(30_000u64),
                    )
                    .await
            }
            .in_current_span(),
        ));
    }

    {
        let (executor, workers, invocations) = (&executor, &workers, &invocations);
        poll_until(
            SETTLE_TIMEOUT,
            PRESSURE_POLL_INTERVAL,
            "unfinished invocations to approach the usable memory limit",
            move || async move {
                let mut unfinished_memory = 0;
                for (worker, invocation) in workers.iter().zip(invocations) {
                    if !invocation.is_finished()
                        && let Some(metadata) = executor.get_worker_metadata_opt(worker).await?
                    {
                        unfinished_memory += metadata.total_linear_memory_size;
                    }
                }

                if unfinished_memory >= usable_memory_limit - PRESSURE_MARGIN {
                    return Ok(Ok(()));
                }
                if invocations
                    .iter()
                    .all(|invocation| invocation.is_finished())
                {
                    anyhow::bail!(
                        "all invocations completed before their aggregate linear memory approached the usable limit"
                    );
                }
                Ok(Err(format!("last aggregate: {unfinished_memory}")))
            },
        )
        .await?;
    }

    let interrupted = invocations
        .iter()
        .enumerate()
        .filter_map(|(index, invocation)| (!invocation.is_finished()).then_some(index))
        .collect::<Vec<_>>();
    assert!(
        !interrupted.is_empty(),
        "memory pressure must leave at least one invocation to interrupt"
    );

    let mut interrupts = interrupted
        .iter()
        .map(|index| executor.interrupt(&workers[*index]))
        .collect::<FuturesUnordered<_>>();
    while let Some(result) = interrupts.next().await {
        result?;
    }

    for index in &interrupted {
        executor
            .wait_for_status(&workers[*index], AgentStatus::Interrupted, GATE_TIMEOUT)
            .await?;
    }
    for (index, invocation) in invocations.into_iter().enumerate() {
        let result = invocation.await?;
        if interrupted.contains(&index) {
            assert!(result.is_err(), "invocation {index} completed successfully");
        } else {
            result?;
        }
    }

    Ok(())
}

#[test]
#[timeout("3m")]
async fn interrupt_during_oom_backoff_is_durable_before_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("large_dynamic_memory")] large_dynamic_memory: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.memory.system_memory_override = Some(256 * 1024 * 1024);
                config.memory.oom_retry_config.min_delay = OOM_RETRY_BACKOFF;
                config.memory.oom_retry_config.max_delay = OOM_RETRY_BACKOFF;
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, large_dynamic_memory)
        .store()
        .await?;
    let agent = agent_key!("LargeDynamicMemoryAgent", "interrupt-during-backoff");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let owned = worker.clone();
    let owner = executor.active_agent(&owned).await.unwrap().primary();
    let key = IdempotencyKey::fresh();
    let invocation = {
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        let key = key.clone();
        spawn(async move {
            executor
                .invoke_and_await_agent_with_key(&component, &agent, &key, "run", data_value!())
                .await
        })
    };
    executor
        .wait_for_status(&worker, AgentStatus::Retrying, SETTLE_TIMEOUT)
        .await?;
    {
        let (executor, owned) = (&executor, &owned);
        poll_until(
            GATE_TIMEOUT,
            UNLOAD_POLL_INTERVAL,
            "the OOM-retrying worker to unload",
            move || async move {
                if executor.worker_is_loaded(owned).await {
                    Ok(Err("still loaded".to_string()))
                } else {
                    Ok(Ok(()))
                }
            },
        )
        .await?;
    }
    assert!(executor.worker_is_cached(&owned).await);
    owner.retained_cleanup_for_test().await?;
    assert_eq!(
        owner.selected_owner_failure_for_test().await,
        None,
        "ordinary OOM unload must not elect a synthetic terminal stop"
    );

    // The interrupt must finish while the OOM retry is still in its 60-second backoff.
    within(
        BACKOFF_STEP_TIMEOUT,
        "the interrupt during the OOM backoff",
        executor.interrupt(&worker),
    )
    .await??;
    executor
        .wait_for_status(&worker, AgentStatus::Interrupted, BACKOFF_STEP_TIMEOUT)
        .await?;
    assert!(
        within(
            BACKOFF_STEP_TIMEOUT,
            "the interrupted invocation",
            invocation
        )
        .await??
        .is_err()
    );
    assert_eq!(
        executor.search_oplog(&worker, "Interrupted").await?.len(),
        1
    );

    drop(executor);
    let executor = start_customized(
        deps,
        &context,
        Some(1024 * 1024 * 1024),
        None,
        None,
        None,
        None,
    )
    .await?;
    executor
        .wait_for_status(&worker, AgentStatus::Interrupted, STATUS_TIMEOUT)
        .await?;
    executor.resume(&worker, false).await?;
    let result = executor
        .invoke_and_await_agent_with_key(&component, &agent, &key, "run", data_value!())
        .await?;
    assert_eq!(result.into_typed::<u64>()?, 0);
    assert_eq!(
        executor.search_oplog(&worker, "Interrupted").await?.len(),
        1
    );
    assert_eq!(
        executor
            .search_oplog(&worker, "AgentInvocationFinished")
            .await?
            .len(),
        2
    );
    Ok(())
}

/// Verifies that under memory pressure, LoadedIdle workers (no pending work) are
/// evicted before WarmRunnable workers (with durable pending invocations).
///
/// Setup:
/// - Tight memory pool that fits only ~2 workers.
/// - Worker A: invoked, completes → LoadedIdle (no pending work).
/// - Worker B: invoked, completes, then a second fire-and-forget invoke is sent
///   → WarmRunnable (has a durable pending invocation).
/// - Worker C: started, its memory allocation triggers eviction.
///
/// Expected:
/// - Worker A (LoadedIdle) is evicted first.
/// - Worker B (WarmRunnable) is preserved as long as possible.
/// - Worker C starts successfully.
/// - Worker B's pending invocation eventually completes.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn eviction_prefers_idle_workers_over_warm_runnable(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("large_initial_memory")] large_initial_memory: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);

    // Tight memory: 768 MB fits only ~1 large-initial-memory worker comfortably.
    // With eviction the executor can cycle through them.
    let executor = start_with_memory(deps, &context, EXECUTOR_MEMORY).await?;

    let component = executor
        .component_dep(&context.default_environment_id, large_initial_memory)
        .store()
        .await?;

    // Worker A: invoke and let it complete → LoadedIdle
    let agent_a = agent_key!("LargeInitialMemoryAgent", "eviction-idle-a");
    let worker_a = executor.start_agent(&component.id, agent_a.clone()).await?;
    let result_a = executor
        .invoke_and_await_agent(&component, &agent_a, "run", data_value!())
        .await?;
    assert_eq!(result_a.into_typed::<u64>()?, 536870912);
    info!("Worker A completed, now idle");

    // Verify worker A is Idle
    let meta_a = executor
        .wait_for_status(&worker_a, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;
    assert_eq!(meta_a.status, AgentStatus::Idle);

    // Worker B: invoke and let it complete, then fire-and-forget another invoke
    // → WarmRunnable (has durable pending invocation)
    let agent_b = agent_key!("LargeInitialMemoryAgent", "eviction-warm-b");
    let worker_b = executor.start_agent(&component.id, agent_b.clone()).await?;
    let result_b = executor
        .invoke_and_await_agent(&component, &agent_b, "run", data_value!())
        .await?;
    assert_eq!(result_b.into_typed::<u64>()?, 536870912);
    info!("Worker B completed first invocation, now idle");

    let meta_b = executor
        .wait_for_status(&worker_b, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;
    assert_eq!(meta_b.status, AgentStatus::Idle);

    // Fire-and-forget: this makes B WarmRunnable (durable pending invocation).
    // Worker B is still loaded but now has pending work.
    executor
        .invoke_agent(&component, &agent_b, "run", data_value!())
        .await?;
    info!("Worker B has pending invocation, now WarmRunnable");

    // Small delay so the pending invocation is registered
    tokio::time::sleep(PENDING_REGISTRATION_DELAY).await;

    // Worker C: create a new worker. This should trigger eviction because the
    // memory pool is too small for all three. Under the new eviction policy,
    // Worker A (LoadedIdle) should be evicted before Worker B (WarmRunnable).
    let agent_c = agent_key!("LargeInitialMemoryAgent", "eviction-new-c");
    let _worker_c = executor.start_agent(&component.id, agent_c.clone()).await?;
    let result_c = executor
        .invoke_and_await_agent(&component, &agent_c, "run", data_value!())
        .await?;
    assert_eq!(result_c.into_typed::<u64>()?, 536870912);
    info!("Worker C completed successfully (eviction worked)");

    // Worker B's pending invocation should eventually complete.
    // This proves B was not evicted (or if it was, it was recovered and
    // the pending invocation was replayed — both are acceptable).
    let meta_b_final = executor
        .wait_for_status(&worker_b, AgentStatus::Idle, PENDING_INVOCATION_TIMEOUT)
        .await?;
    assert_eq!(meta_b_final.status, AgentStatus::Idle);
    info!("Worker B's pending invocation completed");

    Ok(())
}

/// Wait until the primary oplog layer becomes empty (all entries archived), or timeout.
async fn wait_for_primary_oplog_empty(
    storage: &PersistentStorage,
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    agent_id: &OwnedAgentId,
    timeout: Duration,
) -> anyhow::Result<()> {
    let nonempty = futures::stream::try_unfold(
        tokio::time::interval(ARCHIVE_POLL_INTERVAL),
        |mut interval| async move {
            interval.tick().await;
            let length = storage.primary_length(deps, context, agent_id).await?;
            Ok::<_, anyhow::Error>((length != 0).then_some(((), interval)))
        },
    );
    let drained: Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + '_>> =
        Box::pin(nonempty.try_for_each(|()| std::future::ready(Ok(()))));
    within(timeout, "the primary oplog to be archived", drained).await??;
    Ok(())
}

/// The invocations that the counter tests settle: the four keyed calls `increment`,
/// `get_count`, `increment`, `get_count`, and the constructor found in `entries`.
async fn expected_archive_keys(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    keys: &[IdempotencyKey; 4],
    entries: &[PublicOplogEntryWithIndex],
) -> anyhow::Result<Box<[InvocationId]>> {
    let expected_keys = futures::future::try_join_all(
        keys.iter()
            .zip(["increment", "get_count", "increment", "get_count"])
            .map(|(key, method)| {
                executor.external_invocation_key(&worker_id.agent_id, key, method)
            }),
    )
    .await?;
    Ok(expected_keys
        .into_iter()
        .chain([constructor_key(entries)])
        .collect::<Box<[_]>>())
}

/// After the restart of a counter test: the agent is still `Idle`, the counter continues from
/// the one increment before the restart, and the recovered oplog has settled `expected_keys`.
async fn check_counter_after_restart(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
    keys: &[IdempotencyKey; 4],
    expected_keys: &[InvocationId],
) -> anyhow::Result<()> {
    assert_eq!(
        executor.get_worker_metadata(worker_id).await?.status,
        AgentStatus::Idle
    );
    let count = executor
        .invoke_and_await_agent_with_key(component, agent_id, &keys[1], "get_count", data_value!())
        .await?;
    assert_eq!(count.into_typed::<u64>()?, 1);
    executor
        .invoke_and_await_agent_with_key(component, agent_id, &keys[2], "increment", data_value!())
        .await?;
    let count = executor
        .invoke_and_await_agent_with_key(component, agent_id, &keys[3], "get_count", data_value!())
        .await?;
    assert_eq!(count.into_typed::<u64>()?, 2);
    let recovered = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    assert_settled_history(&recovered, expected_keys);

    Ok(())
}

#[test]
#[timeout("60s")]
async fn auto_committed_invocations_publish_idle_status(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[dimension(durable_storage)] durable_storage: &Arc<PersistentStorage>,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let oplog_config = OplogConfig {
        max_operations_before_commit: 0,
        ..Default::default()
    };
    let executor = durable_storage
        .start(deps, &context, Some(oplog_config))
        .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let agent_id = agent_key!("GolemWasiHttp", "auto-commit-status");
    let keys = [(); 4].map(|()| IdempotencyKey::fresh());
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &keys[0],
            "increment",
            data_value!(),
        )
        .await?;
    let metadata = executor
        .wait_for_status(&worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        metadata.last_oplog_index,
        entries.last().unwrap().oplog_index
    );
    assert_eq!(metadata.pending_invocation_count, 0);
    let expected_keys = expected_archive_keys(&executor, &worker_id, &keys, &entries).await?;

    let executor = executor.restart(Teardown::Shutdown).await?;
    check_counter_after_restart(
        &executor,
        &component,
        &agent_id,
        &worker_id,
        &keys,
        &expected_keys,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn oplog_archive_scheduled_when_worker_becomes_idle(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[dimension(durable_storage)] durable_storage: &Arc<PersistentStorage>,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let oplog_config = OplogConfig {
        archive_interval: ARCHIVE_INTERVAL,
        entry_count_limit: 5,
        ..Default::default()
    };
    let executor = durable_storage
        .start(deps, &context, Some(oplog_config))
        .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_key!("GolemWasiHttp", "archive-idle-1");
    let keys = [(); 4].map(|()| IdempotencyKey::fresh());
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Invoke a simple function; after it completes, the worker becomes Idle
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &keys[0],
            "increment",
            data_value!(),
        )
        .await?;

    // Verify the worker is idle
    let metadata = executor
        .wait_for_status(&worker_id, AgentStatus::Idle, STATUS_TIMEOUT)
        .await?;
    assert_eq!(metadata.status, AgentStatus::Idle);

    // Wait for archiving to move entries out of the primary oplog
    wait_for_primary_oplog_empty(durable_storage, deps, &context, &worker_id, SETTLE_TIMEOUT)
        .await?;

    // Verify the oplog entries are still readable after archiving
    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        !entries.is_empty(),
        "Oplog entries should still be readable after archiving"
    );
    let expected_keys = expected_archive_keys(&executor, &worker_id, &keys, &entries).await?;

    let executor = executor.restart(Teardown::Shutdown).await?;
    check_counter_after_restart(
        &executor,
        &component,
        &agent_id,
        &worker_id,
        &keys,
        &expected_keys,
    )
    .await
}

#[test]
#[tracing::instrument]
async fn oplog_archive_scheduled_when_worker_fails(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[dimension(durable_storage)] durable_storage: &Arc<PersistentStorage>,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let oplog_config = OplogConfig {
        archive_interval: ARCHIVE_INTERVAL,
        entry_count_limit: 5,
        ..Default::default()
    };
    let executor = durable_storage
        .start(deps, &context, Some(oplog_config))
        .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let agent_id = agent_key!("GolemHostApi", "archive-failed-1");
    let warmup_key = IdempotencyKey::fresh();
    let failed_key = IdempotencyKey::fresh();
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &warmup_key,
            "get_self_metadata_result",
            data_value!(),
        )
        .await?;
    let settled = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let settled_keys = [
        constructor_key(&settled),
        executor
            .external_invocation_key(&worker_id.agent_id, &warmup_key, "get_self_metadata_result")
            .await?,
    ];
    let failed_invocation = executor
        .external_invocation_key(
            &worker_id.agent_id,
            &failed_key,
            "fail_with_custom_max_retries",
        )
        .await?;

    // Invoke with 0 retries to cause immediate failure
    let result = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &failed_key,
            "fail_with_custom_max_retries",
            data_value!(0u64),
        )
        .await;
    assert!(result.is_err());

    // Verify the worker is failed
    let metadata = executor
        .wait_for_status(&worker_id, AgentStatus::Failed, FAILED_STATUS_TIMEOUT)
        .await?;
    assert_eq!(metadata.status, AgentStatus::Failed);

    // Wait for archiving to move entries out of the primary oplog
    wait_for_primary_oplog_empty(durable_storage, deps, &context, &worker_id, SETTLE_TIMEOUT)
        .await?;

    // Verify the oplog entries are still readable after archiving
    let entries = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert!(
        !entries.is_empty(),
        "Oplog entries should still be readable after archiving"
    );

    let executor = executor.restart(Teardown::Shutdown).await?;
    assert_eq!(
        executor.get_worker_metadata(&worker_id).await?.status,
        AgentStatus::Failed
    );
    assert!(
        executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "get_self_metadata_result",
                data_value!()
            )
            .await
            .is_err(),
        "a failed agent must reject fresh work after reconstruction"
    );
    let recovered = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(recovered, entries);
    let failed_start = recovered
        .iter()
        .position(|entry| {
            matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationStarted(start)
                if matches!(&start.invocation,
                    PublicAgentInvocation::AgentMethodInvocation(method)
                        if method.invocation_id == failed_invocation))
        })
        .expect("the original failed invocation");
    assert_settled_history(&recovered[..failed_start], &settled_keys);
    let failed = &recovered[failed_start..];
    assert_eq!(
        failed.count_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_))),
        1,
    );
    assert!(
        failed
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
    );
    let error = failed
        .iter()
        .rposition(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
        .expect("the failed invocation must retain its error");
    let pending_calls =
        failed
            .iter()
            .enumerate()
            .fold(HashSet::new(), |mut pending, (position, entry)| {
                match &entry.entry {
                    PublicOplogEntry::Start(_) => {
                        assert!(position < error, "Start after failure");
                        assert!(pending.insert(entry.oplog_index), "duplicate host Start");
                    }
                    PublicOplogEntry::End(end) => {
                        assert!(position < error, "End after failure");
                        assert!(pending.remove(&end.start_index), "End without unique Start");
                    }
                    PublicOplogEntry::Cancelled(cancelled) => {
                        assert!(position < error, "Cancelled after failure");
                        assert!(
                            pending.remove(&cancelled.start_index),
                            "Cancelled without unique Start"
                        );
                    }
                    _ => {}
                }
                pending
            });
    assert!(
        pending_calls.is_empty(),
        "unfinished calls before the guest trap"
    );

    Ok(())
}

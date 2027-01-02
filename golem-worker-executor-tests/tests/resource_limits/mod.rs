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

test_r::tag_suite!(snapshots, group5);
test_r::tag_suite!(stop_cause, group5);

mod snapshots;
mod stop_cause;

use crate::Tracing;
use crate::execution_observations::WorkerObservations;
use axum::Router;
use axum::routing::{get, post};
use futures::FutureExt;
use golem_api_grpc::proto::golem::workerexecutor::v1::create_worker_response;
use golem_common::model::agent::{InvocationFreshnessDisposition, ParsedAgentKey};
use golem_common::model::component::ComponentDto;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::{AgentError, OplogEntry, OplogIndex};
use golem_common::model::{AgentStatus, InterruptKind, OwnedAgentId, Timestamp};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::dsl::{GATE_TIMEOUT, TestDsl, spin_until, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_worker_executor::durable_host::tool::ToolOwnerFailureMetadata;
use golem_worker_executor::services::active_agents::ConcurrentAgentPermit;
use golem_worker_executor::services::golem_config::FilesystemStorageMode;
use golem_worker_executor::services::oplog::TEST_READ;
use golem_worker_executor::services::{HasOplog, UsesAllDeps};
use golem_worker_executor::worker::{CreateIntent, EvictionClass, NewOwner, Worker};
use golem_worker_executor::workerctx::default::Context;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, TestContext, TestExecutorOverrides, TestWorkerExecutor,
    WorkerExecutorTestDependencies, start_with_concurrent_agent_limit,
    start_with_concurrent_agent_limit_and_overrides, start_with_invocation_limits,
    start_with_overrides, start_with_table_limit,
};
use golem_worker_executor_test_utils::{assert_worker_error, callers};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::io::AsyncReadExt;
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinHandle;

/// How long a test waits for a stop receipt, a permit hand-over, a scheduler enqueue or an
/// unload that follows at once from a step of the test.
const HANDOVER_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a test waits before it checks that a contested start or create is still pending.
const PENDING_CHECK_DELAY: Duration = Duration::from_millis(250);

/// How long the RPC through a terminating callee may take under the concurrent-agent limit.
const RPC_PROGRESS_TIMEOUT: Duration = Duration::from_secs(45);

/// How long a waiting agent may take to start after an idle agent releases its permit; well
/// beyond what starting a counter agent takes.
const IDLE_RELEASE_TIMEOUT: Duration = Duration::from_secs(15);

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("http_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("large_dynamic_memory")]
    PrecompiledComponent
);

/// An executor with one concurrent-agent slot, the counter component and a started seed agent
/// whose worker gives access to the executor's dependencies. The fields drop in declaration
/// order, so the seed worker drops before the executor.
struct PermitPressure {
    seed: Arc<Worker<Context>>,
    seed_id: OwnedAgentId,
    component: ComponentDto,
    executor: TestWorkerExecutor,
}

/// A target worker created suspended through the seed's dependencies.
struct SuspendedTarget {
    id: OwnedAgentId,
    worker: Arc<Worker<Context>>,
}

impl PermitPressure {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        agent_counters: &PrecompiledComponent,
        seed: ParsedAgentKey,
    ) -> anyhow::Result<Self> {
        let executor = start_with_concurrent_agent_limit(deps, context, 1).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_counters)
            .store()
            .await?;
        let seed_id = executor.start_agent(&component.id, seed).await?;
        let seed = executor
            .production_active_agent(&seed_id)
            .await
            .unwrap()
            .primary();
        Ok(Self {
            seed,
            seed_id,
            component,
            executor,
        })
    }

    /// Takes the only account permit under the seed's agent id.
    async fn holder_permit(&self) -> ConcurrentAgentPermit {
        self.executor
            .acquire_account_concurrent_agent_permit(self.seed_id.agent_id)
            .await
    }

    /// Creates `name` as a suspended worker without starting it.
    async fn suspended_target(
        &self,
        context: &TestContext,
        name: &ParsedAgentKey,
    ) -> anyhow::Result<SuspendedTarget> {
        let id = self
            .executor
            .keyed_agent_id(context.default_environment_id, name)?;
        let worker = Worker::get_or_create_suspended_with_freshness(
            self.seed.all(),
            &id,
            None,
            vec![],
            None,
            None,
            &InvocationContextStack::fresh(),
            callers::anonymous(),
            InvocationFreshnessDisposition::MayExist,
            CreateIntent::Create {
                ancestors: Default::default(),
                parent_invocation: None,
                owner: NewOwner::keyed(self.component.id, name.clone()),
                idempotency_key: None,
                exclusive: false,
            },
        )
        .await?;
        Ok(SuspendedTarget { id, worker })
    }
}

/// A local HTTP server whose `/poll` handler signals `entered` and then blocks until the test
/// adds a permit to `release`. `HttpClient2.start_polling` polls `GET /poll` until the body
/// equals "done", so withholding the permit keeps the polling agent Running, not evictable and
/// holding its permit for as long as needed.
///
/// A zero-permit semaphore is used rather than a Notify so the release is not sensitive to
/// whether the request's waiter is registered before the release call: a permit added before
/// the handler reaches `acquire` is simply waiting for it. The handler consumes one permit
/// permanently, so a single added permit releases exactly one poll, not a recycled one.
struct GatedPollServer {
    /// Serves `/poll` until the fixture drops.
    _server: LocalHttpServer,
    port: u16,
    release: Arc<Semaphore>,
    entered: Arc<Notify>,
}

impl GatedPollServer {
    async fn start() -> anyhow::Result<Self> {
        let release = Arc::new(Semaphore::new(0));
        let entered = Arc::new(Notify::new());
        let route = Router::new().route(
            "/poll",
            get({
                let release = release.clone();
                let entered = entered.clone();
                move || {
                    let release = release.clone();
                    let entered = entered.clone();
                    async move {
                        entered.notify_one();
                        release
                            .acquire()
                            .await
                            .expect("gate semaphore closed")
                            .forget();
                        "done".to_string()
                    }
                }
            }),
        );
        let server = LocalHttpServer::serve(route).await?;
        let port = server.port();
        Ok(Self {
            _server: server,
            port,
            release,
            entered,
        })
    }
}

/// Starts `agent` in a background task, waits [`PENDING_CHECK_DELAY`] and asserts that the
/// start is still pending, which proves the start contends for the permit.
async fn start_in_background_and_check_pending(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent: &ParsedAgentKey,
    message: &str,
) -> JoinHandle<anyhow::Result<OwnedAgentId>> {
    let executor = executor.clone();
    let component_id = component.id;
    let agent = agent.clone();
    let start = tokio::spawn(async move { executor.start_agent(&component_id, agent).await });
    tokio::time::sleep(PENDING_CHECK_DELAY).await;
    assert!(!start.is_finished(), "{message}");
    start
}

async fn production_context_memory_admission_is_isolated_from_shared_rss(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    pinned_limit: Option<u64>,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_concurrent_agent_limit_and_overrides(
        deps,
        &context,
        1,
        TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                config.memory.system_memory_override = pinned_limit;
                config.memory.enable_measured_admission = true;
                // Zero headroom exposes accidental RSS admission without large allocations.
                config.memory.worker_memory_ratio = if pinned_limit.is_some() { 1.0 } else { 0.0 };
                config.memory.component_size_coefficient = 0.0;
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let worker_id = within(
        GATE_TIMEOUT,
        "in-process admission must not charge unrelated process RSS",
        executor.start_agent(
            &component.id,
            agent_key!("Networking", "admission-isolation"),
        ),
    )
    .await??;
    executor
        .wait_for_status(&worker_id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("30s")]
#[test_r::tag(group5)]
async fn production_context_memory_admission_is_isolated_from_shared_rss_unpinned(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    production_context_memory_admission_is_isolated_from_shared_rss(
        last_unique_id,
        deps,
        host_api_tests,
        None,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("30s")]
#[test_r::tag(group5)]
async fn production_context_memory_admission_is_isolated_from_shared_rss_pinned(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    production_context_memory_admission_is_isolated_from_shared_rss(
        last_unique_id,
        deps,
        host_api_tests,
        Some(32 * 1024 * 1024),
    )
    .await
}

/// The `it_agent_counters_release` component has a static function table with
/// 275 entries. Setting the limit well above that (1000) ensures normal
/// invocations are unaffected by the table limit enforcement.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn table_within_limit_succeeds(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    // Limit is 1000, component table is 275 — well within the limit.
    let executor = start_with_table_limit(deps, &context, 1000).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let agent_id = agent_key!("Counter", "table-limit-ok-1");
    executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Normal invocation should succeed with a generous table limit.
    executor
        .invoke_and_await_agent(&component, &agent_id, "increment", data_value!())
        .await?;

    Ok(())
}

/// After a worker fails to start due to ExceededTableLimit, attempting to
/// create the same agent again should also fail (it's not retriable — the
/// component simply cannot be instantiated with this table limit).
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn table_exceeding_limit_not_retried(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_table_limit(deps, &context, 100).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let agent_id = agent_key!("Counter", "table-limit-no-retry-1");

    // First attempt: expect failure due to table limit at instantiation.
    let first_result = executor.start_agent(&component.id, agent_id.clone()).await;
    assert!(
        first_result.is_err(),
        "expected first start_agent to fail with ExceededTableLimit"
    );

    // Second attempt with the same agent: also expect failure.
    // The component table limit hasn't changed, so instantiation will fail again.
    let second_result = executor.start_agent(&component.id, agent_id.clone()).await;
    assert!(
        second_result.is_err(),
        "expected second start_agent to also fail (not retry successfully)"
    );

    let err_str = format!("{second_result:?}");
    // The second error may be AgentAlreadyExists or another instantiation failure —
    // either way the worker is not running and the limit is still respected.
    assert!(
        err_str.contains("function table")
            || err_str.contains("ExceededTableLimit")
            || err_str.contains("already exists")
            || err_str.contains("AlreadyExists"),
        "expected a relevant error on second attempt, got: {err_str}"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// Concurrent agent limit tests
// ---------------------------------------------------------------------------

/// When the concurrent agent limit is not yet reached, agents start immediately
/// without waiting for a permit.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn concurrent_agent_limit_not_reached_starts_immediately(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_concurrent_agent_limit(deps, &context, 2).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let a1 = agent_key!("Counter", "concurrent-limit-ok-1");
    executor.start_agent(&component.id, a1.clone()).await?;

    let a2 = agent_key!("Counter", "concurrent-limit-ok-2");
    executor.start_agent(&component.id, a2.clone()).await?;

    // Both agents should be invocable.
    executor
        .invoke_and_await_agent(&component, &a1, "increment", data_value!())
        .await?;
    executor
        .invoke_and_await_agent(&component, &a2, "increment", data_value!())
        .await?;

    Ok(())
}

/// An RPC to a terminating callee must make progress even when the caller
/// occupies the account's only concurrent-agent slot. The two-slot test is the
/// control of the one-slot test, with the same fixture and RPC method.
async fn concurrent_agent_limit_allows_rpc_progress(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_counters: &PrecompiledComponent,
    limit: u64,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_concurrent_agent_limit(deps, &context, limit).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let caller = agent_key!("Counter", "rpc-permit-caller");
    let callee = agent_key!("Counter", "rpc-permit-caller-inner");

    // Complete both constructors before exercising the contested RPC path.
    // Incrementing the callee also verifies its code is independently executable.
    executor.start_agent(&component.id, callee.clone()).await?;
    let initial = executor
        .invoke_and_await_agent(&component, &callee, "increment", data_value!())
        .await?;
    assert_eq!(initial.into_typed::<u32>()?, 1);
    executor.start_agent(&component.id, caller.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &caller, "increment", data_value!())
        .await?;

    let result = within(
        RPC_PROGRESS_TIMEOUT,
        format!("the RPC to complete with concurrency limit {limit}"),
        executor.invoke_and_await_agent(
            &component,
            &caller,
            "increment_through_rpc",
            data_value!(),
        ),
    )
    .await??;
    assert_eq!(result.into_typed::<u32>()?, 2);
    let count = executor
        .invoke_and_await_agent(&component, &callee, "increment", data_value!())
        .await?;
    assert_eq!(count.into_typed::<u32>()?, 3);
    eprintln!(
        "RPC completed and incremented the callee exactly once with concurrency limit {limit}"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn concurrent_agent_limit_allows_rpc_progress_with_two_slots(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    concurrent_agent_limit_allows_rpc_progress(last_unique_id, deps, agent_counters, 2).await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn concurrent_agent_limit_allows_rpc_progress_with_one_slot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    concurrent_agent_limit_allows_rpc_progress(last_unique_id, deps, agent_counters, 1).await
}

#[test]
#[timeout("2m")]
#[test_r::tag(group5)]
async fn initial_wait_processes_interrupt_after_permit_grant(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let pressure = PermitPressure::start(
        deps,
        &context,
        agent_counters,
        agent_key!("Counter", "waiting-stop-seed"),
    )
    .await?;
    let executor = &pressure.executor;
    let component = &pressure.component;
    for (kind, drop_requester) in [
        (InterruptKind::Restart, false),
        (InterruptKind::Jump, false),
        (InterruptKind::Interrupt(Timestamp::now_utc()), false),
        (InterruptKind::ShardLost, false),
        (InterruptKind::Restart, true),
    ] {
        let held = pressure.holder_permit().await;
        let name = agent_key!("Counter", format!("waiting-stop-{kind:?}-{drop_requester}"));
        let SuspendedTarget { id, worker } = pressure.suspended_target(&context, &name).await?;
        let attempt = Worker::start_if_needed(worker.clone()).await?.unwrap();
        assert!(worker.is_loading());
        let existing = worker.await_interrupt_for_test();
        let mut receipt = worker
            .set_interrupting(kind)
            .await?
            .expect("accepted loading stop");
        assert_eq!(existing.await, kind);
        assert_eq!(
            Worker::start_if_needed(worker.clone()).await?,
            Some(attempt)
        );
        assert!(matches!(receipt.try_recv(), Err(TryRecvError::Empty)));
        let entries = worker
            .oplog()
            .read_exact(
                TEST_READ,
                OplogIndex::INITIAL,
                worker.oplog().current_oplog_index().await.as_u64(),
            )
            .await?;
        assert!(!entries.values().any(|entry| matches!(
            entry,
            OplogEntry::Suspend { .. }
                | OplogEntry::Interrupted { .. }
                | OplogEntry::AgentInvocationFinished { .. }
        )));
        drop(held);
        if drop_requester {
            drop(receipt);
        } else {
            within(HANDOVER_TIMEOUT, "the stop receipt", receipt.recv()).await??;
        }
        if matches!(kind, InterruptKind::Interrupt(_) | InterruptKind::ShardLost) {
            worker.join_accepted_stops_for_test().await?;
            worker.retained_cleanup_for_test().await?;
        }
        let oplog = worker.oplog();
        let entries = oplog
            .read_exact(
                TEST_READ,
                OplogIndex::INITIAL,
                oplog.current_oplog_index().await.as_u64(),
            )
            .await?;
        if matches!(kind, InterruptKind::Interrupt(_) | InterruptKind::ShardLost) {
            assert!(!entries.values().any(|entry| matches!(
                entry,
                OplogEntry::Suspend { .. } | OplogEntry::AgentInvocationFinished { .. }
            )));
        }
        let interrupted = entries
            .values()
            .filter(|entry| matches!(entry, OplogEntry::Interrupted { .. }))
            .count();
        if matches!(kind, InterruptKind::Interrupt(_)) {
            assert_eq!(interrupted, 1);
            drop(
                within(
                    HANDOVER_TIMEOUT,
                    "the target's permit after the stop",
                    executor.acquire_account_concurrent_agent_permit(id.agent_id),
                )
                .await?,
            );
            continue;
        }
        assert_eq!(interrupted, 0);
        if kind == InterruptKind::ShardLost {
            drop(
                within(
                    HANDOVER_TIMEOUT,
                    "the target's permit after the stop",
                    executor.acquire_account_concurrent_agent_permit(id.agent_id),
                )
                .await?,
            );
            continue;
        }
        let result = executor
            .invoke_and_await_agent(component, &name, "increment", data_value!())
            .await?;
        assert_eq!(result.into_typed::<u32>()?, 1);
        let entries = worker
            .oplog()
            .read_exact(
                TEST_READ,
                OplogIndex::INITIAL,
                worker.oplog().current_oplog_index().await.as_u64(),
            )
            .await?;
        assert_eq!(
            entries
                .values()
                .filter(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. }))
                .count(),
            2,
            "one constructor and one increment"
        );
    }
    Ok(())
}

#[test]
#[timeout("2m")]
#[test_r::tag(group5)]
async fn closed_window_retains_late_stop_health_without_reacquiring_permit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    {
        let context = TestContext::new(last_unique_id);
        let root = tempfile::tempdir()?;
        let storage_root = root.path().to_path_buf();
        let executor = start_with_concurrent_agent_limit_and_overrides(
            deps,
            &context,
            1,
            TestExecutorOverrides {
                configure: Some(Arc::new(move |config| {
                    config.filesystem_storage.mode = FilesystemStorageMode::Directory {
                        root: storage_root.clone().into(),
                    };
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_counters)
            .store()
            .await?;
        let name = agent_key!("Counter", "sealed-stop");
        let id = executor.start_agent(&component.id, name.clone()).await?;
        let owned = id.clone();
        let worker = executor
            .production_active_agent(&owned)
            .await
            .unwrap()
            .primary();
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &name, "increment", data_value!())
                .await?
                .into_typed::<u32>()?,
            1
        );
        // Acquiring the real account permit establishes physical release of the old window.
        let held = executor
            .acquire_account_concurrent_agent_permit(id.agent_id)
            .await;
        worker.join_accepted_stops_for_test().await?;
        let directory = root
            .path()
            .join(context.default_environment_id.to_string())
            .join(format!("{:08x}", id.agent_id.type_tag()))
            .join(golem_service_base::storage::blob::agent_path_segment(
                &id.agent_id,
            ));
        assert!(directory.is_dir());
        let mut reacquisition = crate::scheduler_waits::queued(&context.account_id, &id.agent_id);
        drop(worker.set_interrupting(InterruptKind::Restart).await?);
        within(
            HANDOVER_TIMEOUT,
            "the permit reacquisition to enter the scheduler queue",
            reacquisition.entered(),
        )
        .await??;
        let agent_directory = &directory;
        spin_until(
            HANDOVER_TIMEOUT,
            "the agent directory to be removed",
            move || async move {
                Ok(if agent_directory.exists() {
                    Err("the agent directory exists".to_string())
                } else {
                    Ok(())
                })
            },
        )
        .await?;
        drop(
            worker
                .set_interrupting(InterruptKind::Interrupt(Timestamp::now_utc()))
                .await?,
        );
        worker.join_accepted_stops_for_test().await?;
        worker.await_ready_to_process_commands().await?;
        let loaded_worker = &worker;
        spin_until(
            HANDOVER_TIMEOUT,
            "the worker to unload",
            move || async move {
                Ok(if loaded_worker.is_loaded().await {
                    Err("the worker is loaded".to_string())
                } else {
                    Ok(())
                })
            },
        )
        .await?;
        worker.retained_cleanup_for_test().await?;
        assert!(!worker.is_loaded().await);
        let entries = worker
            .oplog()
            .read_exact(
                TEST_READ,
                OplogIndex::INITIAL,
                worker.oplog().current_oplog_index().await.as_u64(),
            )
            .await?;
        assert_eq!(
            entries
                .values()
                .filter(|entry| matches!(entry, OplogEntry::Interrupted { .. }))
                .count(),
            1
        );
        assert!(
            !entries
                .values()
                .any(|entry| matches!(entry, OplogEntry::Suspend { .. }))
        );
        drop(held);
    }
    Ok(())
}

#[test]
#[timeout("2m")]
#[test_r::tag(group5)]
async fn released_window_late_stop_cancels_real_permit_reacquisition(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_concurrent_agent_limit_and_overrides(
        deps,
        &context,
        1,
        TestExecutorOverrides::agent_sockets_enabled(),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let name = agent_key!("Networking", "unload-stop-seal");
    let id = executor.start_agent(&component.id, name.clone()).await?;
    let worker = executor
        .production_active_agent(&id)
        .await
        .unwrap()
        .primary();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let (connected, connection) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = connected.send(());
        let mut byte = [0];
        assert!(matches!(socket.read(&mut byte).await, Ok(0) | Err(_)));
    });
    let invocation = tokio::spawn({
        let executor = executor.clone();
        async move {
            executor
                .invoke_and_await_agent(&component, &name, "tcp_collect_p3", data_value!(port))
                .await
        }
    });
    connection.await?;
    let holder_id = executor.keyed_agent_id(
        context.default_environment_id,
        &agent_key!("GolemHostApi", "late-stop-permit-holder"),
    )?;
    let mut permit = Box::pin(executor.acquire_account_concurrent_agent_permit(holder_id.agent_id));
    assert!(
        (&mut permit).now_or_never().is_none(),
        "real FIFO contender cannot acquire the active owner's permit"
    );
    let mut reacquisition = crate::scheduler_waits::queued(&context.account_id, &id.agent_id);
    let mut first = worker
        .set_interrupting(InterruptKind::Restart)
        .await?
        .expect("accepted Restart");
    within(HANDOVER_TIMEOUT, "the Restart receipt", first.recv()).await??;
    let held = within(HANDOVER_TIMEOUT, "the contender's permit", permit).await?;
    worker.join_accepted_stops_for_test().await?;
    server.await?;
    assert!(matches!(
        first.try_recv(),
        Err(TryRecvError::Empty | TryRecvError::Closed)
    ));
    // The existing event follows actual enqueue in the scheduler, after this loop's unload.
    within(
        HANDOVER_TIMEOUT,
        "the permit reacquisition to enter the scheduler queue",
        reacquisition.entered(),
    )
    .await??;
    assert!(
        worker.is_loaded().await,
        "the original loop still owns the waiter"
    );
    assert_eq!(Worker::start_if_needed(worker.clone()).await?, None);
    assert!(
        !worker.is_loading(),
        "Restart did not create a new startup attempt"
    );
    let accepted = InterruptKind::Interrupt(Timestamp::now_utc());
    assert!(
        worker.set_interrupting(accepted).await?.is_none(),
        "the suspended unloaded loop has no Loading/Running signal receipt"
    );
    within(
        HANDOVER_TIMEOUT,
        "the worker to be ready to process commands",
        worker.await_ready_to_process_commands(),
    )
    .await??;
    worker.join_accepted_stops_for_test().await?;
    worker.retained_cleanup_for_test().await?;
    assert!(!worker.is_loaded().await);
    assert!(!worker.is_loading());
    executor
        .wait_for_status(&id, AgentStatus::Interrupted, HANDOVER_TIMEOUT)
        .await?;
    assert!(invocation.await?.is_err());
    let entries = worker
        .oplog()
        .read_exact(
            TEST_READ,
            OplogIndex::INITIAL,
            worker.oplog().current_oplog_index().await.as_u64(),
        )
        .await?;
    assert_eq!(
        entries
            .values()
            .filter(|entry| matches!(entry, OplogEntry::Interrupted { .. }))
            .count(),
        1
    );
    assert!(
        !entries
            .values()
            .any(|entry| matches!(entry, OplogEntry::Suspend { .. }))
    );
    assert_eq!(
        entries
            .values()
            .filter(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. }))
            .count(),
        1
    );
    drop(held);
    Ok(())
}

/// A restarted agent waiting to reacquire its concurrent-agent permit must
/// still respond to terminal lifecycle requests.
async fn concurrent_agent_limit_restarted_waiter_stops_without_permit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    http_tests: &PrecompiledComponent,
    delete: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_concurrent_agent_limit(deps, &context, 1).await?;
    let poll_server = GatedPollServer::start().await?;
    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let agent_id = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), poll_server.port.to_string());
    let worker_id = executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;
    executor
        .invoke_agent(&component, &agent_id, "start_polling", data_value!("done"))
        .await?;
    within(
        GATE_TIMEOUT,
        "the agent to poll the gated server",
        poll_server.entered.notified(),
    )
    .await?;

    let owned = worker_id.clone();
    let worker = executor
        .production_active_agent(&owned)
        .await
        .unwrap()
        .primary();
    let finished = executor
        .search_oplog(&worker_id, "AgentInvocationFinished")
        .await?
        .len();
    let permit_waiter = executor.acquire_account_concurrent_agent_permit(
        executor
            .keyed_agent_id(
                context.default_environment_id,
                &agent_key!("Counter", "restart-waiter-permit-holder"),
            )?
            .agent_id,
    );
    tokio::pin!(permit_waiter);
    // Poll the FIFO waiter before Restart releases the running owner's permit.
    tokio::select! {
        biased;
        _ = &mut permit_waiter => panic!("holder acquired the running owner's permit"),
        _ = tokio::task::yield_now() => {}
    }

    let mut reacquisition =
        crate::scheduler_waits::queued(&context.account_id, &worker_id.agent_id);
    executor.simulated_crash(&worker_id).await?;
    let held_permit = within(
        HANDOVER_TIMEOUT,
        "the permit holder to acquire after restart",
        &mut permit_waiter,
    )
    .await?;
    worker.join_accepted_stops_for_test().await?;
    within(
        HANDOVER_TIMEOUT,
        "the permit reacquisition to enter the scheduler queue",
        reacquisition.entered(),
    )
    .await??;
    assert_eq!(
        worker.selected_owner_failure_for_test().await,
        Some(ToolOwnerFailureMetadata::Lifecycle)
    );

    if delete {
        within(
            HANDOVER_TIMEOUT,
            "delete to finish without the held permit",
            executor.delete_worker(&worker_id),
        )
        .await??;
    } else {
        let interrupt = tokio::spawn({
            let executor = executor.clone();
            let worker_id = worker_id.clone();
            async move { executor.interrupt(&worker_id).await }
        });
        within(
            HANDOVER_TIMEOUT,
            "interrupt to finish without the held permit",
            interrupt,
        )
        .await???;
        executor
            .wait_for_status(&worker_id, AgentStatus::Interrupted, HANDOVER_TIMEOUT)
            .await?;
        assert_eq!(
            executor
                .search_oplog(&worker_id, "Interrupted")
                .await?
                .len(),
            1
        );
        assert_eq!(
            executor
                .search_oplog(&worker_id, "AgentInvocationFinished")
                .await?
                .len(),
            finished
        );
        worker.retained_cleanup_for_test().await?;
    }

    drop(held_permit);
    drop(poll_server);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn concurrent_agent_limit_restarted_waiter_stops_without_permit_interrupt(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    concurrent_agent_limit_restarted_waiter_stops_without_permit(
        last_unique_id,
        deps,
        http_tests,
        false,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn concurrent_agent_limit_restarted_waiter_stops_without_permit_delete(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    concurrent_agent_limit_restarted_waiter_stops_without_permit(
        last_unique_id,
        deps,
        http_tests,
        true,
    )
    .await
}

/// A management resume records its requester on a `ResumeRequested` also when the agent waits
/// for a permit: alice's resume starts an unloaded idle agent, which waits behind the running agent
/// that holds the only permit, and bob's resume finds it in `WaitingForPermit`. Both records are
/// stored before the agent gets its permit.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn a_resume_of_an_agent_waiting_for_a_permit_records_its_requester(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_concurrent_agent_limit(deps, &context, 1).await?;
    let counters_component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let waiter = agent_key!("Counter", "resume-waits-for-permit");
    let waiter_id = executor
        .start_agent(&counters_component.id, waiter.clone())
        .await?;
    executor
        .invoke_and_await_agent(&counters_component, &waiter, "increment", data_value!())
        .await?;
    executor
        .wait_for_status(&waiter_id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;
    let waiter_worker = executor
        .production_active_agent(&waiter_id)
        .await
        .expect("the idle agent is active")
        .primary();
    // The status is `Idle` before the invocation loop releases the permit and waits for a command.
    within(GATE_TIMEOUT, "the idle agent to unload", async {
        while !waiter_worker.stop_if_idle().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;

    // The gated /poll server keeps the holder Running with the only permit.
    let poll_server = GatedPollServer::start().await?;
    let http_component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;
    let holder = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), poll_server.port.to_string());
    let holder_id = executor
        .start_agent_with(&http_component.id, holder.clone(), env, Vec::new())
        .await?;
    executor
        .invoke_agent(
            &http_component,
            &holder,
            "start_polling",
            data_value!("done"),
        )
        .await?;
    executor
        .wait_for_status(&holder_id, AgentStatus::Running, GATE_TIMEOUT)
        .await?;

    let alice = callers::user("https://idp.example", "alice");
    let bob = callers::user("https://idp.example", "bob");
    within(
        GATE_TIMEOUT,
        "alice's resume starts the agent and does not wait for its permit",
        executor
            .as_requester(alice.clone())
            .resume(&waiter_id, false),
    )
    .await??;
    within(
        GATE_TIMEOUT,
        "bob's resume finds the agent waiting for its permit",
        executor.as_requester(bob.clone()).resume(&waiter_id, false),
    )
    .await??;
    let requested = executor
        .stored_oplog(&waiter_id.agent_id)
        .await
        .into_iter()
        .filter_map(|entry| match entry {
            OplogEntry::ResumeRequested { requester, .. } => Some(*requester),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        requested,
        vec![alice, bob],
        "each resume names its requester before the agent gets its permit"
    );
    assert_eq!(
        executor.get_worker_metadata(&holder_id).await?.status,
        AgentStatus::Running,
        "the holder keeps the only permit while the resumes are recorded"
    );

    poll_server.release.add_permits(1);
    executor
        .wait_for_status(&holder_id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;
    executor
        .invoke_and_await_agent(&counters_component, &waiter, "increment", data_value!())
        .await?;
    drop(poll_server);
    Ok(())
}

/// When the limit is reached with no idle agents, a new agent waits in
/// WaitingForPermit until the running agent finishes and its permit is returned.
///
/// Uses an HTTP-gated server to keep a1 provably Running (not Idle) while a2
/// is in WaitingForPermit, eliminating any timing dependency on agent
/// initialization speed.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn concurrent_agent_limit_waits_for_running_agent_to_finish(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_concurrent_agent_limit(deps, &context, 1).await?;

    // The gated /poll server keeps a1 Running and holding the only permit.
    let poll_server = GatedPollServer::start().await?;

    let http_component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;

    // Start a1 using the HttpClient2 agent. Pass the HTTP server port via env.
    let a1 = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), poll_server.port.to_string());
    let a1_id = executor
        .start_agent_with(&http_component.id, a1.clone(), env, Vec::new())
        .await?;

    // Enqueue start_polling (fire-and-forget). a1 immediately starts Running,
    // polling the gated server — it cannot complete or go Idle until we notify.
    executor
        .invoke_agent(&http_component, &a1, "start_polling", data_value!("done"))
        .await?;

    // Confirm a1 is provably Running (holds the only permit, is not evictable).
    executor
        .wait_for_status(&a1_id, AgentStatus::Running, GATE_TIMEOUT)
        .await?;

    let counters_component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    // Spawn a2's start in background while a1 still holds only permit.
    // It must stay pending until gate opens; otherwise test is not exercising
    // contested path.
    let a2 = agent_key!("Counter", "concurrent-wait-http-2");
    let a2_start = start_in_background_and_check_pending(
        &executor,
        &counters_component,
        &a2,
        "a2 start finished while a1 was still Running; test did not hit permit contention",
    )
    .await;

    // Release the gate — a1's poll loop returns "done", its invocation
    // completes, and its permit is returned to the semaphore via Drop.
    // This unblocks a2 from WaitingForPermit.
    poll_server.release.add_permits(1);

    // Wait for a1 to become Idle (invocation done, permit released).
    executor
        .wait_for_status(&a1_id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;

    // a2 is now unblocked. invoke_and_await_agent will block until a2 has
    // acquired its permit and processed the invocation — this is the proof
    // that the waiting-and-unblocking path works correctly.
    executor
        .invoke_and_await_agent(&counters_component, &a2, "increment", data_value!())
        .await?;

    let a2_id = within(
        GATE_TIMEOUT,
        "a2 start should unblock after a1 releases permit",
        a2_start,
    )
    .await???;
    executor
        .wait_for_status(&a2_id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;

    drop(poll_server);
    Ok(())
}

/// Idle agents must release their concurrent-agent permit so new agents can
/// start without evicting the idle ones.
///
/// Setup: limit=1, keep a1 actively Running via an HTTP gate. While a1 is
/// Running (not evictable) and holds the only permit, start a2 in the
/// background — it blocks in WaitingForPermit. Release the gate so a1's
/// invocation completes and a1 goes Idle.
///
/// With the bug (idle agents hold permits): a1 stays idle but still holds the
/// permit. a2 remains blocked in WaitingForPermit because there is nothing to
/// evict (the `try_free_up` callback found a1 was still Running at the time it
/// was called, and now a1 is idle but the callback already returned false). a2
/// never starts, and invoking it times out.
///
/// With the fix (idle agents release permits): a1 goes Idle and immediately
/// drops its permit. a2's `acquire_owned().await` unblocks, a2 starts, and its
/// invocation succeeds within the timeout.
///
/// Crucially, this test does NOT rely on eviction. The only way a2 can start
/// is if a1's permit was returned to the pool by the idle transition, not by
/// `stop_if_idle` eviction.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn concurrent_agent_idle_releases_permit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    // limit=1: exactly one concurrent-agent permit.
    let executor = start_with_concurrent_agent_limit(deps, &context, 1).await?;

    // --- HTTP gate: keeps a1 provably Running until we release it. ---
    // The handler blocks until the test adds a permit, so a1 stays Running
    // (blocked in /poll) until then regardless of how the runner schedules the tasks.
    let poll_server = GatedPollServer::start().await?;

    let http_component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;

    // Start a1 using HttpClient2 (polls GET /poll until body equals "done").
    let a1 = agent_key!("HttpClient2");
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), poll_server.port.to_string());
    let a1_id = executor
        .start_agent_with(&http_component.id, a1.clone(), env, Vec::new())
        .await?;

    // Fire-and-forget: a1 starts polling the gated server.
    executor
        .invoke_agent(&http_component, &a1, "start_polling", data_value!("done"))
        .await?;

    // Confirm a1 is Running (holds the only permit, is NOT evictable).
    executor
        .wait_for_status(&a1_id, AgentStatus::Running, GATE_TIMEOUT)
        .await?;

    // Spawn a2 in background while a1 still holds only permit. Assert start is
    // still pending before gate opens. That proves later success comes from
    // permit release on idle transition, not lucky late scheduling.
    let counters_component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let a2 = agent_key!("Counter", "idle-permit-2");
    let a2_start = start_in_background_and_check_pending(
        &executor,
        &counters_component,
        &a2,
        "a2 start finished while a1 was still Running; test did not hit idle-release path",
    )
    .await;

    // Release the gate. a1's poll returns "done", invocation completes, a1 goes Idle.
    // With the fix: Idle transition drops the permit → semaphore notifies a2 → a2 starts.
    // With the bug: a1 stays Idle but holds permit → a2 remains blocked forever.
    poll_server.release.add_permits(1);

    // a2 should now be unblocked (fix) or remain stuck (bug).
    within(
        IDLE_RELEASE_TIMEOUT,
        "a2 to start after a1 went Idle and released its permit \
         (on a timeout, idle agents are still holding permits)",
        executor.invoke_and_await_agent(&counters_component, &a2, "increment", data_value!()),
    )
    .await??;

    let a2_id = within(
        GATE_TIMEOUT,
        "a2 start should unblock after a1 goes idle and releases permit",
        a2_start,
    )
    .await???;
    executor
        .wait_for_status(&a2_id, AgentStatus::Idle, GATE_TIMEOUT)
        .await?;

    drop(poll_server);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn live_memory_growth_cannot_bypass_executor_admission(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("large_dynamic_memory")] large_dynamic_memory: &PrecompiledComponent,
) -> anyhow::Result<()> {
    const EXECUTOR_MEMORY_BYTES: u64 = 32 * 1024 * 1024;
    const GROWTH_MIB: u64 = 30;

    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.memory.system_memory_override = Some(EXECUTOR_MEMORY_BYTES);
                config.memory.worker_memory_ratio = 1.0;
                config.memory.component_size_coefficient = 0.0;
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, large_dynamic_memory)
        .store()
        .await?;
    let victim_agent = agent_key!("LargeDynamicMemoryAgent", "executor-admission-victim");
    let victim_worker = executor
        .start_agent(&component.id, victim_agent.clone())
        .await?;
    let victim_owned = victim_worker.clone();
    let victim = &victim_owned;
    let executor_ref = &executor;
    spin_until(
        GATE_TIMEOUT,
        "the co-resident worker must become idle and evictable",
        move || async move {
            let class = executor_ref.worker_eviction_class(victim).await;
            Ok(if class == Some(EvictionClass::LoadedIdle) {
                Ok(())
            } else {
                Err(format!("eviction class {class:?}"))
            })
        },
    )
    .await?;

    let growing_agent = agent_key!("LargeDynamicMemoryAgent", "executor-admission-growing");
    let growing_worker = executor
        .start_agent(&component.id, growing_agent.clone())
        .await?;
    let growing_owned = growing_worker.clone();
    let victim_bytes = executor.worker_memory_requirement(&victim_owned).await?;
    let growing_bytes = executor.worker_memory_requirement(&growing_owned).await?;
    let growth_bytes = GROWTH_MIB * 1024 * 1024;
    assert!(
        victim_bytes + growing_bytes <= EXECUTOR_MEMORY_BYTES,
        "both initial workers must fit before growth: victim={victim_bytes}, growing={growing_bytes}, pool={EXECUTOR_MEMORY_BYTES}"
    );
    assert!(
        growing_bytes + growth_bytes <= EXECUTOR_MEMORY_BYTES,
        "one worker plus its requested growth must fit after eviction: worker={growing_bytes}, growth={growth_bytes}, pool={EXECUTOR_MEMORY_BYTES}"
    );
    assert!(
        victim_bytes + growing_bytes + growth_bytes > EXECUTOR_MEMORY_BYTES,
        "the co-resident worker must make the requested growth exceed headroom: victim={victim_bytes}, growing={growing_bytes}, growth={growth_bytes}, pool={EXECUTOR_MEMORY_BYTES}"
    );

    let result = executor
        .invoke_and_await_agent(
            &component,
            &growing_agent,
            "run_with_memory_and_work",
            data_value!(GROWTH_MIB, 0u64),
        )
        .await?;
    assert_eq!(result.into_typed::<u64>()?, 0);
    assert!(
        !executor.worker_is_loaded(&victim_owned).await,
        "live growth must complete only after admission evicts the idle co-resident worker"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// Per-invocation call limit tests
// ---------------------------------------------------------------------------

/// Sets the per-invocation HTTP call limit to 0 so that any outgoing HTTP
/// request from the component immediately traps with
/// `WorkerExceededHttpCallLimit`. The `http_tests` component's `run` function
/// makes exactly one HTTP call; with limit 0 it should fail before the call
/// reaches the network.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn http_call_limit_exceeded_traps_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("http_tests")] http_tests: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    // Limit is 0: the very first HTTP call in any invocation must trap.
    let executor = start_with_invocation_limits(deps, &context, 0, u64::MAX).await?;

    // Spin up a minimal HTTP server. The worker should trap before it reaches
    // the server, but we still bind one so the PORT env var resolves correctly.
    let http_server =
        LocalHttpServer::serve(Router::new().route("/", post(|| async { "ok" }))).await?;
    let host_http_port = http_server.port();

    let component = executor
        .component_dep(&context.default_environment_id, http_tests)
        .store()
        .await?;

    let mut env = HashMap::new();
    env.insert("PORT".to_string(), host_http_port.to_string());

    let agent_id = agent_key!("HttpClient");
    executor
        .start_agent_with(&component.id, agent_id.clone(), env, Vec::new())
        .await?;

    // The invocation must fail because the HTTP limit is 0.
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "run", data_value!())
        .await;

    let error =
        result.expect_err("expected invocation to fail due to HTTP call limit, but it succeeded");
    assert_worker_error!(
        error,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::ExceededHttpCallLimit,
            ..
        }
    );

    Ok(())
}

/// Sets the per-invocation RPC call limit to 0 so that any outgoing RPC call
/// from the component immediately traps with `WorkerExceededRpcCallLimit`.
/// The `agent_rpc_rust` component's `add_and_get` function makes an RPC call
/// to a counter worker; with limit 0 it should trap before the call is made.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn rpc_call_limit_exceeded_traps_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    // Limit is 0: the very first RPC call in any invocation must trap.
    let executor = start_with_invocation_limits(deps, &context, u64::MAX, 0).await?;

    // Store the counter component that will be the RPC target.
    executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let rpc_component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let caller_id = agent_key!("RustParent", "rpc_limit_test");
    executor
        .start_agent(&rpc_component.id, caller_id.clone())
        .await?;

    // The invocation must fail because the RPC limit is 0.
    // `spawn_child` is a function that makes an RPC call to create a child worker.
    let result = executor
        .invoke_and_await_agent(
            &rpc_component,
            &caller_id,
            "spawn_child",
            data_value!("payload"),
        )
        .await;

    let error =
        result.expect_err("expected invocation to fail due to RPC call limit, but it succeeded");
    assert_worker_error!(
        error,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::ExceededRpcCallLimit,
            ..
        }
    );

    Ok(())
}

async fn prepare_worker_does_not_start_target_and_public_create_waits_for_loading(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_counters: &PrecompiledComponent,
    check_public_create: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_concurrent_agent_limit(deps, &context, 1).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent = agent_key!("Counter", "cold-prepare-under-permit-pressure");
    let agent_id = executor.keyed_agent_id(context.default_environment_id, &agent)?;
    let owned_agent_id = agent_id.clone();
    let held_permit = executor
        .acquire_account_concurrent_agent_permit(
            executor
                .keyed_agent_id(
                    context.default_environment_id,
                    &agent_key!("Counter", "permit-holder"),
                )?
                .agent_id,
        )
        .await;
    let request = executor.create_keyed_worker_request(&component.id, &agent)?;

    let first = within(
        HANDOVER_TIMEOUT,
        "the first prepare_worker",
        executor.client.clone().prepare_worker(request.clone()),
    )
    .await??
    .into_inner();
    let first_fingerprint = match first.result {
        Some(create_worker_response::Result::Success(success)) => success.instance_id.unwrap(),
        other => anyhow::bail!("prepare_worker failed: {other:?}"),
    };
    assert!(!executor.worker_is_loaded(&owned_agent_id).await);

    let second = executor
        .client
        .clone()
        .prepare_worker(request.clone())
        .await?
        .into_inner();
    let second_fingerprint = match second.result {
        Some(create_worker_response::Result::Success(success)) => success.instance_id.unwrap(),
        other => anyhow::bail!("repeated prepare_worker failed: {other:?}"),
    };
    assert_eq!(second_fingerprint, first_fingerprint);
    assert!(!executor.worker_is_loaded(&owned_agent_id).await);
    assert!(!executor.worker_has_pending_startup(&owned_agent_id).await);

    if !check_public_create {
        drop(held_permit);
        executor.client.clone().prepare_worker(request).await?;
        assert!(!executor.worker_is_loaded(&owned_agent_id).await);
        assert!(!executor.worker_has_pending_startup(&owned_agent_id).await);
        return Ok(());
    }

    let mut client = executor.client.clone();
    let create = tokio::spawn(async move { client.create_worker(request).await });
    tokio::time::sleep(PENDING_CHECK_DELAY).await;
    assert!(
        !create.is_finished(),
        "public create did not wait for loading"
    );

    drop(held_permit);
    let created = within(
        GATE_TIMEOUT,
        "create_worker after the permit release",
        create,
    )
    .await???;
    let created_fingerprint = match created.into_inner().result {
        Some(create_worker_response::Result::Success(success)) => success.instance_id.unwrap(),
        other => anyhow::bail!("create_worker failed after permit release: {other:?}"),
    };
    assert_eq!(created_fingerprint, first_fingerprint);
    assert!(executor.worker_is_loaded(&owned_agent_id).await);
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn prepare_worker_does_not_start_target_and_public_create_waits_for_loading_prepare_only(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    prepare_worker_does_not_start_target_and_public_create_waits_for_loading(
        last_unique_id,
        deps,
        agent_counters,
        false,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn prepare_worker_does_not_start_target_and_public_create_waits_for_loading_public_create(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
) -> anyhow::Result<()> {
    prepare_worker_does_not_start_target_and_public_create_waits_for_loading(
        last_unique_id,
        deps,
        agent_counters,
        true,
    )
    .await
}

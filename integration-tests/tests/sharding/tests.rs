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

use anyhow::{Context, ensure};
use axum::Router;
use axum::http::StatusCode;
use axum::routing::post;
use bytes::Bytes;
use futures::{StreamExt, future::join_all};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    CompletePromiseRequest, complete_promise_response, worker_executor_client::WorkerExecutorClient,
};
use golem_common::config::ConfigLoader;
use golem_common::model::agent::{OwnedAgentId, OwnerKind, ParsedAgentKey};
use golem_common::model::component::ComponentDto;
use golem_common::model::oplog::{
    PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::tool::ToolFilesystemAccess;
use golem_common::model::{
    AgentFingerprint, AgentStatus, IdempotencyKey, NUMBER_OF_SHARDS, OplogIndex, PromiseId,
};
use golem_common::tracing::{TracingConfig, init_tracing_with_default_debug_env_filter};
use golem_common::{agent_key, data_value};
use golem_service_base::model::auth::AuthCtx;
use golem_shard_manager::config::ShardManagerConfig;
use golem_test_framework::components::rdb::DbInfo;
use golem_test_framework::components::worker_executor::WorkerExecutor;
use golem_test_framework::components::worker_executor::spawned::SpawnedWorkerExecutor;
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{
    DbType, EnvBasedTestDependencies, EnvBasedTestDependenciesConfig, TestDependencies,
    WorkerExecutorClusterControl, WorkerExecutorClusterControlDispatch,
    WorkerExecutorClusterControlStub,
};
use golem_test_framework::dsl::{TestDsl, TestDslExtended, poll_until, within};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::OplogView;
use golem_test_framework::oplog_processor::OplogProcessorCallbacks;
use integration_tests::oplog_processors::{
    StandaloneToolOptions, StandaloneToolProcessors, finished_indices,
};
use integration_tests::registry::OplogProcessorPlugin;
use rand::prelude::*;
use rand::rng;
use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;
use test_r::{flaky, test, test_dep, timeout};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_stream::wrappers::IntervalStream;
use tracing::{Instrument, Level, error, info};
use uuid::Uuid;

async fn observe_executor_count<S, F, Fut>(
    expected: usize,
    within: Duration,
    startup: S,
    mut scrape: F,
) -> (S::Output, anyhow::Result<()>)
where
    S: Future,
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<Box<[String]>>>,
{
    let deadline = tokio::time::Instant::now() + within;
    let count = async {
        let last_scrape_error = Mutex::new(None);
        let observed = IntervalStream::new(tokio::time::interval(Duration::from_millis(100)))
            .then(|_| scrape())
            .filter_map(|reported| {
                let result = match reported {
                    Err(error)
                        if error
                            .downcast_ref::<reqwest::Error>()
                            .is_some_and(|error| !error.is_status()) =>
                    {
                        *last_scrape_error.lock().unwrap() = Some(error);
                        None
                    }
                    Err(error) => Some(Err(error)),
                    Ok(metrics) => batch_matches(expected, &metrics).transpose(),
                };
                std::future::ready(result)
            });
        tokio::pin!(observed);
        let result = tokio::time::timeout_at(deadline, observed.next())
            .await
            .with_context(|| {
                format!(
                    "count {expected} was not observed by the deadline; latest scrape error: {:?}",
                    last_scrape_error.lock().unwrap()
                )
            })?
            .context("the observation stream ended")?;
        ensure!(
            tokio::time::Instant::now() < deadline,
            "count {expected} was not observed by the deadline; latest scrape error: {:?}",
            last_scrape_error.lock().unwrap()
        );
        result
    };
    tokio::join!(startup, count)
}

fn batch_matches(expected: usize, metrics: &[String]) -> anyhow::Result<Option<()>> {
    ensure!(
        metrics.len() == 2,
        "expected metrics from both earlier executors"
    );
    let ready = metrics.iter().try_fold(true, |ready, metrics| {
        let count = metrics
            .lines()
            .find_map(|line| line.strip_prefix("golem_executor_count "))
            .context("missing required metric golem_executor_count")?
            .parse::<usize>()
            .context("invalid metric golem_executor_count")?;
        let missing_leases = metrics
            .lines()
            .find_map(|line| {
                line.strip_prefix("golem_shard_lease_renewals_total{outcome=\"lease_not_found\"} ")
            })
            .context("missing required metric for lease_not_found renewals")?
            .parse::<u64>()
            .context("invalid metric for lease_not_found renewals")?;
        ensure!(
            missing_leases == 0,
            "the fixture requires no lease loss, including setup; re-registration could supply the count"
        );
        anyhow::Ok(ready && count == expected)
    })?;
    Ok(ready.then_some(()))
}

/// Both earlier executors report two, then three within one lease from the third launch.
/// The first executor holds all shards before the second starts, and a rebalance threshold of
/// 1.0 never moves a shard to an executor that joins later. The second executor stays empty, so
/// no assignment can refresh its count. Startup and metrics polling run together.
#[test]
#[timeout("600s")]
async fn a_third_executor_refreshes_both_existing_counts_within_one_lease(_tracing: &Tracing) {
    if golem_common::config::env_config_provider()
        .contains("advanced.shard_manager.rebalance_threshold")
    {
        panic!(
            "GOLEM_ADVANCED__SHARD_MANAGER__REBALANCE_THRESHOLD is not supported by this fixture; the fixture sets the threshold to 1.0"
        );
    }
    if let Some(variable) = ["REDIS_PORT", "REGISTRY_HTTP_PORT"]
        .into_iter()
        .find(|variable| std::env::var_os(variable).is_some())
    {
        panic!("{variable} is not supported by this fixture; use GOLEM_TEST_PORT_OFFSET");
    }
    let config = EnvBasedTestDependenciesConfig {
        worker_executor_cluster_size: 1,
        shard_manager_rebalance_threshold: Some(JOIN_WITHOUT_REBALANCE),
        db_type: DbType::Sqlite,
        redis_host: "127.0.0.1".to_string(),
        redis_port: 23100,
        registry_http_port: 23101,
        registry_grpc_port: 23102,
        shard_manager_http_port: 23103,
        shard_manager_grpc_port: 23104,
        compilation_http_port: 23105,
        compilation_grpc_port: 23106,
        worker_http_port: 23107,
        worker_grpc_port: 23108,
        worker_custom_request_port: 23109,
        worker_mcp_port: 23110,
        executor_base_http_port: 23120,
        executor_base_grpc_port: 23130,
        ..EnvBasedTestDependenciesConfig::default()
    }
    .with_env_overrides();
    let second_http_port = config
        .executor_base_http_port
        .checked_add(1)
        .expect("the second executor's HTTP port exceeds 65535");
    let second_grpc_port = config
        .executor_base_grpc_port
        .checked_add(1)
        .expect("the second executor's gRPC port exceeds 65535");
    let third_http_port = config
        .executor_base_http_port
        .checked_add(2)
        .expect("the third executor's HTTP port exceeds 65535");
    let third_grpc_port = config
        .executor_base_grpc_port
        .checked_add(2)
        .expect("the third executor's gRPC port exceeds 65535");
    let executable = config.service_binaries_dir().join("worker-executor");
    let working_directory = config.golem_repo_root.join("golem-worker-executor");
    let manager_config = config
        .golem_repo_root
        .join("golem-shard-manager/config/shard-manager.toml")
        .canonicalize()
        .unwrap();
    let manager_config = ConfigLoader::<ShardManagerConfig>::new(&manager_config)
        .figment()
        .extract::<ShardManagerConfig>()
        .expect("the effective shard manager configuration must load");
    let lease_duration = manager_config.shard_lease_duration;
    // Dependency setup flushes Redis. The fixture requires an isolated test endpoint.
    let redis_port = std::net::TcpListener::bind((config.redis_host.as_str(), config.redis_port))
        .expect("the fixture refuses an occupied Redis endpoint before dependency setup");
    drop(redis_port);
    let deps = EnvBasedTestDependencies::new(config).await.unwrap();
    // The second executor must register after the first holds every shard. In one pass the
    // manager would split the shards between them.
    poll_until(
        ROUTING_TABLE_TIMEOUT,
        Duration::from_millis(200),
        "the first executor to hold every shard",
        || async {
            let table = deps.shard_manager().get_routing_table().await?;
            let counts: Vec<usize> = table.shards_per_pod().into_values().collect();
            Ok(if counts == [NUMBER_OF_SHARDS] {
                Ok(())
            } else {
                Err(format!("{table}"))
            })
        },
    )
    .await
    .expect("the first executor must hold all 1024 shards before the second starts");
    let spawn = |http_port, grpc_port| {
        SpawnedWorkerExecutor::new(
            &executable,
            &working_directory,
            http_port,
            grpc_port,
            deps.rdb(),
            deps.shard_manager(),
            deps.worker_service(),
            Level::WARN,
            Level::WARN,
            Level::WARN,
            deps.registry_service(),
            None,
            None,
            false,
            false,
        )
    };
    let second = Arc::new(spawn(second_http_port, second_grpc_port).await);
    let mut executors = deps.worker_executor_cluster().to_vec();
    executors.push(second.clone());
    let executors = executors.into_boxed_slice();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    let scrape = || async {
        join_all(executors.iter().map(|executor| {
            let client = &client;
            async move {
                let (url, _) = executor
                    .metrics_endpoint()
                    .context("executor has no metrics endpoint")?;
                anyhow::Ok(
                    client
                        .get(url)
                        .send()
                        .await?
                        .error_for_status()?
                        .text()
                        .await?,
                )
            }
        }))
        .await
        .into_iter()
        .collect::<anyhow::Result<Box<[_]>>>()
    };

    // At a rebalance threshold of 1.0 the manager never moves a shard between live executors.
    // The empty executor receives no assignment or revoke, including a pending fan-out or its
    // retry.
    let before = within(
        ROUTING_TABLE_TIMEOUT,
        "the before-join routing table",
        deps.shard_manager().get_routing_table(),
    )
    .await
    .expect("the before-join routing table must arrive within 30 seconds")
    .unwrap();
    assert_eq!(before.shards_per_pod().len(), 1);
    let (_, initial_count) =
        observe_executor_count(2, Duration::from_secs(60), std::future::ready(()), &scrape).await;
    initial_count
        .expect("invalid setup: both earlier executors must first report two without lease loss");
    let (third, count_result) = observe_executor_count(
        3,
        lease_duration,
        spawn(third_http_port, third_grpc_port),
        &scrape,
    )
    .await;
    // Scrape again after the count observation, so re-registration cannot supply three
    // while an earlier metrics snapshot still reports no missing lease.
    let (_, no_re_registration) =
        observe_executor_count(3, Duration::from_secs(5), std::future::ready(()), &scrape).await;
    let after = within(
        ROUTING_TABLE_TIMEOUT,
        "the after-join routing table",
        deps.shard_manager().get_routing_table(),
    )
    .await;
    let shutdown = third
        .kill_and_wait(tokio::time::Instant::now() + Duration::from_secs(30))
        .await;
    let second_shutdown = second
        .kill_and_wait(tokio::time::Instant::now() + Duration::from_secs(30))
        .await;
    count_result.expect("both earlier executors must report three within one lease period from starting the third executor");
    let after = after
        .expect("the after-join routing table must arrive within 30 seconds")
        .unwrap();
    shutdown.expect("the third executor must stop and be reaped");
    second_shutdown.expect("the second executor must stop and be reaped");
    no_re_registration.expect("renewal, not re-registration, must refresh the count");
    let [before, after] = [before, after].map(|table| {
        let mut table: golem_api_grpc::proto::golem::shardmanager::RoutingTable = table.into();
        table
            .shard_assignments
            .sort_unstable_by_key(|entry| entry.shard_id.as_ref().unwrap().value);
        table
    });
    assert_eq!(before, after, "the join must not move any shard");
}

pub struct Tracing;

// The global subscriber can be installed only once per process, and a retry of a failed test
// creates its dependencies again in the same process.
static TRACING_INIT: Once = Once::new();

impl Tracing {
    pub fn init() -> Self {
        TRACING_INIT.call_once(|| {
            crate::platform::enable_stack_overflow_backtrace();
            init_tracing_with_default_debug_env_filter(
                &TracingConfig::test("sharding-tests").with_env_overrides(),
            );
        });
        Self
    }
}

#[test_dep(scope = Hosted, worker = both(WorkerExecutorClusterControl))]
pub async fn create_deps() -> EnvBasedTestDependencies {
    let deps = EnvBasedTestDependencies::new(EnvBasedTestDependenciesConfig::new())
        .await
        .unwrap();

    deps.redis_monitor().assert_valid();

    deps
}

#[test_dep(scope = PerWorker)]
pub fn tracing() -> Tracing {
    Tracing::init()
}

/// How long the shard manager may take to return its routing table.
const ROUTING_TABLE_TIMEOUT: Duration = Duration::from_secs(30);
/// The rebalance threshold at which the manager gives a joining executor no shard while the
/// other executors are live.
const JOIN_WITHOUT_REBALANCE: f64 = 1.0;

/// How long each invocation of a sharding scenario may take to finish, counted per join.
const INVOCATION_JOIN_TIMEOUT: Duration = Duration::from_secs(180);

/// The pause between the two invocation rounds of the chaos test.
const INVOCATION_ROUND_GAP: Duration = Duration::from_secs(10);

struct Scenario;

impl Scenario {
    pub fn case_1(sleep_duration: Duration) -> Vec<Step> {
        Step::invoke_and_await(
            vec![Step::StopAllWorkerExecutor],
            vec![
                Step::RestartShardManager,
                Step::Sleep(sleep_duration),
                Step::StartWorkerExecutors(4),
            ],
        )
    }

    pub fn case_2() -> Vec<Step> {
        Step::invoke_and_await(
            vec![
                Step::StopAllWorkerExecutor,
                Step::RestartShardManager,
                Step::StartWorkerExecutors(4),
                Step::RestartShardManager,
            ],
            vec![],
        )
    }

    pub fn case_3(sleep_duration: Duration) -> Vec<Step> {
        Step::invoke_and_await(
            vec![
                Step::StopAllWorkerExecutor,
                Step::RestartShardManager,
                Step::StartWorkerExecutors(4),
                Step::StopWorkerExecutors(3),
                Step::Sleep(sleep_duration),
            ],
            vec![],
        )
    }

    pub fn case_4() -> Vec<Step> {
        Step::invoke_and_await(
            vec![Step::StopAllWorkerExecutor, Step::RestartShardManager],
            vec![
                Step::StopWorkerExecutors(4),
                Step::StartWorkerExecutors(3),
                Step::Sleep(Duration::from_secs(1)),
                Step::StopWorkerExecutors(2),
            ],
        )
    }
}

#[test]
#[timeout(240000)]
#[flaky(5)]
async fn coordinated_scenario_01_01(
    deps: &EnvBasedTestDependencies,
    cluster_control: &WorkerExecutorClusterControlStub,
    _tracing: &Tracing,
) {
    coordinated_scenario(
        deps,
        cluster_control,
        4,
        vec![
            Scenario::case_1(Duration::from_secs(3)),
            Scenario::case_2(),
            Scenario::case_3(Duration::from_secs(3)),
        ]
        .into_iter()
        .flatten()
        .collect(),
    )
    .await;
}

#[test]
#[timeout(240000)]
#[flaky(5)]
async fn coordinated_scenario_01_02(
    deps: &EnvBasedTestDependencies,
    cluster_control: &WorkerExecutorClusterControlStub,
    _tracing: &Tracing,
) {
    coordinated_scenario(
        deps,
        cluster_control,
        30,
        vec![
            Scenario::case_1(Duration::from_secs(5)),
            Scenario::case_2(),
            Scenario::case_3(Duration::from_secs(3)),
        ]
        .into_iter()
        .flatten()
        .collect(),
    )
    .await;
}

#[test]
#[timeout(240000)]
#[flaky(5)]
async fn coordinated_scenario_02_01(
    deps: &EnvBasedTestDependencies,
    cluster_control: &WorkerExecutorClusterControlStub,
    _tracing: &Tracing,
) {
    coordinated_scenario(
        deps,
        cluster_control,
        10,
        vec![
            Scenario::case_2(),
            Scenario::case_3(Duration::from_secs(3)),
            Scenario::case_1(Duration::from_secs(3)),
        ]
        .into_iter()
        .flatten()
        .collect(),
    )
    .await;
}

#[test]
#[timeout(240000)]
#[flaky(5)]
async fn coordinated_scenario_03_01(
    deps: &EnvBasedTestDependencies,
    cluster_control: &WorkerExecutorClusterControlStub,
    _tracing: &Tracing,
) {
    coordinated_scenario(
        deps,
        cluster_control,
        10,
        vec![
            Scenario::case_3(Duration::from_secs(3)),
            Scenario::case_4(),
            Scenario::case_3(Duration::from_secs(3)),
        ]
        .into_iter()
        .flatten()
        .collect(),
    )
    .await;
}

#[test]
#[timeout(240000)]
#[flaky(5)]
async fn service_is_responsive_to_shard_changes(
    deps: &EnvBasedTestDependencies,
    cluster_control: &WorkerExecutorClusterControlStub,
    _tracing: &Tracing,
) {
    let cluster = ShardingCluster::new(deps, cluster_control);
    cluster.reset().await;
    let workers = cluster.create_component_and_start_workers(4).await;

    let chaos_cluster = cluster.clone();
    let (stop_tx, stop_rx) = mpsc::channel(128);
    let chaos = tokio::spawn(
        async move {
            unstable_environment(&chaos_cluster, stop_rx).await;
        }
        .in_current_span(),
    );

    info!("All workers started");

    for c in 0..2 {
        if c != 0 {
            tokio::time::sleep(INVOCATION_ROUND_GAP).await;
        }
        info!("Invoking workers ({c})");
        cluster.invoke_and_await_workers(&workers).await;
        info!("Invoking workers done ({c})");
    }

    info!("Sharding test completed");
    stop_tx.send(()).await.unwrap();
    chaos.await.unwrap();
}

/// A setting path that is left behind would start the cluster with another shard count.
#[test]
#[timeout(240000)]
async fn the_executors_together_hold_each_of_the_1024_shards_once(
    deps: &EnvBasedTestDependencies,
    cluster_control: &WorkerExecutorClusterControlStub,
    _tracing: &Tracing,
) {
    let cluster = ShardingCluster::new(deps, cluster_control);
    cluster.reset().await;
    let executors = cluster_control.started_indices().await.len();

    let shard_ids = poll_until(
        ROUTING_TABLE_TIMEOUT,
        Duration::from_millis(200),
        "every executor to hold shards",
        || async {
            let table = deps.shard_manager().get_routing_table().await?;
            if table.shards_per_pod().len() < executors {
                return Ok(Err(format!("{table}")));
            }
            let table: golem_api_grpc::proto::golem::shardmanager::RoutingTable = table.into();
            Ok(Ok(table
                .shard_assignments
                .iter()
                .map(|entry| entry.shard_id.as_ref().unwrap().value)
                .collect::<Vec<_>>()))
        },
    )
    .await
    .unwrap();

    let mut shard_ids = shard_ids;
    shard_ids.sort_unstable();
    assert_eq!(
        shard_ids,
        (0..NUMBER_OF_SHARDS as i64).collect::<Vec<_>>(),
        "the assignment sets must together hold ids 0 to 1023, each id in exactly one set"
    );
}

async fn coordinated_scenario(
    deps: &EnvBasedTestDependencies,
    cluster_control: &WorkerExecutorClusterControlStub,
    number_of_workers: usize,
    steps: Vec<Step>,
) {
    let cluster = ShardingCluster::new(deps, cluster_control);
    cluster.reset().await;
    let workers = Arc::new(
        cluster
            .create_component_and_start_workers(number_of_workers)
            .await,
    );

    let (worker_command_tx, worker_command_rx) = mpsc::channel(128);
    let (worker_event_tx, mut worker_event_rx) = mpsc::channel(128);
    let (env_command_tx, env_command_rx) = mpsc::channel(128);
    let (env_event_tx, env_event_rx) = mpsc::channel(128);

    let chaos_cluster = cluster.clone();
    let chaos = tokio::spawn(
        async move {
            coordinated_environment(&chaos_cluster, env_command_rx, env_event_tx).await;
        }
        .in_current_span(),
    );

    let mut checked_command_sender = CheckedCommandSender::new(env_command_tx, env_event_rx);

    let invoker_cluster = cluster.clone();
    let invoker = tokio::task::spawn(
        async move {
            worker_invocation(&invoker_cluster, worker_command_rx, worker_event_tx).await;
        }
        .in_current_span(),
    );

    for step in steps {
        let formatted_step = format!("{step:?}");
        info!("Step: {} - Started", formatted_step);
        match step {
            Step::StartWorkerExecutors(n) => {
                checked_command_sender
                    .send(EnvCommand::StartWorkerExecutors(n))
                    .await;
            }
            Step::StopWorkerExecutors(n) => {
                checked_command_sender
                    .send(EnvCommand::StopWorkerExecutors(n))
                    .await;
            }
            Step::StopAllWorkerExecutor => {
                checked_command_sender
                    .send(EnvCommand::StopAllWorkerExecutor)
                    .await;
            }
            Step::RestartShardManager => {
                checked_command_sender
                    .send(EnvCommand::RestartShardManager)
                    .await;
            }
            Step::Sleep(duration) => {
                tokio::time::sleep(duration).await;
            }
            Step::InvokeAndAwaitWorkersAsync(name) => {
                worker_command_tx
                    .send(WorkerCommand::InvokeAndAwaitWorkers {
                        name,
                        workers: workers.clone(),
                    })
                    .await
                    .unwrap();
            }
            Step::WaitForInvokeAndAwaitResult => {
                let evt = worker_event_rx.recv().await.unwrap();
                info!("Invoke and await completed: {evt:?}");
            }
        }
        info!("Step: {} - Done", formatted_step);
    }

    info!("Sharding test completed");
    worker_command_tx.send(WorkerCommand::Stop).await.unwrap();
    checked_command_sender.send(EnvCommand::Stop).await;
    chaos.await.unwrap();
    invoker.await.unwrap();
}

#[derive(Debug)]
enum Command {
    StartShard,
    StopShard,
    RestartShardManager,
}

/// The `Counter` agents that a sharding scenario invokes.
struct CounterWorkers {
    component: ComponentDto,
    agent_ids: Vec<ParsedAgentKey>,
}

/// The test dependencies and the executor cluster control of the sharding tests, with the
/// operations the scenarios apply to the cluster.
#[derive(Clone)]
struct ShardingCluster {
    deps: EnvBasedTestDependencies,
    cluster_control: WorkerExecutorClusterControlStub,
}

impl ShardingCluster {
    fn new(
        deps: &EnvBasedTestDependencies,
        cluster_control: &WorkerExecutorClusterControlStub,
    ) -> Self {
        Self {
            deps: deps.clone(),
            cluster_control: cluster_control.clone(),
        }
    }

    /// Stops every service of the cluster, clears the shard manager's state and Redis, and
    /// starts the shard manager and every executor again.
    async fn reset(&self) {
        info!("Reset started");
        self.stop_all_worker_executors().await;
        self.stop_shard_manager().await;
        self.clean_shard_manager_state().await;
        self.flush_redis_db().await;
        self.start_shard_manager().await;
        self.start_all_worker_executors().await;
        info!("Reset done");
    }

    async fn create_component_and_start_workers(&self, n: usize) -> CounterWorkers {
        let admin = self.deps.admin().await;
        let (_, env) = admin.app_and_env().await.unwrap();
        info!("Storing component");
        let component = admin
            .component(&env.id, "it_agent_counters_release")
            .name("it:agent-counters")
            .store()
            .await
            .unwrap();
        info!("ComponentId: {}", component.id);

        let mut agent_ids = Vec::new();

        for i in 1..=n {
            info!("Worker {i} starting");
            let agent_id = agent_key!("Counter", format!("sharding-test-{i}"));
            admin
                .start_agent(&component.id, agent_id.clone())
                .await
                .unwrap();
            info!("Worker {i} started");
            agent_ids.push(agent_id);
        }

        info!("All workers started");

        CounterWorkers {
            component,
            agent_ids,
        }
    }

    /// Invokes `increment` on every agent of `workers` at once, and panics when an invocation
    /// fails or when no invocation finishes within [`INVOCATION_JOIN_TIMEOUT`].
    async fn invoke_and_await_workers(&self, workers: &CounterWorkers) {
        let mut tasks = JoinSet::new();
        for agent_id in &workers.agent_ids {
            let admin = self.deps.admin().await;
            tasks.spawn({
                let agent_id = agent_id.clone();
                let component = workers.component.clone();
                async move {
                    let idempotency_key = IdempotencyKey::fresh();
                    let result = admin
                        .invoke_and_await_agent_with_key(
                            &component,
                            &agent_id,
                            &idempotency_key,
                            "increment",
                            data_value!(),
                        )
                        .await;
                    (agent_id, result)
                }
                .in_current_span()
            });
        }

        info!("Workers invoked");
        let mut pending_count = workers.agent_ids.len();
        let mut completed_agents: Vec<String> = Vec::new();
        loop {
            match within(
                INVOCATION_JOIN_TIMEOUT,
                "the next worker invocation",
                tasks.join_next(),
            )
            .await
            {
                Ok(Some(result)) => {
                    let (agent_id, result) = result.unwrap();
                    match result {
                        Ok(_) => {
                            pending_count -= 1;
                            completed_agents.push(agent_id.to_string());
                            info!("Worker invoke success: {agent_id}, pending: {pending_count}",);
                        }
                        Err(err) => {
                            error!("Worker invoke error: {agent_id}, {err:?}");
                            panic!("Worker invoke error: {agent_id}, {err:?}");
                        }
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    let pending: Vec<String> = workers
                        .agent_ids
                        .iter()
                        .map(|a| a.to_string())
                        .filter(|a| !completed_agents.contains(a))
                        .collect();
                    tasks.abort_all();
                    panic!(
                        "Timed out waiting for worker invocations. Still pending ({pending_count}): {}",
                        pending.join(", ")
                    );
                }
            }
        }
        info!("All workers finished invocation");
    }

    async fn start_all_worker_executors(&self) {
        let stopped = self.cluster_control.stopped_indices().await;
        for idx in stopped {
            self.cluster_control.start(idx).await;
        }
    }

    async fn start_random_worker_executors(&self, n: usize) {
        let mut stopped = self.cluster_control.stopped_indices().await;
        if !stopped.is_empty() {
            stopped.shuffle(&mut rng());
            for idx in &stopped[0..n] {
                self.cluster_control.start(*idx).await;
            }
        }
    }

    async fn stop_random_worker_executors(&self, n: usize) {
        let mut started = self.cluster_control.started_indices().await;
        if !started.is_empty() {
            started.shuffle(&mut rng());
            for idx in &started[0..n] {
                self.cluster_control.stop(*idx).await;
            }
        }
    }

    async fn stop_all_worker_executors(&self) {
        let started = self.cluster_control.started_indices().await;
        for idx in started {
            self.cluster_control.stop(idx).await;
        }
    }

    async fn start_shard_manager(&self) {
        self.cluster_control.start_shard_manager().await;
    }

    async fn stop_shard_manager(&self) {
        self.cluster_control.stop_shard_manager().await;
    }

    async fn restart_shard_manager(&self) {
        self.cluster_control.restart_shard_manager().await;
    }

    async fn flush_redis_db(&self) {
        // Route through the parent-owned Redis owner so reset/control
        // operations all go through the single source of truth instead
        // of opening a worker-local connection. Matches every other
        // lifecycle call in `ShardingCluster::reset`.
        self.cluster_control
            .flush_redis_db(0)
            .await
            .expect("WorkerExecutorClusterControl::flush_redis_db(0) must succeed");
    }

    async fn clean_shard_manager_state(&self) {
        match self.deps.rdb().info() {
            DbInfo::Sqlite(_) => {
                let sqlite_files = [
                    "shard_manager.db",
                    "shard_manager.db-shm",
                    "shard_manager.db-wal",
                ];

                for file in sqlite_files {
                    let _ = tokio::fs::remove_file(
                        self.deps.temp_directory().join("sqlite").join(file),
                    )
                    .await;
                }
            }
            DbInfo::Postgres(pg) => {
                let pool = sqlx::PgPool::connect(&pg.public_connection_string())
                    .await
                    .expect("Failed to connect to Postgres");
                sqlx::query("DELETE FROM golem_shard_manager.shard_manager_state")
                    .execute(&pool)
                    .await
                    .expect("Failed to clean shard_manager_state");
                let _ = sqlx::query("DELETE FROM golem_shard_manager.quota_leases")
                    .execute(&pool)
                    .await;
                let _ = sqlx::query("DELETE FROM golem_shard_manager.quota_resources")
                    .execute(&pool)
                    .await;
                // The local-mode mirror of the shard state; assignments first, because of
                // the foreign key.
                let _ = sqlx::query("DELETE FROM golem_shard_manager.shard_assignments")
                    .execute(&pool)
                    .await;
                let _ = sqlx::query("DELETE FROM golem_shard_manager.executor_leases")
                    .execute(&pool)
                    .await;
                pool.close().await;
            }
            DbInfo::Mysql(_) => {
                panic!("Mysql is not supported in sharding tests");
            }
        }
    }
}

#[derive(Debug, Clone)]
enum Step {
    StartWorkerExecutors(usize),
    StopWorkerExecutors(usize),
    StopAllWorkerExecutor,
    RestartShardManager,
    Sleep(Duration),
    InvokeAndAwaitWorkersAsync(String),
    WaitForInvokeAndAwaitResult,
}

impl Step {
    pub fn invoke_and_await(before_invoke: Vec<Step>, before_await: Vec<Step>) -> Vec<Step> {
        let step_count = before_invoke.len() + 1 + before_await.len();
        let mut step_descriptions = Vec::with_capacity(step_count);
        let mut steps = Vec::with_capacity(step_count);

        {
            for step in &before_invoke {
                step_descriptions.push(format!("{step:?}"));
            }

            step_descriptions.push("Invoke".to_string());

            for step in &before_await {
                step_descriptions.push(format!("{step:?}"));
            }

            step_descriptions.push("Wait".to_string());
        }
        let description = step_descriptions.join(", ");

        {
            for step in before_invoke {
                steps.push(step);
            }

            steps.push(Step::InvokeAndAwaitWorkersAsync(description));

            for step in before_await {
                steps.push(step);
            }

            steps.push(Step::WaitForInvokeAndAwaitResult)
        }

        steps
    }
}

#[allow(dead_code)]
#[derive(Debug)]
enum EnvCommand {
    StartWorkerExecutors(usize),
    StopWorkerExecutors(usize),
    StopAllWorkerExecutor,
    StartShardManager,
    StopShardManager,
    RestartShardManager,
    Stop,
}

impl EnvCommand {
    fn response_event(&self) -> Option<EnvEvent> {
        match self {
            EnvCommand::StartWorkerExecutors(_) => Some(EnvEvent::StartWorkerExecutorsDone),
            EnvCommand::StopWorkerExecutors(_) => Some(EnvEvent::StopWorkerExecutorsDone),
            EnvCommand::StopAllWorkerExecutor => Some(EnvEvent::StopAllWorkerExecutorDone),
            EnvCommand::StartShardManager => Some(EnvEvent::StartShardManagerDone),
            EnvCommand::StopShardManager => Some(EnvEvent::StopShardManagerDone),
            EnvCommand::RestartShardManager => Some(EnvEvent::RestartShardManagerDone),
            EnvCommand::Stop => None,
        }
    }
}

#[allow(clippy::enum_variant_names)]
#[derive(Debug, PartialEq)]
enum EnvEvent {
    StartWorkerExecutorsDone,
    StopWorkerExecutorsDone,
    StopAllWorkerExecutorDone,
    StartShardManagerDone,
    StopShardManagerDone,
    RestartShardManagerDone,
}

struct CheckedCommandSender {
    env_command_tx: mpsc::Sender<EnvCommand>,
    env_event_rx: mpsc::Receiver<EnvEvent>,
}

impl CheckedCommandSender {
    fn new(
        env_command_tx: mpsc::Sender<EnvCommand>,
        env_event_rx: mpsc::Receiver<EnvEvent>,
    ) -> Self {
        Self {
            env_command_tx,
            env_event_rx,
        }
    }

    async fn send(&mut self, command: EnvCommand) {
        let response_event = command.response_event();
        self.env_command_tx.send(command).await.unwrap();
        if let Some(response_event) = response_event {
            let event = self.env_event_rx.recv().await.unwrap();
            assert_eq!(event, response_event);
        };
    }
}

enum WorkerCommand {
    InvokeAndAwaitWorkers {
        name: String,
        workers: Arc<CounterWorkers>,
    },
    Stop,
}

#[derive(Debug)]
enum WorkerEvent {
    #[allow(dead_code)]
    InvokeAndAwaitWorkersCompleted(String),
}

async fn coordinated_environment(
    cluster: &ShardingCluster,
    mut command_rx: mpsc::Receiver<EnvCommand>,
    event_tx: mpsc::Sender<EnvEvent>,
) {
    info!("Starting Golem Sharding Tester");

    loop {
        let command = command_rx.recv().await.unwrap();
        let formatted_command = format!("{command:?}");
        let response_event = command.response_event();

        info!("Command: {} - Started", formatted_command);
        match command {
            EnvCommand::StartWorkerExecutors(n) => {
                cluster.start_random_worker_executors(n).await;
            }
            EnvCommand::StopWorkerExecutors(n) => {
                cluster.stop_random_worker_executors(n).await;
            }
            EnvCommand::StopAllWorkerExecutor => {
                cluster.stop_all_worker_executors().await;
            }
            EnvCommand::StartShardManager => {
                cluster.start_shard_manager().await;
            }
            EnvCommand::StopShardManager => {
                cluster.stop_shard_manager().await;
            }
            EnvCommand::RestartShardManager => {
                cluster.restart_shard_manager().await;
            }
            EnvCommand::Stop => break,
        }

        if let Some(response_event) = response_event {
            event_tx.send(response_event).await.unwrap();
        }

        info!("Command: {} - Done", formatted_command);
    }
}

async fn worker_invocation(
    cluster: &ShardingCluster,
    mut command_rx: mpsc::Receiver<WorkerCommand>,
    event_tx: mpsc::Sender<WorkerEvent>,
) {
    while let WorkerCommand::InvokeAndAwaitWorkers { name, workers } =
        command_rx.recv().await.unwrap()
    {
        cluster.invoke_and_await_workers(&workers).await;
        event_tx
            .send(WorkerEvent::InvokeAndAwaitWorkersCompleted(name))
            .await
            .unwrap();
    }
}

async fn unstable_environment(cluster: &ShardingCluster, mut stop_rx: mpsc::Receiver<()>) {
    info!("Starting Golem Sharding Tester");

    async fn worker(cluster: &ShardingCluster) {
        let mut commands = [
            Command::StartShard,
            Command::StopShard,
            Command::RestartShardManager,
        ];
        commands.shuffle(&mut rng());
        let command = &commands[0];
        let formatted_command = format!("{command:?}");
        info!("Command: {} - Started", formatted_command);
        match command {
            Command::StartShard => {
                cluster.start_random_worker_executors(1).await;
            }
            Command::StopShard => {
                cluster.stop_random_worker_executors(1).await;
            }
            Command::RestartShardManager => {
                cluster.restart_shard_manager().await;
            }
        }
        info!("Command: {} - Done", formatted_command);
    }

    fn random_seconds() -> u64 {
        rng().random_range(1..10)
    }

    // A blocking sleep on purpose: it also stalls this worker thread, which is part of the
    // chaos timing the test was tuned for.
    while stop_rx.try_recv().is_err() {
        std::thread::sleep(Duration::from_secs(random_seconds()));
        worker(cluster).await;
    }
}

// ========================================================================
// Oplog processor plugin tests
// ========================================================================

/// How long a test waits for the processor callbacks and for the oplog completions behind them.
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(120);

/// How long an agent may take to become idle or running again after its executor moved.
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(60);

/// How long an agent may take to become idle or running again after a simulated crash.
const CRASH_RECOVERY_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the shard manager gets to detect an executor loss and reassign the shards.
const REASSIGNMENT_GRACE: Duration = Duration::from_secs(5);

/// How long an executor stays stopped before it starts again.
const EXECUTOR_DOWNTIME: Duration = Duration::from_secs(3);

/// How often the standalone test checks for the first tool batch.
const FIRST_BATCH_POLL: Duration = Duration::from_millis(100);

/// A `Repository` agent of the counters component with the oplog processor installed, on a
/// cluster reset to 16 shards.
struct ProcessorCounterFixture {
    user: TestUserContext<EnvBasedTestDependencies>,
    component: ComponentDto,
    repo_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    callbacks: OplogProcessorCallbacks,
}

impl ProcessorCounterFixture {
    async fn new(cluster: &ShardingCluster) -> anyhow::Result<Self> {
        cluster.reset().await;

        let user = cluster.deps.admin().await;
        let (_, env) = user.app_and_env().await?;
        let callbacks = OplogProcessorCallbacks::start().await?;
        let processor = OplogProcessorPlugin::register(
            &user,
            &env.id,
            &format!("oplog-processor-{}", Uuid::new_v4()),
        )
        .await?;
        let component = user
            .component(&env.id, "it_agent_counters_release")
            .name("it:agent-counters")
            .with_parametrized_plugin(
                "Repository",
                &processor.grant.id,
                0,
                callbacks.plugin_parameters(),
            )
            .store()
            .await?;

        let repo_id = agent_key!("Repository", "worker1");
        let worker_id = user.start_agent(&component.id, repo_id.clone()).await?;
        Ok(Self {
            user,
            component,
            repo_id,
            worker_id,
            callbacks,
        })
    }

    /// Adds the items `G{i}` / `Item {i}` for each `i` of `items`, one call at a time.
    async fn add(&self, items: Range<usize>) -> anyhow::Result<()> {
        for i in items {
            self.user
                .invoke_and_await_agent(
                    &self.component,
                    &self.repo_id,
                    "add",
                    data_value!(format!("G{i}"), format!("Item {i}")),
                )
                .await?;
        }
        Ok(())
    }

    /// Waits until the agent is idle or running again.
    async fn wait_until_recovered(&self, timeout: Duration) -> anyhow::Result<()> {
        self.user
            .wait_for_statuses(
                &self.worker_id,
                &[AgentStatus::Idle, AgentStatus::Running],
                timeout,
            )
            .await?;
        Ok(())
    }

    /// Two-phase setup gate: waits for `expected` invocations in the oplog, then for their
    /// callbacks.
    async fn wait_for_delivery(&self, expected: usize) -> anyhow::Result<()> {
        self.callbacks
            .wait_for_oplog_completions(&self.user, &self.worker_id, expected, CALLBACK_TIMEOUT)
            .await?;
        self.callbacks
            .wait_for_invocations(expected, CALLBACK_TIMEOUT)
            .await?;
        Ok(())
    }

    async fn source_history(&self) -> anyhow::Result<SourceHistory> {
        let oplog = self
            .user
            .get_oplog(&self.worker_id, OplogIndex::INITIAL)
            .await?;
        Ok(SourceHistory::of(&oplog))
    }
}

/// The invocations of a source agent's oplog.
struct SourceHistory {
    /// The method of each `AgentInvocationStarted`, with `agent-initialization` for the
    /// constructor.
    method_names: Vec<String>,
    /// The oplog indexes of the `AgentInvocationFinished` entries, sorted.
    finish_indices: Vec<u64>,
}

impl SourceHistory {
    fn of(oplog: &[PublicOplogEntryWithIndex]) -> Self {
        let method_names = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(start) => Some(match &start.invocation {
                    PublicAgentInvocation::AgentInitialization(_) => {
                        "agent-initialization".to_string()
                    }
                    PublicAgentInvocation::AgentMethodInvocation(method) => {
                        method.method_name.clone()
                    }
                    other => panic!("unexpected source invocation: {other:?}"),
                }),
                _ => None,
            })
            .collect();
        let mut finish_indices = finished_indices(oplog);
        finish_indices.sort_unstable();
        Self {
            method_names,
            finish_indices,
        }
    }

    fn count_of(&self, method: &str) -> usize {
        self.method_names
            .iter()
            .filter(|name| name.as_str() == method)
            .count()
    }
}

/// The number of `names` equal to `name`.
fn count_named(names: &[String], name: &str) -> usize {
    names.iter().filter(|f| f.as_str() == name).count()
}

/// Stops two random executors, gives the shard manager time to reassign their shards, and starts
/// two again.
async fn restart_two_random_executors(cluster: &ShardingCluster) {
    cluster.stop_random_worker_executors(2).await;
    tokio::time::sleep(REASSIGNMENT_GRACE).await;
    cluster.start_random_worker_executors(2).await;
}

/// The local server that the provider tool reports its promise checkpoints and its effects to.
struct ProviderCheckpoints {
    server: LocalHttpServer,
    /// The oplog index of each promise the provider created, from `POST /standalone-promise`.
    promise_indices: mpsc::UnboundedReceiver<OplogIndex>,
    /// The number of effects the provider performed, from `POST /`.
    effects: Arc<AtomicUsize>,
}

impl ProviderCheckpoints {
    async fn start() -> anyhow::Result<Self> {
        let (checkpoint_tx, promise_indices) = mpsc::unbounded_channel();
        let effects = Arc::new(AtomicUsize::new(0));
        let received_effects = effects.clone();
        let server = LocalHttpServer::serve(
            Router::new()
                .route(
                    "/standalone-promise",
                    post(move |body: Bytes| {
                        let tx = checkpoint_tx.clone();
                        async move {
                            let index = std::str::from_utf8(&body).unwrap().parse::<u64>().unwrap();
                            tx.send(OplogIndex::from_u64(index)).unwrap();
                            StatusCode::NO_CONTENT
                        }
                    }),
                )
                .route(
                    "/",
                    post(move || {
                        let effects = received_effects.clone();
                        async move {
                            effects.fetch_add(1, Ordering::SeqCst);
                            StatusCode::NO_CONTENT
                        }
                    }),
                ),
        )
        .await?;
        Ok(Self {
            server,
            promise_indices,
            effects,
        })
    }

    /// The environment of the caller component, which the provider tool reads its ports from.
    fn caller_env(&self) -> BTreeMap<String, String> {
        let port = self.server.port().to_string();
        BTreeMap::from([
            ("PROVIDER_PROMISE_CHECKPOINT_PORT".into(), port.clone()),
            ("NATIVE_ORDER_HTTP_PORT".into(), port),
        ])
    }

    fn effects(&self) -> usize {
        self.effects.load(Ordering::SeqCst)
    }
}

async fn restart_executors_and_complete_tool_promise(
    cluster: &ShardingCluster,
    source: &OwnedAgentId,
    promise: &PromiseId,
) -> anyhow::Result<()> {
    cluster.stop_all_worker_executors().await;
    cluster.start_all_worker_executors().await;
    let routing = cluster.deps.shard_manager().get_routing_table().await?;
    let pod = routing
        .lookup(&source.agent_id)
        .context("standalone source has no executor assignment")?;
    let mut executor =
        WorkerExecutorClient::connect(format!("http://{}:{}", pod.ip, pod.port)).await?;
    let response = executor
        .complete_promise(CompletePromiseRequest {
            promise_id: Some(promise.clone().into()),
            data: Vec::new(),
            environment_id: Some(source.environment_id.into()),
            auth_ctx: Some(AuthCtx::System.into()),
        })
        .await?
        .into_inner();
    ensure!(
        matches!(response.result, Some(complete_promise_response::Result::Success(ref success)) if success.completed),
        "standalone promise completion failed: {response:?}"
    );
    Ok(())
}

#[test]
#[timeout(360000)]
async fn standalone_tool_oplog_processors_survive_executor_reconstruction(
    deps: &EnvBasedTestDependencies,
    cluster_control: &WorkerExecutorClusterControlStub,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let cluster = ShardingCluster::new(deps, cluster_control);
    cluster.reset().await;
    let user = deps.admin().await;
    let (_, env) = user.app_and_env().await?;
    let mut checkpoints = ProviderCheckpoints::start().await?;
    let processors = StandaloneToolProcessors::deploy(
        &user,
        &env.id,
        StandaloneToolOptions {
            caller_env: checkpoints.caller_env(),
            filesystem_access: ToolFilesystemAccess::Allowed,
            plugin_name_suffix: format!("-{}", Uuid::new_v4()),
        },
    )
    .await?;

    let (source, promise) =
        schedule_and_capture_source(deps, &user, &processors, &mut checkpoints).await?;

    // Remove both live installations before reconstructing the accepted owner.
    // Its remaining batches must still use the descriptors pinned at acceptance.
    processors.uninstall_live_installations(&user).await?;
    restart_executors_and_complete_tool_promise(&cluster, &source, &promise).await?;

    let response = processors
        .invoke_no_stream(deps, &user, "standalone-promise", "await")
        .await?;
    ensure!(
        response.status.is_success(),
        "reconstructed invocation returned {}: {}",
        response.status,
        response.body
    );
    assert!(
        response.body.contains("no-stream:standalone-promise"),
        "{}",
        response.body
    );
    assert_eq!(checkpoints.effects(), 1);

    await_and_check_deliveries(&user, &processors, &source).await
}

/// Schedules the tool invocation, waits for the provider's promise checkpoint and the first
/// tool batch, and checks the standalone source agent that the batch names. Nothing is delivered
/// and no effect is performed yet. Returns the source and its pending promise.
async fn schedule_and_capture_source(
    deps: &EnvBasedTestDependencies,
    user: &TestUserContext<EnvBasedTestDependencies>,
    processors: &StandaloneToolProcessors,
    checkpoints: &mut ProviderCheckpoints,
) -> anyhow::Result<(OwnedAgentId, PromiseId)> {
    let response = processors
        .invoke_no_stream(deps, user, "standalone-promise", "schedule")
        .await?;
    let invocation_id = response
        .invocation_id
        .context("standalone invocation receipt")?;
    ensure!(
        response.status.is_success(),
        "standalone invocation returned {}: {}",
        response.status,
        response.body
    );
    let promise_index = within(
        CALLBACK_TIMEOUT,
        "the provider's promise checkpoint",
        checkpoints.promise_indices.recv(),
    )
    .await?
    .context("promise checkpoint server stopped")?;
    let source_id = poll_until(
        CALLBACK_TIMEOUT,
        FIRST_BATCH_POLL,
        "the first tool batch",
        || async {
            Ok(processors
                .tool
                .batches()
                .first()
                .map(|batch| batch.source_worker_id.clone())
                .ok_or_else(|| "no tool batch yet".to_string()))
        },
    )
    .await?;
    let source = OwnedAgentId {
        environment_id: processors.env,
        agent_id: source_id.parse()?,
    };
    let oplog = user.get_oplog(&source, OplogIndex::INITIAL).await?;
    let PublicOplogEntry::Create(create) = &oplog[0].entry else {
        panic!("standalone source has no Create entry")
    };
    let fingerprint = AgentFingerprint(create.instance_id);
    assert_eq!(create.owner_kind, OwnerKind::StandaloneTool);
    assert_eq!(
        create.standalone_tool.as_ref().unwrap().invocation_id,
        invocation_id.id()
    );
    assert_eq!(
        create
            .initial_active_plugins
            .iter()
            .map(|plugin| plugin.installation_name.as_str())
            .collect::<HashSet<_>>(),
        HashSet::from([
            processors.tool_installation.installation_name.as_str(),
            processors
                .middleware_installation
                .installation_name
                .as_str(),
        ])
    );
    assert_eq!(processors.tool.batches().invocation_count(), 0);
    assert_eq!(checkpoints.effects(), 0);
    let promise = PromiseId {
        agent_id: source.agent_id,
        fingerprint,
        oplog_idx: promise_index,
    };
    Ok((source, promise))
}

/// The tool and middleware processors each receive the one finished invocation of `source`,
/// once, and the baseline processor receives nothing.
async fn await_and_check_deliveries(
    user: &TestUserContext<EnvBasedTestDependencies>,
    processors: &StandaloneToolProcessors,
    source: &OwnedAgentId,
) -> anyhow::Result<()> {
    processors
        .tool
        .wait_for_invocations(1, CALLBACK_TIMEOUT)
        .await?;
    processors
        .middleware
        .wait_for_invocations(1, CALLBACK_TIMEOUT)
        .await?;
    tokio::time::sleep(QUIET_WINDOW).await;
    let tool = processors.tool.batches();
    let middleware = processors.middleware.batches();
    let oplog = user.get_oplog(source, OplogIndex::INITIAL).await?;
    let finishes = finished_indices(&oplog);
    assert_eq!(finishes.len(), 1);
    let source_id = source.agent_id.to_string();
    for batches in [&tool, &middleware] {
        assert!(
            batches
                .iter()
                .all(|batch| batch.source_worker_id == source_id && batch.agent_type.is_none())
        );
        assert_eq!(batches.invocation_indices(), finishes);
        batches.assert_unique_oplog_indices();
    }
    assert!(
        processors.baseline.batches().is_empty(),
        "component baseline must not receive standalone tool entries"
    );
    Ok(())
}

/// How long the standalone test waits for late callbacks before it reads them.
const QUIET_WINDOW: Duration = Duration::from_secs(5);

// ========================================================================
// I1: Shard reassignment — no entry loss
// ========================================================================

#[test]
#[timeout(240000)]
#[flaky(3)]
async fn oplog_processor_shard_reassignment_no_loss(
    deps: &EnvBasedTestDependencies,
    cluster_control: &WorkerExecutorClusterControlStub,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let cluster = ShardingCluster::new(deps, cluster_control);
    let fixture = ProcessorCounterFixture::new(&cluster).await?;
    fixture.add(0..3).await?;
    fixture.wait_for_delivery(4).await?;

    // Shard reassignment: stop 2 executors, allow reassignment, then start them back.
    restart_two_random_executors(&cluster).await;
    // Wait for the worker to become usable again after shard movement.
    fixture.wait_until_recovered(RECOVERY_TIMEOUT).await?;
    fixture.add(3..6).await?;

    let batches = fixture
        .callbacks
        .wait_for_invocations(7, CALLBACK_TIMEOUT)
        .await?;
    let history = fixture.source_history().await?;
    // A processor may receive the start and finish in different instances. Its
    // resident name map is not authoritative; compare delivered finish indices
    // against the source history, including duplicates and missing completions.
    let mut delivered_completions = batches.invocation_indices();
    delivered_completions.sort_unstable();
    assert_eq!(history.finish_indices.len(), 7);
    assert_eq!(delivered_completions, history.finish_indices);
    // Exactly-once: exactly 1 init + 6 adds, no duplicates across shard reassignment.
    assert_eq!(history.count_of("agent-initialization"), 1);
    assert_eq!(history.count_of("add"), 6);
    batches.assert_unique_oplog_indices();
    Ok(())
}

// ========================================================================
// I2: Shard move with in-flight batch
// ========================================================================

#[test]
#[timeout(240000)]
#[flaky(3)]
async fn oplog_processor_shard_move_inflight(
    deps: &EnvBasedTestDependencies,
    cluster_control: &WorkerExecutorClusterControlStub,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let cluster = ShardingCluster::new(deps, cluster_control);
    let fixture = ProcessorCounterFixture::new(&cluster).await?;
    fixture.add(0..2).await?;
    fixture
        .callbacks
        .wait_for_oplog_completions(&fixture.user, &fixture.worker_id, 3, CALLBACK_TIMEOUT)
        .await?;

    // Stop all executors immediately — before flush timer fires
    cluster.stop_all_worker_executors().await;
    cluster.start_all_worker_executors().await;
    tokio::time::sleep(REASSIGNMENT_GRACE).await;
    fixture.wait_until_recovered(RECOVERY_TIMEOUT).await?;
    fixture.add(2..4).await?;

    fixture
        .callbacks
        .wait_for_oplog_completions(&fixture.user, &fixture.worker_id, 5, CALLBACK_TIMEOUT)
        .await?;
    let batches = fixture
        .callbacks
        .wait_for_invocations(5, CALLBACK_TIMEOUT)
        .await?;
    let history = fixture.source_history().await?;
    assert_eq!(history.finish_indices.len(), 5);
    // A shard move can split start/finish across plugin instances, losing the
    // callback's function name. Completion indices still identify every delivery.
    let mut delivered = batches.invocation_indices();
    delivered.sort_unstable();
    assert_eq!(
        delivered, history.finish_indices,
        "Missing or duplicate completions: {batches:?}"
    );
    assert_eq!(history.count_of("agent-initialization"), 1);
    assert_eq!(history.count_of("add"), 4);
    Ok(())
}

// ========================================================================
// I3: Locality recovery — delivery continues after shard reassignment
// ========================================================================

#[test]
#[timeout(480000)]
#[flaky(5)]
async fn oplog_processor_locality_recovery(
    deps: &EnvBasedTestDependencies,
    cluster_control: &WorkerExecutorClusterControlStub,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let cluster = ShardingCluster::new(deps, cluster_control);
    let fixture = ProcessorCounterFixture::new(&cluster).await?;
    fixture.add(0..3).await?;
    fixture.wait_for_delivery(4).await?;

    restart_two_random_executors(&cluster).await;
    fixture.wait_until_recovered(RECOVERY_TIMEOUT).await?;
    fixture.add(3..6).await?;

    let batches = fixture
        .callbacks
        .wait_for_invocations(7, CALLBACK_TIMEOUT)
        .await?;
    let fn_names = batches.function_names();
    // Exactly-once: exactly 1 init + 6 adds, no duplicates after locality recovery.
    assert_eq!(count_named(&fn_names, "agent-initialization"), 1);
    assert_eq!(count_named(&fn_names, "add"), 6);
    batches.assert_unique_oplog_indices();
    Ok(())
}

// ========================================================================
// I4: End-to-end stress with crashes
// ========================================================================

#[test]
#[timeout(360000)]
#[flaky(5)]
async fn oplog_processor_stress_with_crashes(
    deps: &EnvBasedTestDependencies,
    cluster_control: &WorkerExecutorClusterControlStub,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let cluster = ShardingCluster::new(deps, cluster_control);
    let fixture = ProcessorCounterFixture::new(&cluster).await?;

    for i in 0..20 {
        fixture.add(i..i + 1).await?;

        // Crash at iteration 7
        if i == 7 {
            info!("I4: Triggering simulated crash at iteration {i}");
            fixture.user.simulated_crash(&fixture.worker_id).await?;
            fixture.wait_until_recovered(CRASH_RECOVERY_TIMEOUT).await?;
        }

        // Stop/start executor at iteration 14
        if i == 14 {
            info!("I4: Stopping/starting executor at iteration {i}");
            cluster.stop_random_worker_executors(1).await;
            tokio::time::sleep(EXECUTOR_DOWNTIME).await;
            cluster.start_random_worker_executors(1).await;
            tokio::time::sleep(REASSIGNMENT_GRACE).await;
            fixture.wait_until_recovered(RECOVERY_TIMEOUT).await?;
        }
    }

    // Exactly-once: exactly 1 init + 20 adds, no duplicates despite crash + executor restart.
    let batches = fixture
        .callbacks
        .wait_for_invocations(21, CALLBACK_TIMEOUT)
        .await?;
    let fn_names = batches.function_names();
    assert_eq!(count_named(&fn_names, "agent-initialization"), 1);
    assert_eq!(count_named(&fn_names, "add"), 20);
    batches.assert_unique_oplog_indices();
    Ok(())
}

#[cfg(unix)]
mod unix {
    use super::*;
    use golem_common::schema::SchemaValue;
    use test_r::{test, timeout};

    /// Under the executor's `suspend_after` (10s by default), so the sleep runs in flight instead
    /// of suspending the agent: the executors freeze mid-invocation, which is the case a lease
    /// alone cannot stop - a frozen executor wakes up still holding work it can try to finish.
    const DELAY_MILLIS: u64 = 8_000;

    /// How long after the invocations start the executors are frozen, so that every invocation
    /// is inside its sleep.
    const INVOCATIONS_IN_FLIGHT: Duration = Duration::from_secs(2);

    /// How long the executors stay frozen. Long enough for the shard manager to have taken the
    /// frozen executors' shards away and granted them to the survivor at a higher epoch, so that
    /// it recovers and finishes their invocations itself, and past the delay, so that the frozen
    /// executors' own sleeps are over the moment they wake. What normally moves the shards is the
    /// shard manager's health check, which unregisters an executor once its probes and their
    /// retries have gone unanswered, usually well before its lease runs out; and the worker
    /// service's keep-alive drops the calls stuck on a frozen executor, so that they are retried
    /// against the new owner. The lease is only the upper bound on the move: at the default 60s,
    /// renewed every 20s and reaped on a 20s tick, an unrenewed lease is gone within 80s of the
    /// pause. That bound keeps a thawed executor from waking up as the owner; it does not stretch
    /// the callers' retries, which count on the health check.
    const PAUSE_WINDOW: Duration = Duration::from_secs(90);

    /// The `InstantiationGrowthCounter` agents that the pause test invokes.
    struct FencedAgents {
        component: ComponentDto,
        agents: Vec<(ParsedAgentKey, OwnedAgentId)>,
    }

    #[test]
    #[timeout(360000)]
    // Not `#[flaky]`, unlike the scenarios above: what this pins is that a duplicate never
    // happens, and a retry would hide one that only happens some of the time.
    async fn an_executor_paused_until_its_shards_move_cannot_finish_the_invocations_it_started(
        deps: &EnvBasedTestDependencies,
        cluster_control: &WorkerExecutorClusterControlStub,
        _tracing: &Tracing,
    ) {
        let cluster = ShardingCluster::new(deps, cluster_control);
        cluster.reset().await;
        let admin = deps.admin().await;
        let fenced = start_fenced_agents(&admin).await;

        // Read before anything is in flight, so that connecting does not eat into the delay the
        // executors have to be frozen inside.
        let pool = match deps.rdb().info() {
            DbInfo::Postgres(pg) => sqlx::PgPool::connect(&pg.public_connection_string())
                .await
                .expect("Failed to connect to Postgres"),
            _ => panic!("this test only implements reading the stored owning epochs from Postgres"),
        };
        let mut initial_epochs = Vec::new();
        for (parsed_agent_id, agent_id) in &fenced.agents {
            let epoch = stored_owning_epoch(&pool, agent_id)
                .await
                .unwrap_or_else(|| {
                    panic!("{parsed_agent_id}: the owning epoch is recorded before the first entry")
                });
            initial_epochs.push(epoch);
        }

        let mut invocations = JoinSet::new();
        for (parsed_agent_id, _) in &fenced.agents {
            let user = deps.admin().await;
            let component = fenced.component.clone();
            let parsed_agent_id = parsed_agent_id.clone();
            invocations.spawn(
                async move {
                    let result = user
                        .invoke_and_await_agent_with_key(
                            &component,
                            &parsed_agent_id,
                            &IdempotencyKey::fresh(),
                            "delayed_increment",
                            data_value!(DELAY_MILLIS),
                        )
                        .await;
                    (parsed_agent_id, result)
                }
                .in_current_span(),
            );
        }

        freeze_survivor_takeover_and_thaw(cluster_control).await;

        while let Some(joined) = within(
            INVOCATION_JOIN_TIMEOUT,
            "the invocations to finish",
            invocations.join_next(),
        )
        .await
        .expect("Timed out waiting for the invocations to finish")
        {
            let (parsed_agent_id, result) = joined.unwrap();
            let value = result
                .unwrap_or_else(|err| panic!("{parsed_agent_id}: invocation failed: {err:?}"))
                .into_return_value()
                .unwrap_or_else(|| panic!("{parsed_agent_id}: expected a return value"));
            assert_eq!(
                value,
                SchemaValue::U32(1),
                "{parsed_agent_id}: the delayed increment must be applied exactly once"
            );
        }

        assert_epochs_never_decrease(&pool, &fenced.agents, &initial_epochs).await;
        pool.close().await;

        assert_every_started_executor_serves(cluster_control, "while the invocations finished")
            .await;

        assert_single_completion_and_state(&admin, &fenced).await;

        // Again after the follow-up calls: they are the first new traffic after the thaw, and the
        // first chance for a re-registered executor to recover agents on a shard it was given back.
        assert_every_started_executor_serves(
            cluster_control,
            "while the agents were invoked again",
        )
        .await;
    }

    async fn start_fenced_agents(
        admin: &TestUserContext<EnvBasedTestDependencies>,
    ) -> FencedAgents {
        let (_, env) = admin.app_and_env().await.unwrap();
        let component = admin
            .component(&env.id, "it_agent_counters_release")
            .name("it:agent-counters")
            .store()
            .await
            .unwrap();

        let mut agents = Vec::new();
        for i in 1..=8 {
            let parsed_agent_id = agent_key!("InstantiationGrowthCounter", format!("fenced-{i}"));
            let agent_id = admin
                .start_agent(&component.id, parsed_agent_id.clone())
                .await
                .unwrap();
            agents.push((parsed_agent_id, agent_id));
        }
        FencedAgents { component, agents }
    }

    /// Freezes every executor but one while the invocations are inside their sleeps, waits
    /// [`PAUSE_WINDOW`], and thaws them.
    async fn freeze_survivor_takeover_and_thaw(cluster_control: &WorkerExecutorClusterControlStub) {
        // Every invocation is inside its sleep now, on whichever executor owns its agent. Freezing
        // all executors but one leaves the survivor as the only one to take their shards over, so
        // nothing here needs to know which executor owned which agent.
        tokio::time::sleep(INVOCATIONS_IN_FLIGHT).await;
        let started = cluster_control.started_indices().await;
        let (survivor, frozen) = started
            .split_first()
            .expect("the reset starts every executor");
        info!("Pausing worker executors {frozen:?}, keeping {survivor}");
        for idx in frozen {
            cluster_control.pause(*idx).await;
        }

        tokio::time::sleep(PAUSE_WINDOW).await;

        // Thawed, the frozen executors carry on from exactly where they stopped, still holding
        // invocations the survivor now owns. For each one, either the executor gives the agent up
        // when it re-registers, or it finishes the sleep first and the fence refuses its write.
        // Which of the two each agent took is a race this cannot steer, and both are safe only
        // because the survivor recorded a higher epoch first, which the epoch check asserts.
        // The refusal itself is pinned deterministically by golem-worker-executor's oplog and
        // indexed-storage tests; in a live cluster it is visible as
        // `golem_oplog_epoch_fence_total{op="append",outcome="refused"}`.
        info!("Resuming worker executors {frozen:?}");
        for idx in frozen {
            cluster_control.resume(*idx).await;
        }
    }

    /// No agent's stored owning epoch went down, and at least one went up.
    async fn assert_epochs_never_decrease(
        pool: &sqlx::PgPool,
        agents: &[(ParsedAgentKey, OwnedAgentId)],
        initial_epochs: &[i64],
    ) {
        let mut owner_changed = false;
        for ((parsed_agent_id, agent_id), initial) in agents.iter().zip(initial_epochs) {
            let current = stored_owning_epoch(pool, agent_id)
                .await
                .unwrap_or_else(|| {
                    panic!("{parsed_agent_id}: the owning epoch is no longer recorded")
                });
            assert!(
                current >= *initial,
                "{parsed_agent_id}: the stored epoch went down from {initial} to {current}"
            );
            owner_changed |= current > *initial;
        }
        assert!(
            owner_changed,
            "no agent's shard changed owner during the test, so the run exercised neither the \
             give-up nor the fence"
        );
    }

    /// Each agent's oplog records one completion of the delayed call, and one more increment
    /// returns two.
    async fn assert_single_completion_and_state(
        admin: &TestUserContext<EnvBasedTestDependencies>,
        fenced: &FencedAgents,
    ) {
        for (parsed_agent_id, agent_id) in &fenced.agents {
            assert_eq!(
                count_completions_of(admin, agent_id, "delayed_increment").await,
                1,
                "{parsed_agent_id}: exactly one executor may record the invocation's completion"
            );
            // The agent's state agrees: one increment from the delayed call, one from this.
            let next = admin
                .invoke_and_await_agent(
                    &fenced.component,
                    parsed_agent_id,
                    "increment",
                    data_value!(),
                )
                .await
                .unwrap()
                .into_return_value()
                .unwrap_or_else(|| panic!("{parsed_agent_id}: expected a return value"));
            assert_eq!(
                next,
                SchemaValue::U32(2),
                "{parsed_agent_id}: the delayed increment must not have been applied twice"
            );
        }
    }

    /// Asserts that no started executor has died: a write the fence let through would land in an
    /// oplog the survivor is writing too, and a conflicting append there is fatal to the executor
    /// that makes it - which can be the rightful owner. Checked through the health endpoint rather
    /// than process liveness: an aborting process stays "running" until the OS has finished
    /// writing its crash report, which can outlast this test. Each call is a single probe, so it
    /// only covers what happened before it.
    async fn assert_every_started_executor_serves(
        cluster_control: &WorkerExecutorClusterControlStub,
        during: &str,
    ) {
        for idx in cluster_control.started_indices().await {
            assert!(
                cluster_control.is_serving(idx).await,
                "worker executor {idx} stopped serving {during}"
            );
        }
    }

    /// The owning epoch the executors' indexed storage holds for `agent_id`'s oplog. Read from the
    /// storage itself because the public oplog does not carry the shard epoch.
    async fn stored_owning_epoch(pool: &sqlx::PgPool, agent_id: &OwnedAgentId) -> Option<i64> {
        sqlx::query_scalar(
            "SELECT epoch FROM golem_worker_executor_indexed.indexed_key_epoch \
             WHERE namespace = 'durable-worker-oplog' AND env = $1 AND agent = $2",
        )
        .bind(agent_id.environment_id.0)
        .bind(agent_id.agent_id.as_uuid())
        .fetch_optional(pool)
        .await
        .expect("Failed to read indexed_key_epoch")
    }

    /// Counts the completions `agent_id`'s oplog records for `method`. Scoped to one method on
    /// purpose: an agent's own initialization completes asynchronously after `start_agent` returns,
    /// so any count taken over every method races it.
    async fn count_completions_of(
        user: &impl TestDsl,
        agent_id: &OwnedAgentId,
        method: &str,
    ) -> usize {
        user.get_oplog(agent_id, OplogIndex::INITIAL)
            .await
            .unwrap()
            .count_of(|entry| {
                matches!(
                    entry,
                    PublicOplogEntry::AgentInvocationFinished(params)
                        if params.method_name.as_deref() == Some(method)
                )
            })
    }
}

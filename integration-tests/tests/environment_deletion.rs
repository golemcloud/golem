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

use anyhow::anyhow;
use axum::Router;
use axum::routing::post;
use golem_client::api::{
    AgentError, RegistryServiceClient, RegistryServiceClientLive, WorkerError,
};
use golem_common::model::api::error_code;
use golem_common::model::component::ComponentDto;
use golem_common::model::environment::Environment;
use golem_common::model::{AgentStatus, PromiseId};
use golem_common::tracing::{TracingConfig, init_tracing_with_default_debug_env_filter};
use golem_common::{agent_key, data_value};
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{
    DbType, EnvBasedTestDependencies, EnvBasedTestDependenciesConfig, TestDependencies,
};
use golem_test_framework::dsl::{TestDsl, TestDslExtended, poll_until, within};
use golem_test_framework::local_http::LocalHttpServer;
use integration_tests::api_error::assert_api_error;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;
use test_r::{define_matrix_dimension, test, test_dep, timeout};
use tracing::debug;
use tracing::info;

test_r::enable!();

// Matrix dimension for the DB backend. Each test below declares
// `#[dimension(db)]` on its `deps: &EnvBasedTestDependencies` parameter,
// producing one test per case named `<test>_postgres` / `<test>_sqlite`,
// each carrying the `db_postgres` / `db_sqlite` auto-tag (selectable via
// `:tag:db_postgres` / `:tag:db_sqlite`).
define_matrix_dimension!(db: EnvBasedTestDependencies -> "postgres", "sqlite");

#[derive(Debug)]
pub struct Tracing;

// The global subscriber can be installed only once per process, and a retry of a failed test
// creates its dependencies again in the same process.
static TRACING_INIT: Once = Once::new();

#[cfg(unix)]
#[path = "platform/unix.rs"]
mod platform;
#[cfg(not(unix))]
#[path = "platform/non_unix.rs"]
mod platform;

impl Tracing {
    pub fn init() -> Self {
        TRACING_INIT.call_once(|| {
            platform::enable_stack_overflow_backtrace();
            init_tracing_with_default_debug_env_filter(
                &TracingConfig::test_pretty_without_time("integration-tests").with_env_overrides(),
            );
        });
        Self
    }
}

#[test_dep]
pub fn tracing() -> Tracing {
    Tracing::init()
}

#[test_dep]
pub async fn create_deps(_tracing: &Tracing) -> EnvBasedTestDependencies {
    let deps = EnvBasedTestDependencies::new(EnvBasedTestDependenciesConfig {
        worker_executor_cluster_size: 1,
        oplog_archive_interval: Some(Duration::from_secs(2)),
        db_type: DbType::Postgres,
        ..EnvBasedTestDependenciesConfig::new()
    })
    .await
    .expect("Failed constructing test dependencies");

    deps.redis_monitor().assert_valid();

    deps
}

#[test_dep(tagged_as = "postgres")]
pub async fn create_deps_postgres(_tracing: &Tracing) -> EnvBasedTestDependencies {
    let deps = EnvBasedTestDependencies::new(EnvBasedTestDependenciesConfig {
        worker_executor_cluster_size: 1,
        oplog_archive_interval: Some(Duration::from_secs(2)),
        db_type: DbType::Postgres,
        ..EnvBasedTestDependenciesConfig::new()
    })
    .await
    .expect("Failed constructing test dependencies");

    deps.redis_monitor().assert_valid();

    deps
}

#[test_dep(tagged_as = "sqlite")]
pub async fn create_deps_sqlite(_tracing: &Tracing) -> EnvBasedTestDependencies {
    let deps = EnvBasedTestDependencies::new(EnvBasedTestDependenciesConfig {
        worker_executor_cluster_size: 1,
        oplog_archive_interval: Some(Duration::from_secs(2)),
        db_type: DbType::Sqlite,
        ..EnvBasedTestDependenciesConfig::new()
    })
    .await
    .expect("Failed constructing test dependencies");

    deps.redis_monitor().assert_valid();

    deps
}

/// How long the deletion takes to reach the executor through the invalidation events.
const INVALIDATION_PROPAGATION: Duration = Duration::from_secs(2);
/// The window after the propagation in which a stopped agent must not ping.
const STABLE_WINDOW: Duration = Duration::from_secs(3);
/// How long the pending archive action takes to fire: the archive interval of 2 s plus a
/// scheduler process interval of up to 2 s, with a margin.
const ARCHIVE_FIRE_WINDOW: Duration = Duration::from_secs(8);
const PING_TIMEOUT: Duration = Duration::from_secs(30);
const PING_POLL: Duration = Duration::from_millis(200);
/// The pings that show that the self-scheduling loop runs.
const LOOP_PINGS: u64 = 3;
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);
const DELETION_VISIBILITY_TIMEOUT: Duration = Duration::from_secs(10);
const DELETION_VISIBILITY_POLL: Duration = Duration::from_millis(100);

/// A user, its registry client, and a new environment that the test deletes.
struct DeletableEnv {
    user: TestUserContext<EnvBasedTestDependencies>,
    client: RegistryServiceClientLive,
    env: Environment,
}

impl DeletableEnv {
    async fn new(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let user = deps.user().await?;
        let client = user.registry_service_client().await;
        let (_, env) = user.app_and_env().await?;
        Ok(Self { user, client, env })
    }

    async fn delete(&self) -> anyhow::Result<()> {
        self.client
            .delete_environment(&self.env.id.0, self.env.revision.into())
            .await?;
        Ok(())
    }
}

async fn store_counters(
    user: &TestUserContext<EnvBasedTestDependencies>,
    env: &Environment,
) -> anyhow::Result<ComponentDto> {
    user.component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await
}

/// Verify that deleting an environment stops a self-scheduling agent.
///
/// The agent sends an HTTP POST to a local test server on every `tick`, then
/// schedules itself 500 ms into the future.  Once the environment is deleted
/// the scheduler can no longer activate the agent (component metadata fetch
/// returns NotFound for a deleted environment) and the ping counter stops
/// advancing.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn environment_deletion_stops_self_scheduling_agent(
    #[dimension(db)] deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = DeletableEnv::new(deps).await?;
    let user = &test.user;

    let ping_count = Arc::new(AtomicU64::new(0));
    let server = LocalHttpServer::serve(Router::new().route(
        "/ping",
        post({
            let ping_count = ping_count.clone();
            move || async move {
                ping_count.fetch_add(1, Ordering::SeqCst);
                "ok"
            }
        }),
    ))
    .await?;

    let component = user
        .component(&test.env.id, "golem_it_agent_rpc_rust_release")
        .name("golem-it:agent-rpc-rust")
        .store()
        .await?;

    let agent_name = "http-polling-self-scheduler-test";
    let parsed_agent_id = agent_key!("HttpPollingSelfScheduler", agent_name);
    user.start_agent(&component.id, parsed_agent_id.clone())
        .await?;

    user.invoke_agent(
        &component,
        &parsed_agent_id,
        "tick",
        data_value!("127.0.0.1", server.port()),
    )
    .await?;

    poll_until(PING_TIMEOUT, PING_POLL, "the agent loop to start", || {
        let ping_count = &ping_count;
        async move {
            let pings = ping_count.load(Ordering::SeqCst);
            Ok(if pings >= LOOP_PINGS {
                Ok(())
            } else {
                Err(format!("got {pings} pings"))
            })
        }
    })
    .await?;

    test.delete().await?;

    tokio::time::sleep(INVALIDATION_PROPAGATION).await;
    let count_after_delete = ping_count.load(Ordering::SeqCst);

    tokio::time::sleep(STABLE_WINDOW).await;
    let count_stable = ping_count.load(Ordering::SeqCst);

    drop(server);

    assert_eq!(
        count_after_delete, count_stable,
        "agent kept pinging after environment deletion ({count_after_delete} → {count_stable})"
    );

    Ok(())
}

/// Regression test for executor panic when the oplog archiver fires for a
/// worker whose environment has been deleted.
///
/// Panic path (stack frames from production trace):
///   SchedulerServiceDefault background loop
///     → ScheduledAction::ArchiveOplog handler
///     → SchedulerWorkerAccess::open_oplog
///     → Worker::get_or_create_suspended
///     → Worker::new
///     → DefaultWorkerService::get
///     → component_service.get_metadata(revision)   ← returns ComponentNotFound
///     → unwrap_or_else(|err| panic!(...))           ← BOOM
///
/// The archiver is scheduled when a worker transitions to Idle/Failed/Exited.
/// With GOLEM_ADVANCED__WORKER_EXECUTOR__OPLOG__ARCHIVE_INTERVAL=2s (set in the test framework env) the
/// archive action fires within a few seconds after the worker goes idle.
/// Deleting the environment before that window expires reproduces the panic.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn oplog_archive_in_deleted_environment_does_not_panic(
    #[dimension(db)] deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = DeletableEnv::new(deps).await?;
    let component = store_counters(&test.user, &test.env).await?;

    // Invoke a method so the worker completes and transitions to Idle, which
    // schedules an ArchiveOplog action 2 s from now (archive_interval=2s in tests).
    test.user
        .invoke_and_await_agent(
            &component,
            &agent_key!("Counter", "archive-panic-test"),
            "increment",
            data_value!(),
        )
        .await?;

    // Delete the environment while the ArchiveOplog action is pending.
    test.delete().await?;

    debug!("deleted environment {}", test.env.id);

    tokio::time::sleep(ARCHIVE_FIRE_WINDOW).await;

    // Verify the executor is still alive
    assert!(deps.worker_executor_cluster().is_running().await);

    // Verify the executor is still alive by making an unrelated call on a
    // fresh environment. If the scheduler task panicked the executor would
    // be unresponsive. Only having a single executor guarantees we are hitting the instance.
    let liveness_user = deps.user().await?;
    let (_, liveness_env) = liveness_user.app_and_env().await?;
    let liveness_component = store_counters(&liveness_user, &liveness_env).await?;

    liveness_user
        .invoke_and_await_agent(
            &liveness_component,
            &agent_key!("Counter", "liveness-check"),
            "increment",
            data_value!(),
        )
        .await
        .map_err(|e| anyhow!(
            "executor is no longer responsive after ArchiveOplog fired on deleted environment: {e}"
        ))?;

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn invoke_existing_agent_in_deleted_environment_fails(
    #[dimension(db)] deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = DeletableEnv::new(deps).await?;
    let component = store_counters(&test.user, &test.env).await?;

    let parsed_agent_id = agent_key!("Counter", "env-delete-existing");

    test.user
        .invoke_and_await_agent(&component, &parsed_agent_id, "increment", data_value!())
        .await?;

    test.delete().await?;

    tokio::time::sleep(INVALIDATION_PROPAGATION).await;

    let error = test
        .user
        .invoke_and_await_agent(&component, &parsed_agent_id, "increment", data_value!())
        .await
        .unwrap_err();

    let result: Result<(), _> = Err(error.downcast::<golem_client::Error<AgentError>>().unwrap());
    assert_api_error(&result, 404, error_code::RESOURCE_NOT_FOUND);

    Ok(())
}

/// Invoking a method on a non-existing agent whose environment has been deleted
/// should also return a 404.
#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn invoke_new_agent_in_deleted_environment_fails(
    #[dimension(db)] deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = DeletableEnv::new(deps).await?;
    let component = store_counters(&test.user, &test.env).await?;

    test.delete().await?;

    tokio::time::sleep(INVALIDATION_PROPAGATION).await;

    let error = test
        .user
        .invoke_and_await_agent(
            &component,
            &agent_key!("Counter", "env-delete-new"),
            "increment",
            data_value!(),
        )
        .await
        .unwrap_err();

    let result: Result<(), _> = Err(error.downcast::<golem_client::Error<AgentError>>().unwrap());
    assert_api_error(&result, 404, error_code::RESOURCE_NOT_FOUND);

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn complete_promise_in_deleted_environment_results_in_404(
    #[dimension(db)] deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = DeletableEnv::new(deps).await?;
    let user = &test.user;

    let component = user
        .component(&test.env.id, "golem_it_agent_promise")
        .name("golem-it:agent-promise")
        .store()
        .await?;

    let agent_id = agent_key!("PromiseAgent", "promise-env-delete-test");
    let worker = user.start_agent(&component.id, agent_id.clone()).await?;

    let promise_id = user
        .invoke_and_await_agent(&component, &agent_id, "getPromise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;

    // Suspend the agent on the promise.
    user.invoke_agent(
        &component,
        &agent_id,
        "awaitPromise",
        data_value!(promise_id.clone()),
    )
    .await?;

    user.wait_for_status(&worker, AgentStatus::Suspended, STATUS_TIMEOUT)
        .await?;

    // Delete the environment while the agent is suspended.
    test.delete().await?;

    // Invalidation is asynchronous. Observe deletion without completing the promise,
    // so the completion below still targets a pending promise rather than a consumed one.
    // `within` also bounds a metadata read that hangs.
    within(
        DELETION_VISIBILITY_TIMEOUT,
        "environment deletion to become visible through agent metadata",
        poll_until(
            DELETION_VISIBILITY_TIMEOUT,
            DELETION_VISIBILITY_POLL,
            "environment deletion to become visible through agent metadata",
            || {
                let worker = &worker;
                async move {
                    Ok(if user.get_worker_metadata_opt(worker).await?.is_none() {
                        Ok(())
                    } else {
                        Err("the agent metadata is still visible".to_string())
                    })
                }
            },
        ),
    )
    .await??;

    info!("Completing pending promise");

    let error = user
        .complete_promise(&component.environment_id, &promise_id, b"ignored".to_vec())
        .await
        .unwrap_err();

    let result: Result<(), _> = Err(error
        .downcast::<golem_client::Error<WorkerError>>()
        .unwrap());
    assert_api_error(&result, 404, error_code::AGENT_NOT_FOUND);

    Ok(())
}

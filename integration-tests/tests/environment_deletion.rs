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

use golem_common::tracing::{TracingConfig, init_tracing_with_default_debug_env_filter};
use golem_test_framework::config::{
    DbType, EnvBasedTestDependencies, EnvBasedTestDependenciesConfig, TestDependencies,
};
use std::sync::Once;
use std::time::Duration;
use test_r::{define_matrix_dimension, test_dep};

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

/// Some tests stop and start the worker executors that every test of the binary shares, so the
/// tests run one at a time.
#[test_r::sequential]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use axum::Router;
    use axum::routing::post;
    use futures::future::join_all;
    use futures::{StreamExt, TryStreamExt};
    use golem_client::api::{
        AgentError, RegistryServiceClient, RegistryServiceClientLive, WorkerClient,
        WorkerClientLive, WorkerError,
    };
    use golem_client::model::GetOplogResponse;
    use golem_common::config::DbPostgresConfig;
    use golem_common::model::api::error_code;
    use golem_common::model::component::ComponentDto;
    use golem_common::model::environment::Environment;
    use golem_common::model::oplog::{OplogIndex, OplogRange};
    use golem_common::model::{
        AgentFingerprint, AgentStatus, AgentStatusRecord, OwnedAgentId, PromiseId,
    };
    use golem_common::serialization::{deserialize, serialize};
    use golem_common::{agent_key, data_value};
    use golem_service_base::storage::blob::fs::FileSystemBlobStorage;
    use golem_service_base::storage::blob::{
        BlobStorage, BlobStorageNamespace, agent_path_segment,
    };
    use golem_test_framework::components::rdb::DbInfo;
    use golem_test_framework::config::dsl_impl::TestUserContext;
    use golem_test_framework::dsl::{TestDsl, TestDslExtended, poll_until, within};
    use golem_test_framework::local_http::LocalHttpServer;
    use golem_worker_executor::services::golem_config::KeyValueStoragePostgresConfig;
    use golem_worker_executor::services::oplog::retention::OplogRetention;
    use golem_worker_executor::storage::keyvalue::multi_sqlite::MultiSqliteKeyValueStorage;
    use golem_worker_executor::storage::keyvalue::postgres::PostgresKeyValueStorage;
    use golem_worker_executor::storage::keyvalue::{KeyValueStorage, KeyValueStorageNamespace};
    use integration_tests::api_error::assert_api_error;
    use pretty_assertions::assert_eq;
    use sqlx::Connection;
    use sqlx::sqlite::SqliteConnectOptions;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use test_r::{test, timeout};
    use tracing::debug;
    use tracing::info;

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
    /// How many times the test reads the stored status before it gives up waiting for the status
    /// that covers the last oplog entry.
    const STORED_STATUS_READS: u32 = 300;
    const STORED_STATUS_POLL: Duration = Duration::from_millis(100);
    /// The retained start that the test stores for the oplog of its agent.
    const RETAINED_START: OplogIndex = OplogIndex::from_u64(3);
    const OPLOG_PAGE_SIZE: u64 = 100;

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

        let result: Result<(), _> =
            Err(error.downcast::<golem_client::Error<AgentError>>().unwrap());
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

        let result: Result<(), _> =
            Err(error.downcast::<golem_client::Error<AgentError>>().unwrap());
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

    /// The key-value storage that the worker executors of `deps` keep their records in.
    async fn executor_key_value_storage(
        deps: &EnvBasedTestDependencies,
    ) -> anyhow::Result<Arc<dyn KeyValueStorage + Send + Sync>> {
        // The PostgreSQL schema that the test framework gives the worker executors.
        const NAMESPACE: &str = "golem_worker_executor";
        match deps.rdb().info() {
            // A SQLite state store keeps the key-values of the worker executors in one database
            // per namespace under `kv-store` in the data directory.
            DbInfo::Sqlite(path) => Ok(Arc::new(MultiSqliteKeyValueStorage::new(
                &path.join("kv-store"),
                1,
                false,
            ))),
            DbInfo::Postgres(postgres) => Ok(Arc::new(
                PostgresKeyValueStorage::configured(&KeyValueStoragePostgresConfig {
                    postgres: DbPostgresConfig {
                        host: postgres.public_host.clone(),
                        database: postgres.database_name.clone(),
                        username: postgres.username.clone(),
                        password: postgres.password.clone(),
                        port: postgres.public_port,
                        max_connections: 1,
                        schema: Some(NAMESPACE.to_string()),
                        acquire_timeout: None,
                    },
                })
                .await
                .map_err(|error| anyhow!(error))?,
            )),
            DbInfo::Mysql(_) => anyhow::bail!("worker executors do not store key-values in MySQL"),
        }
    }

    /// The last index of the status that the worker executors stored for the agent incarnation
    /// `fingerprint`, or `None` when they stored no status.
    async fn stored_status_index(
        storage: &Arc<dyn KeyValueStorage + Send + Sync>,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> anyhow::Result<Option<OplogIndex>> {
        // The field of the stored status that holds its last index.
        const CORE_FIELD: &str = "core";
        storage
            .get_all(
                "test",
                "stored_status_index",
                "agent_status",
                KeyValueStorageNamespace::AgentStatus {
                    owned_agent_id: owned_agent_id.clone(),
                    fingerprint,
                },
            )
            .await?
            .into_iter()
            .find(|(name, _)| name == CORE_FIELD)
            .map(|(_, bytes)| {
                deserialize::<AgentStatusRecord>(&bytes)
                    .map(|status| status.oplog_idx)
                    .map_err(|error| anyhow!(error))
            })
            .transpose()
    }

    /// Waits until the status that the worker executors stored for the agent incarnation
    /// `fingerprint` covers `last`, the last index of its oplog. The executors store the status in
    /// the background, and a fold after a restart continues from the stored status.
    async fn wait_for_stored_status(
        storage: &Arc<dyn KeyValueStorage + Send + Sync>,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        last: OplogIndex,
    ) -> anyhow::Result<()> {
        for attempt in 0..STORED_STATUS_READS {
            if attempt > 0 {
                tokio::time::sleep(STORED_STATUS_POLL).await;
            }
            let stored = stored_status_index(storage, owned_agent_id, fingerprint).await?;
            if stored.is_some_and(|index| index >= last) {
                return Ok(());
            }
        }
        Err(anyhow!(
            "the stored status of {owned_agent_id} did not reach {last} in {STORED_STATUS_READS} reads"
        ))
    }

    /// Stops the worker executors, stores `retention` for the oplog of `owned_agent_id`, and starts
    /// the executors again, so that they read the retention from the storage. Before the stop it waits until the stored status covers `last`, so the fold after
    /// the start reads no entry below the retained start.
    async fn restart_with_retained_start(
        deps: &EnvBasedTestDependencies,
        user: &TestUserContext<EnvBasedTestDependencies>,
        owned_agent_id: &OwnedAgentId,
        retention: &OplogRetention,
        last: OplogIndex,
    ) -> anyhow::Result<()> {
        let storage = executor_key_value_storage(deps).await?;
        let fingerprint = user.get_worker_metadata(owned_agent_id).await?.fingerprint;
        wait_for_stored_status(&storage, owned_agent_id, fingerprint, last).await?;

        let cluster = deps.worker_executor_cluster();
        let started = cluster.started_indices().await;
        join_all(started.iter().map(|index| cluster.stop(*index))).await;
        let encoded = serialize(retention).map_err(anyhow::Error::msg)?;
        storage
            .set(
                "oplog",
                "force_retained_start",
                "oplog_retention",
                KeyValueStorageNamespace::AgentOplogRetention {
                    owned_agent_id: owned_agent_id.clone(),
                },
                "Durable",
                &encoded,
            )
            .await?;
        drop(storage);
        join_all(started.iter().map(|index| cluster.start(*index))).await;
        Ok(())
    }

    /// The first page of up to [`OPLOG_PAGE_SIZE`] entries of the oplog of `owned_agent_id`
    /// through the REST API, from `from`, or without a `from`.
    async fn oplog_page(
        client: &WorkerClientLive,
        owned_agent_id: &OwnedAgentId,
        from: Option<OplogIndex>,
    ) -> Result<GetOplogResponse, golem_client::Error<WorkerError>> {
        client
            .get_oplog(
                &owned_agent_id.environment_id.0,
                &owned_agent_id.agent_id.0,
                from.map(|from| from.as_u64()),
                OPLOG_PAGE_SIZE,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
    }

    /// Whether `text` names `retained_start` as the start of an expired oplog. A start with more
    /// digits, such as 30 for 3, does not match.
    fn names_expired_start(text: &str, retained_start: OplogIndex) -> bool {
        let needle = format!("starts at index {retained_start}");
        text.match_indices(needle.as_str())
            .any(|(at, _)| !text[at + needle.len()..].starts_with(|c: char| c.is_ascii_digit()))
    }

    /// `GET .../oplog` on an agent whose retained start is 3 returns the entries from the start with
    /// their original indexes, also without a `from`. A `from` of 1 or 2, before the start, returns
    /// the `OPLOG_EXPIRED` error body that names the start. A page without a `from` of an agent whose
    /// start is 1 starts at index 1. The test stops and starts the worker executors, so it runs in
    /// this binary, whose dependencies own the executor processes.
    ///
    /// The worker service reads the metadata of the agent before it reads the oplog, and the
    /// executor folds the status of the agent forward from its stored status. Before the stop, the
    /// test waits until the stored status covers the last entry of the oplog, so the fold reads no
    /// entry below the start.
    #[test]
    #[tracing::instrument]
    #[timeout("4m")]
    async fn get_oplog_starts_at_the_retained_start(
        #[dimension(db)] deps: &EnvBasedTestDependencies,
        _tracing: &Tracing,
    ) -> anyhow::Result<()> {
        let user = deps.user().await?;
        let (_, env) = user.app_and_env().await?;
        let component = user
            .component(&env.id, "golem_it_host_api_tests_release")
            .name("golem-it:host-api-tests")
            .store()
            .await?;
        let parsed_agent_id = agent_key!("GolemHostApi", "oplog-retained-start");
        let parsed_control_id = agent_key!("GolemHostApi", "oplog-start-at-1");
        let agent_id = user
            .start_agent(&component.id, parsed_agent_id.clone())
            .await?;
        let control_id = user
            .start_agent(&component.id, parsed_control_id.clone())
            .await?;
        for parsed_id in [&parsed_agent_id, &parsed_control_id] {
            user.invoke_and_await_agent(
                &component,
                parsed_id,
                "generate_idempotency_keys",
                data_value!(),
            )
            .await?;
        }
        let history = user.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
        let last = history
            .last()
            .map(|entry| entry.oplog_index)
            .unwrap_or(OplogIndex::NONE);
        assert!(
            last > RETAINED_START,
            "the oplog has entries after the start: {history:?}"
        );

        restart_with_retained_start(
            deps,
            &user,
            &agent_id,
            &OplogRetention::at_boundary(RETAINED_START, component.revision),
            last,
        )
        .await?;

        let client = user
            .deps
            .worker_service()
            .worker_http_client(&user.token)
            .await;
        let page_without_from = oplog_page(&client, &agent_id, None).await?;
        let control_page_without_from = oplog_page(&client, &control_id, None).await?;
        let page_from_start = user.get_oplog(&agent_id, RETAINED_START).await?;
        let expired = join_all(
            [OplogIndex::INITIAL, RETAINED_START.previous()]
                .into_iter()
                .map(|from| oplog_page(&client, &agent_id, Some(from))),
        )
        .await;

        // A page without a `from` starts at the retained start, or at index 1 when nothing
        // expired.
        assert_eq!(
            page_without_from.first_index_in_chunk,
            RETAINED_START.as_u64()
        );
        assert_eq!(
            page_without_from
                .entries
                .first()
                .map(|entry| entry.oplog_index()),
            Some(RETAINED_START),
            "a page without a `from` gives its entries from the retained start"
        );
        assert_eq!(
            control_page_without_from
                .entries
                .first()
                .map(|entry| entry.oplog_index()),
            Some(OplogIndex::INITIAL),
            "a page without a `from` of an agent whose start is 1 gives its entries from index 1"
        );

        // The retained entries keep their original indexes.
        let retained = history
            .iter()
            .filter(|entry| entry.oplog_index >= RETAINED_START)
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(
            page_from_start[..retained.len()],
            retained[..],
            "the entries keep their original indexes"
        );

        // A `from` before the retained start returns the `OPLOG_EXPIRED` body that names the
        // start.
        for result in expired {
            match result {
                Err(golem_client::Error::Item(WorkerError::Error400(body))) => {
                    assert_eq!(body.code, error_code::OPLOG_EXPIRED);
                    assert!(
                        body.errors
                            .iter()
                            .any(|error| names_expired_start(error, RETAINED_START)),
                        "{body:?}"
                    );
                }
                other => panic!("expected the OPLOG_EXPIRED error body, got {other:?}"),
            }
        }
        Ok(())
    }

    /// The count of the entries of the durable agent in the primary oplog and in the compressed layer.
    /// The function reads the count from the indexed storage of the spawned executors. The count is
    /// `None` when the read fails, for example while an executor creates the storage.
    async fn indexed_oplog_rows(rdb: &DbInfo, agent_id: &OwnedAgentId) -> Option<i64> {
        const ROWS: &str = "SELECT COUNT(*) FROM {table} \
         WHERE namespace IN ('durable-worker-oplog', 'durable-worker-c1-oplog') AND {key}";
        match rdb {
            DbInfo::Postgres(pg) => {
                let pool = sqlx::PgPool::connect(&pg.public_connection_string())
                    .await
                    .ok()?;
                let query = ROWS
                    .replace("{table}", "golem_worker_executor_indexed.index_storage")
                    .replace("{key}", "env = $1 AND agent = $2");
                let rows = sqlx::query_scalar::<_, i64>(&query)
                    .bind(agent_id.environment_id.0)
                    .bind(agent_id.agent_id.as_uuid())
                    .fetch_one(&pool)
                    .await
                    .ok();
                pool.close().await;
                rows
            }
            DbInfo::Sqlite(path) => {
                let root = path.join("kv-store");
                let file_key = format!("{}_{}", agent_id.environment_id, agent_id.agent_id);
                let mut rows = 0;
                for layer in ["oplog", "compressed-oplog-l1"] {
                    let file = root.join(format!("durable-{layer}-{file_key}.db"));
                    // MultiSQLite can remove the per-agent database when it trims the last row.
                    if !tokio::fs::try_exists(&file).await.ok()? {
                        continue;
                    }
                    let mut connection = sqlx::SqliteConnection::connect_with(
                        &SqliteConnectOptions::new().filename(file).read_only(true),
                    )
                    .await
                    .ok()?;
                    let query = ROWS
                        .replace("{table}", "index_storage")
                        .replace("{key}", "key = ?");
                    rows += sqlx::query_scalar::<_, i64>(&query)
                        .bind(agent_id.storage_key())
                        .fetch_one(&mut connection)
                        .await
                        .ok()?;
                }
                Some(rows)
            }
            DbInfo::Mysql(_) => None,
        }
    }

    /// Waits until the archive moved the whole history of the durable agent to the blob layer. Then the
    /// blob layer holds a chunk of the agent that ends at `last`. The primary oplog and the compressed
    /// layer hold no entry of the agent. The archive drops the entries of a layer only after it wrote
    /// them to the next layer. The spawned executors keep their blobs in the local blob storage below
    /// the temporary directory.
    async fn wait_until_archived_to_the_blob_layer(
        deps: &EnvBasedTestDependencies,
        agent_id: &OwnedAgentId,
        last: u64,
    ) -> anyhow::Result<()> {
        let rdb = &deps.rdb().info();
        let root = std::env::temp_dir().join("ittest-local-object-store/golem");
        let namespace = BlobStorageNamespace::CompressedOplog {
            environment_id: agent_id.environment_id,
            type_tag: agent_id.agent_id.type_tag(),
            agent_mode: golem_common::model::agent::AgentMode::Durable,
            level: 0,
        };
        let segment = agent_path_segment(&agent_id.agent_id);
        let archived = move || {
            let (root, namespace, segment, rdb) =
                (root.clone(), namespace.clone(), segment.clone(), rdb);
            async move {
                let Ok(storage) = FileSystemBlobStorage::attach_existing(&root) else {
                    return false;
                };
                let blob_chunk = storage
                    .list_blobs_below(
                        "integration_test",
                        "wait_until_archived",
                        namespace,
                        std::path::Path::new(&segment),
                    )
                    .await
                    .is_ok_and(|blobs| {
                        blobs.iter().any(|blob| {
                            blob.path
                                .file_name()
                                .and_then(|name| name.to_str())
                                .and_then(|name| name.split('-').next())
                                .and_then(|index| index.parse::<u64>().ok())
                                == Some(last)
                        })
                    });
                blob_chunk && indexed_oplog_rows(rdb, agent_id).await == Some(0)
            }
        };
        let done = StreamExt::filter_map(
            StreamExt::then(futures::stream::repeat(()), move |()| {
                let archived = archived();
                async move {
                    let done = archived.await;
                    if !done {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    done
                }
            }),
            |done| futures::future::ready(done.then_some(())),
        );
        tokio::time::timeout(
            Duration::from_secs(60),
            StreamExt::next(&mut Box::pin(done)),
        )
        .await
        .map_err(|_| anyhow!("the oplog of {agent_id} did not move to the blob layer"))?;
        Ok(())
    }

    /// Over REST, the test reads ranges and searches ranges of an agent after the archive moved its
    /// whole oplog to the blob layer. The reads give the same entries as the reads before the archive.
    #[test]
    #[tracing::instrument]
    #[timeout("4m")]
    async fn oplog_range_reads_of_an_archived_agent(
        #[dimension(db)] deps: &EnvBasedTestDependencies,
        _tracing: &Tracing,
    ) -> anyhow::Result<()> {
        let user = deps.user().await?;
        let (_, env) = user.app_and_env().await?;
        let component = user
            .component(&env.id, "it_agent_counters_release")
            .name("it:agent-counters")
            .store()
            .await?;
        let repository = agent_key!("Repository", "archived-range");
        let agent_id = user.start_agent(&component.id, repository.clone()).await?;
        let (user, component, repository) = (&user, &component, &repository);
        futures::stream::iter([
            ("G1000", "Golem T-Shirt M"),
            ("G1002", "Mud Golem"),
            ("G1001", "Golem Cloud Subscription 1y"),
            ("G1002", "Mud Golem"),
        ])
        .map(anyhow::Ok)
        .try_for_each(|(id, name)| async move {
            user.invoke_and_await_agent(component, repository, "add", data_value!(id, name))
                .await
                .map(|_| ())
        })
        .await?;

        let full = user.read_oplog(&agent_id, OplogRange::ALL, None).await?;
        let matches = user.search_oplog(&agent_id, "G1002").await?;
        assert_eq!(matches.len(), 2, "G1002");
        let last = user.get_oplog_last_index(&agent_id).await?;
        // The read of the whole oplog holds every index from 1 to the last index. So the range reads
        // below can take their entries from it by position.
        assert_eq!(
            full.iter()
                .map(|entry| entry.oplog_index.as_u64())
                .collect::<Vec<_>>(),
            (1..=last).collect::<Vec<_>>()
        );
        wait_until_archived_to_the_blob_layer(deps, &agent_id, last).await?;

        let index = OplogIndex::from_u64;
        let range =
            |from: u64, to: u64| OplogRange::new(Some(index(from)), Some(index(to))).unwrap();
        let (first, second) = (
            matches[0].oplog_index.as_u64(),
            matches[1].oplog_index.as_u64(),
        );
        assert_eq!(
            user.read_oplog(&agent_id, OplogRange::ALL, None).await?,
            full
        );
        assert_eq!(
            user.read_oplog(&agent_id, range(first + 1, last), Some("G1002"))
                .await?,
            vec![matches[1].clone()]
        );
        assert_eq!(
            user.read_oplog(&agent_id, range(first, second - 1), Some("G1002"))
                .await?,
            vec![matches[0].clone()]
        );
        assert_eq!(
            user.read_oplog(&agent_id, range(first, second), None)
                .await?,
            full[(first - 1) as usize..second as usize].to_vec()
        );
        Ok(())
    }
}

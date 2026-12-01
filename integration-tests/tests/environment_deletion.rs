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
use futures::{StreamExt, TryStreamExt};
use golem_client::api::RegistryServiceClient;
use golem_common::model::oplog::{OplogIndex, OplogRange};
use golem_common::model::{AgentStatus, OwnedAgentId, PromiseId};
use golem_common::schema::FromSchema;
use golem_common::tracing::{TracingConfig, init_tracing_with_default_debug_env_filter};
use golem_common::{agent_key, data_value};
use golem_service_base::storage::blob::fs::FileSystemBlobStorage;
use golem_service_base::storage::blob::{BlobStorage, BlobStorageNamespace, agent_path_segment};
use golem_test_framework::components::rdb::DbInfo;
use golem_test_framework::config::{
    DbType, EnvBasedTestDependencies, EnvBasedTestDependenciesConfig, TestDependencies,
};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use pretty_assertions::assert_matches;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;
use test_r::{define_matrix_dimension, test, test_dep, timeout};
use tracing::Instrument;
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
    let user = deps.user().await?;
    let registry_client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let ping_count = Arc::new(AtomicU64::new(0));
    let ping_count_clone = ping_count.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();

    let http_server = tokio::spawn(
        async move {
            let route = Router::new().route(
                "/ping",
                post(move || {
                    let counter = ping_count_clone.clone();
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        "ok"
                    }
                }),
            );
            axum::serve(listener, route).await.unwrap();
        }
        .in_current_span(),
    );

    let component = user
        .component(&env.id, "golem_it_agent_rpc_rust_release")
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
        golem_common::data_value!("127.0.0.1", port as u16),
    )
    .await?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if ping_count.load(Ordering::SeqCst) >= 3 {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            http_server.abort();
            anyhow::bail!(
                "timed out waiting for the agent loop to start (got {} pings)",
                ping_count.load(Ordering::SeqCst)
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    registry_client
        .delete_environment(&env.id.0, env.revision.into())
        .await?;

    tokio::time::sleep(Duration::from_secs(2)).await;
    let count_after_delete = ping_count.load(Ordering::SeqCst);

    tokio::time::sleep(Duration::from_secs(3)).await;
    let count_stable = ping_count.load(Ordering::SeqCst);

    http_server.abort();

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
    let user = deps.user().await?;
    let registry_client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    // Invoke a method so the worker completes and transitions to Idle, which
    // schedules an ArchiveOplog action 2 s from now (archive_interval=2s in tests).
    user.invoke_and_await_agent(
        &component,
        &agent_key!("Counter", "archive-panic-test"),
        "increment",
        data_value!(),
    )
    .await?;

    // Delete the environment while the ArchiveOplog action is pending.
    registry_client
        .delete_environment(&env.id.0, env.revision.into())
        .await?;

    debug!("deleted environment {}", env.id);

    // Wait long enough for the archive action to fire (archive_interval=2s +
    // scheduler process_interval≤2s → up to 4s; 8s is a comfortable margin).
    tokio::time::sleep(Duration::from_secs(8)).await;

    // Verify the executor is still alive
    assert!(deps.worker_executor_cluster().is_running().await);

    // Verify the executor is still alive by making an unrelated call on a
    // fresh environment. If the scheduler task panicked the executor would
    // be unresponsive. Only having a single executor guarantees we are hitting the instance.
    let liveness_user = deps.user().await?;
    let (_, liveness_env) = liveness_user.app_and_env().await?;

    let liveness_component = liveness_user
        .component(&liveness_env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    liveness_user
        .invoke_and_await_agent(
            &liveness_component,
            &agent_key!("Counter", "liveness-check"),
            "increment",
            data_value!(),
        )
        .await
        .map_err(|e| anyhow::anyhow!(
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
    let user = deps.user().await?;
    let registry_client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    let parsed_agent_id = agent_key!("Counter", "env-delete-existing");

    user.invoke_and_await_agent(&component, &parsed_agent_id, "increment", data_value!())
        .await?;

    registry_client
        .delete_environment(&env.id.0, env.revision.into())
        .await?;

    // Allow the invalidation event to propagate to the executor.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;

    let error = user
        .invoke_and_await_agent(&component, &parsed_agent_id, "increment", data_value!())
        .await
        .unwrap_err();

    let downcasted = error
        .downcast_ref::<golem_client::Error<golem_client::api::AgentError>>()
        .unwrap();

    assert_matches!(
        downcasted,
        golem_client::Error::Item(golem_client::api::AgentError::Error404(_))
    );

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
    let user = deps.user().await?;
    let registry_client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "it_agent_counters_release")
        .name("it:agent-counters")
        .store()
        .await?;

    registry_client
        .delete_environment(&env.id.0, env.revision.into())
        .await?;

    // Allow the invalidation event to propagate to the executor.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;

    let error = user
        .invoke_and_await_agent(
            &component,
            &agent_key!("Counter", "env-delete-new"),
            "increment",
            data_value!(),
        )
        .await
        .unwrap_err();

    let downcasted = error
        .downcast_ref::<golem_client::Error<golem_client::api::AgentError>>()
        .unwrap();

    assert_matches!(
        downcasted,
        golem_client::Error::Item(golem_client::api::AgentError::Error404(_))
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
async fn complete_promise_in_deleted_environment_results_in_404(
    #[dimension(db)] deps: &EnvBasedTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let registry_client = user.registry_service_client().await;
    let (_, env) = user.app_and_env().await?;

    let component = user
        .component(&env.id, "golem_it_agent_promise")
        .name("golem-it:agent-promise")
        .store()
        .await?;

    let agent_id = agent_key!("PromiseAgent", "promise-env-delete-test");
    let worker = user.start_agent(&component.id, agent_id.clone()).await?;

    let result = user
        .invoke_and_await_agent(&component, &agent_id, "getPromise", data_value!())
        .await?;

    let promise_id_value = result
        .into_return_value()
        .ok_or_else(|| anyhow!("expected promise id return value"))?;
    let promise_id =
        <PromiseId as FromSchema>::from_value(&promise_id_value).map_err(|e| anyhow!("{e}"))?;

    // Suspend the agent on the promise.
    user.invoke_agent(
        &component,
        &agent_id,
        "awaitPromise",
        data_value!(promise_id.clone()),
    )
    .await?;

    user.wait_for_status(&worker, AgentStatus::Suspended, Duration::from_secs(10))
        .await?;

    // Delete the environment while the agent is suspended.
    registry_client
        .delete_environment(&env.id.0, env.revision.into())
        .await?;

    // Invalidation is asynchronous. Observe deletion without completing the promise,
    // so the completion below still targets a pending promise rather than a consumed one.
    tokio::time::timeout(Duration::from_secs(10), async {
        while user.get_worker_metadata_opt(&worker).await?.is_some() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(|_| anyhow!("environment deletion did not become visible through agent metadata"))??;

    info!("Completing pending promise");

    let error = user
        .complete_promise(&component.environment_id, &promise_id, b"ignored".to_vec())
        .await
        .unwrap_err();

    let downcasted = error
        .downcast_ref::<golem_client::Error<golem_client::api::WorkerError>>()
        .unwrap();

    assert_matches!(
        downcasted,
        golem_client::Error::Item(golem_client::api::WorkerError::Error404(_))
    );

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
            let file = path.join("golem_worker_executor-indexed.db");
            let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}?mode=ro", file.display()))
                .await
                .ok()?;
            let query = ROWS
                .replace("{table}", "index_storage")
                .replace("{key}", "key = ?");
            let rows = sqlx::query_scalar::<_, i64>(&query)
                .bind(agent_id.storage_key())
                .fetch_one(&pool)
                .await
                .ok();
            pool.close().await;
            rows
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
    let range = |from: u64, to: u64| OplogRange::new(Some(index(from)), Some(index(to))).unwrap();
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

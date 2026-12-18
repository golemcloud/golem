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

use golem_common::model::OwnedAgentId;
use golem_common::model::agent::AgentMode;
use golem_redis::RedisPool;
use golem_service_support::config::{DbPostgresConfig, RedisConfig};
use golem_test_framework::components::rdb::docker_postgres::DockerPostgresRdb;
use golem_worker_executor::services::golem_config::{
    GolemConfig, IndexedStorageConfig, IndexedStoragePostgresConfig, KeyValueStorageCacheConfig,
    KeyValueStorageConfig, KeyValueStorageInnerConfig, KeyValueStorageNamespaceRoutedConfig,
    KeyValueStoragePostgresConfig, OplogConfig, SchedulerStorageConfig,
    SchedulerStoragePostgresConfig,
};
use golem_worker_executor::storage::indexed::postgres::PostgresIndexedStorage;
use golem_worker_executor::storage::indexed::{IndexedStorage, IndexedStorageNamespace};
use golem_worker_executor::storage::keyvalue::KeyValueStorage;
use golem_worker_executor::storage::keyvalue::postgres::PostgresKeyValueStorage;
use golem_worker_executor::storage::keyvalue::redis::RedisKeyValueStorage;
use golem_worker_executor::storage::keyvalue::sqlite::SqliteKeyValueStorage;
use golem_worker_executor_test_utils::{
    TestContext, TestExecutorOverrides, TestWorkerExecutor, WorkerExecutorTestDependencies,
    agent_oplog_length, sqlite_storage_config, start_with_oplog_config, start_with_overrides,
    start_with_redis_cache,
};
use sqlx::SqlitePool;
use sqlx::postgres::PgPoolOptions;
use sqlx::sqlite::SqliteConnectOptions;
use std::collections::BTreeMap;
use std::sync::Arc;
use url::Url;
use uuid::Uuid;

/// Creates a fresh database named `{prefix}_{uuid}` on `server` and returns its configuration.
pub(crate) async fn fresh_postgres_database(
    server: &DockerPostgresRdb,
    prefix: &str,
) -> DbPostgresConfig {
    let db_name = format!("{prefix}_{}", Uuid::new_v4().simple());
    let admin_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&server.public_connection_string())
        .await
        .expect("Cannot create postgres admin pool");
    sqlx::query(&format!("CREATE DATABASE \"{db_name}\";"))
        .execute(&admin_pool)
        .await
        .expect("Cannot create postgres test database");
    DbPostgresConfig {
        host: "localhost".to_string(),
        database: db_name,
        username: "postgres".to_string(),
        password: "postgres".to_string(),
        port: Url::parse(&server.public_connection_string())
            .expect("Invalid postgres connection string")
            .port()
            .expect("Postgres connection string missing port"),
        max_connections: 10,
        schema: None,
        acquire_timeout: None,
    }
}

/// A Redis key-value storage whose keys carry a fresh random prefix.
pub(crate) async fn isolated_redis_kvs(host: String, port: u16) -> Arc<RedisKeyValueStorage> {
    let redis_pool = RedisPool::configured(&RedisConfig {
        host,
        port,
        database: 0,
        tracing: false,
        pool_size: 1,
        retries: Default::default(),
        key_prefix: Uuid::new_v4().to_string(),
        username: None,
        password: None,
        tls: false,
    })
    .await
    .expect("Cannot create redis pool for routed kvs");
    Arc::new(RedisKeyValueStorage::new(redis_pool))
}

/// Reads one integer with `sql` from the existing SQLite database at `database`, binding `bind`
/// when given.
pub(crate) async fn sqlite_scalar(
    database: &str,
    sql: &str,
    bind: Option<String>,
) -> anyhow::Result<i64> {
    let options = SqliteConnectOptions::new()
        .filename(database)
        .create_if_missing(false);
    let pool = SqlitePool::connect_with(options).await?;
    let mut query = sqlx::query_scalar(sql);
    if let Some(bind) = bind {
        query = query.bind(bind);
    }
    let value: i64 = query.fetch_one(&pool).await?;
    pool.close().await;
    Ok(value)
}

#[derive(Debug)]
pub(crate) enum PersistentStorage {
    Sqlite,
    Postgres(Box<DockerPostgresRdb>),
}

fn postgres_config(
    server: &DockerPostgresRdb,
    context: &TestContext,
    store: &str,
) -> DbPostgresConfig {
    let url = Url::parse(&server.public_connection_string()).unwrap();
    DbPostgresConfig {
        host: url.host_str().unwrap().to_string(),
        database: url.path().trim_start_matches('/').to_string(),
        username: url.username().to_string(),
        password: url.password().unwrap_or_default().to_string(),
        port: url.port().unwrap(),
        max_connections: 8,
        schema: Some(format!(
            "{}_{}",
            context.redis_prefix().replace([':', '-'], "_"),
            store
        )),
        acquire_timeout: None,
    }
}

/// Starts an executor whose key-value, indexed and scheduler stores are schemas on `server`, after
/// `configure` changes the rest of its configuration.
pub async fn start_on_postgres(
    server: &DockerPostgresRdb,
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    configure: impl Fn(&mut GolemConfig) + Send + Sync + 'static,
) -> anyhow::Result<TestWorkerExecutor> {
    let key_value = postgres_config(server, context, "kv");
    let indexed = postgres_config(server, context, "indexed");
    let scheduler = postgres_config(server, context, "scheduler");
    start_with_overrides(
        deps,
        context,
        TestExecutorOverrides::configured(move |config| {
            config.key_value_storage =
                KeyValueStorageConfig::Postgres(KeyValueStoragePostgresConfig {
                    postgres: key_value.clone(),
                });
            config.indexed_storage =
                IndexedStorageConfig::Postgres(IndexedStoragePostgresConfig::new(indexed.clone()));
            config.scheduler_storage =
                SchedulerStorageConfig::Postgres(SchedulerStoragePostgresConfig {
                    postgres: scheduler.clone(),
                });
            configure(config);
        }),
    )
    .await
}

/// Counts the rows of every table in the key-value, indexed and scheduler schemas of an executor
/// that [`start_on_postgres`] started, by `{schema}.{table}`. With `naming`, a UUID, counts only
/// the rows whose text form contains it, or contains its bytes as the hex text of a binary
/// column.
pub async fn row_counts(
    server: &DockerPostgresRdb,
    context: &TestContext,
    naming: Option<Uuid>,
) -> anyhow::Result<BTreeMap<String, i64>> {
    let mut counts = BTreeMap::new();
    for store in ["kv", "indexed", "scheduler"] {
        let schema = postgres_config(server, context, store)
            .schema
            .expect("each store has its own schema");
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&server.public_connection_string())
            .await?;
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT table_name::text FROM information_schema.tables WHERE table_schema = $1 AND table_type = 'BASE TABLE' AND table_name NOT LIKE '\\_sqlx%'",
        )
        .bind(&schema)
        .fetch_all(&pool)
        .await?;
        for table in tables {
            let count: i64 = match naming {
                Some(naming) => {
                    sqlx::query_scalar(&format!(
                        "SELECT count(*) FROM \"{schema}\".\"{table}\" t WHERE t::text LIKE $1 OR t::text LIKE $2"
                    ))
                    .bind(format!("%{}%", naming.hyphenated()))
                    .bind(format!("%{}%", naming.simple()))
                    .fetch_one(&pool)
                    .await?
                }
                None => {
                    sqlx::query_scalar(&format!("SELECT count(*) FROM \"{schema}\".\"{table}\""))
                        .fetch_one(&pool)
                        .await?
                }
            };
            counts.insert(format!("{schema}.{table}"), count);
        }
        pool.close().await;
    }
    Ok(counts)
}

impl PersistentStorage {
    pub(crate) async fn start_with_cache(
        &self,
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
    ) -> anyhow::Result<TestWorkerExecutor> {
        match self {
            Self::Sqlite => start_with_redis_cache(deps, context).await,
            Self::Postgres(server) => {
                let key_value = postgres_config(server, context, "kv");
                let indexed = postgres_config(server, context, "indexed");
                let scheduler = postgres_config(server, context, "scheduler");
                let cache = RedisConfig {
                    host: deps.redis.public_host(),
                    port: deps.redis.public_port(),
                    key_prefix: context.redis_prefix(),
                    ..Default::default()
                };
                start_with_overrides(
                    deps,
                    context,
                    TestExecutorOverrides {
                        configure: Some(Arc::new(move |config| {
                            config.key_value_storage = KeyValueStorageConfig::NamespaceRouted(
                                KeyValueStorageNamespaceRoutedConfig {
                                    cache: KeyValueStorageCacheConfig::Redis(cache.clone()),
                                    persistent: KeyValueStorageInnerConfig::Postgres(
                                        KeyValueStoragePostgresConfig {
                                            postgres: key_value.clone(),
                                        },
                                    ),
                                },
                            );
                            config.indexed_storage = IndexedStorageConfig::Postgres(
                                IndexedStoragePostgresConfig::new(indexed.clone()),
                            );
                            config.scheduler_storage =
                                SchedulerStorageConfig::Postgres(SchedulerStoragePostgresConfig {
                                    postgres: scheduler.clone(),
                                });
                        })),
                        ..Default::default()
                    },
                )
                .await
            }
        }
    }

    pub(crate) async fn key_value(
        &self,
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
    ) -> anyhow::Result<Arc<dyn KeyValueStorage + Send + Sync>> {
        match self {
            Self::Sqlite => Ok(Arc::new(
                SqliteKeyValueStorage::configured(&sqlite_storage_config(deps, context)).await?,
            )),
            Self::Postgres(server) => Ok(Arc::new(
                PostgresKeyValueStorage::configured(&KeyValueStoragePostgresConfig {
                    postgres: postgres_config(server, context, "kv"),
                })
                .await
                .map_err(anyhow::Error::msg)?,
            )),
        }
    }

    pub(crate) async fn start(
        &self,
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        oplog: Option<OplogConfig>,
    ) -> anyhow::Result<TestWorkerExecutor> {
        match self {
            Self::Sqlite => start_with_oplog_config(deps, context, oplog).await,
            Self::Postgres(server) => {
                start_on_postgres(server, deps, context, move |config| {
                    if let Some(oplog) = &oplog {
                        config.oplog = oplog.clone();
                    }
                })
                .await
            }
        }
    }

    pub(crate) async fn primary_length(
        &self,
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        agent: &OwnedAgentId,
    ) -> anyhow::Result<u64> {
        match self {
            Self::Sqlite => agent_oplog_length(deps, context, agent).await,
            Self::Postgres(server) => {
                let storage = PostgresIndexedStorage::configured(
                    &IndexedStoragePostgresConfig::new(postgres_config(server, context, "indexed")),
                )
                .await
                .map_err(anyhow::Error::msg)?;
                Ok(storage
                    .length(
                        "test",
                        "primary_length",
                        IndexedStorageNamespace::OpLog {
                            owned_agent_id: agent.clone(),
                            agent_mode: AgentMode::Durable,
                        },
                        &agent.storage_key(),
                    )
                    .await?)
            }
        }
    }
}

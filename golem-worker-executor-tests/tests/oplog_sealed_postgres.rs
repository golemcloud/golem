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
use crate::oplog_blob_archive::ReadCounter;
use anyhow::Context;
use golem_api_grpc::proto::golem::worker::{
    AgentInvocationMode, InvocationFreshnessDisposition, invocation_session_result,
};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    GetAgentMetadataRequest, get_agent_metadata_response,
};
use golem_common::base_model::worker_filter::{AgentFilter, FilterComparator};
use golem_common::config::DbPostgresConfig;
use golem_common::model::agent::{AgentMetadataDto, AgentMode, AgentTypeName, InvocationOperation};
use golem_common::model::component::ComponentRevision;
use golem_common::model::oplog::{LogLevel, OplogEntry, OplogIndex};
use golem_common::model::{
    AgentFingerprint, AgentStatus, IdempotencyKey, OwnedAgentId, PromiseId, ScanCursor,
    ScheduledAction, ShardId, ShardLeaseClock, ShardLeaseRevision,
};
use golem_common::schema::{FromSchema, SchemaValue};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::metrics::storage::LOGICAL_OPERATIONS_TOTAL;
use golem_service_base::storage::blob::{
    BlobStorage, BlobStorageLabelledApi, BlobStorageNamespace, agent_path_segment,
};
use golem_test_framework::components::rdb::docker_postgres::DockerPostgresRdb;
use golem_test_framework::dsl::{TestDsl, poll_until, within};
use golem_test_framework::oplog::OplogShape;
use golem_worker_executor::services::golem_config::{
    IndexedStorageConfig, IndexedStoragePostgresConfig, KeyValueStorageConfig,
    KeyValueStoragePostgresConfig, OplogSealMode, SchedulerStorageConfig,
    SchedulerStoragePostgresConfig,
};
use golem_worker_executor::services::oplog::OplogOpenPurpose;
use golem_worker_executor::services::oplog::retention::OplogRetention;
use golem_worker_executor::services::shard::ShardService;
use golem_worker_executor::services::stream_session_index::StreamSessionIndexService;
use golem_worker_executor::services::{HasOplog, HasOplogService, HasWorkerService, UsesAllDeps};
use golem_worker_executor::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use golem_worker_executor::storage::keyvalue::{
    KeyValueStorage, KeyValueStorageError, KeyValueStorageLabelledApi, KeyValueStorageNamespace,
};
use golem_worker_executor::worker::Worker;
use golem_worker_executor_test_utils::{
    DecoratedBlobStorage, ExecutorTest, LastUniqueId, PrecompiledComponent, Teardown, TestContext,
    TestExecutorOverrides, TestWorkerExecutor, WorkerExecutorTestDependencies, assert_worker_error,
    callers, scheduler_sqlite_storage_config, sqlite_storage_config, start_with_overrides,
};
use sqlx::PgPool;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);

/// All per-agent SQL tables, independently enumerated from the three storage schemas.
const TABLES: [&str; 6] = [
    "indexed.index_storage",
    "indexed.indexed_key_epoch",
    "keyvalue.kv_storage",
    "keyvalue.set_storage",
    "keyvalue.sorted_set_storage",
    "scheduler.scheduled_actions",
];

const COUNTS_TIMEOUT: Duration = Duration::from_secs(10);
const GATE_TIMEOUT: Duration = Duration::from_secs(20);
const ACQUISITION_TIMEOUT: Duration = Duration::from_secs(30);
const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(60);
const SEAL_TIMEOUT: Duration = Duration::from_secs(90);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const COUNTS_POLL_INTERVAL: Duration = Duration::from_millis(50);
const COLLECTION_POLL_INTERVAL: Duration = Duration::from_millis(100);
const ACQUISITION_POLL_INTERVAL: Duration = Duration::from_millis(10);
const COUNTERS_UNCHANGED_WINDOW: Duration = Duration::from_millis(250);
const ISOLATION_WINDOW: Duration = Duration::from_millis(300);
const POPULATION_IDLE_WINDOW: Duration = Duration::from_secs(5);

struct ArchiveStores {
    _lease_renewal: tokio_util::task::AbortOnDropHandle<()>,
    _postgres: DockerPostgresRdb,
    _s3: crate::oplog_blob_archive::S3Test,
    pool: PgPool,
    blobs: Arc<dyn BlobStorage>,
    shard: Arc<Mutex<Option<Arc<dyn ShardService>>>>,
    overrides: TestExecutorOverrides,
}

impl ArchiveStores {
    async fn new(population: bool) -> anyhow::Result<Self> {
        let postgres = DockerPostgresRdb::new(&uuid::Uuid::new_v4().to_string(), false).await;
        let connection = postgres.public_connection_string();
        let url = url::Url::parse(&connection)?;
        let pg = DbPostgresConfig {
            host: url.host_str().unwrap().to_string(),
            port: url.port().unwrap(),
            database: url.path().trim_start_matches('/').to_string(),
            username: url.username().to_string(),
            password: url.password().unwrap().to_string(),
            max_connections: 10,
            schema: None,
            acquire_timeout: None,
        };
        let pool = PgPool::connect(&connection).await?;
        let s3 = crate::oplog_blob_archive::new_s3_test();
        let blobs: Arc<dyn BlobStorage> = Arc::new(s3.s3_storage().await);
        let shard: Arc<Mutex<Option<Arc<dyn ShardService>>>> = Arc::new(Mutex::new(None));
        let lease_renewal = tokio_util::task::AbortOnDropHandle::new(tokio::spawn({
            let shard = shard.clone();
            async move {
                loop {
                    let service = shard.lock().unwrap().clone();
                    if let Some(service) = service
                        && service.try_get_current_assignment().is_some()
                    {
                        Self::renew_assignment(service.as_ref())
                            .expect("test lease renewal failed");
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }));
        let overrides = TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                let in_schema = |schema: &str| DbPostgresConfig {
                    schema: Some(schema.to_string()),
                    ..pg.clone()
                };
                config.indexed_storage =
                    IndexedStorageConfig::Postgres(IndexedStoragePostgresConfig {
                        postgres: in_schema("indexed"),
                        drop_prefix_delete_batch_size: 1024,
                        max_concurrent_ops: None,
                    });
                config.key_value_storage =
                    KeyValueStorageConfig::Postgres(KeyValueStoragePostgresConfig {
                        postgres: in_schema("keyvalue"),
                    });
                config.scheduler_storage =
                    SchedulerStorageConfig::Postgres(SchedulerStoragePostgresConfig {
                        postgres: in_schema("scheduler"),
                    });
                config.oplog.indexed_storage_layers = 2;
                config.oplog.blob_storage_layers = 1;
                config.oplog.entry_count_limit = 32;
                config.oplog.archive_interval = Duration::from_millis(100);
                config.oplog.shard_lease_max_ttl = Duration::from_secs(10);
                config.oplog.skew_margin = Duration::from_millis(100);
                config.oplog.seal_put_timeout = Duration::from_secs(1);
                config.oplog.server_commit_bound = Duration::from_secs(1);
                config.scheduler.refresh_interval = Duration::from_millis(50);
                config.suspend.suspend_after = if population {
                    Duration::from_secs(600)
                } else {
                    Duration::from_millis(100)
                };
                config.suspend.wait_suspend_grace = config.suspend.suspend_after;
                config.suspend.wait_suspend_check_interval = Duration::from_millis(50);
            })),
            wrap_blob_storage: Some(Arc::new({
                let blobs = blobs.clone();
                move |_| blobs.clone()
            })),
            wrap_shard_service: Some(Arc::new({
                let shard = shard.clone();
                move |inner| {
                    *shard.lock().unwrap() = Some(inner.clone());
                    inner
                }
            })),
            ..Default::default()
        };
        Ok(Self {
            _lease_renewal: lease_renewal,
            _postgres: postgres,
            _s3: s3,
            pool,
            blobs,
            shard,
            overrides,
        })
    }

    fn renew(&self) -> anyhow::Result<()> {
        let shard = self.shard.lock().unwrap().clone().unwrap();
        Self::renew_assignment(shard.as_ref())
    }

    fn renew_assignment(shard: &dyn ShardService) -> anyhow::Result<()> {
        let assignment = shard.current_assignment()?;
        shard.update_lease(
            &assignment.shard_epochs,
            ShardLeaseClock {
                sent_at: Instant::now(),
                wall_anchor: SystemTime::now(),
                ttl: Duration::from_secs(10),
            },
            ShardLeaseRevision {
                incarnation: uuid::Uuid::new_v4(),
                number: 1,
            },
            assignment.executor_count,
        )?;
        Ok(())
    }

    async fn counts(&self) -> anyhow::Result<[i64; 6]> {
        let mut result = [0; 6];
        for (index, table) in TABLES.iter().enumerate() {
            result[index] = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&self.pool)
                .await?;
        }
        Ok(result)
    }

    async fn wait_counts(&self, expected: [i64; 6]) -> anyhow::Result<[i64; 6]> {
        let result = poll_until(
            COUNTS_TIMEOUT,
            COUNTS_POLL_INTERVAL,
            format!("row counts {expected:?} for {TABLES:?}"),
            || async {
                self.renew()?;
                let counts = self.counts().await?;
                Ok(if counts == expected {
                    Ok(counts)
                } else {
                    Err(format!("row counts are {counts:?}"))
                })
            },
        )
        .await;
        if result.is_err() {
            let keys: Vec<(String, String)> = sqlx::query_as(
                "SELECT namespace, key FROM keyvalue.kv_storage ORDER BY namespace, key",
            )
            .fetch_all(&self.pool)
            .await?;
            println!("Population timeout KV keys: {keys:?}");
        }
        result
    }

    async fn sealed(&self, id: &OwnedAgentId, mode: AgentMode) -> anyhow::Result<usize> {
        poll_until(
            SEAL_TIMEOUT,
            POLL_INTERVAL,
            format!("the {mode:?} seal and removal of indexed rows for {id:?}"),
            || async {
                self.renew()?;
                let entries = self
                    .blobs
                    .with("test", "wait_sealed")
                    .list_page(
                        BlobStorageNamespace::SealRecords {
                            environment_id: id.environment_id,
                            type_tag: id.agent_id.type_id().unwrap().get(),
                            agent_mode: mode,
                        },
                        &Path::new("seals").join(agent_path_segment(&id.agent_id)),
                        None,
                        1000,
                    )
                    .await?;
                let rows: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM indexed.index_storage WHERE env = $1 AND agent = $2",
                )
                .bind(id.environment_id.0)
                .bind(id.agent_id.as_uuid())
                .fetch_one(&self.pool)
                .await?;
                if rows == 0
                    && entries
                        .iter()
                        .any(|entry| entry.path.extension().is_some_and(|ext| ext == "sealed"))
                {
                    let chunks = self
                        .blobs
                        .with("test", "sealed_chunks")
                        .list_blobs_below(
                            BlobStorageNamespace::CompressedOplog {
                                environment_id: id.environment_id,
                                type_tag: id.agent_id.type_id().unwrap().get(),
                                agent_mode: mode,
                                level: 0,
                            },
                            &Path::new("chunks").join(agent_path_segment(&id.agent_id)),
                        )
                        .await?;
                    return Ok(Ok(chunks.len()));
                }
                Ok(Err(format!(
                    "indexed rows={rows}, seal entries={entries:?}"
                )))
            },
        )
        .await
    }

    async fn collected(
        &self,
        agents: &[(OwnedAgentId, AgentMode)],
        fingerprint: Option<AgentFingerprint>,
    ) -> anyhow::Result<()> {
        poll_until(
            LIFECYCLE_TIMEOUT,
            COLLECTION_POLL_INTERVAL,
            format!("collection of seals for {agents:?}, fingerprint={fingerprint:?}"),
            || async {
                self.renew()?;
                let mut keys = 0;
                for (id, mode) in agents {
                    keys += self
                        .blobs
                        .with("test", "wait_collected")
                        .list_page(
                            BlobStorageNamespace::SealRecords {
                                environment_id: id.environment_id,
                                type_tag: id.agent_id.type_id().unwrap().get(),
                                agent_mode: *mode,
                            },
                            &Path::new("seals").join(agent_path_segment(&id.agent_id)),
                            None,
                            1000,
                        )
                        .await?
                        .iter()
                        .filter(|entry| {
                            fingerprint.is_none_or(|fp| {
                                entry
                                    .path
                                    .file_stem()
                                    .unwrap()
                                    .to_string_lossy()
                                    .ends_with(&fp.to_string())
                            })
                        })
                        .count();
                }
                Ok(if keys == 0 {
                    Ok(())
                } else {
                    Err(format!("{keys} seal keys remain"))
                })
            },
        )
        .await
    }
}

fn promise(value: &SchemaValue) -> PromiseId {
    PromiseId::from_value(value).expect("expected a promise ID returned by the guest")
}

async fn list_agents(
    executor: &TestWorkerExecutor,
    id: &OwnedAgentId,
    agent_type: &str,
    mode: AgentMode,
) -> anyhow::Result<Vec<AgentMetadataDto>> {
    let mut cursor = ScanCursor::default();
    let mut listed = Vec::new();
    loop {
        let (next, page) = executor
            .get_workers_metadata(
                &id.environment_id,
                &AgentTypeName(agent_type.to_string()),
                Some(AgentFilter::new_mode(FilterComparator::Equal, mode)),
                cursor,
                100,
                true,
            )
            .await?;
        listed.extend(page);
        match next {
            Some(next) => cursor = next,
            None => return Ok(listed),
        }
    }
}

async fn metadata_with_retained_start(
    executor: &TestWorkerExecutor,
    id: &OwnedAgentId,
) -> anyhow::Result<(AgentMetadataDto, u64)> {
    let (metadata, retained_start) = metadata_endpoint(executor, id, true).await?;
    Ok((
        metadata,
        retained_start.context("requested retained start")?,
    ))
}

async fn metadata_endpoint(
    executor: &TestWorkerExecutor,
    id: &OwnedAgentId,
    include_retained_start: bool,
) -> anyhow::Result<(AgentMetadataDto, Option<u64>)> {
    let response = executor
        .client
        .clone()
        .get_agent_metadata(GetAgentMetadataRequest {
            agent_id: Some(id.agent_id.into()),
            environment_id: Some(id.environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            include_retained_start,
        })
        .await?
        .into_inner();
    match response.result {
        Some(get_agent_metadata_response::Result::Success(metadata)) => Ok((
            metadata.try_into().map_err(anyhow::Error::msg)?,
            response.retained_start,
        )),
        other => anyhow::bail!("metadata endpoint failed: {other:?}"),
    }
}

/// The observer never connects to the indexed database. Every statement in that database counts,
/// including pool setup, locks and transaction utilities, regardless of its query text.
async fn indexed_statement_calls(observer: &PgPool, database: &str) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(sum(calls), 0)::bigint FROM pg_stat_statements WHERE dbid = (SELECT oid FROM pg_database WHERE datname = $1)",
    )
    .bind(database)
    .fetch_one(observer)
    .await?)
}

async fn acquisition_calls(
    observer: &PgPool,
    database: &str,
    blobs: &ReadCounter,
) -> anyhow::Result<[i64; 4]> {
    let [reads, writes, seal_lists] = blobs.calls();
    Ok([
        indexed_statement_calls(observer, database).await?,
        reads as i64,
        writes as i64,
        seal_lists as i64,
    ])
}

async fn await_budget_invocation_settlement(
    executor: &TestWorkerExecutor,
    owned: &OwnedAgentId,
) -> anyhow::Result<()> {
    poll_until(
        ACQUISITION_TIMEOUT,
        ACQUISITION_POLL_INTERVAL,
        "the measured invocation's FIFO status fold",
        || async {
            let Some(worker) = executor.active_agents().try_get(owned).await else {
                return Ok(Ok(()));
            };
            // This FIFO actor read follows the completion fold without querying indexed storage.
            let metadata = worker.get_latest_worker_metadata().await;
            Ok(
                if matches!(
                    metadata.last_known_status.status,
                    AgentStatus::Idle | AgentStatus::Exited
                ) {
                    Ok(())
                } else {
                    Err(format!("status is {:?}", metadata.last_known_status.status))
                },
            )
        },
    )
    .await
}

/// Include asynchronous completion work in the measured operation, rather than sampling just
/// the RPC response. No metadata or oplog polling may add work to the indexed database here.
async fn settled_acquisition_calls(
    observer: &PgPool,
    database: &str,
    blobs: &ReadCounter,
) -> anyhow::Result<[i64; 4]> {
    within(
        COUNTS_TIMEOUT,
        "indexed and blob counters unchanged for 250ms",
        async {
            let mut last = acquisition_calls(observer, database, blobs).await?;
            let mut unchanged_since = Instant::now();
            loop {
                tokio::time::sleep(POLL_INTERVAL).await;
                let next = acquisition_calls(observer, database, blobs).await?;
                if next != last {
                    last = next;
                    unchanged_since = Instant::now();
                } else if unchanged_since.elapsed() >= COUNTERS_UNCHANGED_WINDOW {
                    return anyhow::Ok(next);
                }
            }
        },
    )
    .await?
}

#[test]
#[timeout("5m")]
async fn sealed_postgres_full_acquisition_adds_no_storage_calls(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let postgres = DockerPostgresRdb::new(&uuid::Uuid::new_v4().to_string(), true).await;
    let connection = postgres.public_connection_string();
    let url = url::Url::parse(&connection)?;
    let observer = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&connection)
        .await?;
    let track_utility: String = sqlx::query_scalar("SHOW pg_stat_statements.track_utility")
        .fetch_one(&observer)
        .await?;
    assert_eq!(track_utility, "on");
    let s3 = crate::oplog_blob_archive::new_s3_test();
    let mut control: Option<[[i64; 4]; 6]> = None;
    // This is a gate-off control on the same source, not a measurement of a main checkout.
    for seals_enabled in [false, true] {
        let context = TestContext::new(last_unique_id);
        let database = format!("acquisition_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE \"{database}\""))
            .execute(&observer)
            .await?;
        let pg = DbPostgresConfig {
            host: url.host_str().unwrap().to_string(),
            port: url.port().unwrap(),
            database: database.clone(),
            username: url.username().to_string(),
            password: url.password().unwrap().to_string(),
            max_connections: 1,
            schema: None,
            acquire_timeout: None,
        };
        let target = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .test_before_acquire(false)
            .connect_with(pg.connect_options())
            .await?;
        let mut calibration = target.acquire().await?;
        let before = indexed_statement_calls(&observer, &database).await?;
        for query in ["BEGIN", "SELECT 1", "COMMIT"] {
            sqlx::query(query).execute(&mut *calibration).await?;
        }
        assert_eq!(
            indexed_statement_calls(&observer, &database).await? - before,
            3,
            "all-statement accounting must include BEGIN and COMMIT"
        );
        drop(calibration);
        let blobs = Arc::new(ReadCounter::default());
        let blob_storage = Arc::new(DecoratedBlobStorage::new(
            blobs.clone(),
            Arc::new(s3.s3_storage().await),
        ));
        let kv = sqlite_storage_config(deps, &context);
        let scheduler = scheduler_sqlite_storage_config(deps, &context);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                configure: Some(Arc::new(move |config| {
                    config.indexed_storage =
                        IndexedStorageConfig::Postgres(IndexedStoragePostgresConfig {
                            postgres: pg.clone(),
                            drop_prefix_delete_batch_size: 1024,
                            max_concurrent_ops: None,
                        });
                    config.key_value_storage = KeyValueStorageConfig::Sqlite(kv.clone());
                    config.scheduler_storage = if seals_enabled {
                        SchedulerStorageConfig::Sqlite(scheduler.clone())
                    } else {
                        SchedulerStorageConfig::InMemory(Default::default())
                    };
                    config.oplog.indexed_storage_layers = 2;
                    config.oplog.blob_storage_layers = 1;
                    config.oplog.seal.mode = if seals_enabled {
                        OplogSealMode::On
                    } else {
                        OplogSealMode::Off
                    };
                    config.oplog.entry_count_limit = 1_000_000;
                    config.oplog.archive_interval = Duration::from_secs(3600);
                    config.oplog.sweep.enabled = false;
                    config.agent_status_flush.enabled = false;
                    config.suspend.suspend_after = Duration::from_secs(600);
                    config.suspend.wait_suspend_grace = Duration::from_secs(600);
                })),
                wrap_blob_storage: Some(Arc::new({
                    let blob_storage = blob_storage.clone();
                    move |_| blob_storage.clone()
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, counters)
            .store()
            .await?;
        let key = agent_key!("Counter", "acquisition-budget");
        let owned = executor.start_agent(&component.id, key.clone()).await?;
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &key, "increment", data_value!())
                .await?
                .into_typed::<u32>()?,
            1
        );
        await_budget_invocation_settlement(&executor, &owned).await?;
        let seed = executor
            .active_agents()
            .try_get(&owned)
            .await
            .context("the durable seed must remain cached")?;
        let retained_oplog = seed
            .oplog()
            .inner()
            .expect("TestOplog wraps the service handle");
        let all = seed.all().clone();
        drop(seed);
        let before = settled_acquisition_calls(&observer, &database, blobs.as_ref()).await?;
        tokio::time::sleep(ISOLATION_WINDOW).await;
        assert_eq!(
            acquisition_calls(&observer, &database, blobs.as_ref()).await?,
            before,
            "the isolated executor must have no background indexed or blob traffic"
        );
        let ephemeral_key = agent_key!("EphemeralCounter", "acquisition-budget");
        let invocation = IdempotencyKey::fresh();
        let ephemeral = crate::agent::ephemeral_agent_id(
            &executor,
            component.environment_id,
            &ephemeral_key,
            &invocation,
            "increment",
        );
        // TestDsl's convenience invocation always sends MayExist. Use its public session path
        // for KnownFresh, with the same target and request-key construction as the DSL.
        let fresh_result = executor
            .invoke_agent_session(
                executor
                    .invocation(&component, "increment")
                    .on_key(&ephemeral_key)
                    .with_component_id()
                    .idempotency_key(&invocation)
                    .with_request_key()
                    .caller(callers::account(executor.auth_ctx().account_id()))
                    .mode(AgentInvocationMode::Await)
                    .freshness(InvocationFreshnessDisposition::KnownFresh)
                    .input(data_value!())?
                    .build()?,
            )
            .await?;
        let Some(invocation_session_result::Result::MethodResult(value)) = fresh_result.result
        else {
            anyhow::bail!("KnownFresh must return its method result: {fresh_result:?}");
        };
        assert_eq!(
            u32::from_value(&SchemaValue::try_from(value).map_err(anyhow::Error::msg)?)
                .map_err(anyhow::Error::msg)?,
            1
        );
        await_budget_invocation_settlement(&executor, &ephemeral).await?;
        let after = settled_acquisition_calls(&observer, &database, blobs.as_ref()).await?;
        let fresh = std::array::from_fn::<_, 4, _>(|i| after[i] - before[i]);

        let mut may_exist = [[0; 4]; 2];
        for (i, agent_type) in ["Counter", "EphemeralCounter"].into_iter().enumerate() {
            let key = agent_key!(agent_type, "may-exist-acquisition-budget");
            let invocation = IdempotencyKey::fresh();
            let owned = if i == 0 {
                executor.keyed_agent_id(component.environment_id, &key)?
            } else {
                crate::agent::ephemeral_agent_id(
                    &executor,
                    component.environment_id,
                    &key,
                    &invocation,
                    "increment",
                )
            };
            assert!(!executor.worker_is_cached(&owned).await);
            let before = settled_acquisition_calls(&observer, &database, blobs.as_ref()).await?;
            assert_eq!(
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &key,
                        &invocation,
                        "increment",
                        data_value!(),
                    )
                    .await?
                    .into_typed::<u32>()?,
                1,
                "MayExist must create and invoke a previously unused ID"
            );
            await_budget_invocation_settlement(&executor, &owned).await?;
            let after = settled_acquisition_calls(&observer, &database, blobs.as_ref()).await?;
            may_exist[i] = std::array::from_fn(|i| after[i] - before[i]);
        }

        poll_until(
            ACQUISITION_TIMEOUT,
            ACQUISITION_POLL_INTERVAL,
            "the measured ephemeral agent to unload",
            || async {
                if executor.worker_is_loaded(&ephemeral).await {
                    executor.stop_worker_if_idle(&ephemeral).await?;
                    Ok(Err("the ephemeral agent is still loaded".into()))
                } else {
                    Ok(Ok(()))
                }
            },
        )
        .await?;
        within(
            ACQUISITION_TIMEOUT,
            "retirement of the measured ephemeral agent",
            executor.retire_unloaded_worker(&ephemeral),
        )
        .await??;
        assert!(!executor.worker_is_cached(&ephemeral).await);
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM index_storage WHERE env = $1 AND agent = $2)",
        )
        .bind(ephemeral.environment_id.0)
        .bind(ephemeral.agent_id.as_uuid())
        .fetch_one(&target)
        .await?;
        assert!(present, "the cold ephemeral open must start PG-present");
        let before = settled_acquisition_calls(&observer, &database, blobs.as_ref()).await?;
        let reopened = Worker::get_exact_existing_suspended(&all, &ephemeral).await?;
        assert_eq!(reopened.agent_mode(), AgentMode::Ephemeral);
        assert!(reopened.oplog().shard_epoch().is_some());
        assert!(reopened.oplog().fence().is_none());
        let after = settled_acquisition_calls(&observer, &database, blobs.as_ref()).await?;
        let cold_ephemeral = std::array::from_fn::<_, 4, _>(|i| after[i] - before[i]);
        drop(reopened);

        let before = settled_acquisition_calls(&observer, &database, blobs.as_ref()).await?;
        assert!(executor.worker_is_loaded(&owned).await);
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &key, "increment", data_value!())
                .await?
                .into_typed::<u32>()?,
            2
        );
        await_budget_invocation_settlement(&executor, &owned).await?;
        let after = settled_acquisition_calls(&observer, &database, blobs.as_ref()).await?;
        let loaded = std::array::from_fn::<_, 4, _>(|i| after[i] - before[i]);

        poll_until(
            ACQUISITION_TIMEOUT,
            ACQUISITION_POLL_INTERVAL,
            "the measured durable agent to unload",
            || async {
                if executor.worker_is_loaded(&owned).await {
                    executor.stop_worker_if_idle(&owned).await?;
                    Ok(Err("the durable agent is still loaded".into()))
                } else {
                    Ok(Ok(()))
                }
            },
        )
        .await?;
        within(
            ACQUISITION_TIMEOUT,
            "retirement of the measured durable agent",
            executor.retire_unloaded_worker(&owned),
        )
        .await??;
        assert!(!executor.worker_is_cached(&owned).await);
        let before = settled_acquisition_calls(&observer, &database, blobs.as_ref()).await?;
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &key, "increment", data_value!())
                .await?
                .into_typed::<u32>()?,
            3,
            "the cold acquisition must replay the never-sealed durable counter"
        );
        await_budget_invocation_settlement(&executor, &owned).await?;
        let after = settled_acquisition_calls(&observer, &database, blobs.as_ref()).await?;
        let cold = std::array::from_fn::<_, 4, _>(|i| after[i] - before[i]);
        let reacquired = executor
            .active_agents()
            .try_get(&owned)
            .await
            .context("the cold acquisition must cache its Worker")?;
        assert!(
            Arc::ptr_eq(
                &retained_oplog,
                &reacquired
                    .oplog()
                    .inner()
                    .expect("TestOplog wraps the service handle"),
            ),
            "the cold Worker must reuse the exact live oplog handle"
        );
        drop(reacquired);
        let measured = [
            fresh,
            loaded,
            cold,
            cold_ephemeral,
            may_exist[0],
            may_exist[1],
        ];
        for (operation, calls) in [
            "known_fresh_ephemeral",
            "loaded_durable",
            "cold_durable",
            "cold_owning_ephemeral",
            "may_exist_new_durable",
            "may_exist_new_ephemeral",
        ]
        .into_iter()
        .zip(measured)
        {
            println!(
                "full_acquisition seals_enabled={seals_enabled} operation={operation} all_indexed_statements={} blob_reads={} blob_writes={} seal_lists={}",
                calls[0], calls[1], calls[2], calls[3]
            );
            assert!(calls[0] > 0, "the invocation must execute indexed SQL");
            assert_eq!(
                calls[3],
                if seals_enabled && operation.starts_with("may_exist_new_") {
                    2
                } else {
                    0
                },
                "{operation} may only pay the initial parallel two-mode LIST"
            );
        }
        drop(retained_oplog);
        executor.shutdown_and_wait_for_invocation_loops().await?;
        drop(executor);
        target.close().await;
        if seals_enabled {
            let control = control.unwrap();
            assert_eq!(
                measured[..3],
                control[..3],
                "enabling seals must add no indexed statement, blob read, blob write or seal LIST"
            );
            assert!(
                measured[3][0] <= control[3][0],
                "cold owning ephemeral acquisition must add no indexed statement: seals={} control={}",
                measured[3][0],
                control[3][0]
            );
            assert_eq!(
                measured[3][1..],
                control[3][1..],
                "cold owning ephemeral acquisition must preserve blob reads, writes and seal LISTs"
            );
            for (measured, control) in measured[4..].iter().zip(&control[4..]) {
                assert!(
                    measured[0] <= control[0],
                    "MayExist creation must add no indexed statement: seals={} control={}",
                    measured[0],
                    control[0]
                );
                assert_eq!(
                    measured[1],
                    control[1] + measured[3],
                    "only the two seal LISTs may add blob reads"
                );
                assert_eq!(measured[2], control[2]);
            }
        } else {
            control = Some(measured);
        }
    }
    Ok(())
}

#[test]
#[timeout("8m")]
async fn sealed_postgres_lifecycle_survives_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host: &PrecompiledComponent,
    #[tagged_as("agent_counters")] counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let stores = ArchiveStores::new(false).await?;
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_overrides(deps, last_unique_id, host, stores.overrides.clone())
        .await?;
    stores.renew()?;
    let key = agent_key!("GolemHostApi", "sealed-postgres");
    let id = executor.start_agent(&component.id, key.clone()).await?;
    let value = executor
        .invoke_and_await_agent(&component, &key, "create_promise", data_value!())
        .await?
        .into_return_value()
        .unwrap();
    let external = promise(&value);
    let invocation = IdempotencyKey::fresh();
    let params = crate::raw_params(vec![SchemaValue::U64(8300), value]);
    executor
        .invoke_agent_with_key(
            &component,
            &key,
            &invocation,
            "sleep_then_local_calls_then_await_promise",
            params.clone(),
        )
        .await?;
    let timer = poll_until(
        ACQUISITION_TIMEOUT,
        POLL_INTERVAL,
        "the real timer's CompletePromise action",
        || async {
            let actions: Vec<Vec<u8>> =
                sqlx::query_scalar("SELECT action FROM scheduler.scheduled_actions")
                    .fetch_all(&stores.pool)
                    .await?;
            for bytes in actions {
                let action: ScheduledAction =
                    golem_common::serialization::deserialize(&bytes).map_err(anyhow::Error::msg)?;
                if let ScheduledAction::CompletePromise { promise_id, .. } = action
                    && promise_id.agent_id == id.agent_id
                    && promise_id != external
                {
                    return Ok(Ok(promise_id));
                }
            }
            Ok(Err("no matching timer action".into()))
        },
    )
    .await?;
    let namespace = format!("promises:{}:{}", id.storage_key(), timer.fingerprint);
    let pending_timer: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM keyvalue.kv_storage WHERE namespace = $1 AND key = $2)",
    )
    .bind(&namespace)
    .bind(timer.storage_key(id.environment_id))
    .fetch_one(&stores.pool)
    .await?;
    assert!(
        pending_timer,
        "the real timer must persist its pending promise"
    );
    poll_until(
        ACQUISITION_TIMEOUT,
        POLL_INTERVAL,
        "the timer promise's completed KV row",
        || async {
            let completed: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM keyvalue.kv_storage WHERE namespace = $1 AND key = $2)",
            )
            .bind(&namespace)
            .bind(format!("{}:completed", timer.storage_key(id.environment_id)))
            .fetch_one(&stores.pool)
            .await?;
            Ok(if completed {
                Ok(())
            } else {
                Err("the timer promise has not completed".into())
            })
        },
    )
    .await?;
    poll_until(
        LIFECYCLE_TIMEOUT,
        POLL_INTERVAL,
        "external-promise suspension after the large history",
        || async {
            let metadata = executor.get_worker_metadata(&id).await?;
            Ok(
                if metadata.status == AgentStatus::Suspended
                    && metadata.last_oplog_index.as_u64() > 8192
                {
                    Ok(())
                } else {
                    Err(format!(
                        "status={:?}, tip={}",
                        metadata.status, metadata.last_oplog_index
                    ))
                },
            )
        },
    )
    .await?;
    let chunks = stores.sealed(&id, AgentMode::Durable).await?;
    assert!(chunks > 1, "large history must exercise multiple chunks");
    stores.wait_counts([0, 0, 1, 0, 0, 0]).await?;
    let history = executor.stored_oplog(&id.agent_id).await;
    assert!(history.len() > 8192);
    let public_history = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    assert_eq!(
        stores.counts().await?,
        [0, 0, 1, 0, 0, 0],
        "only the external pending promise may remain"
    );
    let pending: Vec<(String, String)> =
        sqlx::query_as("SELECT namespace, key FROM keyvalue.kv_storage")
            .fetch_all(&stores.pool)
            .await?;
    assert_eq!(
        pending,
        vec![(
            format!("promises:{}:{}", id.storage_key(), external.fingerprint),
            external.storage_key(id.environment_id)
        )]
    );
    let metadata = executor.get_worker_metadata(&id).await?;
    assert_eq!(
        list_agents(&executor, &id, "GolemHostApi", AgentMode::Durable).await?,
        vec![metadata.clone()]
    );
    let executor = executor.restart(Teardown::Shutdown).await?;
    stores.renew()?;
    assert_eq!(
        list_agents(&executor, &id, "GolemHostApi", AgentMode::Durable).await?,
        vec![metadata.clone()]
    );
    assert_eq!(executor.get_worker_metadata(&id).await?, metadata);
    assert_eq!(executor.stored_oplog(&id.agent_id).await, history);
    assert_eq!(
        executor.get_oplog(&id, OplogIndex::INITIAL).await?,
        public_history
    );
    assert_eq!(
        stores.counts().await?,
        [0, 0, 1, 0, 0, 0],
        "read-only APIs must not restore rows"
    );
    executor
        .complete_promise(&id.environment_id, &external, vec![42, 7])
        .await?;
    let result = executor
        .invoke_and_await_agent_with_key(
            &component,
            &key,
            &invocation,
            "sleep_then_local_calls_then_await_promise",
            params,
        )
        .await?
        .into_return_value()
        .unwrap();
    assert_eq!(Vec::<u8>::from_value(&result).unwrap(), vec![42, 7]);
    executor
        .wait_for_status(&id, AgentStatus::Idle, LIFECYCLE_TIMEOUT)
        .await?;
    OplogShape::of(&executor.get_oplog(&id, OplogIndex::INITIAL).await?).assert_settled();
    executor.delete_worker(&id).await?;
    let replacement = executor.start_agent(&component.id, key.clone()).await?;
    assert_eq!(replacement, id);
    assert_ne!(
        executor.agent_fingerprint(&replacement.agent_id).await?,
        external.fingerprint
    );
    let fresh_history = executor.stored_oplog(&replacement.agent_id).await;
    assert!(fresh_history.iter().all(|entry| !history.contains(entry)));
    let mut fresh_metadata = executor.get_worker_metadata(&replacement).await?;
    fresh_metadata.created_at = fresh_metadata.created_at.to_millis().into();
    stores
        .collected(
            &[(id.clone(), AgentMode::Durable)],
            Some(external.fingerprint),
        )
        .await?;
    assert_eq!(
        executor.stored_oplog(&replacement.agent_id).await,
        fresh_history
    );
    let mut collected_metadata = executor.get_worker_metadata(&replacement).await?;
    collected_metadata.created_at = collected_metadata.created_at.to_millis().into();
    assert_eq!(collected_metadata, fresh_metadata);
    let fresh_promise = executor
        .invoke_and_await_agent(&component, &key, "create_promise", data_value!())
        .await?
        .into_return_value()
        .unwrap();
    assert_eq!(
        promise(&fresh_promise).fingerprint,
        fresh_metadata.fingerprint
    );
    executor.delete_worker(&replacement).await?;
    stores
        .collected(&[(replacement, AgentMode::Durable)], None)
        .await?;
    stores.wait_counts([0; 6]).await?;

    let counter_component = executor
        .component_dep(&context.default_environment_id, counters)
        .store()
        .await?;
    let ephemeral_key = agent_key!("EphemeralCounter", "sealed-postgres-ephemeral");
    let invocation = IdempotencyKey::fresh();
    let ephemeral = crate::agent::ephemeral_agent_id(
        &executor,
        counter_component.environment_id,
        &ephemeral_key,
        &invocation,
        "increment",
    );
    executor
        .invoke_and_await_agent_with_key(
            &counter_component,
            &ephemeral_key,
            &invocation,
            "increment",
            data_value!(),
        )
        .await?;
    stores.sealed(&ephemeral, AgentMode::Ephemeral).await?;
    let ephemeral_history = executor.get_oplog(&ephemeral, OplogIndex::INITIAL).await?;
    assert!(!ephemeral_history.is_empty());
    OplogShape::of(&ephemeral_history).assert_settled();
    let ephemeral_metadata = executor.get_worker_metadata(&ephemeral).await?;
    assert_eq!(
        list_agents(
            &executor,
            &ephemeral,
            "EphemeralCounter",
            AgentMode::Ephemeral
        )
        .await?,
        vec![ephemeral_metadata.clone()]
    );
    stores.wait_counts([0; 6]).await?;
    let executor = executor.restart(Teardown::Shutdown).await?;
    stores.renew()?;
    assert_eq!(
        executor.get_oplog(&ephemeral, OplogIndex::INITIAL).await?,
        ephemeral_history
    );
    assert_eq!(
        executor.get_worker_metadata(&ephemeral).await?,
        ephemeral_metadata
    );
    assert_eq!(
        list_agents(
            &executor,
            &ephemeral,
            "EphemeralCounter",
            AgentMode::Ephemeral
        )
        .await?,
        vec![ephemeral_metadata]
    );
    assert_eq!(stores.counts().await?, [0; 6]);
    executor.delete_worker(&ephemeral).await?;
    stores
        .collected(&[(ephemeral, AgentMode::Ephemeral)], None)
        .await?;
    stores.wait_counts([0; 6]).await?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok(())
}

#[test]
#[timeout("5m")]
async fn sealed_postgres_metadata_obeys_retention_through_restart_and_reseal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let stores = ArchiveStores::new(true).await?;
    let faults = KeyValueStorageFaults::default();
    let storage: Arc<Mutex<Option<Arc<dyn KeyValueStorage + Send + Sync>>>> =
        Arc::new(Mutex::new(None));
    let mut overrides = stores.overrides.clone();
    let configure = overrides.configure.clone().unwrap();
    overrides.configure = Some(Arc::new(move |config| {
        configure(config);
        config.max_in_function_retry_delay = Duration::ZERO;
        config.retry.max_attempts = 1;
    }));
    overrides.wrap_key_value_storage = Some(Arc::new({
        let storage = storage.clone();
        let faults = faults.clone();
        move |inner| {
            *storage.lock().unwrap() = Some(inner.clone());
            Arc::new(FaultInjectingKeyValueStorage::new(inner, faults.clone()))
        }
    }));
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_overrides(deps, last_unique_id, host, overrides.clone()).await?;
    stores.renew()?;
    let key = agent_key!("GolemHostApi", "sealed-retained-metadata");
    let id = executor.start_agent(&component.id, key.clone()).await?;
    let gate = faults.gate_next(
        "create",
        KeyValueStorageError::other("retained metadata promise failure"),
    );
    let invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent(&component, &key, "create_promise", data_value!())
                .await
        }
    });
    within(
        GATE_TIMEOUT,
        "the promise creation failure gate",
        gate.entered(),
    )
    .await?;
    let log = |message: &str| {
        OplogEntry::log(
            None,
            LogLevel::Stderr,
            String::new(),
            message.to_string(),
            None,
        )
    };
    let excluded = executor
        .add_and_commit_oplog_entry(
            &id.agent_id,
            log("stderr below the retained metadata boundary"),
        )
        .await?;
    let retained_start = executor
        .add_and_commit_oplog_entry(
            &id.agent_id,
            log("stderr above the retained metadata boundary"),
        )
        .await?;
    assert!(retained_start > excluded && excluded > OplogIndex::INITIAL);
    let retention = OplogRetention::at_boundary(retained_start, ComponentRevision::new(17)?);
    let ephemeral_retention = OplogRetention::at_boundary(excluded, ComponentRevision::new(9)?);
    let kv = storage.lock().unwrap().clone().unwrap();
    // force_oplog_retained_start writes SQLite. This fixture uses the same encoded record
    // in its captured PostgreSQL storage instead of changing an unrelated SQLite database.
    kv.with_entity("test", "retained_metadata", "oplog_retention")
        .set(
            KeyValueStorageNamespace::AgentOplogRetention {
                owned_agent_id: id.clone(),
            },
            "Durable",
            &retention,
        )
        .await
        .map_err(anyhow::Error::msg)?;
    kv.with_entity("test", "retained_metadata", "oplog_retention")
        .set(
            KeyValueStorageNamespace::AgentOplogRetention {
                owned_agent_id: id.clone(),
            },
            "Ephemeral",
            &ephemeral_retention,
        )
        .await
        .map_err(anyhow::Error::msg)?;
    let status_before_failure = executor
        .active_agents()
        .try_get(&id)
        .await
        .context("the paused invocation keeps its worker cached")?
        .get_latest_worker_metadata()
        .await
        .last_known_status;
    assert!(status_before_failure.oplog_idx >= retained_start);
    gate.release();
    let failure = within(
        GATE_TIMEOUT,
        "the injected promise failure to reach its caller",
        invocation,
    )
    .await??
    .expect_err("the injected promise failure must reach the caller");
    assert_worker_error!(
        failure,
        WorkerExecutorError::InvocationFailed { error, .. }
            if error.message().contains("retained metadata promise failure"),
        "the injected promise failure must fail its invocation"
    );
    executor
        .wait_for_status(&id, AgentStatus::Failed, ACQUISITION_TIMEOUT)
        .await?;
    stores.sealed(&id, AgentMode::Durable).await?;
    stores.wait_counts([0; 6]).await?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);

    // Keep the manual marked-present interval independent of the scheduler's archive tick.
    let configure = overrides.configure.clone().unwrap();
    overrides.configure = Some(Arc::new(move |config| {
        configure(config);
        config.oplog.archive_interval = Duration::from_secs(3600);
    }));
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    stores.renew()?;
    let check_metadata = |metadata: &AgentMetadataDto, start: u64| {
        assert_eq!(start, retained_start.as_u64());
        assert_eq!(metadata.status, AgentStatus::Failed);
        let error = metadata
            .last_error
            .as_deref()
            .expect("retained error must be reported");
        assert!(
            error.contains("retained metadata promise failure"),
            "{error}"
        );
        assert!(
            !error.contains("stderr below the retained metadata boundary"),
            "{error}"
        );
        assert!(!error.contains("OplogExpired"), "{error}");
    };
    let (sealed_metadata, start) = metadata_with_retained_start(&executor, &id).await?;
    check_metadata(&sealed_metadata, start);
    assert_eq!(executor.get_worker_metadata(&id).await?, sealed_metadata);
    assert_eq!(
        stores.counts().await?,
        [0; 6],
        "sealed metadata must not restore rows"
    );

    let service = executor.services().oplog_service();
    let seal = service.seal_service().context("seal service is enabled")?;
    let record = seal.record(&id).await?.context("sealed agent record")?;
    assert_eq!(record.durable_retention, Some(retention));
    assert_eq!(record.ephemeral_retention, Some(ephemeral_retention));
    assert_eq!(
        service.retention(&id, AgentMode::Durable, None).await?,
        retention
    );
    let assignment = stores
        .shard
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .current_assignment()?;
    let epoch = assignment
        .epoch_of(&ShardId::from_agent_id(
            &id.agent_id,
            assignment.number_of_shards,
        ))
        .context("agent shard is assigned")?;
    seal.unseal_record(&id, epoch, &record, OplogOpenPurpose::Delete)
        .await?;
    let pending = seal
        .prepare(record.metadata.clone(), epoch)
        .await?
        .context("restored history remains sealable")?;
    seal.remove_moved_copies(&pending).await?;
    let marked_counts = stores.counts().await?;
    assert_eq!(
        marked_counts[2], 0,
        "cleanup removes the restored retention row"
    );
    assert!(
        marked_counts[0] > 0,
        "the marked-present manifests still exist"
    );
    let (marked_metadata, start) = metadata_with_retained_start(&executor, &id).await?;
    check_metadata(&marked_metadata, start);
    assert_eq!(marked_metadata, sealed_metadata);
    let worker_service = executor.services().worker_service();
    assert!(
        kv.with_entity("test", "status_after_metadata", "status")
            .get_raw(
                KeyValueStorageNamespace::AgentStatus {
                    owned_agent_id: id.clone(),
                    fingerprint: record.metadata.fingerprint,
                },
                "core",
            )
            .await
            .map_err(anyhow::Error::msg)?
            .is_some(),
        "the owner's marked-present read publishes a status cache"
    );
    assert!(
        kv.with("test", "retention_after_metadata")
            .keys(KeyValueStorageNamespace::AgentOplogRetention {
                owned_agent_id: id.clone(),
            })
            .await
            .map_err(anyhow::Error::msg)?
            .is_empty(),
        "metadata must not recreate the retention row"
    );
    let after_metadata = stores.counts().await?;
    assert!(after_metadata[2] > marked_counts[2]);
    assert_eq!(
        [&after_metadata[..2], &after_metadata[3..]],
        [&marked_counts[..2], &marked_counts[3..]],
        "marked-present reads only publish derived KV caches"
    );
    worker_service
        .remove_cached_status(&id, record.metadata.fingerprint)
        .await?;
    StreamSessionIndexService::clear_stored(kv.as_ref(), &id, record.metadata.fingerprint).await?;
    assert!(seal.release(&pending).await?);
    let released_counts = stores.counts().await?;
    assert_eq!(&released_counts[..5], &[0; 5]);
    let (resealed_metadata, start) = metadata_with_retained_start(&executor, &id).await?;
    check_metadata(&resealed_metadata, start);
    assert_eq!(resealed_metadata, sealed_metadata);
    assert_eq!(
        stores.counts().await?,
        released_counts,
        "resealed metadata must not restore rows"
    );
    let resealed = seal.record(&id).await?.context("resealed agent record")?;
    assert_eq!(resealed.durable_retention, Some(retention));
    assert_eq!(resealed.ephemeral_retention, Some(ephemeral_retention));

    for include_retained_start in [false, true] {
        for release_during_status_fold in [true, false] {
            let scenario = format!(
                "include_retained_start={include_retained_start}, release_during_status_fold={release_during_status_fold}"
            );
            let resealed = seal
                .record(&id)
                .await?
                .with_context(|| format!("current sealed record before {scenario}"))?;
            assert!(
                !executor.worker_is_cached(&id).await,
                "the endpoint must select persisted authority, not a resident actor"
            );
            seal.unseal_record(&id, epoch, &resealed, OplogOpenPurpose::Delete)
                .await
                .with_context(|| format!("unseal before {scenario}"))?;
            let baseline = if release_during_status_fold {
                // This is the real status before the failed host call, not a fabricated index.
                // It forces a tail fold after WorkerService has returned its Present receipt.
                assert!(
                    status_before_failure.oplog_idx < resealed.metadata.last_known_status.oplog_idx
                );
                status_before_failure.clone()
            } else {
                // A current baseline needs no fold read. The first retention read is therefore
                // in the endpoint, after get_latest_metadata_with_authority has returned.
                resealed.metadata.last_known_status.clone()
            };
            executor
                .services()
                .worker_service()
                .write_cached_status(&id, resealed.metadata.fingerprint, None, baseline)
                .await
                .with_context(|| format!("seed cached baseline for {scenario}"))?;
            let (present_metadata, present_start) =
                metadata_endpoint(&executor, &id, include_retained_start)
                    .await
                    .with_context(|| format!("read stable Present metadata for {scenario}"))?;
            assert_eq!(
                present_metadata, sealed_metadata,
                "the same cached baseline must reconstruct correctly without movement"
            );
            assert_eq!(
                present_start,
                include_retained_start.then_some(retained_start.as_u64())
            );
            let cached_reads = faults.calls("read_cached_status");
            let first_read = faults.gate_next_pass("read_retention");
            let request = tokio::spawn({
                let executor = executor.clone();
                let id = id.clone();
                async move { metadata_endpoint(&executor, &id, include_retained_start).await }
            });
            within(
                GATE_TIMEOUT,
                format!("the metadata request's dependent retention read for {scenario}"),
                first_read.entered(),
            )
            .await?;
            assert_eq!(
                faults.calls("read_cached_status"),
                cached_reads + 1,
                "identity selection must consume the seeded cached status exactly once"
            );
            let tail_read = if !release_during_status_fold && include_retained_start {
                // Let the optional retained-start lookup finish before pausing the last-error
                // tail. Arm its successor before releasing this gate, so there is no race.
                let tail_read = faults.gate_next_pass("read_retention");
                first_read.release();
                within(
                    GATE_TIMEOUT,
                    format!("last-error retention after the optional lookup for {scenario}"),
                    tail_read.entered(),
                )
                .await?;
                Some(tail_read)
            } else {
                None
            };
            assert!(!request.is_finished());
            let present_counts = stores.counts().await?;
            assert!(present_counts[0] > 0, "the selected source is PG-present");
            let pending = seal
                .prepare(resealed.metadata.clone(), epoch)
                .await
                .with_context(|| format!("prepare reseal for {scenario}"))?
                .context("the paused metadata source remains sealable")?;
            worker_service
                .remove_cached_status(&id, resealed.metadata.fingerprint)
                .await
                .with_context(|| format!("remove cached status for {scenario}"))?;
            StreamSessionIndexService::clear_stored(
                kv.as_ref(),
                &id,
                resealed.metadata.fingerprint,
            )
            .await
            .with_context(|| format!("clear stream index for {scenario}"))?;
            seal.remove_moved_copies(&pending)
                .await
                .with_context(|| format!("remove moved copies for {scenario}"))?;
            assert!(
                seal.release(&pending)
                    .await
                    .with_context(|| format!("release indexed rows for {scenario}"))?
            );
            let released_counts = stores.counts().await?;
            assert_eq!(&released_counts[..5], &[0; 5]);
            assert!(
                !request.is_finished(),
                "release must finish before the dependent read resumes"
            );
            tail_read.as_ref().unwrap_or(&first_read).release();
            let (metadata, start) = within(
                GATE_TIMEOUT,
                format!("the metadata retry after release for {scenario}"),
                request,
            )
            .await?
            .with_context(|| format!("join metadata request for {scenario}"))?
            .with_context(|| format!("read metadata after release for {scenario}"))?;
            assert_eq!(
                start,
                include_retained_start.then_some(retained_start.as_u64())
            );
            check_metadata(&metadata, retained_start.as_u64());
            assert_eq!(
                metadata, sealed_metadata,
                "release during status_fold={release_during_status_fold}, include_retained_start={include_retained_start} must preserve sealed metadata and its recorded error"
            );
            assert_eq!(
                stores.counts().await?,
                released_counts,
                "metadata retries must not restore per-agent rows"
            );
        }
    }
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok(())
}

#[test]
#[timeout("10m")]
async fn sealed_postgres_population_has_constant_rows(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host: &PrecompiledComponent,
    #[tagged_as("agent_counters")] counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let stores = ArchiveStores::new(true).await?;
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_overrides(deps, last_unique_id, host, stores.overrides.clone())
        .await?;
    stores.renew()?;
    let counter_component = executor
        .component_dep(&context.default_environment_id, counters)
        .store()
        .await?;
    let mut active = Vec::new();
    for n in 0..3 {
        let key = agent_key!("Clocks", format!("active-{n}"));
        let id = executor.start_agent(&component.id, key.clone()).await?;
        executor
            .invoke_agent(&component, &key, "sleep_for", data_value!(600.0f64))
            .await?;
        executor
            .wait_for_status(&id, AgentStatus::Running, COUNTS_TIMEOUT)
            .await?;
        active.push(id);
    }
    // Running timers need no durable wake until suspension; wait for constructor archive acks.
    poll_until(
        ACQUISITION_TIMEOUT,
        COUNTS_POLL_INTERVAL,
        "constructor ArchiveOplog actions to be acknowledged",
        || async {
            stores.renew()?;
            let actions: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM scheduler.scheduled_actions")
                    .fetch_one(&stores.pool)
                    .await?;
            Ok(if actions == 0 {
                Ok(())
            } else {
                Err(format!("{actions} scheduler actions remain"))
            })
        },
    )
    .await?;
    // The active controls' constructor results are indexed asynchronously.
    within(ACQUISITION_TIMEOUT, "the active constructors' result indexes", async {
        for id in &active {
            let worker = executor.active_agents().try_get(id).await.unwrap();
            poll_until(
                ACQUISITION_TIMEOUT,
                COUNTS_POLL_INTERVAL,
                format!("the constructor result index for {id:?}"),
                || async {
                    let metadata = worker.get_latest_worker_metadata().await;
                    if let Some((key, _)) = metadata
                        .last_known_status
                        .invocation_results
                        .iter()
                        .find(|(_, result)| result.operation == Some(InvocationOperation::Constructor))
                    {
                        let namespace = format!(
                            "agent-invocation-result-index:{}:{}",
                            id.storage_key(), metadata.fingerprint
                        );
                        let exists: bool = sqlx::query_scalar(
                            "SELECT EXISTS(SELECT 1 FROM keyvalue.kv_storage WHERE namespace = $1 AND key = $2)",
                        )
                        .bind(namespace)
                        .bind(format!("ir:{key}"))
                        .fetch_one(&stores.pool)
                        .await?;
                        if exists {
                            return Ok(Ok(()));
                        }
                    }
                    Ok(Err("the constructor's result is not indexed".into()))
                },
            )
            .await?;
        }
        anyhow::Ok(())
    })
    .await??;
    let baseline = stores.counts().await?;
    println!(
        "sealed_population=0 tables={TABLES:?} rows={baseline:?} sealed_pending_obligations=0"
    );
    let mut agents = Vec::new();
    let mut chunk_counts = BTreeSet::new();
    let mut ephemeral_lifecycle = Duration::ZERO;
    const LIST_CALLERS: [&str; 8] = [
        "prepare",
        "verify_record",
        "read_record",
        "read_attempt",
        "moved_data",
        "deletion",
        "gc_tombstones",
        "gc_revalidate",
    ];
    let mut ephemeral_seal_operations = [0u64; 9];
    let seal_operations = || {
        std::array::from_fn::<_, 9, _>(|index| {
            if index == 0 {
                LOGICAL_OPERATIONS_TOTAL
                    .with_label_values(&[
                        "blob",
                        "put_if_absent_once",
                        "oplog_seal",
                        "write_record",
                        "",
                    ])
                    .get()
            } else {
                LOGICAL_OPERATIONS_TOTAL
                    .with_label_values(&[
                        "blob",
                        "list_page",
                        "oplog_seal",
                        LIST_CALLERS[index - 1],
                        "",
                    ])
                    .get()
            }
        })
    };
    for size in [10, 50, 200] {
        while agents.len() < size {
            stores.renew()?;
            let n = agents.len();
            if n % 2 == 0 {
                let key = agent_key!("GolemHostApi", format!("population-{n}"));
                let id = executor.start_agent(&component.id, key.clone()).await?;
                let value = executor
                    .invoke_and_await_agent(&component, &key, "create_promise", data_value!())
                    .await?
                    .into_return_value()
                    .unwrap();
                let completed = promise(&value);
                executor
                    .complete_promise(&id.environment_id, &completed, vec![n as u8])
                    .await?;
                let calls = [0, 40, 160][n / 2 % 3];
                executor
                    .invoke_and_await_agent(
                        &component,
                        &key,
                        "local_calls_then_await_promise",
                        crate::raw_params(vec![SchemaValue::U64(calls), value]),
                    )
                    .await?;
                chunk_counts.insert(stores.sealed(&id, AgentMode::Durable).await?);
                agents.push((id, AgentMode::Durable));
            } else {
                let key = agent_key!("EphemeralCounter", format!("population-{n}"));
                let invocation = IdempotencyKey::fresh();
                let id = crate::agent::ephemeral_agent_id(
                    &executor,
                    counter_component.environment_id,
                    &key,
                    &invocation,
                    "increment",
                );
                let started = Instant::now();
                let before = seal_operations();
                executor
                    .invoke_and_await_agent_with_key(
                        &counter_component,
                        &key,
                        &invocation,
                        "increment",
                        data_value!(),
                    )
                    .await?;
                chunk_counts.insert(stores.sealed(&id, AgentMode::Ephemeral).await?);
                ephemeral_lifecycle += started.elapsed();
                let after = seal_operations();
                for index in 0..ephemeral_seal_operations.len() {
                    ephemeral_seal_operations[index] += after[index] - before[index];
                }
                agents.push((id, AgentMode::Ephemeral));
            }
        }
        // Release precedes acknowledgement of its archive action.
        let counts = stores.wait_counts(baseline).await?;
        for id in &active {
            assert_eq!(
                executor.get_worker_metadata(id).await?.status,
                AgentStatus::Running
            );
        }
        println!(
            "sealed_population={size} tables={TABLES:?} rows={counts:?} sealed_pending_obligations=0 ephemeral_invocation_to_observed_seal_total_ms={} ephemeral_seal_record_puts={} ephemeral_seal_record_lists={} list_callers={LIST_CALLERS:?} lists_by_caller={:?} ephemeral_retirements={}",
            ephemeral_lifecycle.as_millis(),
            ephemeral_seal_operations[0],
            ephemeral_seal_operations[1..].iter().sum::<u64>(),
            &ephemeral_seal_operations[1..],
            size / 2
        );
        assert_eq!(counts, baseline, "sealed population must add no SQL rows");
    }
    assert!(
        chunk_counts.len() > 1,
        "population must vary archive chunk counts: {chunk_counts:?}"
    );
    let idle_before = seal_operations();
    tokio::time::sleep(POPULATION_IDLE_WINDOW).await;
    let idle_after = seal_operations();
    println!(
        "sealed_population_idle_ms=5000 operations=[put, {LIST_CALLERS:?}] deltas={:?}",
        std::array::from_fn::<_, 9, _>(|i| idle_after[i] - idle_before[i])
    );
    for (id, _) in &agents {
        stores.renew()?;
        executor.delete_worker(id).await?;
    }
    stores.collected(&agents, None).await?;
    stores.wait_counts(baseline).await?;
    for id in active {
        executor.delete_worker(&id).await?;
    }
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok(())
}

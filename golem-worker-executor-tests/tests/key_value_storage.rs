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

use crate::WorkerExecutorTestDependencies;
use crate::persistent_storage::{fresh_postgres_database, isolated_redis_kvs};
use async_trait::async_trait;
use bytes::Bytes;
use fred::prelude::{ClientLike, Config, Pool as FredRedisPool, ServerConfig};
use futures::FutureExt;
use futures::future::BoxFuture;
use golem_common::model::AgentFingerprint;
use golem_common::model::environment::EnvironmentId;
use golem_redis::RedisPool;
use golem_service_support::config::DbSqliteConfig;
use golem_test_framework::components::rdb::docker_postgres::DockerPostgresRdb;
use golem_test_framework::components::redis::Redis;
use golem_test_framework::dsl::{GATE_TIMEOUT, within};
use golem_worker_executor::services::golem_config::KeyValueStoragePostgresConfig;
use golem_worker_executor::storage::keyvalue::memory::InMemoryKeyValueStorage;
use golem_worker_executor::storage::keyvalue::multi_sqlite::MultiSqliteKeyValueStorage;
use golem_worker_executor::storage::keyvalue::namespace_routed::NamespaceRoutedKeyValueStorage;
use golem_worker_executor::storage::keyvalue::postgres::PostgresKeyValueStorage;
use golem_worker_executor::storage::keyvalue::sqlite::SqliteKeyValueStorage;
use golem_worker_executor::storage::keyvalue::{
    KeyValueStorage, KeyValueStorageNamespace, StreamIndexPublication, StreamIndexStage,
};
use pretty_assertions::assert_eq;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use std::fmt::{Debug, Formatter};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use test_r::{define_matrix_dimension, inherit_test_dep, test, test_dep, timeout};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio_util::task::AbortOnDropHandle;
use uuid::{Uuid, uuid};

const SVC: &str = "test";
const API: &str = "api";
const ENTITY: &str = "entity";

/// The expiry `set_with_expiry_contract` writes, and how long it waits for that expiry to pass.
const SHORT_EXPIRY: Duration = Duration::from_millis(50);
const EXPIRY_ELAPSED: Duration = Duration::from_millis(250);

fn sorted<T: Ord>(mut items: Vec<T>) -> Vec<T> {
    items.sort();
    items
}

/// Removes the namespaces expired at the given Unix time in milliseconds, and answers how many.
type ExpirySweep = Box<dyn Fn(i64) -> BoxFuture<'static, u64> + Send + Sync>;

#[async_trait]
trait GetKeyValueStorage: Debug {
    async fn get_key_value_storage(&self) -> Arc<dyn KeyValueStorage + Send + Sync>;

    fn observes_expiry(&self) -> bool {
        false
    }

    /// A fresh storage with its expiry sweep, for a backend that sweeps expired namespaces.
    async fn swept_key_value_storage(
        &self,
    ) -> Option<(Arc<dyn KeyValueStorage + Send + Sync>, ExpirySweep)> {
        None
    }

    /// A fresh PostgreSQL storage with its expiry sweep and a pool on its database, through
    /// which a test holds locks that order its writers against the sweep.
    async fn postgres_key_value_storage(&self) -> Option<PostgresStorageUnderTest> {
        None
    }
}

/// A PostgreSQL key-value storage, its expiry sweep and a pool on the same database.
struct PostgresStorageUnderTest {
    storage: Arc<dyn KeyValueStorage + Send + Sync>,
    sweep: ExpirySweep,
    pool: PgPool,
}

/// How many namespaces one sweep in the tests removes at most.
const SWEEP_BATCH: i64 = 1000;

struct InMemoryKeyValueStorageWrapper;

impl Debug for InMemoryKeyValueStorageWrapper {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("InMemoryKeyValueStorageWrapper")
    }
}

#[async_trait]
impl GetKeyValueStorage for InMemoryKeyValueStorageWrapper {
    async fn get_key_value_storage(&self) -> Arc<dyn KeyValueStorage + Send + Sync> {
        Arc::new(InMemoryKeyValueStorage::new())
    }
}

#[test_dep(scope = Shared, tagged_as = "in_memory")]
async fn in_memory_storage(
    _deps: &WorkerExecutorTestDependencies,
) -> Arc<dyn GetKeyValueStorage + Send + Sync> {
    Arc::new(InMemoryKeyValueStorageWrapper)
}

struct SqliteKeyValueStorageWrapper {
    tempdirs: Arc<Mutex<Vec<TempDir>>>,
}

impl SqliteKeyValueStorageWrapper {
    fn new() -> Self {
        Self {
            tempdirs: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl Debug for SqliteKeyValueStorageWrapper {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("SqliteKeyValueStorageWrapper")
    }
}

#[async_trait]
impl GetKeyValueStorage for SqliteKeyValueStorageWrapper {
    async fn get_key_value_storage(&self) -> Arc<dyn KeyValueStorage + Send + Sync> {
        let tempdir = tempfile::tempdir().unwrap();
        let database = tempdir.path().join("kv.db").to_string_lossy().into_owned();
        self.tempdirs.lock().unwrap().push(tempdir);
        let config = DbSqliteConfig {
            database,
            max_connections: 10,
            foreign_keys: false,
        };
        let kvs = SqliteKeyValueStorage::configured(&config).await.unwrap();
        Arc::new(kvs)
    }

    async fn swept_key_value_storage(
        &self,
    ) -> Option<(Arc<dyn KeyValueStorage + Send + Sync>, ExpirySweep)> {
        let tempdir = tempfile::tempdir().unwrap();
        let database = tempdir.path().join("kv.db").to_string_lossy().into_owned();
        self.tempdirs.lock().unwrap().push(tempdir);
        let config = DbSqliteConfig {
            database,
            max_connections: 10,
            foreign_keys: false,
        };
        let kvs = Arc::new(SqliteKeyValueStorage::configured(&config).await.unwrap());
        let swept = kvs.clone();
        let sweep: ExpirySweep = Box::new(move |now| {
            let swept = swept.clone();
            async move {
                swept
                    .remove_expired_namespaces(now, SWEEP_BATCH)
                    .await
                    .unwrap()
            }
            .boxed()
        });
        Some((kvs, sweep))
    }
}

struct MultiSqliteKeyValueStorageWrapper {
    tempdirs: Arc<Mutex<Vec<TempDir>>>,
}

impl MultiSqliteKeyValueStorageWrapper {
    fn new() -> Self {
        Self {
            tempdirs: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl Debug for MultiSqliteKeyValueStorageWrapper {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("MultiSqliteKeyValueStorageWrapper")
    }
}

#[async_trait]
impl GetKeyValueStorage for MultiSqliteKeyValueStorageWrapper {
    async fn get_key_value_storage(&self) -> Arc<dyn KeyValueStorage + Send + Sync> {
        let tempdir = tempfile::tempdir().unwrap();
        let path = tempdir.path().to_path_buf();
        self.tempdirs.lock().unwrap().push(tempdir);

        let kvs = MultiSqliteKeyValueStorage::new(&path, 10, true);
        Arc::new(kvs)
    }

    async fn swept_key_value_storage(
        &self,
    ) -> Option<(Arc<dyn KeyValueStorage + Send + Sync>, ExpirySweep)> {
        let tempdir = tempfile::tempdir().unwrap();
        let path = tempdir.path().to_path_buf();
        self.tempdirs.lock().unwrap().push(tempdir);
        let kvs = Arc::new(MultiSqliteKeyValueStorage::new(&path, 10, true));
        let swept = kvs.clone();
        let sweep: ExpirySweep = Box::new(move |now| {
            let swept = swept.clone();
            async move {
                swept
                    .remove_expired_namespaces(now, SWEEP_BATCH)
                    .await
                    .unwrap()
            }
            .boxed()
        });
        Some((kvs, sweep))
    }
}

#[test_dep(scope = Shared, tagged_as = "sqlite")]
async fn sqlite_storage(
    _deps: &WorkerExecutorTestDependencies,
) -> Arc<dyn GetKeyValueStorage + Send + Sync> {
    Arc::new(SqliteKeyValueStorageWrapper::new())
}

#[test_dep(scope = Shared, tagged_as = "multi_sqlite")]
async fn multi_sqlite_storage(
    _deps: &WorkerExecutorTestDependencies,
) -> Arc<dyn GetKeyValueStorage + Send + Sync> {
    Arc::new(MultiSqliteKeyValueStorageWrapper::new())
}

struct PostgresKeyValueStorageWrapper {
    postgres: DockerPostgresRdb,
}

impl Debug for PostgresKeyValueStorageWrapper {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("PostgresKeyValueStorageWrapper")
    }
}

#[async_trait]
impl GetKeyValueStorage for PostgresKeyValueStorageWrapper {
    async fn get_key_value_storage(&self) -> Arc<dyn KeyValueStorage + Send + Sync> {
        let postgres = fresh_postgres_database(&self.postgres, "kv").await;
        let config = KeyValueStoragePostgresConfig { postgres };

        let kvs = PostgresKeyValueStorage::configured(&config)
            .await
            .expect("Cannot create postgres key value storage");
        Arc::new(kvs)
    }

    async fn swept_key_value_storage(
        &self,
    ) -> Option<(Arc<dyn KeyValueStorage + Send + Sync>, ExpirySweep)> {
        self.postgres_key_value_storage()
            .await
            .map(|under_test| (under_test.storage, under_test.sweep))
    }

    async fn postgres_key_value_storage(&self) -> Option<PostgresStorageUnderTest> {
        let postgres = fresh_postgres_database(&self.postgres, "kv_swept").await;
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect(
                &self
                    .postgres
                    .public_connection_string_to_db(&postgres.database),
            )
            .await
            .expect("Cannot connect to the postgres test database");
        let config = KeyValueStoragePostgresConfig { postgres };
        let kvs = Arc::new(
            PostgresKeyValueStorage::configured(&config)
                .await
                .expect("Cannot create postgres key value storage"),
        );
        let swept = kvs.clone();
        let sweep: ExpirySweep = Box::new(move |now| {
            let swept = swept.clone();
            async move {
                swept
                    .remove_expired_namespaces(now, SWEEP_BATCH)
                    .await
                    .unwrap()
            }
            .boxed()
        });
        Some(PostgresStorageUnderTest {
            storage: kvs,
            sweep,
            pool,
        })
    }
}

#[test_dep(scope = Shared, tagged_as = "postgres")]
async fn postgres_storage(
    _deps: &WorkerExecutorTestDependencies,
) -> Arc<dyn GetKeyValueStorage + Send + Sync> {
    let unique_network_id = Uuid::new_v4().to_string();
    let postgres = DockerPostgresRdb::new(&unique_network_id, false).await;
    Arc::new(PostgresKeyValueStorageWrapper { postgres })
}

struct NamespaceRoutedKeyValueStorageWrapper {
    redis: Arc<dyn Redis + Send + Sync>,
    postgres: DockerPostgresRdb,
}

impl Debug for NamespaceRoutedKeyValueStorageWrapper {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("NamespaceRoutedKeyValueStorageWrapper")
    }
}

#[async_trait]
impl GetKeyValueStorage for NamespaceRoutedKeyValueStorageWrapper {
    async fn get_key_value_storage(&self) -> Arc<dyn KeyValueStorage + Send + Sync> {
        let redis_storage: Arc<dyn KeyValueStorage + Send + Sync> =
            isolated_redis_kvs(self.redis.public_host(), self.redis.public_port()).await;

        let postgres = fresh_postgres_database(&self.postgres, "kv_routed").await;
        let postgres_config = KeyValueStoragePostgresConfig { postgres };
        let postgres_storage: Arc<dyn KeyValueStorage + Send + Sync> = Arc::new(
            PostgresKeyValueStorage::configured(&postgres_config)
                .await
                .expect("Cannot create postgres key value storage for routed kvs"),
        );

        Arc::new(NamespaceRoutedKeyValueStorage::new(
            redis_storage,
            postgres_storage,
        ))
    }

    fn observes_expiry(&self) -> bool {
        true
    }
}

#[test_dep(scope = Shared, tagged_as = "namespace_routed")]
async fn namespace_routed_storage(
    deps: &WorkerExecutorTestDependencies,
) -> Arc<dyn GetKeyValueStorage + Send + Sync> {
    let redis = deps.redis.clone();
    let redis_monitor = deps.redis_monitor.clone();
    redis.assert_valid();
    redis_monitor.assert_valid();

    let unique_network_id = Uuid::new_v4().to_string();
    let postgres = DockerPostgresRdb::new(&unique_network_id, false).await;

    Arc::new(NamespaceRoutedKeyValueStorageWrapper { redis, postgres })
}

#[derive(Debug)]
struct Namespaces {
    pub ns: KeyValueStorageNamespace,
    pub ns2: KeyValueStorageNamespace,
}

#[test_dep(scope = PerWorker, tagged_as = "ns1")]
fn ns() -> Namespaces {
    Namespaces {
        ns: KeyValueStorageNamespace::Worker {
            owned_agent_id: crate::fresh_owned_agent_id(),
        },
        ns2: KeyValueStorageNamespace::UserDefined {
            environment_id: EnvironmentId(uuid!("296aa41a-ff44-4882-8f34-08b7fe431aa4")),
            bucket: "test-bucket".into(),
        },
    }
}

#[test_dep(scope = PerWorker, tagged_as = "ns2")]
fn ns2() -> Namespaces {
    Namespaces {
        ns: KeyValueStorageNamespace::UserDefined {
            environment_id: EnvironmentId(uuid!("296aa41a-ff44-4882-8f34-08b7fe431aa4")),
            bucket: "test-bucket".into(),
        },
        ns2: KeyValueStorageNamespace::Worker {
            owned_agent_id: crate::fresh_owned_agent_id(),
        },
    }
}

// Exercises the per-agent `AgentStatus` namespace (Redis-hash routed) used by the split agent
// status cache, across every backend.
#[test_dep(scope = PerWorker, tagged_as = "ns3")]
fn ns3() -> Namespaces {
    Namespaces {
        ns: KeyValueStorageNamespace::AgentStatus {
            owned_agent_id: crate::fresh_owned_agent_id(),
            fingerprint: AgentFingerprint(uuid!("00000000-0000-0000-0000-000000000001")),
        },
        ns2: KeyValueStorageNamespace::UserDefined {
            environment_id: EnvironmentId(uuid!("296aa41a-ff44-4882-8f34-08b7fe431aa4")),
            bucket: "test-bucket-2".into(),
        },
    }
}

#[test_dep(scope = PerWorker, tagged_as = "ns4")]
fn ns4() -> Namespaces {
    Namespaces {
        ns: KeyValueStorageNamespace::AgentInvocationResultIndex {
            owned_agent_id: crate::fresh_owned_agent_id(),
            fingerprint: AgentFingerprint(uuid!("00000000-0000-0000-0000-000000000001")),
        },
        ns2: KeyValueStorageNamespace::UserDefined {
            environment_id: EnvironmentId(uuid!("296aa41a-ff44-4882-8f34-08b7fe431aa4")),
            bucket: "test-bucket-3".into(),
        },
    }
}

inherit_test_dep!(WorkerExecutorTestDependencies);

define_matrix_dimension!(kvs: Arc<dyn GetKeyValueStorage + Send + Sync> -> "in_memory", "sqlite", "multi_sqlite", "postgres", "namespace_routed");
define_matrix_dimension!(nss: Namespaces -> "ns1", "ns2", "ns3", "ns4");

#[test]
#[timeout("30s")]
async fn redis_pool_recovers_after_partial_initialization_failure(
    deps: &WorkerExecutorTestDependencies,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let redis_address = (deps.redis.public_host(), deps.redis.public_port());
    let (reject_connection, mut connection_may_fail) = oneshot::channel();
    let _proxy = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut connections = JoinSet::new();
        let mut accepted = 0;
        loop {
            let (mut downstream, _) = listener.accept().await.unwrap();
            accepted += 1;
            if accepted == 2 {
                // Keep one client connected before failing the other client's handshake.
                (&mut connection_may_fail).await.unwrap();
                continue;
            }
            let mut upstream = TcpStream::connect(&redis_address).await.unwrap();
            connections.spawn(async move {
                tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await
            });
        }
    }));

    let fred_pool = FredRedisPool::new(
        Config {
            server: ServerConfig::new_centralized("127.0.0.1", port),
            ..Default::default()
        },
        None,
        None,
        None,
        2,
    )?;
    let pool = RedisPool::new(fred_pool.clone(), format!("{}:", Uuid::new_v4()));
    let first_pool = pool.clone();
    let mut first_get = AbortOnDropHandle::new(tokio::spawn(async move {
        first_pool
            .with(SVC, API)
            .get::<Option<String>, _>("key")
            .await
    }));

    within(GATE_TIMEOUT, "one Redis pool client to connect", async {
        while !fred_pool
            .clients()
            .iter()
            .any(|client| client.is_connected())
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    reject_connection.send(()).unwrap();
    let first_result = within(
        GATE_TIMEOUT,
        "the partial pool initialization to fail",
        &mut first_get,
    )
    .await??;
    assert!(
        first_result.is_err(),
        "the failed handshake must fail initialization"
    );

    within(GATE_TIMEOUT, "the same Redis pool to recover", async {
        let api = pool.with(SVC, API);
        api.set::<(), _, _>("key", "value-after-reconnect", None, None, false)
            .await?;
        let value: Option<String> = api.get("key").await?;
        assert_eq!(value.as_deref(), Some("value-after-reconnect"));
        api.del::<(), _>("key").await
    })
    .await??;
    fred_pool.quit().await?;
    Ok(())
}

#[test]
#[test_r::timeout("30s")]
async fn recovery_index_lost_remove_reply_cannot_overtake_registration() {
    use golem_common::model::{RetryConfig, ShardEpoch, ShardId};
    use golem_worker_executor::services::worker::recovery_index::RecoveryIndex;
    use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
    use golem_worker_executor::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };
    use golem_worker_executor::storage::keyvalue::retrying::RetryingKeyValueStorage;

    let faults = KeyValueStorageFaults::default();
    let storage = Arc::new(RetryingKeyValueStorage::new(
        Arc::new(FaultInjectingKeyValueStorage::new(
            Arc::new(InMemoryKeyValueStorage::new()),
            faults.clone(),
        )),
        RetryConfig {
            max_attempts: 3,
            min_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(1),
            multiplier: 1.0,
            max_jitter_factor: None,
        },
    ));
    let index = RecoveryIndex::new(storage);
    let owner = crate::fresh_owned_agent_id();
    let fingerprint = AgentFingerprint(Uuid::new_v4());
    let shard = ShardId::new(17);
    let epoch = ShardEpoch(3);
    index.claim(shard, epoch).await.unwrap();
    let mut removal = index.lock(&owner, fingerprint, shard, epoch).await;
    removal.register().await.unwrap();
    let mut canceled_waiter = Box::pin(index.lock(&owner, fingerprint, shard, epoch));
    assert!(futures::poll!(canceled_waiter.as_mut()).is_pending());
    drop(canceled_waiter);
    faults.apply_before_failing();
    faults.fail(
        "update_recovery",
        1,
        KeyValueStorageError::Transient("lost remove reply".into()),
    );
    let retry = faults.pause_next("update_recovery");
    let removing = tokio::spawn(async move { removal.remove_if(async { Ok(true) }).await });
    retry.entered().await;
    assert!(index.members(shard, epoch).await.unwrap().is_empty());
    let registration = index.lock(&owner, fingerprint, shard, epoch);
    tokio::pin!(registration);
    assert!(futures::poll!(registration.as_mut()).is_pending());
    retry.release();
    assert!(removing.await.unwrap().unwrap());
    let mut registration = registration.await;
    registration.register().await.unwrap();
    drop(registration);
    assert_eq!(
        index.members(shard, epoch).await.unwrap(),
        vec![(owner.clone(), fingerprint)]
    );
}

#[test]
async fn recovery_index_epoch_fences_preserve_exact_members(
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
) {
    recovery_index_epoch_contract(kvs.get_key_value_storage().await).await;
}

#[test]
#[test_r::timeout("30s")]
async fn recovery_index_scan_rejects_handoff_and_survives_cache_loss() {
    use golem_common::model::{ShardEpoch, ShardId};
    use golem_service_base::error::worker_executor::WorkerExecutorError;
    use golem_worker_executor::services::worker::recovery_index::RecoveryIndex;
    use golem_worker_executor::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };

    let persistent = Arc::new(InMemoryKeyValueStorage::new());
    let faults = KeyValueStorageFaults::default();
    let routed = Arc::new(NamespaceRoutedKeyValueStorage::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        persistent.clone(),
    ));
    let index = RecoveryIndex::new(Arc::new(FaultInjectingKeyValueStorage::new(
        routed,
        faults.clone(),
    )));
    let owner = crate::fresh_owned_agent_id();
    let fingerprint = AgentFingerprint(Uuid::new_v4());
    let shard = ShardId::new(17);
    index.claim(shard, ShardEpoch(0)).await.unwrap();
    let mut guard = index.lock(&owner, fingerprint, shard, ShardEpoch(0)).await;
    guard.register().await.unwrap();
    drop(guard);
    let scan = faults.pause_next("enum_recovery");
    let scanning = {
        let index = index.clone();
        tokio::spawn(async move { index.members(shard, ShardEpoch(0)).await })
    };
    scan.entered().await;
    // A new cache and reconciler retain the same durable membership and owner fence.
    let restarted = RecoveryIndex::new(Arc::new(NamespaceRoutedKeyValueStorage::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        persistent,
    )));
    restarted.claim(shard, ShardEpoch(1)).await.unwrap();
    scan.release();
    assert!(matches!(
        scanning.await.unwrap(),
        Err(WorkerExecutorError::ShardingNotReady)
    ));
    assert_eq!(
        restarted.members(shard, ShardEpoch(1)).await.unwrap(),
        vec![(owner, fingerprint)]
    );
    assert!(restarted.claim(shard, ShardEpoch(0)).await.is_err());
}

#[test]
#[test_r::timeout("30s")]
async fn recovery_index_lost_claim_reply_cannot_lower_a_newer_epoch() {
    use golem_common::model::{RetryConfig, ShardEpoch, ShardId};
    use golem_service_base::error::worker_executor::WorkerExecutorError;
    use golem_worker_executor::services::worker::recovery_index::RecoveryIndex;
    use golem_worker_executor::storage::keyvalue::KeyValueStorageError;
    use golem_worker_executor::storage::keyvalue::fault_injecting::{
        FaultInjectingKeyValueStorage, KeyValueStorageFaults,
    };
    use golem_worker_executor::storage::keyvalue::retrying::RetryingKeyValueStorage;

    for interpose_new_owner in [false, true] {
        let storage = Arc::new(InMemoryKeyValueStorage::new());
        let faults = KeyValueStorageFaults::default();
        let index = RecoveryIndex::new(Arc::new(RetryingKeyValueStorage::new(
            Arc::new(FaultInjectingKeyValueStorage::new(
                storage.clone(),
                faults.clone(),
            )),
            RetryConfig {
                max_attempts: 3,
                min_delay: Duration::from_millis(1),
                max_delay: Duration::from_millis(1),
                multiplier: 1.0,
                max_jitter_factor: None,
            },
        )));
        let shard = ShardId::new(17);
        faults.apply_before_failing();
        // Allow the initial read, then lose the successful claim's reply and hold its retry.
        faults.fail_after(
            "claim_recovery",
            1,
            1,
            KeyValueStorageError::Transient("lost claim reply".into()),
        );
        // The fault selector consumes matching gates in order, including the passing first read.
        let retry = faults.pause_next("claim_recovery");
        let claiming = {
            let index = index.clone();
            tokio::spawn(async move { index.claim(shard, ShardEpoch(0)).await })
        };
        retry.entered().await;
        if interpose_new_owner {
            RecoveryIndex::new(storage.clone())
                .claim(shard, ShardEpoch(1))
                .await
                .unwrap();
        }
        retry.release();
        let result = claiming.await.unwrap();
        if interpose_new_owner {
            assert!(matches!(result, Err(WorkerExecutorError::ShardingNotReady)));
        } else {
            result.unwrap();
        }
        let epoch = ShardEpoch(u64::from(interpose_new_owner));
        assert!(
            RecoveryIndex::new(storage)
                .members(shard, epoch)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
async fn recovery_index_epoch_fences_on_direct_redis(deps: &WorkerExecutorTestDependencies) {
    use golem_service_support::config::RedisConfig;
    use golem_worker_executor::storage::keyvalue::redis::RedisKeyValueStorage;

    let redis_pool = RedisPool::configured(&RedisConfig {
        host: deps.redis.public_host(),
        port: deps.redis.public_port(),
        database: 0,
        tracing: false,
        pool_size: 2,
        retries: Default::default(),
        key_prefix: Uuid::new_v4().to_string(),
        username: None,
        password: None,
        tls: false,
    })
    .await
    .unwrap();
    recovery_index_epoch_contract(Arc::new(RedisKeyValueStorage::new(redis_pool))).await;
}

async fn recovery_index_epoch_contract(kvs: Arc<dyn KeyValueStorage + Send + Sync>) {
    use golem_common::model::{ShardEpoch, ShardId};
    use golem_service_base::error::worker_executor::WorkerExecutorError;
    use golem_worker_executor::services::worker::recovery_index::RecoveryIndex;

    let old = RecoveryIndex::new(kvs.clone());
    // Another executor has a different lock registry, but shares the authoritative storage.
    let new = RecoveryIndex::new(kvs.clone());
    let shard = ShardId::new(17);
    let other_shard = ShardId::new(29);
    let owner = crate::fresh_owned_agent_id();
    let fingerprint = AgentFingerprint(Uuid::new_v4());
    let replacement = AgentFingerprint(Uuid::new_v4());
    let member = (owner.clone(), fingerprint);
    let replacement_member = (owner.clone(), replacement);
    old.claim(shard, ShardEpoch(0)).await.unwrap();
    old.claim(shard, ShardEpoch(0)).await.unwrap();
    let mut guard = old.lock(&owner, fingerprint, shard, ShardEpoch(0)).await;
    guard.register().await.unwrap();
    assert_eq!(
        old.members(shard, ShardEpoch(0)).await.unwrap(),
        vec![member.clone()]
    );

    // A claim preserves the old registration. Both stale mutation directions must now fail.
    new.claim(shard, ShardEpoch(4)).await.unwrap();
    assert_eq!(
        new.members(shard, ShardEpoch(4)).await.unwrap(),
        vec![member.clone()]
    );
    assert!(matches!(
        guard.register().await,
        Err(WorkerExecutorError::ShardingNotReady)
    ));
    assert!(matches!(
        guard.remove_if(async { Ok(true) }).await,
        Err(WorkerExecutorError::ShardingNotReady)
    ));
    assert!(old.claim(shard, ShardEpoch(0)).await.is_err());
    assert!(old.members(shard, ShardEpoch(0)).await.is_err());

    drop(guard);
    let mut current = new.lock(&owner, fingerprint, shard, ShardEpoch(4)).await;
    assert!(!current.remove_if(async { Ok(false) }).await.unwrap());
    assert!(
        current
            .remove_if(async {
                Err(WorkerExecutorError::runtime(
                    "cannot establish committed status",
                ))
            })
            .await
            .is_err()
    );
    assert_eq!(
        new.members(shard, ShardEpoch(4)).await.unwrap(),
        vec![member.clone()]
    );
    drop(current);
    let mut replacement_guard = new.lock(&owner, replacement, shard, ShardEpoch(4)).await;
    replacement_guard.register().await.unwrap();
    drop(replacement_guard);
    let mut current = new.lock(&owner, fingerprint, shard, ShardEpoch(4)).await;
    assert!(current.remove_if(async { Ok(true) }).await.unwrap());
    assert_eq!(
        new.members(shard, ShardEpoch(4)).await.unwrap(),
        vec![replacement_member]
    );
    drop(current);
    let mut replacement_guard = new.lock(&owner, replacement, shard, ShardEpoch(4)).await;
    assert!(
        replacement_guard
            .remove_if(async { Ok(true) })
            .await
            .unwrap()
    );
    assert!(new.members(shard, ShardEpoch(4)).await.unwrap().is_empty());
    // Removing the last member must not erase the epoch and let an old owner register again.
    assert!(old.claim(shard, ShardEpoch(0)).await.is_err());
    new.claim(other_shard, ShardEpoch(0)).await.unwrap();
    assert!(
        new.members(other_shard, ShardEpoch(0))
            .await
            .unwrap()
            .is_empty()
    );

    let (lower, higher) = tokio::join!(
        new.claim(shard, ShardEpoch(5)),
        old.claim(shard, ShardEpoch(6))
    );
    assert!(lower.is_ok() || matches!(lower, Err(WorkerExecutorError::ShardingNotReady)));
    higher.unwrap();
    assert!(new.claim(shard, ShardEpoch(5)).await.is_err());
    assert!(new.members(shard, ShardEpoch(6)).await.unwrap().is_empty());

    // Corrupt or foreign rows must not turn discovery into an incomplete successful scan.
    let ns = KeyValueStorageNamespace::ShardRecovery { shard_id: shard };
    drop(replacement_guard);
    let mut exact = new.lock(&owner, fingerprint, shard, ShardEpoch(6)).await;
    exact.register().await.unwrap();
    drop(exact);
    let valid_member = kvs
        .get_all("test", "copy", "recovery", ns.clone())
        .await
        .unwrap()
        .into_iter()
        .find(|(key, _)| key != "epoch")
        .unwrap()
        .1;
    kvs.set(
        "test",
        "corrupt",
        "recovery",
        ns.clone(),
        "foreign",
        &valid_member,
    )
    .await
    .unwrap();
    assert!(new.members(shard, ShardEpoch(6)).await.is_err());
    kvs.set(
        "test",
        "corrupt",
        "recovery",
        ns.clone(),
        "foreign",
        b"not-a-member",
    )
    .await
    .unwrap();
    assert!(new.members(shard, ShardEpoch(6)).await.is_err());
    kvs.del("test", "corrupt", ns.clone(), "foreign")
        .await
        .unwrap();
    kvs.set("test", "corrupt", "recovery", ns, "epoch", b"not-an-epoch")
        .await
        .unwrap();
    assert!(new.claim(shard, ShardEpoch(7)).await.is_err());
}

#[test]
#[timeout("30s")]
#[tracing::instrument]
async fn get_set_get(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
    #[dimension(nss)] nss: &Namespaces,
) {
    let kvs = kvs.get_key_value_storage().await;
    let ns = nss.ns.clone();

    let key = "key";
    let value = "value".as_bytes();

    let result1 = kvs.get(SVC, API, ENTITY, ns.clone(), key).await.unwrap();
    kvs.set(SVC, API, ENTITY, ns.clone(), key, value)
        .await
        .unwrap();
    let result2 = kvs.get(SVC, API, ENTITY, ns, key).await.unwrap();
    assert_eq!(result1, None);
    assert_eq!(result2, Some(value.into()));
}

#[test]
#[tracing::instrument]
async fn namespaces_are_separate(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
    #[dimension(nss)] nss: &Namespaces,
) {
    let kvs = kvs.get_key_value_storage().await;
    let ns1 = nss.ns.clone();
    let ns2 = nss.ns2.clone();

    let key = "key";
    let value = "value".as_bytes();
    let value2 = "value2".as_bytes();

    let result11 = kvs.get(SVC, API, ENTITY, ns1.clone(), key).await.unwrap();
    kvs.set(SVC, API, ENTITY, ns1.clone(), key, value)
        .await
        .unwrap();
    let result12 = kvs.get(SVC, API, ENTITY, ns2.clone(), key).await.unwrap();
    kvs.set(SVC, API, ENTITY, ns2.clone(), key, value2)
        .await
        .unwrap();
    let result21 = kvs.get(SVC, API, ENTITY, ns1, key).await.unwrap();
    let result22 = kvs.get(SVC, API, ENTITY, ns2, key).await.unwrap();
    assert_eq!(result11, None);
    assert_eq!(result12, None);
    assert_eq!(result21, Some(value.into()));
    assert_eq!(result22, Some(value2.into()));
}

#[test]
#[tracing::instrument]
async fn get_set_get_many(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
    #[dimension(nss)] nss: &Namespaces,
) {
    let kvs = kvs.get_key_value_storage().await;
    let ns = nss.ns.clone();

    let key1 = "key1";
    let key2 = "key2";
    let key3 = "key3";
    let value1 = "value1".as_bytes();
    let value2 = "value2".as_bytes();

    let result1 = kvs
        .get_many(
            SVC,
            API,
            ENTITY,
            ns.clone(),
            [key1.to_string(), key2.to_string(), key3.to_string()].into(),
        )
        .await
        .unwrap();
    kvs.set_many(
        SVC,
        API,
        ENTITY,
        ns.clone(),
        &[(key1, value1), (key2, value2)],
    )
    .await
    .unwrap();
    let result2 = kvs
        .get_many(
            SVC,
            API,
            ENTITY,
            ns.clone(),
            [key1.to_string(), key2.to_string(), key3.to_string()].into(),
        )
        .await
        .unwrap();
    assert_eq!(result1, vec![None, None, None]);
    assert_eq!(
        result2,
        vec![Some(value1.into()), Some(value2.into()), None]
    );
    let repeated = kvs
        .get_many(
            SVC,
            API,
            ENTITY,
            ns,
            [key2, key3, key1, key2, key3, key1]
                .map(str::to_string)
                .into(),
        )
        .await
        .unwrap();
    assert_eq!(
        repeated,
        vec![
            Some(value2.into()),
            None,
            Some(value1.into()),
            Some(value2.into()),
            None,
            Some(value1.into())
        ]
    );
}

#[test]
#[tracing::instrument]
async fn get_all_returns_namespace_snapshot(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
) {
    let kvs = kvs.get_key_value_storage().await;
    let agent_id = crate::fresh_owned_agent_id();
    let other_agent_id = agent_id.clone();
    let ns = KeyValueStorageNamespace::AgentStatus {
        owned_agent_id: agent_id,
        fingerprint: AgentFingerprint(uuid!("00000000-0000-0000-0000-000000000001")),
    };
    let other_ns = KeyValueStorageNamespace::AgentStatus {
        owned_agent_id: other_agent_id,
        fingerprint: AgentFingerprint(uuid!("00000000-0000-0000-0000-000000000002")),
    };

    kvs.set_many(
        SVC,
        API,
        ENTITY,
        ns.clone(),
        &[("field1", b"value1"), ("field2", b"value2")],
    )
    .await
    .unwrap();
    kvs.set(SVC, API, ENTITY, other_ns, "field3", b"value3")
        .await
        .unwrap();

    let mut result = kvs.get_all(SVC, API, ENTITY, ns).await.unwrap();
    result.sort_by(|(left, _), (right, _)| left.cmp(right));

    assert_eq!(
        result,
        vec![
            ("field1".to_string(), Bytes::from_static(b"value1")),
            ("field2".to_string(), Bytes::from_static(b"value2")),
        ]
    );
}

#[test]
#[tracing::instrument]
async fn agent_status_and_its_indexes_are_separate(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
) {
    let kvs = kvs.get_key_value_storage().await;
    let agent_id = crate::fresh_owned_agent_id();
    let status_ns = KeyValueStorageNamespace::AgentStatus {
        owned_agent_id: agent_id.clone(),
        fingerprint: AgentFingerprint(uuid!("00000000-0000-0000-0000-000000000001")),
    };
    let result_index_ns = KeyValueStorageNamespace::AgentInvocationResultIndex {
        owned_agent_id: agent_id.clone(),
        fingerprint: AgentFingerprint(uuid!("00000000-0000-0000-0000-000000000001")),
    };
    let webhook_index_ns = KeyValueStorageNamespace::AgentWebhookAndPromiseIndex {
        owned_agent_id: agent_id.clone(),
        fingerprint: AgentFingerprint(uuid!("00000000-0000-0000-0000-000000000001")),
    };
    let next_result_index_ns = KeyValueStorageNamespace::AgentInvocationResultIndex {
        owned_agent_id: agent_id,
        fingerprint: AgentFingerprint(uuid!("00000000-0000-0000-0000-000000000002")),
    };

    kvs.set(
        SVC,
        API,
        ENTITY,
        status_ns.clone(),
        "same-key",
        b"status-value",
    )
    .await
    .unwrap();
    kvs.set(
        SVC,
        API,
        ENTITY,
        result_index_ns.clone(),
        "same-key",
        b"result-index-value",
    )
    .await
    .unwrap();
    kvs.set(
        SVC,
        API,
        ENTITY,
        webhook_index_ns.clone(),
        "same-key",
        b"webhook-index-value",
    )
    .await
    .unwrap();

    assert_eq!(
        kvs.get(SVC, API, ENTITY, status_ns, "same-key")
            .await
            .unwrap(),
        Some(Bytes::from_static(b"status-value"))
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, result_index_ns, "same-key",)
            .await
            .unwrap(),
        Some(Bytes::from_static(b"result-index-value"))
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, webhook_index_ns, "same-key")
            .await
            .unwrap(),
        Some(Bytes::from_static(b"webhook-index-value"))
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, next_result_index_ns, "same-key",)
            .await
            .unwrap(),
        None,
        "an invocation mapping from fingerprint F1 must be invisible to F2"
    );
}

#[test]
#[tracing::instrument]
async fn set_if_not_exists(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
    #[dimension(nss)] nss: &Namespaces,
) {
    let kvs = kvs.get_key_value_storage().await;
    let ns = nss.ns.clone();

    let key = "key";
    let value1 = "value".as_bytes();
    let value2 = "value2".as_bytes();

    let result1 = kvs
        .set_if_not_exists(SVC, API, ENTITY, ns.clone(), key, value1)
        .await
        .unwrap();
    let result2 = kvs
        .set_if_not_exists(SVC, API, ENTITY, ns.clone(), key, value2)
        .await
        .unwrap();
    let result3 = kvs.get(SVC, API, ENTITY, ns, key).await.unwrap();
    assert!(result1);
    assert!(!result2);
    assert_eq!(result3, Some(value1.into()));
}

fn cas_namespace() -> KeyValueStorageNamespace {
    KeyValueStorageNamespace::AgentDurableStreamSessionIndex {
        owned_agent_id: crate::fresh_owned_agent_id(),
        fingerprint: AgentFingerprint::new(),
    }
}

#[test]
async fn a_stream_index_replacement_is_conditional_and_consumes_the_stage(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
) {
    assert_stream_index_publication(kvs.get_key_value_storage().await).await;
}

#[test]
async fn stream_index_publication_on_direct_redis(deps: &WorkerExecutorTestDependencies) {
    let kvs = isolated_redis_kvs(deps.redis.public_host(), deps.redis.public_port()).await;
    assert_stream_index_publication(kvs).await;
}

async fn assert_stream_index_publication(kvs: Arc<dyn KeyValueStorage + Send + Sync>) {
    let owned_agent_id = crate::fresh_owned_agent_id();
    let fingerprint = AgentFingerprint::new();
    let shared = KeyValueStorageNamespace::AgentDurableStreamSessionIndex {
        owned_agent_id: owned_agent_id.clone(),
        fingerprint,
    };
    let winner = StreamIndexStage {
        owned_agent_id,
        fingerprint,
        generation: Uuid::new_v4(),
    };
    let stale = StreamIndexStage {
        generation: Uuid::new_v4(),
        ..winner.clone()
    };
    for (namespace, marker, key) in [
        (shared.clone(), b"old".as_slice(), "obsolete"),
        (winner.namespace(), b"new", "visible"),
        (stale.namespace(), b"late", "stale"),
    ] {
        assert!(
            kvs.compare_and_mutate_many(
                SVC,
                API,
                ENTITY,
                namespace,
                "coverage",
                None,
                &[("coverage", marker), (key, b"data")],
                &[],
                Duration::from_secs(60),
            )
            .await
            .unwrap()
        );
    }
    let publish = Some(StreamIndexPublication {
        marker: "coverage",
        expected: Some(b"old"),
    });
    kvs.finish_stream_index(&winner, publish).await.unwrap();
    kvs.finish_stream_index(&stale, publish).await.unwrap();
    // A retried publication must not replace the winner with an empty namespace.
    kvs.finish_stream_index(
        &winner,
        Some(StreamIndexPublication {
            marker: "coverage",
            expected: Some(b"new"),
        }),
    )
    .await
    .unwrap();
    for stage in [winner, stale] {
        assert!(
            kvs.keys(SVC, API, stage.namespace())
                .await
                .unwrap()
                .is_empty()
        );
    }
    assert_eq!(
        sorted(kvs.keys(SVC, API, shared.clone()).await.unwrap()),
        vec!["coverage", "visible"]
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, shared, "coverage")
            .await
            .unwrap()
            .as_deref(),
        Some(b"new".as_slice())
    );
}

#[test]
async fn compare_and_set_many_contract(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
) {
    let kvs = kvs.get_key_value_storage().await;
    let ns = cas_namespace();

    assert!(
        kvs.compare_and_set_many(
            SVC,
            API,
            ENTITY,
            ns.clone(),
            "coverage",
            None,
            &[],
            &[("coverage", b"one"), ("row", b"first")]
        )
        .await
        .unwrap()
    );
    assert!(
        !kvs.compare_and_set_many(
            SVC,
            API,
            ENTITY,
            ns.clone(),
            "coverage",
            Some(b"wrong"),
            &["row"],
            &[
                ("coverage", b"bad"),
                ("row", b"bad"),
                ("loser-only", b"bad")
            ]
        )
        .await
        .unwrap()
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, ns.clone(), "row")
            .await
            .unwrap()
            .as_deref(),
        Some(b"first".as_slice())
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, ns.clone(), "loser-only")
            .await
            .unwrap(),
        None
    );
    assert!(
        kvs.compare_and_set_many(
            SVC,
            API,
            ENTITY,
            ns.clone(),
            "coverage",
            Some(b"one"),
            &[],
            &[("coverage", b"two"), ("row", b"second")]
        )
        .await
        .unwrap()
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, ns.clone(), "row")
            .await
            .unwrap()
            .as_deref(),
        Some(b"second".as_slice())
    );
    assert!(
        kvs.compare_and_set_many(
            SVC,
            API,
            ENTITY,
            ns.clone(),
            "absent-guard",
            None,
            &["missing-row"],
            &[("other-row", b"value")],
        )
        .await
        .unwrap()
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, ns.clone(), "absent-guard")
            .await
            .unwrap(),
        None
    );
    assert!(
        kvs.compare_and_set_many(
            SVC,
            API,
            ENTITY,
            ns.clone(),
            "empty-guard",
            None,
            &[],
            &[("empty-guard", b"")],
        )
        .await
        .unwrap()
    );
    assert!(
        !kvs.compare_and_set_many(
            SVC,
            API,
            ENTITY,
            ns.clone(),
            "empty-guard",
            None,
            &["other-row"],
            &[("other-row", b"bad")],
        )
        .await
        .unwrap()
    );
    assert!(
        kvs.compare_and_set_many(
            SVC,
            API,
            ENTITY,
            ns.clone(),
            "empty-guard",
            Some(b""),
            &["empty-guard", "row", "overlap"],
            &[("other-row", b"updated"), ("overlap", b"upserted")],
        )
        .await
        .unwrap()
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, ns.clone(), "empty-guard")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, ns.clone(), "row").await.unwrap(),
        None
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, ns, "overlap")
            .await
            .unwrap()
            .as_deref(),
        Some(b"upserted".as_slice())
    );
}

#[test]
async fn compare_and_mutate_many_contract(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
) {
    let kvs = kvs.get_key_value_storage().await;
    let ns = cas_namespace();
    let expiry = Duration::from_secs(60);

    kvs.set_with_expiry(SVC, API, ENTITY, ns.clone(), "delete-me", b"old", expiry)
        .await
        .unwrap();
    assert!(
        kvs.compare_and_mutate_many(
            SVC,
            API,
            ENTITY,
            ns.clone(),
            "guard",
            None,
            &[("guard", b"one"), ("written", b"value")],
            &["delete-me"],
            expiry,
        )
        .await
        .unwrap()
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, ns.clone(), "delete-me")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, ns.clone(), "written")
            .await
            .unwrap()
            .as_deref(),
        Some(b"value".as_slice())
    );

    assert!(
        !kvs.compare_and_mutate_many(
            SVC,
            API,
            ENTITY,
            ns.clone(),
            "guard",
            Some(b"wrong"),
            &[("written", b"changed"), ("loser", b"value")],
            &["guard"],
            expiry,
        )
        .await
        .unwrap()
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, ns.clone(), "guard")
            .await
            .unwrap()
            .as_deref(),
        Some(b"one".as_slice())
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, ns.clone(), "written")
            .await
            .unwrap()
            .as_deref(),
        Some(b"value".as_slice())
    );
    assert_eq!(kvs.get(SVC, API, ENTITY, ns, "loser").await.unwrap(), None);
}

#[test]
async fn compare_and_delete_flat_key_contract(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
) {
    let kvs = kvs.get_key_value_storage().await;
    let agent_id = crate::fresh_owned_agent_id();
    let namespace = KeyValueStorageNamespace::Worker {
        owned_agent_id: agent_id,
    };
    let key = format!("flat-cas-delete:{}", Uuid::new_v4());
    let expiry = Duration::from_secs(60);

    kvs.set(SVC, API, ENTITY, namespace.clone(), &key, b"first")
        .await
        .unwrap();
    kvs.set(SVC, API, ENTITY, namespace.clone(), &key, b"replacement")
        .await
        .unwrap();
    assert!(
        !kvs.compare_and_mutate_many(
            SVC,
            API,
            ENTITY,
            namespace.clone(),
            &key,
            Some(b"first"),
            &[],
            &[&key],
            expiry,
        )
        .await
        .unwrap()
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, namespace.clone(), &key)
            .await
            .unwrap()
            .as_deref(),
        Some(b"replacement".as_slice())
    );
    assert!(
        kvs.compare_and_mutate_many(
            SVC,
            API,
            ENTITY,
            namespace.clone(),
            &key,
            Some(b"replacement"),
            &[],
            &[&key],
            expiry,
        )
        .await
        .unwrap()
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, namespace, &key).await.unwrap(),
        None
    );
}

#[test]
async fn set_with_expiry_contract(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
) {
    let storage = kvs.get_key_value_storage().await;
    let ns = cas_namespace();
    storage
        .set_with_expiry(
            SVC,
            API,
            ENTITY,
            ns.clone(),
            "expiring",
            b"value",
            SHORT_EXPIRY,
        )
        .await
        .unwrap();
    assert_eq!(
        storage
            .get(SVC, API, ENTITY, ns.clone(), "expiring")
            .await
            .unwrap()
            .as_deref(),
        Some(b"value".as_slice())
    );
    tokio::time::sleep(EXPIRY_ELAPSED).await;
    let after_expiry = storage.get(SVC, API, ENTITY, ns, "expiring").await.unwrap();
    if kvs.observes_expiry() {
        assert_eq!(after_expiry, None, "the value expired after SHORT_EXPIRY");

        let agent_id = crate::fresh_owned_agent_id();
        let fingerprint = AgentFingerprint(uuid!("00000000-0000-0000-0000-000000000001"));
        let physical_hash_key = format!("agent-status:{}:{fingerprint}", agent_id.storage_key());
        storage
            .set(
                SVC,
                API,
                ENTITY,
                KeyValueStorageNamespace::Worker {
                    owned_agent_id: agent_id.clone(),
                },
                &physical_hash_key,
                b"wrong-type",
            )
            .await
            .unwrap();
        assert!(
            storage
                .set_with_expiry(
                    SVC,
                    API,
                    ENTITY,
                    KeyValueStorageNamespace::AgentStatus {
                        owned_agent_id: agent_id,
                        fingerprint,
                    },
                    "field",
                    b"value",
                    Duration::from_secs(60),
                )
                .await
                .is_err(),
            "an expiring write into an agent-status hash fails when its physical key holds a plain value"
        );
    } else {
        assert_eq!(
            after_expiry.as_deref(),
            Some(b"value".as_slice()),
            "a backend that does not observe expiry keeps the value"
        );
    }
}

/// A SQL backend records the expiry of an agent's cache namespace, and its sweep removes the
/// namespace with its rows once it expired. A flat namespace, which all agents share, keeps its
/// keys, and a namespace that a delete emptied keeps no expiry.
#[test]
async fn expired_cache_namespaces_are_swept_with_their_rows(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
) {
    let Some((storage, sweep)) = kvs.swept_key_value_storage().await else {
        return;
    };
    let expiring = cas_namespace();
    let lasting = cas_namespace();
    let flat = KeyValueStorageNamespace::Worker {
        owned_agent_id: crate::fresh_owned_agent_id(),
    };
    for (namespace, fields, expiry) in [
        (&expiring, &["a", "b"][..], Duration::ZERO),
        (&lasting, &["a"][..], Duration::from_secs(3600)),
        (&flat, &["flat-key"][..], Duration::ZERO),
    ] {
        let sets = fields
            .iter()
            .map(|field| (*field, b"value".as_slice()))
            .collect::<Vec<_>>();
        assert!(
            storage
                .compare_and_mutate_many(
                    SVC,
                    API,
                    ENTITY,
                    namespace.clone(),
                    "guard",
                    None,
                    &sets,
                    &[],
                    expiry,
                )
                .await
                .unwrap()
        );
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;

    assert_eq!(
        sweep(now + 1000).await,
        1,
        "only the expired namespace goes"
    );
    let keys = |namespace: &KeyValueStorageNamespace| {
        let storage = storage.clone();
        let namespace = namespace.clone();
        async move { sorted(storage.keys(SVC, API, namespace).await.unwrap()) }
    };
    assert_eq!(keys(&expiring).await, Vec::<String>::new());
    assert_eq!(keys(&lasting).await, vec!["a".to_string()]);
    assert_eq!(
        storage
            .get(SVC, API, ENTITY, flat.clone(), "flat-key")
            .await
            .unwrap()
            .as_deref(),
        Some(b"value".as_slice())
    );

    storage
        .del_many(SVC, API, lasting.clone(), Arc::from(vec!["a".to_string()]))
        .await
        .unwrap();
    assert_eq!(
        sweep(now + 2 * 3600 * 1000).await,
        0,
        "the emptied namespace kept no expiry"
    );

    // An archival removes the status caches with compare-and-mutate calls that only delete.
    let emptied_by_cas = cas_namespace();
    let refused = cas_namespace();
    for (namespace, expected, sets, deletions, applied) in [
        (
            &emptied_by_cas,
            None,
            &[("a", b"value".as_slice())][..],
            &[][..],
            true,
        ),
        (&emptied_by_cas, None, &[][..], &["a"][..], true),
        (
            &refused,
            Some(b"missing".as_slice()),
            &[("a", b"value".as_slice())][..],
            &[][..],
            false,
        ),
    ] {
        assert_eq!(
            storage
                .compare_and_mutate_many(
                    SVC,
                    API,
                    ENTITY,
                    namespace.clone(),
                    "guard",
                    expected,
                    sets,
                    deletions,
                    Duration::from_secs(3600),
                )
                .await
                .unwrap(),
            applied
        );
    }
    assert_eq!(keys(&emptied_by_cas).await, Vec::<String>::new());
    assert_eq!(
        sweep(now + 2 * 3600 * 1000).await,
        0,
        "a namespace emptied by a deletion, or never written, keeps no expiry"
    );
}

/// A compare-and-mutate that the compare refuses writes nothing, so it does not move the expiry
/// of a namespace that holds rows: the namespace still expires at the deadline of its last
/// write.
#[test]
async fn a_refused_compare_and_mutate_keeps_the_expiry_of_its_namespace(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
) {
    let Some((storage, sweep)) = kvs.swept_key_value_storage().await else {
        return;
    };
    let namespace = cas_namespace();
    for (expected, expiry, applied) in [
        (None, Duration::ZERO, true),
        (Some(b"wrong".as_slice()), Duration::from_secs(3600), false),
    ] {
        assert_eq!(
            storage
                .compare_and_mutate_many(
                    SVC,
                    API,
                    ENTITY,
                    namespace.clone(),
                    "guard",
                    expected,
                    &[("guard", b"value".as_slice())],
                    &[],
                    expiry,
                )
                .await
                .unwrap(),
            applied
        );
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;

    assert_eq!(
        sweep(now + 1000).await,
        1,
        "the refused write did not renew the expiry"
    );
    assert_eq!(
        storage.keys(SVC, API, namespace).await.unwrap(),
        Vec::<String>::new()
    );
}

/// A sweep that removes an expired namespace while a compare-and-mutate waits for the lock of
/// its expiry row: the write's absent-key compare matches, because the sweep removed the key too,
/// and the namespace it writes still gets the write's expiry, so a later sweep removes it.
#[test]
async fn a_write_that_waited_for_a_sweep_keeps_the_expiry_of_its_namespace(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
) {
    let Some(PostgresStorageUnderTest {
        storage,
        sweep,
        pool,
    }) = kvs.postgres_key_value_storage().await
    else {
        return;
    };
    let namespace = cas_namespace();
    // Setup: the namespace holds a row and its expiry has passed.
    assert!(
        storage
            .compare_and_mutate_many(
                SVC,
                API,
                ENTITY,
                namespace.clone(),
                "seed",
                None,
                &[("seed", b"value".as_slice())],
                &[],
                Duration::ZERO,
            )
            .await
            .unwrap()
    );

    // Action: the sweep's transaction holds the expiry row while the write starts, and removes
    // the namespace once the write waits for that row.
    let mut sweeping = pool.begin().await.unwrap();
    sqlx::query("SELECT namespace FROM kv_namespace_expiry FOR UPDATE;")
        .execute(&mut *sweeping)
        .await
        .unwrap();
    let write = tokio::spawn({
        let storage = storage.clone();
        let namespace = namespace.clone();
        async move {
            storage
                .compare_and_mutate_many(
                    SVC,
                    API,
                    ENTITY,
                    namespace,
                    "guard",
                    None,
                    &[
                        ("guard", b"value".as_slice()),
                        ("field", b"value".as_slice()),
                    ],
                    &[],
                    Duration::from_secs(3600),
                )
                .await
                .unwrap()
        }
    });
    within(GATE_TIMEOUT, "the write to wait for the expiry row", async {
        while sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock';",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
            == 0
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    sqlx::query(
        "WITH expired AS (DELETE FROM kv_namespace_expiry RETURNING namespace) DELETE FROM kv_storage WHERE namespace IN (SELECT namespace FROM expired);",
    )
    .execute(&mut *sweeping)
    .await
    .unwrap();
    sweeping.commit().await.unwrap();

    // Checks: the write matched and published its rows, and they expire with its deadline.
    assert!(write.await.unwrap(), "the absent-key compare matches");
    assert_eq!(
        sorted(storage.keys(SVC, API, namespace.clone()).await.unwrap()),
        vec!["field".to_string(), "guard".to_string()]
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    assert_eq!(
        sweep(now + 1000).await,
        0,
        "the namespace does not expire before the write's deadline"
    );
    assert_eq!(
        sweep(now + 2 * 3600 * 1000).await,
        1,
        "the namespace that the write published has an expiry"
    );
    assert_eq!(
        storage.keys(SVC, API, namespace).await.unwrap(),
        Vec::<String>::new()
    );
}

#[test]
async fn namespace_routing_rejects_expiry_for_persistent_namespaces(
    _deps: &WorkerExecutorTestDependencies,
) {
    let shared: Arc<dyn KeyValueStorage + Send + Sync> = Arc::new(InMemoryKeyValueStorage::new());
    let kvs = NamespaceRoutedKeyValueStorage::new(shared.clone(), shared.clone());

    let result = kvs
        .set_with_expiry(
            SVC,
            API,
            ENTITY,
            KeyValueStorageNamespace::RunningWorkers,
            "worker",
            b"value",
            Duration::from_secs(60),
        )
        .await;
    assert!(
        result.is_err(),
        "a persistent namespace rejects writes with expiry"
    );
    assert_eq!(
        shared
            .get(
                SVC,
                API,
                ENTITY,
                KeyValueStorageNamespace::RunningWorkers,
                "worker"
            )
            .await
            .unwrap(),
        None,
        "a rejected write stores nothing"
    );
    let result = kvs
        .compare_and_mutate_many(
            SVC,
            API,
            ENTITY,
            KeyValueStorageNamespace::RunningWorkers,
            "guard",
            None,
            &[("worker", b"value")],
            &[],
            Duration::from_secs(60),
        )
        .await;
    assert!(
        result.is_err(),
        "a persistent namespace rejects writes with expiry"
    );
    assert_eq!(
        shared
            .get(
                SVC,
                API,
                ENTITY,
                KeyValueStorageNamespace::RunningWorkers,
                "worker"
            )
            .await
            .unwrap(),
        None,
        "a rejected write stores nothing"
    );
}

#[test]
async fn concurrent_compare_and_set_many_has_one_winner(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
) {
    let kvs = kvs.get_key_value_storage().await;
    let ns = cas_namespace();
    kvs.set_many(
        SVC,
        API,
        ENTITY,
        ns.clone(),
        &[("stale", b"old"), ("winner", b"old")],
    )
    .await
    .unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(16));
    let tasks = (0..16).map(|writer| {
        let kvs = kvs.clone();
        let ns = ns.clone();
        let barrier = barrier.clone();
        tokio::spawn(async move {
            let value = [writer];
            barrier.wait().await;
            kvs.compare_and_set_many(
                SVC,
                API,
                ENTITY,
                ns,
                "coverage",
                None,
                &["stale", "winner"],
                &[("coverage", &value), ("winner", &value)],
            )
            .await
            .unwrap()
        })
    });
    let results = futures::future::join_all(tasks).await;
    assert_eq!(
        results
            .into_iter()
            .map(Result::unwrap)
            .filter(|won| *won)
            .count(),
        1,
        "exactly one concurrent compare-and-set wins"
    );
    assert_eq!(
        kvs.get(SVC, API, ENTITY, ns.clone(), "coverage")
            .await
            .unwrap(),
        kvs.get(SVC, API, ENTITY, ns.clone(), "winner")
            .await
            .unwrap(),
        "the winner wrote both of its rows"
    );
    assert_eq!(kvs.get(SVC, API, ENTITY, ns, "stale").await.unwrap(), None);
}

#[test]
#[tracing::instrument]
async fn del(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
    #[dimension(nss)] nss: &Namespaces,
) {
    let kvs = kvs.get_key_value_storage().await;
    let ns = nss.ns.clone();

    let key = "key";
    let value = "value".as_bytes();

    kvs.del(SVC, API, ns.clone(), key).await.unwrap(); // deleting non-existing key must succeed
    kvs.set(SVC, API, ENTITY, ns.clone(), key, value)
        .await
        .unwrap();
    let result1 = kvs.get(SVC, API, ENTITY, ns.clone(), key).await.unwrap();
    kvs.del(SVC, API, ns.clone(), key).await.unwrap();
    let result2 = kvs.get(SVC, API, ENTITY, ns, key).await.unwrap();

    assert_eq!(result1, Some(value.into()));
    assert_eq!(result2, None);
}

#[test]
#[tracing::instrument]
async fn del_many(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
    #[dimension(nss)] nss: &Namespaces,
) {
    let kvs = kvs.get_key_value_storage().await;
    let ns = nss.ns.clone();

    let key1 = "key";
    let key2 = "key2";
    let value1 = "value1".as_bytes();
    let value2 = "value2".as_bytes();

    kvs.del_many(
        SVC,
        API,
        ns.clone(),
        [key1.to_string(), key2.to_string()].into(),
    )
    .await
    .unwrap(); // deleting non-existing key must succeed
    kvs.set(SVC, API, ENTITY, ns.clone(), key1, value1)
        .await
        .unwrap();
    kvs.set(SVC, API, ENTITY, ns.clone(), key2, value2)
        .await
        .unwrap();
    let result1 = kvs.get(SVC, API, ENTITY, ns.clone(), key1).await.unwrap();
    let result2 = kvs.get(SVC, API, ENTITY, ns.clone(), key2).await.unwrap();
    kvs.del_many(
        SVC,
        API,
        ns.clone(),
        [key1.to_string(), key2.to_string()].into(),
    )
    .await
    .unwrap();
    let result3 = kvs.get(SVC, API, ENTITY, ns.clone(), key1).await.unwrap();
    let result4 = kvs.get(SVC, API, ENTITY, ns.clone(), key2).await.unwrap();

    assert_eq!(result1, Some(value1.into()));
    assert_eq!(result2, Some(value2.into()));
    assert_eq!(result3, None);
    assert_eq!(result4, None);
}

#[test]
#[tracing::instrument]
async fn exists_set_exists(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
    #[dimension(nss)] nss: &Namespaces,
) {
    let kvs = kvs.get_key_value_storage().await;
    let ns = nss.ns.clone();

    let key = "key";
    let value = "value".as_bytes();

    let result1 = kvs.exists(SVC, API, ns.clone(), key).await.unwrap();
    kvs.set(SVC, API, ENTITY, ns.clone(), key, value)
        .await
        .unwrap();
    let result2 = kvs.exists(SVC, API, ns, key).await.unwrap();
    assert!(!result1);
    assert!(result2);
}

#[test]
#[tracing::instrument]
async fn exists_is_per_namespace(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
    #[dimension(nss)] nss: &Namespaces,
) {
    let kvs = kvs.get_key_value_storage().await;
    let ns = nss.ns.clone();
    let ns2 = nss.ns2.clone();

    let key = "key";
    let value = "value".as_bytes();

    let result1 = kvs.exists(SVC, API, ns.clone(), key).await.unwrap();
    kvs.set(SVC, API, ENTITY, ns.clone(), key, value)
        .await
        .unwrap();
    let result2 = kvs.exists(SVC, API, ns, key).await.unwrap();
    let result3 = kvs.exists(SVC, API, ns2, key).await.unwrap();
    assert!(!result1);
    assert!(result2);
    assert!(!result3);
}

#[test]
#[tracing::instrument]
async fn keys(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
    #[dimension(nss)] nss: &Namespaces,
) {
    let kvs = kvs.get_key_value_storage().await;
    let ns = nss.ns2.clone();

    let key1 = "key1";
    let key2 = "key2";

    let keys1 = kvs.keys(SVC, API, ns.clone()).await.unwrap();
    kvs.set(SVC, API, ENTITY, ns.clone(), key1, "value1".as_bytes())
        .await
        .unwrap();
    kvs.set(SVC, API, ENTITY, ns.clone(), key2, "value2".as_bytes())
        .await
        .unwrap();
    let keys2 = kvs.keys(SVC, API, ns.clone()).await.unwrap();
    kvs.del(SVC, API, ns.clone(), key1).await.unwrap();
    let keys3 = kvs.keys(SVC, API, ns).await.unwrap();

    tracing::debug!("keys2: {keys2:?}");

    assert_eq!(keys1, Vec::<String>::new());
    assert_eq!(
        sorted(keys2),
        vec![key1.to_string(), key2.to_string()],
        "both keys are listed after they are set"
    );
    assert_eq!(keys3, vec![key2.to_string()]);
}

#[test]
#[tracing::instrument]
async fn sets(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
    #[dimension(nss)] nss: &Namespaces,
) {
    let kvs = kvs.get_key_value_storage().await;
    let ns = nss.ns.clone();

    let set1 = "set1";
    let set2 = "set2";

    let value1 = "value1".as_bytes();
    let value2 = "value2".as_bytes();
    let value3 = "value3".as_bytes();

    let s11 = kvs
        .members_of_set(SVC, API, ENTITY, ns.clone(), set1)
        .await
        .unwrap();
    let s21 = kvs
        .members_of_set(SVC, API, ENTITY, ns.clone(), set2)
        .await
        .unwrap();

    kvs.add_to_set(SVC, API, ENTITY, ns.clone(), set1, value1)
        .await
        .unwrap();
    kvs.add_to_set(SVC, API, ENTITY, ns.clone(), set1, value2)
        .await
        .unwrap();
    kvs.add_to_set(SVC, API, ENTITY, ns.clone(), set1, value2)
        .await
        .unwrap();

    kvs.add_to_set(SVC, API, ENTITY, ns.clone(), set2, value3)
        .await
        .unwrap();
    kvs.add_to_set(SVC, API, ENTITY, ns.clone(), set2, value3)
        .await
        .unwrap();
    kvs.add_to_set(SVC, API, ENTITY, ns.clone(), set2, value2)
        .await
        .unwrap();

    let s12 = kvs
        .members_of_set(SVC, API, ENTITY, ns.clone(), set1)
        .await
        .unwrap();
    let s22 = kvs
        .members_of_set(SVC, API, ENTITY, ns.clone(), set2)
        .await
        .unwrap();

    kvs.remove_from_set(SVC, API, ENTITY, ns.clone(), set1, value2)
        .await
        .unwrap();
    kvs.remove_from_set(SVC, API, ENTITY, ns.clone(), set2, value2)
        .await
        .unwrap();

    let s13 = kvs
        .members_of_set(SVC, API, ENTITY, ns.clone(), set1)
        .await
        .unwrap();
    let s23 = kvs
        .members_of_set(SVC, API, ENTITY, ns.clone(), set2)
        .await
        .unwrap();

    kvs.remove_from_set(SVC, API, ENTITY, ns.clone(), set1, value2)
        .await
        .unwrap(); // can remove non-existing value
    kvs.remove_from_set(SVC, API, ENTITY, ns.clone(), set2, value2)
        .await
        .unwrap(); // can remove non-existing value

    let s14 = kvs
        .members_of_set(SVC, API, ENTITY, ns.clone(), set1)
        .await
        .unwrap();
    let s24 = kvs
        .members_of_set(SVC, API, ENTITY, ns.clone(), set2)
        .await
        .unwrap();

    assert_eq!(s11, Vec::<Vec<u8>>::new());
    assert_eq!(s21, Vec::<Vec<u8>>::new());

    let members = |values: &[&[u8]]| -> Vec<Bytes> {
        values
            .iter()
            .map(|value| Bytes::copy_from_slice(value))
            .collect()
    };
    assert_eq!(
        sorted(s12),
        members(&[value1, value2]),
        "a repeated add stores the member once"
    );
    assert_eq!(sorted(s22), members(&[value2, value3]));

    assert_eq!(s13, members(&[value1]));
    assert_eq!(s23, members(&[value3]));

    assert_eq!(
        s14,
        members(&[value1]),
        "removing an absent member changes nothing"
    );
    assert_eq!(s24, members(&[value3]));
}

#[test]
#[tracing::instrument]
async fn sorted_sets(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
    #[dimension(nss)] nss: &Namespaces,
) {
    let kvs = kvs.get_key_value_storage().await;
    let ns = nss.ns.clone();

    let set1 = "set1";
    let set2 = "set2";

    let value1 = "value1".as_bytes();
    let value2 = "value2".as_bytes();
    let value3 = "value3".as_bytes();
    let value4 = "value4".as_bytes();

    let s11 = kvs
        .get_sorted_set(SVC, API, ENTITY, ns.clone(), set1)
        .await
        .unwrap();
    let s21 = kvs
        .get_sorted_set(SVC, API, ENTITY, ns.clone(), set2)
        .await
        .unwrap();

    kvs.add_to_sorted_set(SVC, API, ENTITY, ns.clone(), set1, 4.0, value4)
        .await
        .unwrap();
    kvs.add_to_sorted_set(SVC, API, ENTITY, ns.clone(), set1, 1.0, value1)
        .await
        .unwrap();
    kvs.add_to_sorted_set(SVC, API, ENTITY, ns.clone(), set1, 2.0, value2)
        .await
        .unwrap();
    kvs.add_to_sorted_set(SVC, API, ENTITY, ns.clone(), set1, 2.0, value2)
        .await
        .unwrap();

    kvs.add_to_sorted_set(SVC, API, ENTITY, ns.clone(), set2, 4.0, value4)
        .await
        .unwrap();
    kvs.add_to_sorted_set(SVC, API, ENTITY, ns.clone(), set2, 3.0, value3)
        .await
        .unwrap();
    kvs.add_to_sorted_set(SVC, API, ENTITY, ns.clone(), set2, 3.0, value3)
        .await
        .unwrap();
    kvs.add_to_sorted_set(SVC, API, ENTITY, ns.clone(), set2, 2.0, value2)
        .await
        .unwrap();

    let s12 = kvs
        .get_sorted_set(SVC, API, ENTITY, ns.clone(), set1)
        .await
        .unwrap();
    let s22 = kvs
        .get_sorted_set(SVC, API, ENTITY, ns.clone(), set2)
        .await
        .unwrap();

    kvs.remove_from_sorted_set(SVC, API, ENTITY, ns.clone(), set1, value2)
        .await
        .unwrap();
    kvs.remove_from_sorted_set(SVC, API, ENTITY, ns.clone(), set2, value2)
        .await
        .unwrap();

    let s13 = kvs
        .get_sorted_set(SVC, API, ENTITY, ns.clone(), set1)
        .await
        .unwrap();
    let s23 = kvs
        .get_sorted_set(SVC, API, ENTITY, ns.clone(), set2)
        .await
        .unwrap();

    kvs.remove_from_sorted_set(SVC, API, ENTITY, ns.clone(), set1, value2)
        .await
        .unwrap(); // can remove non-existing value
    kvs.remove_from_sorted_set(SVC, API, ENTITY, ns.clone(), set2, value2)
        .await
        .unwrap(); // can remove non-existing value

    let s14 = kvs
        .get_sorted_set(SVC, API, ENTITY, ns.clone(), set1)
        .await
        .unwrap();
    let s24 = kvs
        .get_sorted_set(SVC, API, ENTITY, ns.clone(), set2)
        .await
        .unwrap();

    assert_eq!(s11, Vec::<(f64, Bytes)>::new());
    assert_eq!(s21, Vec::<(f64, Bytes)>::new());

    assert_eq!(
        s12,
        vec![
            (1.0, value1.into()),
            (2.0, value2.into()),
            (4.0, value4.into())
        ]
    );
    assert_eq!(
        s22,
        vec![
            (2.0, value2.into()),
            (3.0, value3.into()),
            (4.0, value4.into())
        ]
    );

    assert_eq!(s13, vec![(1.0, value1.into()), (4.0, value4.into())]);
    assert_eq!(s23, vec![(3.0, value3.into()), (4.0, value4.into())]);

    assert_eq!(s14, vec![(1.0, value1.into()), (4.0, value4.into())]);
    assert_eq!(s24, vec![(3.0, value3.into()), (4.0, value4.into())]);
}

#[test]
#[tracing::instrument]
async fn add_to_sorted_set_updates_score(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
    #[dimension(nss)] nss: &Namespaces,
) {
    let kvs = kvs.get_key_value_storage().await;
    let ns = nss.ns.clone();

    let set1 = "set1";

    let value1 = "value1".as_bytes();
    let value2 = "value2".as_bytes();

    kvs.add_to_sorted_set(SVC, API, ENTITY, ns.clone(), set1, 1.0, value1)
        .await
        .unwrap();
    kvs.add_to_sorted_set(SVC, API, ENTITY, ns.clone(), set1, 2.0, value2)
        .await
        .unwrap();
    kvs.add_to_sorted_set(SVC, API, ENTITY, ns.clone(), set1, 3.0, value2)
        .await
        .unwrap();

    let result = kvs
        .get_sorted_set(SVC, API, ENTITY, ns.clone(), set1)
        .await
        .unwrap();

    assert_eq!(result, vec![(1.0, value1.into()), (3.0, value2.into())]);
}

#[test]
#[tracing::instrument]
async fn query_sorted_set(
    _deps: &WorkerExecutorTestDependencies,
    #[dimension(kvs)] kvs: &Arc<dyn GetKeyValueStorage + Send + Sync>,
    #[dimension(nss)] nss: &Namespaces,
) {
    let kvs = kvs.get_key_value_storage().await;
    let ns = nss.ns.clone();

    let set1 = "set1";
    let set2 = "set2";

    let value1 = "value1".as_bytes();
    let value2 = "value2".as_bytes();
    let value3 = "value3".as_bytes();
    let value4 = "value4".as_bytes();

    let result1 = kvs
        .query_sorted_set(SVC, API, ENTITY, ns.clone(), set1, 0.0, 4.0)
        .await
        .unwrap();

    kvs.add_to_sorted_set(SVC, API, ENTITY, ns.clone(), set1, 1.0, value1)
        .await
        .unwrap();
    kvs.add_to_sorted_set(SVC, API, ENTITY, ns.clone(), set1, 2.0, value2)
        .await
        .unwrap();
    kvs.add_to_sorted_set(SVC, API, ENTITY, ns.clone(), set1, 3.0, value3)
        .await
        .unwrap();
    kvs.add_to_sorted_set(SVC, API, ENTITY, ns.clone(), set2, 4.0, value4)
        .await
        .unwrap();

    let result2 = kvs
        .query_sorted_set(SVC, API, ENTITY, ns.clone(), set1, 0.0, 4.0)
        .await
        .unwrap();
    let result3 = kvs
        .query_sorted_set(SVC, API, ENTITY, ns.clone(), set1, 1.0, 3.0)
        .await
        .unwrap();
    let result4 = kvs
        .query_sorted_set(SVC, API, ENTITY, ns.clone(), set1, 1.5, 3.2)
        .await
        .unwrap();
    let result5 = kvs
        .query_sorted_set(SVC, API, ENTITY, ns.clone(), set2, 4.0, 4.0)
        .await
        .unwrap();

    assert_eq!(result1, Vec::<(f64, Bytes)>::new());
    assert_eq!(
        result2,
        vec![
            (1.0, value1.into()),
            (2.0, value2.into()),
            (3.0, value3.into())
        ]
    );
    assert_eq!(
        result3,
        vec![
            (1.0, value1.into()),
            (2.0, value2.into()),
            (3.0, value3.into())
        ]
    );
    assert_eq!(result4, vec![(2.0, value2.into()), (3.0, value3.into())]);
    assert_eq!(result5, vec![(4.0, value4.into())]);
}

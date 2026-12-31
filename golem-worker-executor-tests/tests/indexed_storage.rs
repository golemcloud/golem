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

use crate::persistent_storage::fresh_postgres_database;
use async_trait::async_trait;
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::{StreamExt, TryStreamExt};
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::{AgentMode, OwnerKind};
use golem_common::model::component::ComponentId;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::{CreateRequest, CreateRequestKind, OplogEntry, OplogIndex};
use golem_common::model::{
    AgentFingerprint, AgentMetadata, AgentStatusRecord, OwnedAgentId, RetryConfig, ShardEpoch,
    Timestamp,
};
use golem_common::serialization::{DecodeError, serialize};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
use golem_service_support::config::DbSqliteConfig;
use golem_test_framework::components::rdb::docker_postgres::DockerPostgresRdb;
use golem_test_framework::dsl::within;
use golem_worker_executor::services::golem_config::IndexedStoragePostgresConfig;
use golem_worker_executor::services::oplog::{
    CommitLevel, OplogService, PrimaryOplogService, TEST_READ,
};
use golem_worker_executor::storage::indexed::memory::InMemoryIndexedStorage;
use golem_worker_executor::storage::indexed::multi_sqlite::MultiSqliteIndexedStorage;
use golem_worker_executor::storage::indexed::postgres::PostgresIndexedStorage;
use golem_worker_executor::storage::indexed::sqlite::SqliteIndexedStorage;
use golem_worker_executor::storage::indexed::{
    IndexedStorage, IndexedStorageError, IndexedStorageLabelledApi, IndexedStorageMetaNamespace,
    IndexedStorageNamespace, ScanResume,
};
use golem_worker_executor_test_utils::{WorkerExecutorTestDependencies, callers};
use pretty_assertions::assert_eq;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use std::fmt::{Debug, Formatter};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use test_r::{define_matrix_dimension, inherit_test_dep, test, test_dep};
use uuid::Uuid;

/// The epoch the owner of a key records, and the higher epoch of an executor that takes it over.
const OWNER_EPOCH: ShardEpoch = ShardEpoch(7);
const TAKEOVER_EPOCH: ShardEpoch = ShardEpoch(8);

/// How long a test waits for an append to block on the epoch row lock, and how often it looks.
const LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(10);

type OpenIndexedStorage =
    Box<dyn Fn() -> BoxFuture<'static, Arc<dyn IndexedStorage + Send + Sync>> + Send + Sync>;

#[async_trait]
trait GetIndexedStorage: Debug {
    async fn get_indexed_storage(&self) -> Arc<dyn IndexedStorage + Send + Sync> {
        let open = self.opener().await;
        open().await
    }

    /// Opens clients onto one store. Persistent backends create independent clients;
    /// the in-memory backend retains and returns the same store.
    async fn opener(&self) -> OpenIndexedStorage;

    /// Two handles onto the SAME store, as two executors racing over one key have.
    async fn get_two_writers(
        &self,
    ) -> (
        Arc<dyn IndexedStorage + Send + Sync>,
        Arc<dyn IndexedStorage + Send + Sync>,
    ) {
        let open = self.opener().await;
        (open().await, open().await)
    }
}

struct InMemoryIndexedStorageWrapper;

impl Debug for InMemoryIndexedStorageWrapper {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "InMemoryIndexedStorageWrapper")
    }
}

#[async_trait]
impl GetIndexedStorage for InMemoryIndexedStorageWrapper {
    async fn opener(&self) -> OpenIndexedStorage {
        let store: Arc<dyn IndexedStorage + Send + Sync> = Arc::new(InMemoryIndexedStorage::new());
        Box::new(move || {
            let store = store.clone();
            Box::pin(async move { store })
        })
    }
}

#[test_dep(scope = Shared, tagged_as = "in_memory")]
async fn in_memory_storage(
    _deps: &WorkerExecutorTestDependencies,
) -> Arc<dyn GetIndexedStorage + Send + Sync> {
    Arc::new(InMemoryIndexedStorageWrapper)
}

struct SqliteIndexedStorageWrapper {
    tempdirs: Arc<Mutex<Vec<TempDir>>>,
}

impl SqliteIndexedStorageWrapper {
    fn new() -> Self {
        Self {
            tempdirs: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl Debug for SqliteIndexedStorageWrapper {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "SqliteIndexedStorageWrapper")
    }
}

#[async_trait]
impl GetIndexedStorage for SqliteIndexedStorageWrapper {
    async fn opener(&self) -> OpenIndexedStorage {
        let tempdir = tempfile::tempdir().unwrap();
        let database = tempdir
            .path()
            .join("indexed.db")
            .to_string_lossy()
            .into_owned();
        self.tempdirs.lock().unwrap().push(tempdir);
        let config = DbSqliteConfig {
            database,
            max_connections: 10,
            foreign_keys: false,
        };
        Box::new(move || {
            let config = config.clone();
            Box::pin(async move {
                Arc::new(SqliteIndexedStorage::configured(&config).await.unwrap())
                    as Arc<dyn IndexedStorage + Send + Sync>
            })
        })
    }
}

#[test_dep(scope = Shared, tagged_as = "sqlite")]
async fn sqlite_storage(
    _deps: &WorkerExecutorTestDependencies,
) -> Arc<dyn GetIndexedStorage + Send + Sync> {
    Arc::new(SqliteIndexedStorageWrapper::new())
}

struct MultiSqliteIndexedStorageWrapper {
    tempdirs: Arc<Mutex<Vec<TempDir>>>,
}

impl MultiSqliteIndexedStorageWrapper {
    fn new() -> Self {
        Self {
            tempdirs: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl Debug for MultiSqliteIndexedStorageWrapper {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("MultiSqliteIndexedStorageWrapper")
    }
}

#[async_trait]
impl GetIndexedStorage for MultiSqliteIndexedStorageWrapper {
    async fn opener(&self) -> OpenIndexedStorage {
        let tempdir = tempfile::tempdir().unwrap();
        let path = tempdir.path().to_path_buf();
        self.tempdirs.lock().unwrap().push(tempdir);
        Box::new(move || {
            let path = path.clone();
            Box::pin(async move {
                Arc::new(MultiSqliteIndexedStorage::new(&path, 10, true))
                    as Arc<dyn IndexedStorage + Send + Sync>
            })
        })
    }
}

#[test_dep(scope = Shared, tagged_as = "multi_sqlite")]
async fn multi_sqlite_storage(
    _deps: &WorkerExecutorTestDependencies,
) -> Arc<dyn GetIndexedStorage + Send + Sync> {
    Arc::new(MultiSqliteIndexedStorageWrapper::new())
}

struct PostgresIndexedStorageWrapper {
    postgres: DockerPostgresRdb,
}

impl Debug for PostgresIndexedStorageWrapper {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("PostgresIndexedStorageWrapper")
    }
}

impl PostgresIndexedStorageWrapper {
    /// A fresh database, and the config that reaches it. Separated from `get_indexed_storage` so a
    /// second storage can be opened onto the same database.
    async fn fresh_database(&self) -> IndexedStoragePostgresConfig {
        IndexedStoragePostgresConfig {
            postgres: fresh_postgres_database(&self.postgres, "idx").await,
            drop_prefix_delete_batch_size: 1024,
            max_concurrent_ops: None,
        }
    }
}

#[async_trait]
impl GetIndexedStorage for PostgresIndexedStorageWrapper {
    async fn opener(&self) -> OpenIndexedStorage {
        let config = self.fresh_database().await;
        Box::new(move || {
            let config = config.clone();
            Box::pin(async move {
                Arc::new(
                    PostgresIndexedStorage::configured(&config)
                        .await
                        .expect("Cannot create postgres indexed storage"),
                ) as Arc<dyn IndexedStorage + Send + Sync>
            })
        })
    }
}

#[test_dep(scope = Shared, tagged_as = "postgres")]
async fn postgres_storage(
    _deps: &WorkerExecutorTestDependencies,
) -> Arc<dyn GetIndexedStorage + Send + Sync> {
    let unique_network_id = Uuid::new_v4().to_string();
    let postgres = DockerPostgresRdb::new(&unique_network_id, false).await;
    Arc::new(PostgresIndexedStorageWrapper { postgres })
}

/// A compressed level no other test writes to, so a walk over it sees a fixed set of keys.
const SCAN_STABLE_LEVEL: usize = 97;

const KEY1: &str = "12345678-0000-0000-0000-000000000000/00000001-0000-8000-8000-000000000001";
const KEY2: &str = "12345678-0000-0000-0000-000000000000/00000002-0000-8000-8000-000000000002";
const KEY3: &str = "12345678-0000-0000-0000-000000000000/00000001-0000-8000-8000-000000000003";
const KEY_PREFIX: &str = "12345678-0000-0000-0000-000000000000/00000001-";

#[derive(Debug, Clone)]
struct IndexedStorageNamespaces {
    ns: IndexedStorageNamespace,
    ns_other: IndexedStorageNamespace,
    meta: IndexedStorageMetaNamespace,
}

#[test_dep(scope = PerWorker, tagged_as = "ns1")]
fn ns() -> IndexedStorageNamespaces {
    IndexedStorageNamespaces {
        ns: IndexedStorageNamespace::OpLog {
            owned_agent_id: crate::fresh_owned_agent_id(),
            agent_mode: AgentMode::Durable,
        },
        ns_other: IndexedStorageNamespace::OpLog {
            owned_agent_id: crate::fresh_owned_agent_id(),
            agent_mode: AgentMode::Durable,
        },
        meta: IndexedStorageMetaNamespace::Oplog {
            agent_mode: AgentMode::Durable,
        },
    }
}

#[test_dep(scope = PerWorker, tagged_as = "ns2")]
fn ns2() -> IndexedStorageNamespaces {
    IndexedStorageNamespaces {
        ns: IndexedStorageNamespace::CompressedOpLog {
            owned_agent_id: crate::fresh_owned_agent_id(),
            agent_mode: AgentMode::Durable,
            level: 1,
        },
        ns_other: IndexedStorageNamespace::CompressedOpLog {
            owned_agent_id: crate::fresh_owned_agent_id(),
            agent_mode: AgentMode::Durable,
            level: 1,
        },
        meta: IndexedStorageMetaNamespace::CompressedOplog {
            agent_mode: AgentMode::Durable,
            level: 1,
        },
    }
}

inherit_test_dep!(WorkerExecutorTestDependencies);

define_matrix_dimension!(is: Arc<dyn GetIndexedStorage + Send + Sync> -> "in_memory", "sqlite", "multi_sqlite", "postgres");
define_matrix_dimension!(sql_is: Arc<dyn GetIndexedStorage + Send + Sync> -> "sqlite", "postgres");
define_matrix_dimension!(persistent_is: Arc<dyn GetIndexedStorage + Send + Sync> -> "sqlite", "multi_sqlite", "postgres");

fn test_agent_metadata() -> AgentMetadata {
    let component_id = ComponentId::new();
    AgentMetadata {
        component_id: Some(component_id),
        agent_type_name: None,
        canonical_key: None,
        agent_id: crate::fresh_owned_agent_id().agent_id,
        owner_kind: OwnerKind::ComponentAgent,
        env: vec![],
        environment_id: EnvironmentId::new(),
        created_by: AccountId::new(),
        created_by_email: AccountEmail::new("test@golem"),
        config: vec![],
        created_at: Timestamp::now_utc(),
        parent: None,
        last_known_status: AgentStatusRecord::default(),
        constructor_parameters: None,
        fingerprint: AgentFingerprint::new(),
        agent_mode: AgentMode::Durable,
        standalone_tool: None,
        create_request: CreateRequest::new(
            CreateRequestKind::GetOrCreate,
            None,
            callers::anonymous(),
            &InvocationContextStack::fresh_rounded(),
        ),
    }
}

async fn primary_oplog_service(
    storage: Arc<dyn IndexedStorage + Send + Sync>,
) -> PrimaryOplogService {
    PrimaryOplogService::new(
        storage,
        Arc::new(InMemoryBlobStorage::new()),
        100,
        100,
        1024,
        32,
        RetryConfig::default(),
    )
    .await
}

/// A pool of `max_connections` connections to the database of `config`, for SQL the storage API
/// does not offer.
async fn admin_pool(
    config: &IndexedStoragePostgresConfig,
    max_connections: u32,
) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(max_connections)
        .connect_with(config.postgres.connect_options())
        .await
}

/// Appends `value` at `id` of `key`, as `IndexedStorage::append` with fixed labels.
async fn put(
    is: &(dyn IndexedStorage + Send + Sync),
    namespace: IndexedStorageNamespace,
    key: &str,
    id: u64,
    value: Vec<u8>,
    epoch: Option<ShardEpoch>,
) -> Result<(), IndexedStorageError> {
    is.append("svc", "api", "entity", namespace, key, id, value, epoch)
        .await
}

/// Every key of `namespace` with `prefix`, read in pages of `count`.
async fn scan_all(
    is: &(dyn IndexedStorage + Send + Sync),
    namespace: IndexedStorageMetaNamespace,
    prefix: Option<&str>,
    count: u64,
) -> Vec<String> {
    let mut keys = Vec::new();
    let mut resume = None;
    loop {
        let (next, chunk) = is
            .with("svc", "api")
            .scan_stable(namespace.clone(), prefix, resume, count)
            .await
            .unwrap();
        keys.extend(chunk);
        match next {
            Some(next) => resume = Some(next),
            None => return keys,
        }
    }
}

async fn read_records(
    storage: &dyn IndexedStorage,
    namespace: &IndexedStorageNamespace,
    key: &str,
) -> Vec<(u64, Vec<u8>)> {
    storage
        .read("test", "reopen", "entry", namespace.clone(), key, 1, 10)
        .await
        .unwrap()
}

async fn append_record(
    storage: &dyn IndexedStorage,
    namespace: &IndexedStorageNamespace,
    key: &str,
    id: u64,
    value: &[u8],
    epoch: Option<ShardEpoch>,
) -> Result<(), IndexedStorageError> {
    storage
        .append(
            "test",
            "append",
            "entry",
            namespace.clone(),
            key,
            id,
            value.to_vec(),
            epoch,
        )
        .await
}

async fn publish_staged_records(
    storage: &dyn IndexedStorage,
    staged: &IndexedStorageNamespace,
    source_key: &str,
    visible: &IndexedStorageNamespace,
    target_key: &str,
    last_id: u64,
) -> bool {
    storage
        .with("test", "publish")
        .move_if_absent(
            staged.clone(),
            source_key,
            visible.clone(),
            target_key,
            last_id,
        )
        .await
        .unwrap()
}

#[test]
#[test_r::timeout("120s")]
async fn committed_oplog_records_survive_cold_reopen(
    #[dimension(persistent_is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
) {
    let open = is.opener().await;
    let metadata = test_agent_metadata();
    let owned = metadata.owned_agent_id();
    let stage_id = Uuid::new_v4();
    let target_key = owned.storage_key();
    let key = format!("{target_key}#{stage_id}");
    let staged = IndexedStorageNamespace::StagedOpLog {
        owned_agent_id: owned.clone(),
        agent_mode: AgentMode::Durable,
    };
    let visible = IndexedStorageNamespace::OpLog {
        owned_agent_id: owned.clone(),
        agent_mode: AgentMode::Durable,
    };
    let first = OplogEntry::suspend().rounded();
    let second = OplogEntry::restart().rounded();
    {
        let service = primary_oplog_service(open().await).await;
        let writer = service
            .create_staged(&owned, AgentMode::Durable, stage_id, metadata)
            .await
            .unwrap();
        writer.add(first.clone()).await.unwrap();
        writer.add(second.clone()).await.unwrap();
        assert_eq!(writer.commit(CommitLevel::Always).await.unwrap().len(), 2);
        let uncommitted = writer.add(OplogEntry::suspend().rounded()).await.unwrap();
        assert_eq!(uncommitted, OplogIndex::from_u64(3));
        let closed = writer.closed();
        drop(writer);
        closed.await.unwrap();
    }

    let storage = open().await;
    let expected = vec![
        (1, serialize(&first).unwrap()),
        (2, serialize(&second).unwrap()),
    ];
    assert_eq!(
        read_records(storage.as_ref(), &staged, &key).await,
        expected
    );
    assert!(
        !storage
            .exists("test", "hidden", visible.clone(), &target_key)
            .await
            .unwrap()
    );

    // Independent clients race to publish different complete stages into the same target.
    let competitor = open().await;
    let competitor_key = format!("{target_key}#{}", Uuid::new_v4());
    append_record(
        competitor.as_ref(),
        &staged,
        &competitor_key,
        1,
        b"other",
        None,
    )
    .await
    .unwrap();
    let (published, other) = tokio::join!(
        publish_staged_records(storage.as_ref(), &staged, &key, &visible, &target_key, 2),
        publish_staged_records(
            competitor.as_ref(),
            &staged,
            &competitor_key,
            &visible,
            &target_key,
            1
        ),
    );
    assert_ne!(published, other, "exactly one publication must win");
    let expected = if published {
        expected
    } else {
        vec![(1, b"other".to_vec())]
    };
    let (loser, tip) = if published {
        (competitor_key.as_str(), 1)
    } else {
        (key.as_str(), 2)
    };
    assert!(
        !publish_staged_records(
            competitor.as_ref(),
            &staged,
            loser,
            &visible,
            &target_key,
            tip
        )
        .await
    );
    assert!(
        competitor
            .exists("test", "loser", staged, loser)
            .await
            .unwrap()
    );
    storage
        .set_key_epoch("test", "owner", visible.clone(), &target_key, OWNER_EPOCH)
        .await
        .unwrap();
    competitor
        .set_key_epoch(
            "test",
            "takeover",
            visible.clone(),
            &target_key,
            TAKEOVER_EPOCH,
        )
        .await
        .unwrap();
    assert_fenced(
        append_record(
            storage.as_ref(),
            &visible,
            &target_key,
            3,
            b"stale",
            Some(OWNER_EPOCH),
        )
        .await,
        7,
        Some(8),
    );
    drop(storage);
    drop(competitor);

    let reopened = open().await;
    assert_eq!(
        read_records(reopened.as_ref(), &visible, &target_key).await,
        expected
    );
    assert_fenced(
        append_record(
            reopened.as_ref(),
            &visible,
            &target_key,
            3,
            b"stale",
            Some(OWNER_EPOCH),
        )
        .await,
        7,
        Some(8),
    );
    append_record(
        reopened.as_ref(),
        &visible,
        &target_key,
        3,
        b"current",
        Some(TAKEOVER_EPOCH),
    )
    .await
    .unwrap();
    drop(reopened);
    let mut expected = expected;
    expected.push((3, b"current".to_vec()));
    assert_eq!(
        read_records(open().await.as_ref(), &visible, &target_key).await,
        expected
    );
}

#[test]
async fn archive_claim_updates_cannot_cross_a_same_epoch_reopen(
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
) {
    let (first, second) = is.get_two_writers().await;
    let agent = crate::fresh_owned_agent_id();
    let key = agent.storage_key();
    let ns = IndexedStorageNamespace::ArchiveWriteClaim {
        owned_agent_id: agent.clone(),
        agent_mode: AgentMode::Durable,
    };
    let (a, b) = tokio::join!(
        first.compare_and_swap_archive_claim(ns.clone(), &key, None, Some(b"claim-a"), None),
        second.compare_and_swap_archive_claim(ns.clone(), &key, None, Some(b"claim-b"), None),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_ne!(a, b, "only one claim may acquire an absent row");
    let old = if a { b"claim-a" } else { b"claim-b" };

    assert!(
        first
            .compare_and_swap_archive_claim(ns.clone(), &key, Some(old), None, None)
            .await
            .unwrap()
    );
    assert!(
        second
            .compare_and_swap_archive_claim(ns.clone(), &key, None, Some(b"reopen"), None)
            .await
            .unwrap()
    );
    assert!(
        second
            .compare_and_swap_archive_claim(
                ns.clone(),
                &key,
                Some(b"reopen"),
                Some(b"reopen/upload"),
                None,
            )
            .await
            .unwrap()
    );
    assert!(
        !first
            .compare_and_swap_archive_claim(ns.clone(), &key, Some(old), Some(b"old-upload"), None)
            .await
            .unwrap()
    );
    assert!(
        !first
            .compare_and_swap_archive_claim(ns.clone(), &key, Some(old), None, None)
            .await
            .unwrap()
    );
    assert_eq!(
        second
            .first("test", "read", "claim", ns.clone(), &key)
            .await
            .unwrap(),
        Some((0, b"reopen/upload".to_vec()))
    );
    assert!(
        second
            .compare_and_swap_archive_claim(ns.clone(), &key, Some(b"reopen/upload"), None, None)
            .await
            .unwrap()
    );

    let primary = IndexedStorageNamespace::OpLog {
        owned_agent_id: agent,
        agent_mode: AgentMode::Durable,
    };
    let former = ShardEpoch(17);
    let current = ShardEpoch(18);
    second
        .set_key_epoch("test", "takeover", primary, &key, current)
        .await
        .unwrap();
    assert!(matches!(
        first
            .compare_and_swap_archive_claim(ns.clone(), &key, None, Some(b"stale"), Some(former))
            .await,
        Err(IndexedStorageError::Fenced { expected, actual: Some(actual), .. })
            if expected == former && actual == current
    ));
    assert!(
        second
            .compare_and_swap_archive_claim(ns, &key, None, Some(b"current"), Some(current))
            .await
            .unwrap()
    );
}

/// An append or a trim guarded by an archive write claim lands only while the agent's claim key
/// holds exactly those bytes, and asserts its epoch as an unguarded one does. A refused guarded
/// write changes nothing.
#[test]
async fn writes_guarded_by_an_archive_claim_land_only_while_it_holds(
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
) {
    let is = is.get_indexed_storage().await;
    let agent = crate::fresh_owned_agent_id();
    let key = agent.storage_key();
    let claim = IndexedStorageNamespace::ArchiveWriteClaim {
        owned_agent_id: agent.clone(),
        agent_mode: AgentMode::Durable,
    };
    let primary = IndexedStorageNamespace::OpLog {
        owned_agent_id: agent.clone(),
        agent_mode: AgentMode::Durable,
    };
    let compressed = IndexedStorageNamespace::CompressedOpLog {
        owned_agent_id: agent,
        agent_mode: AgentMode::Durable,
        level: 1,
    };
    let epoch = ShardEpoch(5);
    for namespace in [&primary, &compressed] {
        is.set_key_epoch("test", "open", namespace.clone(), &key, epoch)
            .await
            .unwrap();
    }
    append_fenced(&is, &primary, &key, &[1, 2, 3], Some(epoch))
        .await
        .unwrap();
    let length = |namespace: IndexedStorageNamespace| {
        let is = is.clone();
        let key = key.clone();
        async move { is.length("test", "length", namespace, &key).await.unwrap() }
    };
    let entry =
        |id: u64| -> Arc<[(u64, Bytes)]> { Arc::from([(id, Bytes::from_static(b"chunk"))]) };

    // A refused epoch is reported before a missing claim.
    assert_fenced(
        is.append_if_archive_claim(&compressed, &key, entry(1), Some(ShardEpoch(4)), b"claim-a")
            .await
            .map(|_| ()),
        4,
        Some(5),
    );
    assert_fenced(
        is.drop_prefix_if_archive_claim(primary.clone(), &key, 2, Some(ShardEpoch(4)), b"claim-a")
            .await
            .map(|_| ()),
        4,
        Some(5),
    );

    // Without a claim, and with another claim, nothing lands.
    assert!(
        !is.append_if_archive_claim(&compressed, &key, entry(1), Some(epoch), b"claim-a")
            .await
            .unwrap()
    );
    assert!(
        is.compare_and_swap_archive_claim(claim.clone(), &key, None, Some(b"claim-a"), Some(epoch))
            .await
            .unwrap()
    );
    assert!(
        !is.append_if_archive_claim(&compressed, &key, entry(1), Some(epoch), b"claim-b")
            .await
            .unwrap()
    );
    assert!(
        !is.drop_prefix_if_archive_claim(primary.clone(), &key, 2, Some(epoch), b"claim-b")
            .await
            .unwrap()
    );
    assert_eq!(
        (
            length(compressed.clone()).await,
            length(primary.clone()).await
        ),
        (0, 3)
    );

    // The holder's writes land, and still assert the epoch.
    assert!(
        is.append_if_archive_claim(&compressed, &key, entry(1), Some(epoch), b"claim-a")
            .await
            .unwrap()
    );
    assert!(
        is.drop_prefix_if_archive_claim(primary.clone(), &key, 2, Some(epoch), b"claim-a")
            .await
            .unwrap()
    );
    assert_fenced(
        is.append_if_archive_claim(&compressed, &key, entry(2), Some(ShardEpoch(4)), b"claim-a")
            .await
            .map(|_| ()),
        4,
        Some(5),
    );
    assert_eq!(
        (
            length(compressed.clone()).await,
            length(primary.clone()).await
        ),
        (1, 1)
    );

    // Once the claim is released, its writes land nowhere.
    assert!(
        is.compare_and_swap_archive_claim(claim.clone(), &key, Some(b"claim-a"), None, Some(epoch))
            .await
            .unwrap()
    );
    assert!(
        !is.append_if_archive_claim(&compressed, &key, entry(2), Some(epoch), b"claim-a")
            .await
            .unwrap()
    );
    assert!(
        !is.drop_prefix_if_archive_claim(primary.clone(), &key, 3, Some(epoch), b"claim-a")
            .await
            .unwrap()
    );
    assert_eq!(
        (
            length(compressed.clone()).await,
            length(primary.clone()).await
        ),
        (1, 1)
    );

    // A trim of a compressed level checks the claim too.
    assert!(
        is.compare_and_swap_archive_claim(claim.clone(), &key, None, Some(b"claim-c"), Some(epoch))
            .await
            .unwrap()
    );
    assert!(
        !is.drop_prefix_if_archive_claim(compressed.clone(), &key, 1, Some(epoch), b"claim-a")
            .await
            .unwrap()
    );
    assert_eq!(length(compressed.clone()).await, 1);
    assert!(
        is.drop_prefix_if_archive_claim(compressed.clone(), &key, 1, Some(epoch), b"claim-c")
            .await
            .unwrap()
    );
    assert_eq!(length(compressed.clone()).await, 0);

    // Deleting the primary oplog removes its claim with it.
    is.delete_with_epoch("test", "delete", primary, &key, Some(epoch))
        .await
        .unwrap();
    assert!(
        !is.append_if_archive_claim(&compressed, &key, entry(2), Some(epoch), b"claim-c")
            .await
            .unwrap(),
        "the claim outlived the delete of the agent's oplog"
    );
}

#[test]
async fn staged_publication_preserves_atomic_visibility(
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
) {
    let storage = is.get_indexed_storage().await;
    let agent = crate::fresh_owned_agent_id();
    let mode = AgentMode::Durable;
    let staged = IndexedStorageNamespace::StagedOpLog {
        owned_agent_id: agent.clone(),
        agent_mode: mode,
    };
    let visible = IndexedStorageNamespace::OpLog {
        owned_agent_id: agent.clone(),
        agent_mode: mode,
    };
    for (_case, ids, expected) in [
        ("missing", vec![], 1),
        ("gap", vec![1, 3], 3),
        ("shifted", vec![2, 3], 2),
        ("wrong-tip", vec![1, 2, 3], 2),
        ("zero-tip", vec![1], 0),
    ] {
        let key = crate::fresh_owned_agent_id().storage_key();
        let key = key.as_str();
        for id in ids {
            storage
                .append(
                    "test",
                    "stage",
                    "entry",
                    staged.clone(),
                    key,
                    id,
                    vec![id as u8],
                    None,
                )
                .await
                .unwrap();
        }
        assert!(
            storage
                .move_if_absent(
                    "test",
                    "publish",
                    staged.clone(),
                    key,
                    visible.clone(),
                    key,
                    expected,
                )
                .await
                .is_err()
        );
        assert!(
            !storage
                .exists("test", "visible", visible.clone(), key)
                .await
                .unwrap()
        );
    }
    let first_stage = format!("{KEY1}#{}", Uuid::new_v4());
    let second_stage = format!("{KEY1}#{}", Uuid::new_v4());
    for (key, value) in [(first_stage.as_str(), 17u8), (second_stage.as_str(), 39)] {
        storage
            .append_many(
                "test",
                "stage",
                "entry",
                &staged,
                key,
                (1..=3)
                    .map(|id| (id, Bytes::from(vec![value, id as u8])))
                    .collect::<Vec<_>>()
                    .into(),
                None,
            )
            .await
            .unwrap();
    }
    assert!(
        storage
            .scan_stable(
                "test",
                "scan",
                IndexedStorageMetaNamespace::Oplog { agent_mode: mode },
                None,
                None,
                100
            )
            .await
            .unwrap()
            .1
            .is_empty()
    );
    let (first, second) = tokio::join!(
        storage.move_if_absent(
            "test",
            "publish",
            staged.clone(),
            &first_stage,
            visible.clone(),
            KEY1,
            3,
        ),
        storage.move_if_absent(
            "test",
            "publish",
            staged.clone(),
            &second_stage,
            visible.clone(),
            KEY1,
            3,
        ),
    );
    let first = first.unwrap();
    assert_ne!(first, second.unwrap());
    let (winner, loser, value) = if first {
        (first_stage.as_str(), second_stage.as_str(), 17)
    } else {
        (second_stage.as_str(), first_stage.as_str(), 39)
    };
    let expected: Vec<_> = (1..=3).map(|id| (id, vec![value, id as u8])).collect();
    assert_eq!(
        storage
            .read("test", "read", "entry", visible.clone(), KEY1, 1, 3)
            .await
            .unwrap(),
        expected
    );
    assert!(
        !storage
            .exists("test", "stage", staged.clone(), winner)
            .await
            .unwrap()
    );
    assert!(
        storage
            .exists("test", "stage", staged.clone(), loser)
            .await
            .unwrap()
    );
    assert!(
        !storage
            .move_if_absent(
                "test",
                "publish",
                staged.clone(),
                loser,
                visible.clone(),
                KEY1,
                3,
            )
            .await
            .unwrap()
    );
    storage
        .delete("test", "discard", staged.clone(), loser)
        .await
        .unwrap();
    assert_eq!(
        storage
            .read("test", "read", "entry", visible.clone(), KEY1, 1, 3)
            .await
            .unwrap(),
        expected
    );

    for (key, first_id) in [(KEY2, 1), (KEY3, 17)] {
        storage
            .append(
                "test",
                "create",
                "entry",
                visible.clone(),
                key,
                first_id,
                vec![61],
                None,
            )
            .await
            .unwrap();
        storage
            .drop_prefix("test", "archive", visible.clone(), key, first_id, None)
            .await
            .unwrap();
        assert!(
            storage
                .exists("test", "exists", visible.clone(), key)
                .await
                .unwrap()
        );
        assert_eq!(
            storage
                .length("test", "length", visible.clone(), key)
                .await
                .unwrap(),
            0
        );
        assert!(
            storage
                .first("test", "first", "entry", visible.clone(), key)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            storage
                .last("test", "last", "entry", visible.clone(), key)
                .await
                .unwrap()
                .is_none()
        );
        storage
            .append(
                "test",
                "stage",
                "entry",
                staged.clone(),
                key,
                1,
                vec![23],
                None,
            )
            .await
            .unwrap();
        assert!(
            !storage
                .move_if_absent(
                    "test",
                    "publish",
                    staged.clone(),
                    key,
                    visible.clone(),
                    key,
                    1,
                )
                .await
                .unwrap()
        );
        storage
            .delete("test", "delete", visible.clone(), key)
            .await
            .unwrap();
        assert!(
            !storage
                .exists("test", "exists", visible.clone(), key)
                .await
                .unwrap()
        );
        assert!(
            storage
                .move_if_absent(
                    "test",
                    "publish",
                    staged.clone(),
                    key,
                    visible.clone(),
                    key,
                    1,
                )
                .await
                .unwrap()
        );
        assert_eq!(
            storage
                .read("test", "read", "entry", visible.clone(), key, 1, first_id)
                .await
                .unwrap(),
            vec![(1, vec![23])]
        );
    }
    let absent = crate::fresh_owned_agent_id().storage_key();
    storage
        .drop_prefix("test", "archive", visible.clone(), &absent, 50, None)
        .await
        .unwrap();
    assert!(
        !storage
            .exists("test", "exists", visible.clone(), &absent)
            .await
            .unwrap()
    );

    let race = crate::fresh_owned_agent_id().storage_key();
    let ordinary_key = crate::fresh_owned_agent_id().storage_key();
    storage
        .append(
            "test",
            "stage",
            "entry",
            staged.clone(),
            &race,
            1,
            vec![51],
            None,
        )
        .await
        .unwrap();
    let (published, ordinary) = tokio::join!(
        storage.move_if_absent(
            "test",
            "publish",
            staged,
            &race,
            visible.clone(),
            &ordinary_key,
            1,
        ),
        storage.append(
            "test",
            "create",
            "entry",
            visible.clone(),
            &ordinary_key,
            1,
            vec![77],
            None,
        ),
    );
    let published = published.unwrap();
    assert_ne!(published, ordinary.is_ok());
    assert_eq!(
        storage
            .read("test", "read", "entry", visible, &ordinary_key, 1, 2)
            .await
            .unwrap(),
        vec![(1, vec![if published { 51 } else { 77 }])]
    );
}

#[test]
async fn postgres_singleton_append_many_preserves_storage_contract(
    #[tagged_as("postgres")] storage: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] primary: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] compressed: &IndexedStorageNamespaces,
) {
    let storage = storage.get_indexed_storage().await;
    let value = Bytes::from_static(&[0, 255, 17, 3]);
    // Once asserting no epoch, which is a lone autocommit INSERT, and once asserting the recorded
    // one, which goes through the fenced transaction. A caller must not be able to tell the two
    // paths apart.
    for (key, shard_epoch) in [(KEY1, None), (KEY2, Some(ShardEpoch(1)))] {
        for ns in [primary, compressed] {
            if let Some(epoch) = shard_epoch {
                storage
                    .set_key_epoch("svc", "api", ns.ns.clone(), key, epoch)
                    .await
                    .unwrap();
            }
            storage
                .append_many(
                    "svc",
                    "api",
                    "entity",
                    &ns.ns,
                    key,
                    Arc::from([]),
                    shard_epoch,
                )
                .await
                .unwrap();
            assert!(
                !storage
                    .exists("svc", "api", ns.ns.clone(), key)
                    .await
                    .unwrap()
            );
            storage
                .append_many(
                    "svc",
                    "api",
                    "entity",
                    &ns.ns,
                    key,
                    Arc::from([(17, value.clone())]),
                    shard_epoch,
                )
                .await
                .unwrap();
            assert_eq!(
                storage
                    .read("svc", "api", "entity", ns.ns.clone(), key, 0, 100)
                    .await
                    .unwrap(),
                vec![(17, value.to_vec())]
            );
            assert_eq!(
                storage
                    .length("svc", "api", ns.ns.clone(), key)
                    .await
                    .unwrap(),
                1
            );
            assert_eq!(
                storage
                    .last("svc", "api", "entity", ns.ns.clone(), key)
                    .await
                    .unwrap(),
                Some((17, value.to_vec()))
            );
            let (_, keys) = storage
                .scan_stable("svc", "api", ns.meta.clone(), Some(key), None, 10)
                .await
                .unwrap();
            assert_eq!(keys, vec![key.to_string()]);
            assert!(matches!(
                storage
                    .append_many(
                        "svc",
                        "api",
                        "entity",
                        &ns.ns,
                        key,
                        Arc::from([(u64::MAX, value.clone())]),
                        shard_epoch,
                    )
                    .await,
                Err(IndexedStorageError::Other(_))
            ));
            assert_eq!(
                storage
                    .length("svc", "api", ns.ns.clone(), key)
                    .await
                    .unwrap(),
                1
            );
        }
        assert!(matches!(
            storage
                .append_many(
                    "svc",
                    "api",
                    "entity",
                    &primary.ns,
                    key,
                    Arc::from([(17, Bytes::from_static(b"replacement"))]),
                    shard_epoch,
                )
                .await,
            Err(IndexedStorageError::Conflict(_))
        ));
        assert_eq!(
            storage
                .read("svc", "api", "entity", primary.ns.clone(), key, 0, 100)
                .await
                .unwrap(),
            vec![(17, value.to_vec())]
        );
    }
}

#[test]
async fn postgres_append_many_rolls_back_across_statement_chunks(
    #[tagged_as("postgres")] storage: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let storage = storage.get_indexed_storage().await;
    for count in [1024, 1025] {
        for epoch in [None, Some(OWNER_EPOCH)] {
            let key = crate::fresh_owned_agent_id().storage_key();
            if let Some(epoch) = epoch {
                storage
                    .set_key_epoch("svc", "api", ns.ns.clone(), &key, epoch)
                    .await
                    .unwrap();
            }
            put(
                &*storage,
                ns.ns.clone(),
                &key,
                count,
                b"original".to_vec(),
                epoch,
            )
            .await
            .unwrap();
            let pairs: Arc<[(u64, Bytes)]> = (1..=count)
                .map(|id| (id, Bytes::from_static(b"new")))
                .collect::<Vec<_>>()
                .into();
            assert!(matches!(
                storage
                    .append_many("svc", "api", "entity", &ns.ns, &key, pairs, epoch)
                    .await,
                Err(IndexedStorageError::Conflict(_))
            ));
            assert_eq!(
                storage
                    .read("svc", "api", "entity", ns.ns.clone(), &key, 0, 2000)
                    .await
                    .unwrap(),
                vec![(count, b"original".to_vec())]
            );
        }
    }
}

#[test]
#[test_r::timeout("60s")]
async fn postgres_fenced_append_observes_locked_epoch_and_commit_errors(
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let wrapper = PostgresIndexedStorageWrapper {
        postgres: DockerPostgresRdb::new(&Uuid::new_v4().to_string(), false).await,
    };
    let config = wrapper.fresh_database().await;
    let storage = Arc::new(PostgresIndexedStorage::configured(&config).await.unwrap());
    let pool = admin_pool(&config, 3).await.unwrap();

    for (key, actual) in [(KEY1, Some(8i64)), (KEY2, None), (KEY3, Some(-1))] {
        storage
            .set_key_epoch("svc", "api", ns.ns.clone(), key, OWNER_EPOCH)
            .await
            .unwrap();
        assert_fenced(
            put(
                &*storage,
                ns.ns.clone(),
                key,
                1,
                vec![17],
                Some(ShardEpoch(u64::MAX)),
            )
            .await,
            u64::MAX,
            Some(7),
        );
        let owned = OwnedAgentId::from_storage_key(key).unwrap();
        let mut tx = pool.begin().await.unwrap();
        if let Some(epoch) = actual {
            sqlx::query("UPDATE indexed_key_epoch SET epoch = $1 WHERE namespace = 'durable-worker-oplog' AND env = $2 AND agent = $3")
                .bind(epoch)
                .bind(owned.environment_id.0)
                .bind(owned.agent_id.as_uuid())
                .execute(&mut *tx)
                .await
                .unwrap();
        } else {
            sqlx::query("DELETE FROM indexed_key_epoch WHERE namespace = 'durable-worker-oplog' AND env = $1 AND agent = $2")
                .bind(owned.environment_id.0)
                .bind(owned.agent_id.as_uuid())
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        let writer = storage.clone();
        let namespace = ns.ns.clone();
        let append = tokio::spawn(async move {
            put(&*writer, namespace, key, 1, vec![23], Some(OWNER_EPOCH)).await
        });
        // Observe the actual row-lock wait before releasing the epoch change.
        within(LOCK_WAIT_TIMEOUT, "the append to wait for the epoch lock", async {
            loop {
                let (blocked,): (bool,) = sqlx::query_as(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database() AND cardinality(pg_blocking_pids(pid)) > 0)",
                ).fetch_one(&pool).await.unwrap();
                if blocked { break; }
                tokio::time::sleep(LOCK_POLL_INTERVAL).await;
            }
        }).await.expect("append did not wait for the epoch lock");
        tx.commit().await.unwrap();
        let result = append.await.unwrap();
        if actual == Some(-1) {
            assert!(
                matches!(result, Err(IndexedStorageError::Other(ref message)) if message.contains("negative epoch -1"))
            );
        } else {
            assert_fenced(result, 7, actual.map(|epoch| epoch as u64));
        }
        assert_eq!(
            storage
                .length("svc", "api", ns.ns.clone(), key)
                .await
                .unwrap(),
            0
        );
    }

    sqlx::raw_sql(
        "CREATE FUNCTION reject_append_at_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'deferred append conflict' USING ERRCODE = '23505'; END $$;
         CREATE CONSTRAINT TRIGGER reject_append AFTER INSERT ON index_storage DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_append_at_commit();",
    ).execute(&pool).await.unwrap();
    let commit_error_key = crate::fresh_owned_agent_id().storage_key();
    storage
        .set_key_epoch("svc", "api", ns.ns.clone(), &commit_error_key, OWNER_EPOCH)
        .await
        .unwrap();
    assert!(matches!(
        put(
            &*storage,
            ns.ns.clone(),
            &commit_error_key,
            1,
            vec![31],
            Some(OWNER_EPOCH)
        )
        .await,
        Err(IndexedStorageError::Conflict(_))
    ));
    assert_eq!(
        storage
            .length("svc", "api", ns.ns.clone(), &commit_error_key)
            .await
            .unwrap(),
        0
    );
}

/// A PostgreSQL oplog entry whose stored bytes carry an unknown version byte, or no bytes at all,
/// fails the strict primary read for good with the decode error of the entry, and the read leaves
/// the stored row as it is. A backend that refuses the select for good fails the indexed read as
/// `Other` and the primary read for good.
#[test]
#[test_r::timeout("90s")]
async fn postgres_strict_reads_reject_undecodable_entries_and_backend_refusals()
-> anyhow::Result<()> {
    let wrapper = PostgresIndexedStorageWrapper {
        postgres: DockerPostgresRdb::new(&Uuid::new_v4().to_string(), false).await,
    };
    let config = wrapper.fresh_database().await;
    let storage = Arc::new(
        PostgresIndexedStorage::configured(&config)
            .await
            .map_err(anyhow::Error::msg)?,
    );
    let pool = admin_pool(&config, 1).await?;
    let id = OwnedAgentId::from_storage_key(KEY1).unwrap();
    let namespace = IndexedStorageNamespace::OpLog {
        owned_agent_id: id.clone(),
        agent_mode: AgentMode::Durable,
    };
    let entry = OplogEntry::suspend().rounded();
    storage
        .append(
            "test",
            "seed",
            "entry",
            namespace.clone(),
            KEY1,
            1,
            serialize(&entry).map_err(anyhow::Error::msg)?,
            None,
        )
        .await?;
    let primary = PrimaryOplogService::new(
        storage.clone(),
        Arc::new(InMemoryBlobStorage::new()),
        100,
        100,
        1024,
        32,
        RetryConfig {
            max_attempts: 2,
            min_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        primary
            .read_exact(TEST_READ, &id, AgentMode::Durable, OplogIndex::INITIAL, 1)
            .await?
            .get(&OplogIndex::INITIAL),
        Some(&entry)
    );

    futures::stream::iter([
        (vec![255], DecodeError::UnknownVersion(255)),
        (vec![], DecodeError::MissingVersion),
    ])
    .map(Ok::<_, anyhow::Error>)
    .try_for_each(|(corrupt, decode_error)| {
        let pool = &pool;
        let primary = &primary;
        let id = &id;
        let storage = storage.clone();
        let namespace = namespace.clone();
        async move {
            sqlx::query("UPDATE index_storage SET value = $1")
                .bind(&corrupt)
                .execute(pool)
                .await?;
            let error: WorkerExecutorError = primary
                .read_exact(TEST_READ, id, AgentMode::Durable, OplogIndex::INITIAL, 1)
                .await
                .unwrap_err()
                .into();
            assert!(
                matches!(error, WorkerExecutorError::OplogFailed { .. }),
                "{error:?}"
            );
            let message = error.to_string();
            assert!(
                message.contains(&format!("failed to decode oplog entry 1: {decode_error}")),
                "{message}"
            );
            assert_eq!(
                storage
                    .read("test", "unchanged", "entry", namespace, KEY1, 1, 1)
                    .await?,
                vec![(1, corrupt)]
            );
            Ok(())
        }
    })
    .await?;

    sqlx::query("DROP TABLE index_storage")
        .execute(&pool)
        .await?;
    assert!(matches!(
        storage
            .read("test", "refused", "entry", namespace, KEY1, 1, 1)
            .await,
        Err(IndexedStorageError::Other(_))
    ));
    let error: WorkerExecutorError = primary
        .read_exact(TEST_READ, &id, AgentMode::Durable, OplogIndex::INITIAL, 1)
        .await
        .unwrap_err()
        .into();
    assert!(
        matches!(error, WorkerExecutorError::OplogFailed { .. }),
        "{error:?}"
    );
    pool.close().await;
    Ok(())
}

#[test]
#[tracing::instrument]
async fn exists_append(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let value1 = "value1".as_bytes().to_vec();

    let result1 = is.exists("svc", "api", ns.ns.clone(), key1).await.unwrap();
    put(&*is, ns.ns.clone(), key1, 1, value1, None)
        .await
        .unwrap();
    let result2 = is.exists("svc", "api", ns.ns.clone(), key1).await.unwrap();

    assert_eq!(result1, false);
    assert_eq!(result2, true);
}

#[test]
#[tracing::instrument]
async fn namespaces_are_separate(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns1: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let value1 = "value1".as_bytes().to_vec();

    put(&*is, ns1.ns.clone(), key1, 1, value1, None)
        .await
        .unwrap();
    let result = is.exists("svc", "api", ns2.ns.clone(), key1).await.unwrap();

    assert_eq!(result, false);
}

#[test]
#[tracing::instrument]
async fn can_append_and_get(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let value1 = "value1".as_bytes().to_vec();
    let value2 = "value2".as_bytes().to_vec();
    let value3 = "value3".as_bytes().to_vec();

    put(&*is, ns.ns.clone(), key1, 1, value1.clone(), None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 2, value2.clone(), None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 3, value3.clone(), None)
        .await
        .unwrap();

    let result = is
        .read("svc", "api", "entity", ns.ns.clone(), key1, 1, 3)
        .await
        .unwrap();

    assert_eq!(result, vec![(1, value1), (2, value2), (3, value3)]);
}

#[test]
#[tracing::instrument]
async fn append_cannot_overwrite(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let value1 = "value1".as_bytes().to_vec();
    let value2 = "value2".as_bytes().to_vec();

    put(&*is, ns.ns.clone(), key1, 1, value1, None)
        .await
        .unwrap();
    let result1 = put(&*is, ns.ns.clone(), key1, 1, value2, None).await;

    assert!(result1.is_err());
}

#[test]
#[tracing::instrument]
async fn append_can_skip(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let value1 = "value1".as_bytes().to_vec();
    let value2 = "value2".as_bytes().to_vec();

    put(&*is, ns.ns.clone(), key1, 4, value1.clone(), None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 8, value2.clone(), None)
        .await
        .unwrap();

    let result = is
        .read("svc", "api", "entity", ns.ns.clone(), key1, 1, 10)
        .await
        .unwrap();

    assert_eq!(result, vec![(4, value1), (8, value2)]);
}

#[test]
#[tracing::instrument]
async fn length(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let value1 = "value1".as_bytes().to_vec();
    let value2 = "value2".as_bytes().to_vec();

    let result1 = is.length("svc", "api", ns.ns.clone(), key1).await.unwrap();
    put(&*is, ns.ns.clone(), key1, 4, value1, None)
        .await
        .unwrap();
    let result2 = is.length("svc", "api", ns.ns.clone(), key1).await.unwrap();
    put(&*is, ns.ns.clone(), key1, 8, value2, None)
        .await
        .unwrap();
    let result3 = is.length("svc", "api", ns.ns.clone(), key1).await.unwrap();

    assert_eq!(result1, 0);
    assert_eq!(result2, 1);
    assert_eq!(result3, 2);
}

#[test]
#[tracing::instrument]
async fn scan_empty(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let result = scan_all(&*is, ns.meta.clone(), None, 10).await;

    assert_eq!(result, Vec::<String>::new());
}

#[test]
#[tracing::instrument]
async fn scan_with_no_pattern_single_paged(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let key2 = KEY2;
    let value1 = "value1".as_bytes().to_vec();
    let value2 = "value2".as_bytes().to_vec();

    put(&*is, ns.ns.clone(), key1, 1, value1, None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key2, 1, value2, None)
        .await
        .unwrap();

    let mut result = scan_all(&*is, ns.meta.clone(), None, 10).await;

    result.sort();
    assert!(result.contains(&key1.to_string()));
    assert!(result.contains(&key2.to_string()));
}

#[test]
#[tracing::instrument]
async fn scan_with_no_pattern_paginated(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let key2 = KEY2;
    let key3 = KEY2;
    let value1 = "value1".as_bytes().to_vec();
    let value2 = "value2".as_bytes().to_vec();
    let value3 = "value3".as_bytes().to_vec();

    put(&*is, ns.ns.clone(), key1, 1, value1.clone(), None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 2, value2.clone(), None)
        .await
        .unwrap();
    put(&*is, ns2.ns.clone(), key2, 1, value2.clone(), None)
        .await
        .unwrap();
    put(&*is, ns.ns_other.clone(), key3, 3, value3.clone(), None)
        .await
        .unwrap();

    let mut r1: Vec<String> = Vec::new();
    let mut resume = None;
    loop {
        let (next, chunk) = is
            .scan_stable("svc", "api", ns.meta.clone(), None, resume, 1)
            .await
            .unwrap();
        r1.extend(chunk);
        resume = next;

        if !r1.is_empty() || resume.is_none() {
            break;
        }
    }

    let mut r2: Vec<String> = Vec::new();
    loop {
        let (next, chunk) = is
            .scan_stable("svc", "api", ns.meta.clone(), None, resume, 1)
            .await
            .unwrap();
        r2.extend(chunk);
        resume = next;

        if resume.is_none() {
            break;
        }
    }

    let mut r3: Vec<String> = Vec::new();
    loop {
        let (next, chunk) = is
            .scan_stable("svc", "api", ns.meta.clone(), None, resume, 1)
            .await
            .unwrap();
        r3.extend(chunk);
        resume = next;

        if resume.is_none() {
            break;
        }
    }

    let mut all = Vec::new();
    all.extend(r1.clone());
    all.extend(r2.clone());
    all.extend(r3.clone());
    all.sort();

    // Note: Redis does not guarantee to return the asked number of items, it is just a hint.
    // check!(r1.len() == 1);
    // check!(r2.len() == 1);
    assert!(all.contains(&key1.to_string()));
    assert!(all.contains(&key2.to_string()));
    assert!(all.contains(&key3.to_string()));
}

/// `scan_stable` must not skip keys when the caller deletes each page it is handed. The keys belong
/// to six agents because the multi-SQLite backend keeps a file per agent, and a second namespace is
/// drained alongside, as an archive step drains the layer below.
#[test]
#[tracing::instrument]
async fn scan_stable_resumes_past_deleted_keys(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
) {
    let is = is.get_indexed_storage().await;
    let swept_meta = IndexedStorageMetaNamespace::CompressedOplog {
        agent_mode: AgentMode::Durable,
        level: SCAN_STABLE_LEVEL,
    };

    // One agent per key, so a backend that shards by agent has six shards to walk.
    let planted: Vec<(IndexedStorageNamespace, IndexedStorageNamespace, String)> = (0..6)
        .map(|_| {
            let agent = crate::fresh_owned_agent_id();
            let key = agent.storage_key();
            let swept = IndexedStorageNamespace::CompressedOpLog {
                owned_agent_id: agent.clone(),
                agent_mode: AgentMode::Durable,
                level: SCAN_STABLE_LEVEL,
            };
            let below = IndexedStorageNamespace::CompressedOpLog {
                owned_agent_id: agent,
                agent_mode: AgentMode::Durable,
                level: SCAN_STABLE_LEVEL + 1,
            };
            (swept, below, key)
        })
        .collect();

    for (swept, below, key) in &planted {
        put(&*is, swept.clone(), key, 1, b"v".to_vec(), None)
            .await
            .unwrap();
        put(&*is, below.clone(), key, 1, b"v".to_vec(), None)
            .await
            .unwrap();
    }

    // Take a page, delete its keys here and in the layer below, and resume from the token.
    let mut seen: Vec<String> = Vec::new();
    let mut resume = None;
    let mut terminated = false;
    for _ in 0..256 {
        let (next, chunk) = is
            .with("svc", "api")
            .scan_stable(swept_meta.clone(), None, resume, 2)
            .await
            .unwrap();
        for key in &chunk {
            if let Some((swept, below, _)) = planted.iter().find(|(_, _, k)| k == key) {
                is.delete("svc", "api", swept.clone(), key).await.unwrap();
                is.delete("svc", "api", below.clone(), key).await.unwrap();
            }
        }
        seen.extend(chunk);
        match next {
            Some(next) => resume = Some(next),
            None => {
                terminated = true;
                break;
            }
        }
    }

    assert!(
        terminated,
        "the walk never reported exhaustion and was cut off by the iteration cap"
    );

    for (_, _, key) in &planted {
        assert!(
            seen.contains(key),
            "key {key} was skipped: the walk moved past something nothing had examined"
        );
    }

    // Redis may return a key more than once, so check membership rather than an exact sequence.
    for key in &seen {
        assert!(
            planted.iter().any(|(_, _, planted)| planted == key),
            "the walk returned {key}, which belongs to no namespace it was pointed at"
        );
    }
}

/// Draining multi-SQLite removes its database files, so later walks do no per-agent database work.
#[test]
#[tracing::instrument]
async fn multi_sqlite_scan_stable_does_not_reopen_drained_files() {
    async fn walk(
        is: &MultiSqliteIndexedStorage,
        meta: &IndexedStorageMetaNamespace,
    ) -> (usize, Vec<String>) {
        let mut resume = None;
        let mut seen: Vec<String> = Vec::new();
        for page in 1..=32 {
            let (next, chunk) = is
                .scan_stable("svc", "api", meta.clone(), None, resume, 2)
                .await
                .unwrap();
            seen.extend(chunk);
            match next {
                Some(next) => resume = Some(next),
                None => return (page, seen),
            }
        }
        panic!("the walk never reported exhaustion and was cut off by the iteration cap");
    }

    let tempdir = TempDir::new().unwrap();
    let is = MultiSqliteIndexedStorage::new(tempdir.path(), 10, true);
    let meta = IndexedStorageMetaNamespace::Oplog {
        agent_mode: AgentMode::Durable,
    };

    // An odd number of agents, so the last page opens fewer files than its budget allows.
    let planted: Vec<(IndexedStorageNamespace, String)> = (0..5)
        .map(|i| {
            let namespace = IndexedStorageNamespace::OpLog {
                owned_agent_id: crate::fresh_owned_agent_id(),
                agent_mode: AgentMode::Durable,
            };
            (namespace, format!("key-{i}"))
        })
        .collect();

    for (namespace, key) in &planted {
        put(&is, namespace.clone(), key, 1, b"v".to_vec(), None)
            .await
            .unwrap();
    }

    let (pages, mut seen) = walk(&is, &meta).await;
    let mut expected: Vec<String> = planted.iter().map(|(_, key)| key.clone()).collect();
    seen.sort();
    expected.sort();
    assert_eq!(seen, expected);
    assert_eq!(pages, 3, "two files to a page, and the fifth ends the walk");

    for (namespace, key) in &planted {
        is.delete("svc", "api", namespace.clone(), key)
            .await
            .unwrap();
    }

    let (pages, seen) = walk(&is, &meta).await;
    assert!(seen.is_empty(), "every key was deleted");
    assert_eq!(
        pages, 1,
        "the drained files were removed, not traversed again"
    );
    assert!(std::fs::read_dir(tempdir.path()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("durable-oplog-")
    }));
}

/// A file created after a listing was cached still shows up in the next walk, because creating a
/// file clears the listing cache.
#[test]
#[tracing::instrument]
async fn multi_sqlite_scan_stable_sees_files_created_after_a_walk() {
    async fn walk(
        is: &MultiSqliteIndexedStorage,
        meta: &IndexedStorageMetaNamespace,
    ) -> Vec<String> {
        let mut resume = None;
        let mut seen: Vec<String> = Vec::new();
        for _ in 0..32 {
            let (next, chunk) = is
                .scan_stable("svc", "api", meta.clone(), None, resume, 2)
                .await
                .unwrap();
            seen.extend(chunk);
            match next {
                Some(next) => resume = Some(next),
                None => {
                    seen.sort();
                    return seen;
                }
            }
        }
        panic!("the walk never reported exhaustion and was cut off by the iteration cap");
    }

    async fn plant(is: &MultiSqliteIndexedStorage, name: &str) -> String {
        let namespace = IndexedStorageNamespace::OpLog {
            owned_agent_id: crate::fresh_owned_agent_id(),
            agent_mode: AgentMode::Durable,
        };
        let key = format!("key-{name}");
        put(is, namespace, &key, 1, b"v".to_vec(), None)
            .await
            .unwrap();
        key
    }

    let tempdir = TempDir::new().unwrap();
    let is = MultiSqliteIndexedStorage::new(tempdir.path(), 10, true);
    let meta = IndexedStorageMetaNamespace::Oplog {
        agent_mode: AgentMode::Durable,
    };

    let mut expected = vec![plant(&is, "first").await, plant(&is, "second").await];
    expected.sort();
    assert_eq!(walk(&is, &meta).await, expected);

    // Straight after a walk, so the listing the walk took is still inside its window.
    expected.push(plant(&is, "third").await);
    expected.sort();
    assert_eq!(
        walk(&is, &meta).await,
        expected,
        "a walk served a cached listing missed a file created after it was taken"
    );
}

/// `last_id` must answer without moving the payload, and must agree with `last` when it does.
#[test]
#[tracing::instrument]
async fn last_id_matches_last_without_the_value(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = crate::fresh_owned_agent_id().storage_key();

    assert_eq!(
        is.with_entity("svc", "api", "entity")
            .last_id(ns.ns.clone(), &key)
            .await
            .unwrap(),
        None,
        "an index with no entries has no last id"
    );

    for id in [1u64, 7, 42] {
        put(
            &*is,
            ns.ns.clone(),
            &key,
            id,
            format!("value-{id}").into_bytes(),
            None,
        )
        .await
        .unwrap();
    }

    let last = is
        .last("svc", "api", "entity", ns.ns.clone(), &key)
        .await
        .unwrap();
    let last_id = is
        .with_entity("svc", "api", "entity")
        .last_id(ns.ns.clone(), &key)
        .await
        .unwrap();

    assert_eq!(last_id, Some(42));
    assert_eq!(last_id, last.map(|(id, _)| id));
}

#[test]
#[tracing::instrument]
async fn scan_with_prefix_pattern_single_paged(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let key2 = KEY2;
    let key3 = KEY3;
    let value1 = "value1".as_bytes().to_vec();
    let value2 = "value2".as_bytes().to_vec();
    let value3 = "value3".as_bytes().to_vec();

    put(&*is, ns.ns.clone(), key1, 1, value1, None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key2, 1, value2, None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key3, 1, value3, None)
        .await
        .unwrap();

    let mut result = scan_all(&*is, ns.meta.clone(), Some(KEY_PREFIX), 10).await;

    result.sort();
    assert!(result.contains(&key1.to_string()));
    assert!(result.contains(&key3.to_string()));
}

#[test]
#[tracing::instrument]
async fn sql_scan_prefix_is_literal_bounded_and_deletion_safe(
    #[tagged_as("sqlite")] storage: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let storage = storage.get_indexed_storage().await;
    let keys = [
        "A-prefix",
        "a",
        "a%",
        "a%tail",
        "a\\tail",
        "a_tail",
        "aa",
        "ae\u{301}",
        "aé",
        "a😀",
        "b",
        "á",
        "\u{10ffff}",
        "\u{10ffff}tail",
    ];
    for key in keys {
        put(&*storage, ns.ns.clone(), key, 1, vec![1], None)
            .await
            .unwrap();
    }
    put(&*storage, ns.ns.clone(), "aa", 2, vec![2], None)
        .await
        .unwrap();

    let expected: Vec<String> = keys
        .into_iter()
        .filter(|key| key.starts_with('a'))
        .map(str::to_string)
        .collect();
    let (_, literal_wildcard) = storage
        .scan_stable("svc", "api", ns.meta.clone(), Some("a%"), None, 10)
        .await
        .unwrap();
    assert_eq!(literal_wildcard, ["a%", "a%tail"]);

    let (resume, first) = storage
        .scan_stable("svc", "api", ns.meta.clone(), Some("a"), None, 2)
        .await
        .unwrap();
    assert_eq!(first, expected[..2]);

    let deleted_marker = first.last().unwrap().clone();
    storage
        .delete("svc", "api", ns.ns.clone(), &deleted_marker)
        .await
        .unwrap();

    let mut actual = first;
    let mut resume = resume;
    loop {
        let (next, page) = storage
            .scan_stable("svc", "api", ns.meta.clone(), Some("a"), resume, 2)
            .await
            .unwrap();
        actual.extend(page);
        resume = next;
        if resume.is_none() {
            break;
        }
    }
    assert_eq!(actual, expected);

    let (_, from_before_prefix) = storage
        .scan_stable(
            "svc",
            "api",
            ns.meta.clone(),
            Some("a"),
            Some(ScanResume::Marker("A".to_string())),
            20,
        )
        .await
        .unwrap();
    assert_eq!(
        from_before_prefix,
        expected
            .iter()
            .filter(|key| **key != deleted_marker)
            .cloned()
            .collect::<Vec<_>>()
    );

    let (_, at_upper_bound) = storage
        .scan_stable(
            "svc",
            "api",
            ns.meta.clone(),
            Some("a"),
            Some(ScanResume::Marker("b".to_string())),
            20,
        )
        .await
        .unwrap();
    assert!(at_upper_bound.is_empty());

    let (_, maximum_prefix) = storage
        .scan_stable("svc", "api", ns.meta.clone(), Some("\u{10ffff}"), None, 20)
        .await
        .unwrap();
    assert_eq!(maximum_prefix, ["\u{10ffff}", "\u{10ffff}tail"]);

    let (_, resumed_maximum_prefix) = storage
        .scan_stable(
            "svc",
            "api",
            ns.meta.clone(),
            Some("\u{10ffff}"),
            Some(ScanResume::Marker("\u{10ffff}".to_string())),
            20,
        )
        .await
        .unwrap();
    assert_eq!(resumed_maximum_prefix, ["\u{10ffff}tail"]);
}

#[test]
async fn sql_canonical_key_prefixes_and_resume_match_text_order(
    #[dimension(sql_is)] storage: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let storage = storage.get_indexed_storage().await;
    let keys = [
        "00000000-0000-0000-0000-000000000000/00000000-0000-8000-8000-000000000000",
        KEY1,
        KEY3,
        KEY2,
        "12345678-0000-0000-0000-000000000000/ffffffff-ffff-8fff-bfff-ffffffffffff",
        "ffffffff-ffff-ffff-ffff-ffffffffffff/ffffffff-ffff-8fff-bfff-ffffffffffff",
    ];
    for key in keys {
        append_fenced(&storage, &ns.ns, key, &[1, 3], None)
            .await
            .unwrap();
    }
    let mut prefixes = vec![
        "".to_string(),
        "%".into(),
        "_".into(),
        "\\".into(),
        "é".into(),
        "\u{10ffff}".into(),
    ];
    for key in keys {
        prefixes.extend((1..=key.len()).map(|end| key[..end].to_string()));
        prefixes.push(format!("{key}x"));
        prefixes.push(key.to_uppercase());
    }
    prefixes.sort();
    prefixes.dedup();
    for prefix in prefixes {
        for marker in [
            None,
            Some(""),
            Some(KEY1),
            Some(KEY2),
            Some("z"),
            // Bounds on either side of the environment/agent separator.
            Some("12345678-0000-0000-0000-000000000000."),
            Some("12345678-0000-0000-0000-0000000000000"),
            // Carry past an agent separator, a hex digit, and an entire agent UUID.
            Some("12345678-0000-0000-0000-000000000000/00000001."),
            Some("12345678-0000-0000-0000-000000000000/00000001-0000-8000-8000-00000000000g"),
            Some("12345678-0000-0000-0000-000000000000/00000001-ffff-ffff-ffff-ffffffffffffx"),
            // A suffix must exclude an exact key; carrying past the largest agent advances env.
            Some("12345678-0000-0000-0000-000000000000/00000001-0000-8000-8000-000000000001x"),
            Some("12345678-0000-0000-0000-000000000000/ffffffff-ffff-ffff-ffff-ffffffffffffx"),
            Some("ffffffff-ffff-ffff-ffff-ffffffffffff/ffffffff-ffff-ffff-ffff-ffffffffffff"),
            Some("ffffffff-ffff-ffff-ffff-ffffffffffff/ffffffff-ffff-ffff-ffff-ffffffffffffx"),
        ] {
            let mut expected: Vec<_> = keys
                .iter()
                .filter(|key| {
                    key.starts_with(&prefix) && marker.is_none_or(|marker| **key > marker)
                })
                .map(|key| key.to_string())
                .collect();
            expected.sort();
            let (resume, actual) = storage
                .scan_stable(
                    "svc",
                    "api",
                    ns.meta.clone(),
                    Some(&prefix),
                    marker.map(|marker| ScanResume::Marker(marker.into())),
                    20,
                )
                .await
                .unwrap();
            assert_eq!(actual, expected, "prefix={prefix:?}, marker={marker:?}");
            assert!(resume.is_none());
        }
    }
    let (resume, first) = storage
        .scan_stable("svc", "api", ns.meta.clone(), Some(KEY_PREFIX), None, 1)
        .await
        .unwrap();
    assert_eq!(first, [KEY1]);
    storage
        .delete("svc", "api", ns.ns.clone(), KEY1)
        .await
        .unwrap();
    let (_, second) = storage
        .scan_stable("svc", "api", ns.meta.clone(), Some(KEY_PREFIX), resume, 1)
        .await
        .unwrap();
    assert_eq!(second, [KEY3]);
    assert_eq!(
        storage
            .scan_stable("svc", "api", ns.meta.clone(), None, None, 0)
            .await
            .unwrap(),
        (None, vec![])
    );
    for resume in [ScanResume::Cursor(0), ScanResume::Marker("\0".into())] {
        assert!(matches!(
            storage
                .scan_stable("svc", "api", ns.meta.clone(), None, Some(resume), 1)
                .await,
            Err(IndexedStorageError::InvalidResume(_))
        ));
    }
}

#[test]
#[test_r::timeout("120s")]
async fn postgres_binary_key_migration_refuses_populated_storage() {
    let wrapper = PostgresIndexedStorageWrapper {
        postgres: DockerPostgresRdb::new(&Uuid::new_v4().to_string(), false).await,
    };
    for seed in [None, Some("entry"), Some("presence"), Some("epoch")] {
        let config = wrapper.fresh_database().await;
        let pool = admin_pool(&config, 1).await.unwrap();
        let mut old = sqlx::migrate::Migrator::new(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../golem-worker-executor/db/migration/indexed/postgres"
        )))
        .await
        .unwrap();
        old.migrations.to_mut().truncate(3);
        old.run(&pool).await.unwrap();
        match seed {
            Some("epoch") => {
                sqlx::query("INSERT INTO indexed_key_epoch (namespace, key, epoch) VALUES ('durable-worker-oplog', $1, 7)")
                    .bind(KEY1).execute(&pool).await.unwrap();
            }
            Some(kind) => {
                sqlx::query("INSERT INTO index_storage (namespace, key, id, value) VALUES ($1, $2, 0, 'payload'::bytea)")
                    .bind(if kind == "presence" { "durable-worker-oplog-present" } else { "durable-worker-oplog" })
                    .bind(KEY1).execute(&pool).await.unwrap();
            }
            None => {}
        }
        let result = PostgresIndexedStorage::configured(&config).await;
        if seed.is_some() {
            assert!(result.unwrap_err().contains("requires empty tables"));
            let (version,): (i64,) = sqlx::query_as("SELECT MAX(version) FROM _sqlx_migrations")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(version, 3);
            if seed == Some("epoch") {
                let (key, epoch): (String, i64) =
                    sqlx::query_as("SELECT key, epoch FROM indexed_key_epoch")
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                assert_eq!(key, KEY1);
                assert_eq!(epoch, 7);
            } else {
                let (key, value): (String, Vec<u8>) =
                    sqlx::query_as("SELECT key, value FROM index_storage")
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                assert_eq!(key, KEY1);
                assert_eq!(value, b"payload");
            }
        } else {
            let storage = result.unwrap();
            let namespace = ns();
            append_fenced(
                &(Arc::new(storage) as Arc<dyn IndexedStorage + Send + Sync>),
                &namespace.ns,
                KEY1,
                &[1],
                None,
            )
            .await
            .unwrap();
            let (env, agent): (Uuid, Uuid) = sqlx::query_as("SELECT env, agent FROM index_storage")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(format!("{env}/{agent}"), KEY1);
        }
    }
}

#[test]
async fn postgres_rejects_noncanonical_keys_and_isolates_staged_epochs(
    #[tagged_as("postgres")] storage: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let storage = storage.get_indexed_storage().await;
    for key in [
        "key",
        &KEY1.replacen("12345678", "ABCDEFAB", 1),
        &KEY1.replace('-', ""),
        &format!("{KEY1}#{}", Uuid::new_v4()),
    ] {
        assert!(matches!(
            append_fenced(&storage, &ns.ns, key, &[1], None).await,
            Err(IndexedStorageError::Other(_))
        ));
    }
    let staged = IndexedStorageNamespace::StagedOpLog {
        owned_agent_id: crate::fresh_owned_agent_id(),
        agent_mode: AgentMode::Durable,
    };
    let first = format!("{KEY1}#{}", Uuid::new_v4());
    let second = format!("{KEY1}#{}", Uuid::new_v4());
    storage
        .set_key_epoch("svc", "api", staged.clone(), &first, OWNER_EPOCH)
        .await
        .unwrap();
    storage
        .set_key_epoch("svc", "api", staged.clone(), &second, ShardEpoch(11))
        .await
        .unwrap();
    append_fenced(&storage, &staged, &first, &[1], Some(OWNER_EPOCH))
        .await
        .unwrap();
    assert_fenced(
        append_fenced(&storage, &staged, &second, &[1], Some(OWNER_EPOCH)).await,
        7,
        Some(11),
    );
    storage
        .delete_with_epoch("svc", "api", staged.clone(), &first, Some(OWNER_EPOCH))
        .await
        .unwrap();
    append_fenced(&storage, &staged, &second, &[1], Some(ShardEpoch(11)))
        .await
        .unwrap();
}

#[test]
#[tracing::instrument]
async fn scan_with_prefix_pattern_paginated(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let key2 = KEY2;
    let key3 = KEY3;
    let value1 = "value1".as_bytes().to_vec();
    let value2 = "value2".as_bytes().to_vec();
    let value3 = "value3".as_bytes().to_vec();

    put(&*is, ns.ns.clone(), key1, 1, value1, None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key2, 1, value2, None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key3, 1, value3, None)
        .await
        .unwrap();

    let mut r1: Vec<String> = Vec::new();
    let mut resume = None;
    loop {
        let (next, chunk) = is
            .scan_stable("svc", "api", ns.meta.clone(), Some(KEY_PREFIX), resume, 1)
            .await
            .unwrap();
        r1.extend(chunk);
        resume = next;

        if r1.len() == 1 || resume.is_none() {
            break;
        }
    }

    let mut r2: Vec<String> = Vec::new();
    loop {
        let (next, chunk) = is
            .scan_stable("svc", "api", ns.meta.clone(), Some(KEY_PREFIX), resume, 1)
            .await
            .unwrap();
        r2.extend(chunk);
        resume = next;

        if resume.is_none() {
            break;
        }
    }

    let mut all = Vec::new();
    all.extend(r1.clone());
    all.extend(r2.clone());
    all.sort();

    // Note: Redis does not guarantee to return the asked number of items, it is just a hint.
    // check!(r1.len() == 1);
    // check!(r2.len() == 1);
    assert!(all.contains(&key1.to_string()));
    assert!(all.contains(&key3.to_string()));
}

#[test]
#[tracing::instrument]
async fn exists_append_delete(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let value1 = "value1".as_bytes().to_vec();

    let result1 = is.exists("svc", "api", ns.ns.clone(), key1).await.unwrap();
    put(&*is, ns.ns.clone(), key1, 1, value1, None)
        .await
        .unwrap();
    is.delete("svc", "api", ns.ns.clone(), key1).await.unwrap();
    let result2 = is.exists("svc", "api", ns.ns.clone(), key1).await.unwrap();

    assert_eq!(result1, false);
    assert_eq!(result2, false);
}

#[test]
#[tracing::instrument]
async fn delete_is_per_namespace(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns1: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let value1 = "value1".as_bytes().to_vec();

    put(&*is, ns1.ns.clone(), key1, 1, value1, None)
        .await
        .unwrap();
    is.delete("svc", "api", ns2.ns.clone(), key1).await.unwrap();
    let result = is.exists("svc", "api", ns1.ns.clone(), key1).await.unwrap();

    assert_eq!(result, true);
}

#[test]
#[tracing::instrument]
async fn delete_non_existing(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;

    let result = is.delete("svc", "api", ns.ns.clone(), key1).await;

    assert!(result.is_ok());
}

#[test]
#[tracing::instrument]
async fn first(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let value1 = "value1".as_bytes().to_vec();
    let value2 = "value2".as_bytes().to_vec();

    let result1 = is
        .first("svc", "api", "entity", ns.ns.clone(), key1)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 5, value1.clone(), None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 7, value2.clone(), None)
        .await
        .unwrap();
    let result2 = is
        .first("svc", "api", "entity", ns.ns.clone(), key1)
        .await
        .unwrap();

    assert_eq!(result1, None);
    assert_eq!(result2, Some((5, value1)));
}

#[test]
#[tracing::instrument]
async fn last(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let value1 = "value1".as_bytes().to_vec();
    let value2 = "value2".as_bytes().to_vec();

    let result1 = is
        .last("svc", "api", "entity", ns.ns.clone(), key1)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 5, value1.clone(), None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 7, value2.clone(), None)
        .await
        .unwrap();
    let result2 = is
        .last("svc", "api", "entity", ns.ns.clone(), key1)
        .await
        .unwrap();

    assert_eq!(result1, None);
    assert_eq!(result2, Some((7, value2)));
}

#[test]
#[tracing::instrument]
async fn closest_low(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let value1 = "value1".as_bytes().to_vec();
    let value2 = "value2".as_bytes().to_vec();

    let result1 = is
        .closest("svc", "api", "entity", ns.ns.clone(), key1, 3)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 5, value1.clone(), None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 7, value2.clone(), None)
        .await
        .unwrap();
    let result2 = is
        .closest("svc", "api", "entity", ns.ns.clone(), key1, 3)
        .await
        .unwrap();

    assert_eq!(result1, None);
    assert_eq!(result2, Some((5, value1)));
}

#[test]
#[tracing::instrument]
async fn closest_match(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let value1 = "value1".as_bytes().to_vec();
    let value2 = "value2".as_bytes().to_vec();

    let result1 = is
        .closest("svc", "api", "entity", ns.ns.clone(), key1, 5)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 5, value1.clone(), None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 7, value2.clone(), None)
        .await
        .unwrap();
    let result2 = is
        .closest("svc", "api", "entity", ns.ns.clone(), key1, 5)
        .await
        .unwrap();

    assert_eq!(result1, None);
    assert_eq!(result2, Some((5, value1)));
}

#[test]
#[tracing::instrument]
async fn closest_mid(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let value1 = "value1".as_bytes().to_vec();
    let value2 = "value2".as_bytes().to_vec();

    let result1 = is
        .closest("svc", "api", "entity", ns.ns.clone(), key1, 6)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 5, value1.clone(), None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 7, value2.clone(), None)
        .await
        .unwrap();
    let result2 = is
        .closest("svc", "api", "entity", ns.ns.clone(), key1, 6)
        .await
        .unwrap();

    assert_eq!(result1, None);
    assert_eq!(result2, Some((7, value2)));
}

#[test]
#[tracing::instrument]
async fn closest_high(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let value1 = "value1".as_bytes().to_vec();
    let value2 = "value2".as_bytes().to_vec();

    let result1 = is
        .closest("svc", "api", "entity", ns.ns.clone(), key1, 10)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 5, value1, None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 7, value2, None)
        .await
        .unwrap();
    let result2 = is
        .closest("svc", "api", "entity", ns.ns.clone(), key1, 10)
        .await
        .unwrap();

    assert_eq!(result1, None);
    assert_eq!(result2, None);
}

#[test]
#[tracing::instrument]
async fn drop_prefix_no_match(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let value1 = "value1".as_bytes().to_vec();
    let value2 = "value2".as_bytes().to_vec();
    let value3 = "value3".as_bytes().to_vec();

    put(&*is, ns.ns.clone(), key1, 10, value1.clone(), None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 11, value2.clone(), None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 12, value3.clone(), None)
        .await
        .unwrap();

    is.drop_prefix("svc", "api", ns.ns.clone(), key1, 5, None)
        .await
        .unwrap();
    let result = is
        .read("svc", "api", "entity", ns.ns.clone(), key1, 1, 100)
        .await
        .unwrap();

    assert_eq!(result, vec![(10, value1), (11, value2), (12, value3)]);
}

#[test]
#[tracing::instrument]
async fn drop_prefix_partial(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let value1 = "value1".as_bytes().to_vec();
    let value2 = "value2".as_bytes().to_vec();
    let value3 = "value3".as_bytes().to_vec();

    put(&*is, ns.ns.clone(), key1, 10, value1.clone(), None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 11, value2.clone(), None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 12, value3.clone(), None)
        .await
        .unwrap();

    is.drop_prefix("svc", "api", ns.ns.clone(), key1, 10, None)
        .await
        .unwrap();
    let result = is
        .read("svc", "api", "entity", ns.ns.clone(), key1, 1, 100)
        .await
        .unwrap();

    assert_eq!(result, vec![(11, value2), (12, value3)]);
}

#[test]
#[tracing::instrument]
async fn drop_prefix_full(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
    #[tagged_as("ns2")] ns2: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;

    let key1 = KEY1;
    let value1 = "value1".as_bytes().to_vec();
    let value2 = "value2".as_bytes().to_vec();
    let value3 = "value3".as_bytes().to_vec();

    put(&*is, ns.ns.clone(), key1, 10, value1, None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 11, value2, None)
        .await
        .unwrap();
    put(&*is, ns.ns.clone(), key1, 12, value3, None)
        .await
        .unwrap();

    is.drop_prefix("svc", "api", ns.ns.clone(), key1, 20, None)
        .await
        .unwrap();
    let result = is
        .read("svc", "api", "entity", ns.ns.clone(), key1, 1, 100)
        .await
        .unwrap();

    assert_eq!(result, vec![]);
}

// ---------------------------------------------------------------------------------------------
// The shard-epoch fence.
//
// Every test below runs against all five backends, and every backend fences, so each expects the
// same refusal from all of them.
// ---------------------------------------------------------------------------------------------

fn assert_fenced(
    result: Result<(), IndexedStorageError>,
    expected_epoch: u64,
    actual_epoch: Option<u64>,
) {
    match result {
        Err(IndexedStorageError::Fenced {
            expected, actual, ..
        }) => {
            assert_eq!(expected, ShardEpoch(expected_epoch), "expected epoch");
            assert_eq!(actual, actual_epoch.map(ShardEpoch), "stored epoch");
        }
        other => panic!("expected a Fenced error, got {other:?}"),
    }
}

#[test]
#[tracing::instrument]
async fn append_with_the_recorded_epoch_is_accepted(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    is.set_key_epoch("svc", "api", ns.ns.clone(), key, OWNER_EPOCH)
        .await
        .unwrap();
    append_three_fenced(&is, ns, key, 7).await;

    assert_eq!(
        is.length("svc", "api", ns.ns.clone(), key).await.unwrap(),
        3
    );
}

#[test]
#[tracing::instrument]
async fn a_stale_epoch_append_is_refused_and_writes_nothing(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    is.set_key_epoch("svc", "api", ns.ns.clone(), key, TAKEOVER_EPOCH)
        .await
        .unwrap();
    let result = is
        .append_many(
            "svc",
            "api",
            "entity",
            &ns.ns,
            key,
            Arc::from([
                (1, Bytes::from_static(b"a")),
                (2, Bytes::from_static(b"b")),
                (3, Bytes::from_static(b"c")),
            ]),
            Some(OWNER_EPOCH),
        )
        .await;

    let length = is.length("svc", "api", ns.ns.clone(), key).await.unwrap();
    assert_fenced(result, 7, Some(8));
    // The whole batch is rolled back, not the tail of it.
    assert_eq!(length, 0, "a refused batch must leave no entry behind");
}

#[test]
#[tracing::instrument]
async fn an_owner_re_opens_at_the_epoch_it_holds(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    // One process re-opening an oplog it already holds, at the epoch it already holds, which
    // happens on every cache eviction.
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    is.set_key_epoch("svc", "api", ns.ns.clone(), key, ShardEpoch(4))
        .await
        .unwrap();
    is.set_key_epoch("svc", "api", ns.ns.clone(), key, ShardEpoch(4))
        .await
        .unwrap();
    is.append_many(
        "svc",
        "api",
        "entity",
        &ns.ns,
        key,
        Arc::from([(1, Bytes::from_static(b"a"))]),
        Some(ShardEpoch(4)),
    )
    .await
    .unwrap();
}

#[test]
#[tracing::instrument]
async fn a_higher_epoch_takes_the_oplog_over(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    // A new owner at a higher epoch takes the oplog over, at which point the old owner is the one
    // being refused.
    let (owner, newcomer) = is.get_two_writers().await;
    let key = KEY1;

    owner
        .set_key_epoch("svc", "api", ns.ns.clone(), key, ShardEpoch(4))
        .await
        .unwrap();
    newcomer
        .set_key_epoch("svc", "api", ns.ns.clone(), key, ShardEpoch(5))
        .await
        .unwrap();
    newcomer
        .append_many(
            "svc",
            "api",
            "entity",
            &ns.ns,
            key,
            Arc::from([(1, Bytes::from_static(b"a"))]),
            Some(ShardEpoch(5)),
        )
        .await
        .unwrap();

    let refused = owner
        .append_many(
            "svc",
            "api",
            "entity",
            &ns.ns,
            key,
            Arc::from([(2, Bytes::from_static(b"b"))]),
            Some(ShardEpoch(4)),
        )
        .await;
    match refused {
        Err(IndexedStorageError::Fenced { actual, .. }) => {
            assert_eq!(actual, Some(ShardEpoch(5)));
        }
        other => panic!("expected a Fenced error, got {other:?}"),
    }
}

#[test]
#[tracing::instrument]
async fn an_append_ahead_of_the_recorded_epoch_is_refused(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    is.set_key_epoch("svc", "api", ns.ns.clone(), key, ShardEpoch(5))
        .await
        .unwrap();

    // The check is equality, not "at least": a record behind the asserted epoch means the open
    // that should have raised it never ran, so the write is not ours to make. Both call shapes, so
    // a single-entry path that parts from the batch path cannot quietly relax the check.
    let batch = is
        .append_many(
            "svc",
            "api",
            "entity",
            &ns.ns,
            key,
            Arc::from([
                (1, Bytes::from_static(b"a")),
                (2, Bytes::from_static(b"b")),
                (3, Bytes::from_static(b"c")),
            ]),
            Some(ShardEpoch(6)),
        )
        .await;
    let batch_length = is.length("svc", "api", ns.ns.clone(), key).await.unwrap();
    let single = put(
        &*is,
        ns.ns.clone(),
        key,
        4,
        b"d".to_vec(),
        Some(ShardEpoch(6)),
    )
    .await;
    let length = is.length("svc", "api", ns.ns.clone(), key).await.unwrap();

    assert_fenced(batch, 6, Some(5));
    assert_eq!(
        batch_length, 0,
        "a refused batch must leave no entry behind"
    );
    assert_fenced(single, 6, Some(5));
    assert_eq!(length, 0, "a refused append must leave no entry behind");
}

#[test]
#[tracing::instrument]
async fn an_append_without_a_recorded_epoch_is_refused(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    // No upsert. Epoch 0 is a perfectly valid epoch, so this also pins that an absent row is not
    // silently treated as zero.
    let result = put(
        &*is,
        ns.ns.clone(),
        key,
        1,
        b"a".to_vec(),
        Some(ShardEpoch(0)),
    )
    .await;

    let length = is.length("svc", "api", ns.ns.clone(), key).await.unwrap();
    assert_fenced(result, 0, None);
    assert_eq!(length, 0);
}

#[test]
#[tracing::instrument]
async fn an_unfenced_append_ignores_the_recorded_epoch(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    is.set_key_epoch("svc", "api", ns.ns.clone(), key, ShardEpoch(9))
        .await
        .unwrap();
    // `None` asserts nothing: it is what the archive layers and generic callers pass.
    put(&*is, ns.ns.clone(), key, 1, b"a".to_vec(), None)
        .await
        .unwrap();

    assert_eq!(
        is.length("svc", "api", ns.ns.clone(), key).await.unwrap(),
        1
    );
}

#[test]
#[tracing::instrument]
async fn the_recorded_epoch_only_ever_climbs(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    // Rising and repeated epochs are accepted ...
    is.set_key_epoch("svc", "api", ns.ns.clone(), key, ShardEpoch(5))
        .await
        .unwrap();
    is.set_key_epoch("svc", "api", ns.ns.clone(), key, ShardEpoch(5))
        .await
        .unwrap();
    is.set_key_epoch("svc", "api", ns.ns.clone(), key, ShardEpoch(9))
        .await
        .unwrap();

    // ... a falling one is not, or a zombie could re-open at its stale epoch and un-fence itself
    // against the current owner.
    let result = is
        .set_key_epoch("svc", "api", ns.ns.clone(), key, TAKEOVER_EPOCH)
        .await;

    assert_fenced(result, 8, Some(9));
    // and the rejected upsert left the record alone
    put(
        &*is,
        ns.ns.clone(),
        key,
        1,
        b"a".to_vec(),
        Some(ShardEpoch(9)),
    )
    .await
    .unwrap();
    assert_fenced(
        put(
            &*is,
            ns.ns.clone(),
            key,
            2,
            b"b".to_vec(),
            Some(TAKEOVER_EPOCH),
        )
        .await,
        8,
        Some(9),
    );
}

#[test]
#[tracing::instrument]
async fn deleting_the_recorded_epoch_fences_later_writes(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    is.set_key_epoch("svc", "api", ns.ns.clone(), key, ShardEpoch(3))
        .await
        .unwrap();
    is.delete_with_epoch("svc", "api", ns.ns.clone(), key, None)
        .await
        .unwrap();
    // Idempotent: deleting again is not an error.
    is.delete_with_epoch("svc", "api", ns.ns.clone(), key, None)
        .await
        .unwrap();

    let result = put(
        &*is,
        ns.ns.clone(),
        key,
        1,
        b"a".to_vec(),
        Some(ShardEpoch(3)),
    )
    .await;

    assert_fenced(result, 3, None);
}

#[test]
#[tracing::instrument]
async fn a_deleted_record_does_not_remember_its_epoch(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    is.set_key_epoch("svc", "api", ns.ns.clone(), key, ShardEpoch(9))
        .await
        .unwrap();
    is.delete_with_epoch("svc", "api", ns.ns.clone(), key, None)
        .await
        .unwrap();

    // The documented limit of the fence: the forward-only rule lives on the record, so once the
    // record is gone a lower epoch than the one it held is recorded and written through. Closing
    // this needs the delete to keep the epoch, which changes this test on purpose.
    is.set_key_epoch("svc", "api", ns.ns.clone(), key, TAKEOVER_EPOCH)
        .await
        .unwrap();
    put(
        &*is,
        ns.ns.clone(),
        key,
        1,
        b"a".to_vec(),
        Some(TAKEOVER_EPOCH),
    )
    .await
    .unwrap();

    assert_eq!(
        is.length("svc", "api", ns.ns.clone(), key).await.unwrap(),
        1
    );
}

async fn append_fenced(
    is: &Arc<dyn IndexedStorage + Send + Sync>,
    ns: &IndexedStorageNamespace,
    key: &str,
    ids: &[u64],
    epoch: Option<ShardEpoch>,
) -> Result<(), IndexedStorageError> {
    let pairs: Vec<(u64, Bytes)> = ids
        .iter()
        .map(|id| (*id, Bytes::from(id.to_string())))
        .collect();
    is.append_many("svc", "api", "entity", ns, key, Arc::from(pairs), epoch)
        .await
}

#[test]
#[tracing::instrument]
async fn the_recorded_writer_deletes_the_key_and_its_record(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    is.set_key_epoch("svc", "api", ns.ns.clone(), key, ShardEpoch(5))
        .await
        .unwrap();
    append_fenced(&is, &ns.ns, key, &[1, 2], Some(ShardEpoch(5)))
        .await
        .unwrap();

    is.delete_with_epoch("svc", "api", ns.ns.clone(), key, Some(ShardEpoch(5)))
        .await
        .unwrap();

    assert_eq!(
        is.length("svc", "api", ns.ns.clone(), key).await.unwrap(),
        0
    );
    // The record went with the entries, so the old epoch writes nothing back.
    assert_fenced(
        append_fenced(&is, &ns.ns, key, &[3], Some(ShardEpoch(5))).await,
        5,
        None,
    );
}

#[test]
#[tracing::instrument]
async fn a_delete_by_a_writer_that_lost_the_key_deletes_nothing(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    // A deletion that outlived its writer's hold on the key: the new holder took it at a higher
    // epoch and wrote to it. The stale delete must leave both the record and the entries alone.
    let (stale, owner) = is.get_two_writers().await;
    let key = KEY1;

    stale
        .set_key_epoch("svc", "api", ns.ns.clone(), key, ShardEpoch(5))
        .await
        .unwrap();
    append_fenced(&stale, &ns.ns, key, &[1], Some(ShardEpoch(5)))
        .await
        .unwrap();
    owner
        .set_key_epoch("svc", "api", ns.ns.clone(), key, ShardEpoch(6))
        .await
        .unwrap();
    append_fenced(&owner, &ns.ns, key, &[2], Some(ShardEpoch(6)))
        .await
        .unwrap();

    assert_fenced(
        stale
            .delete_with_epoch("svc", "api", ns.ns.clone(), key, Some(ShardEpoch(5)))
            .await,
        5,
        Some(6),
    );

    assert_eq!(
        owner
            .length("svc", "api", ns.ns.clone(), key)
            .await
            .unwrap(),
        2,
        "a refused delete removes no entry"
    );
    append_fenced(&owner, &ns.ns, key, &[3], Some(ShardEpoch(6)))
        .await
        .expect("a refused delete leaves the new holder's record in place");
}

#[test]
#[tracing::instrument]
async fn a_delete_asserting_an_epoch_on_a_key_without_a_record_deletes_nothing(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    append_fenced(&is, &ns.ns, key, &[1], None).await.unwrap();

    assert_fenced(
        is.delete_with_epoch("svc", "api", ns.ns.clone(), key, Some(ShardEpoch(1)))
            .await,
        1,
        None,
    );
    assert_eq!(
        is.length("svc", "api", ns.ns.clone(), key).await.unwrap(),
        1
    );
}

#[test]
#[tracing::instrument]
async fn a_delete_asserting_an_epoch_on_a_key_that_is_already_gone_is_accepted(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    // Neither a record nor entries: nothing is left for a writer that lost the key to destroy, so
    // a deletion retried after its own earlier attempt removed the key can finish.
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    is.set_key_epoch("svc", "api", ns.ns.clone(), key, ShardEpoch(3))
        .await
        .unwrap();
    append_fenced(&is, &ns.ns, key, &[1, 2], Some(ShardEpoch(3)))
        .await
        .unwrap();
    is.delete_with_epoch("svc", "api", ns.ns.clone(), key, Some(ShardEpoch(3)))
        .await
        .unwrap();
    is.delete_with_epoch("svc", "api", ns.ns.clone(), key, Some(ShardEpoch(3)))
        .await
        .expect("a repeated delete of a key that is already gone is accepted");
    is.delete_with_epoch("svc", "api", ns.ns.clone(), KEY2, Some(ShardEpoch(3)))
        .await
        .expect("a delete of a key that was never written is accepted");

    assert!(!is.exists("svc", "api", ns.ns.clone(), key).await.unwrap());
    // Accepting the delete recorded nothing: the old epoch still writes nothing back.
    assert_fenced(
        append_fenced(&is, &ns.ns, key, &[3], Some(ShardEpoch(3))).await,
        3,
        None,
    );
}

#[test]
#[tracing::instrument]
async fn an_unfenced_delete_removes_the_key_and_its_record(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let (first, second) = is.get_two_writers().await;
    let key = KEY1;

    first
        .set_key_epoch("svc", "api", ns.ns.clone(), key, OWNER_EPOCH)
        .await
        .unwrap();
    append_fenced(&first, &ns.ns, key, &[1, 2], Some(OWNER_EPOCH))
        .await
        .unwrap();

    // Asserting nothing, so it does not matter that another writer holds the record.
    second
        .delete_with_epoch("svc", "api", ns.ns.clone(), key, None)
        .await
        .unwrap();

    assert_eq!(
        first
            .length("svc", "api", ns.ns.clone(), key)
            .await
            .unwrap(),
        0
    );
    assert_fenced(
        append_fenced(&first, &ns.ns, key, &[3], Some(OWNER_EPOCH)).await,
        7,
        None,
    );
}

#[test]
#[tracing::instrument]
async fn an_empty_batch_is_accepted_whatever_epoch_it_asserts(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    // Nothing to write is nothing to fence: every backend agrees, stale epoch or not.
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    is.set_key_epoch("svc", "api", ns.ns.clone(), key, ShardEpoch(5))
        .await
        .unwrap();

    append_fenced(&is, &ns.ns, key, &[], Some(ShardEpoch(4)))
        .await
        .expect("an empty batch writes nothing, so it is not refused");
    assert_eq!(
        is.length("svc", "api", ns.ns.clone(), key).await.unwrap(),
        0
    );
}

#[test]
#[tracing::instrument]
async fn a_repeated_id_in_a_staged_batch_is_a_conflict(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
) {
    // A stage is an oplog insert like the visible oplog, in a batch as in a single append: a batch
    // re-sent after an indeterminate write collides on its first id.
    let is = is.get_indexed_storage().await;
    let staged = IndexedStorageNamespace::StagedOpLog {
        owned_agent_id: crate::fresh_owned_agent_id(),
        agent_mode: AgentMode::Durable,
    };
    let key = KEY1;

    append_fenced(&is, &staged, key, &[1, 2], None)
        .await
        .unwrap();

    // Only the classification is asserted: an unfenced Redis batch is a pipeline, and its callers
    // reconcile a partial one by reading it back.
    match append_fenced(&is, &staged, key, &[2, 3], None).await {
        Err(IndexedStorageError::Conflict(_)) => {}
        other => panic!("expected a Conflict, got {other:?}"),
    }
}

#[test]
#[tracing::instrument]
async fn a_failed_batch_leaves_no_partial_write(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    // What makes "the fence is checked once per batch" true rather than "once per entry": a
    // backend that loops single appends would leave the entries before the failure behind.
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    is.set_key_epoch("svc", "api", ns.ns.clone(), key, ShardEpoch(1))
        .await
        .unwrap();
    is.append_many(
        "svc",
        "api",
        "entity",
        &ns.ns,
        key,
        Arc::from([(1, Bytes::from_static(b"a")), (2, Bytes::from_static(b"b"))]),
        Some(ShardEpoch(1)),
    )
    .await
    .unwrap();

    // id 1 already exists, so the second entry of this batch violates the primary key.
    let result = is
        .append_many(
            "svc",
            "api",
            "entity",
            &ns.ns,
            key,
            Arc::from([
                (3, Bytes::from_static(b"c")),
                (1, Bytes::from_static(b"dup")),
                (4, Bytes::from_static(b"d")),
            ]),
            Some(ShardEpoch(1)),
        )
        .await;

    assert!(result.is_err(), "a duplicate id must fail the batch");
    assert_eq!(
        is.length("svc", "api", ns.ns.clone(), key).await.unwrap(),
        2,
        "the failed batch must not have written its first entry"
    );
}

async fn append_three_fenced(
    is: &Arc<dyn IndexedStorage + Send + Sync>,
    ns: &IndexedStorageNamespaces,
    key: &str,
    epoch: u64,
) {
    is.append_many(
        "svc",
        "api",
        "entity",
        &ns.ns,
        key,
        Arc::from([
            (1, Bytes::from_static(b"a")),
            (2, Bytes::from_static(b"b")),
            (3, Bytes::from_static(b"c")),
        ]),
        Some(ShardEpoch(epoch)),
    )
    .await
    .unwrap();
}

#[test]
#[tracing::instrument]
async fn a_trim_with_the_recorded_epoch_removes_the_prefix(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    is.set_key_epoch("svc", "api", ns.ns.clone(), key, OWNER_EPOCH)
        .await
        .unwrap();
    append_three_fenced(&is, ns, key, 7).await;

    is.drop_prefix("svc", "api", ns.ns.clone(), key, 1, Some(OWNER_EPOCH))
        .await
        .unwrap();

    let survivors = is
        .read("svc", "api", "entity", ns.ns.clone(), key, 1, 100)
        .await
        .unwrap();
    assert_eq!(
        survivors.into_iter().map(|(id, _)| id).collect::<Vec<_>>(),
        vec![2, 3]
    );
}

#[test]
#[tracing::instrument]
async fn a_stale_epoch_trim_is_refused_and_removes_nothing(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    is.set_key_epoch("svc", "api", ns.ns.clone(), key, OWNER_EPOCH)
        .await
        .unwrap();
    append_three_fenced(&is, ns, key, 7).await;
    // Another writer takes the key over.
    is.set_key_epoch("svc", "api", ns.ns.clone(), key, TAKEOVER_EPOCH)
        .await
        .unwrap();

    let result = is
        .drop_prefix("svc", "api", ns.ns.clone(), key, 3, Some(OWNER_EPOCH))
        .await;

    assert_fenced(result, 7, Some(8));
    assert_eq!(
        is.length("svc", "api", ns.ns.clone(), key).await.unwrap(),
        3,
        "a refused trim must remove nothing"
    );
}

#[test]
#[tracing::instrument]
async fn a_trim_asserting_an_epoch_on_a_key_without_a_record_is_refused(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    for (id, value) in [(1, b"a"), (2, b"b"), (3, b"c")] {
        put(&*is, ns.ns.clone(), key, id, value.to_vec(), None)
            .await
            .unwrap();
    }

    let result = is
        .drop_prefix("svc", "api", ns.ns.clone(), key, 3, Some(OWNER_EPOCH))
        .await;

    assert_fenced(result, 7, None);
    assert_eq!(
        is.length("svc", "api", ns.ns.clone(), key).await.unwrap(),
        3
    );
}

#[test]
#[tracing::instrument]
async fn an_unfenced_trim_ignores_the_recorded_epoch(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    is.set_key_epoch("svc", "api", ns.ns.clone(), key, TAKEOVER_EPOCH)
        .await
        .unwrap();
    append_three_fenced(&is, ns, key, 8).await;

    is.drop_prefix("svc", "api", ns.ns.clone(), key, 1, None)
        .await
        .unwrap();

    assert_eq!(
        is.length("svc", "api", ns.ns.clone(), key).await.unwrap(),
        2
    );
}

#[test]
#[tracing::instrument]
async fn deleting_an_emptied_key_keeps_its_recorded_epoch(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    is.set_key_epoch("svc", "api", ns.ns.clone(), key, OWNER_EPOCH)
        .await
        .unwrap();
    append_three_fenced(&is, ns, key, 7).await;
    is.drop_prefix("svc", "api", ns.ns.clone(), key, 3, Some(OWNER_EPOCH))
        .await
        .unwrap();

    let deleted = is
        .delete_empty_with_epoch("svc", "api", ns.ns.clone(), key, Some(OWNER_EPOCH))
        .await
        .unwrap();
    assert!(deleted, "an emptied key is deleted");
    assert!(!is.exists("svc", "api", ns.ns.clone(), key).await.unwrap());

    // The record survives: the owner keeps writing, a stale writer is still refused.
    put(
        &*is,
        ns.ns.clone(),
        key,
        4,
        b"d".to_vec(),
        Some(OWNER_EPOCH),
    )
    .await
    .unwrap();
    let stale = put(
        &*is,
        ns.ns.clone(),
        key,
        5,
        b"e".to_vec(),
        Some(ShardEpoch(6)),
    )
    .await;
    assert_fenced(stale, 6, Some(7));
}

#[test]
#[tracing::instrument]
async fn a_key_that_still_holds_entries_is_not_deleted(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    is.set_key_epoch("svc", "api", ns.ns.clone(), key, OWNER_EPOCH)
        .await
        .unwrap();
    append_three_fenced(&is, ns, key, 7).await;

    let deleted = is
        .delete_empty_with_epoch("svc", "api", ns.ns.clone(), key, Some(OWNER_EPOCH))
        .await
        .unwrap();

    assert!(!deleted);
    assert_eq!(
        is.length("svc", "api", ns.ns.clone(), key).await.unwrap(),
        3
    );
}

#[test]
#[tracing::instrument]
async fn a_stale_epoch_delete_of_an_emptied_key_deletes_nothing(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
    #[tagged_as("ns1")] ns: &IndexedStorageNamespaces,
) {
    let is = is.get_indexed_storage().await;
    let key = KEY1;

    is.set_key_epoch("svc", "api", ns.ns.clone(), key, OWNER_EPOCH)
        .await
        .unwrap();
    append_three_fenced(&is, ns, key, 7).await;
    is.drop_prefix("svc", "api", ns.ns.clone(), key, 3, Some(OWNER_EPOCH))
        .await
        .unwrap();
    is.set_key_epoch("svc", "api", ns.ns.clone(), key, TAKEOVER_EPOCH)
        .await
        .unwrap();

    let result = is
        .delete_empty_with_epoch("svc", "api", ns.ns.clone(), key, Some(OWNER_EPOCH))
        .await;

    assert_fenced(result.map(|_| ()), 7, Some(8));
    assert!(
        is.exists("svc", "api", ns.ns.clone(), key).await.unwrap(),
        "a refused delete leaves the emptied key in place"
    );
}

/// A blob fence level no other test writes to.
const BLOB_FENCE_LEVEL: usize = 95;

/// The blob level checks its writer's epoch by trimming its fence up to index 0. The check passes
/// only for exactly the recorded epoch: an absent record, an older and a newer epoch are refused.
/// The record is its own: the compressed level with the same agent and level number does not
/// stand in for it, and a delete takes it.
#[test]
#[tracing::instrument]
async fn the_blob_fence_passes_only_the_recorded_epoch(
    deps: &WorkerExecutorTestDependencies,
    #[dimension(is)] is: &Arc<dyn GetIndexedStorage + Send + Sync>,
) {
    let is = is.get_indexed_storage().await;
    let agent_id = crate::fresh_owned_agent_id();
    let fence = IndexedStorageNamespace::BlobOplogFence {
        owned_agent_id: agent_id.clone(),
        agent_mode: AgentMode::Durable,
        level: BLOB_FENCE_LEVEL,
    };
    let compressed = IndexedStorageNamespace::CompressedOpLog {
        owned_agent_id: agent_id,
        agent_mode: AgentMode::Durable,
        level: BLOB_FENCE_LEVEL,
    };
    let key = crate::fresh_owned_agent_id().storage_key();
    let check = |epoch: u64| {
        let is = is.clone();
        let fence = fence.clone();
        let key = key.clone();
        async move {
            is.drop_prefix("svc", "api", fence, &key, 0, Some(ShardEpoch(epoch)))
                .await
        }
    };

    is.set_key_epoch("svc", "api", compressed, &key, ShardEpoch(6))
        .await
        .unwrap();
    assert_fenced(check(6).await, 6, None);

    is.set_key_epoch("svc", "api", fence.clone(), &key, ShardEpoch(6))
        .await
        .unwrap();
    check(6).await.unwrap();
    assert_fenced(check(5).await, 5, Some(6));
    assert_fenced(check(7).await, 7, Some(6));

    is.delete_with_epoch("svc", "api", fence.clone(), &key, Some(ShardEpoch(6)))
        .await
        .unwrap();
    assert_fenced(check(6).await, 6, None);
}

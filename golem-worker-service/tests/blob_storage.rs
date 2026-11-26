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

use anyhow::Error;
use async_trait::async_trait;
use aws_config::BehaviorVersion;
use aws_config::meta::region::RegionProviderChain;
use aws_sdk_s3::Client;
use aws_sdk_s3::config::Credentials;
use bytes::{BufMut, Bytes, BytesMut};
use futures::{StreamExt, TryStreamExt};
use golem_common::model::account::AccountId;
use golem_common::model::agent::AgentMode;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::{AgentFingerprint, AgentId};
use golem_common::widen_infallible;
use golem_service_base::config::{S3BlobStorageConfig, S3BlobStorageCredentialsConfig};
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::replayable_stream::ReplayableStream;
use golem_service_base::storage::blob::sqlite::SqliteBlobStorage;
use golem_service_base::storage::blob::*;
use golem_service_base::storage::blob::{BlobStorage, BlobStorageNamespace, fs, memory, s3};
use golem_test_framework::components::s3::{DockerRustFs, S3Server};
use pretty_assertions::assert_eq;
use sha2::{Digest, Sha256};
use sqlx::sqlite::SqlitePoolOptions;
use std::collections::BTreeSet;
use std::fmt::Debug;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::time::Duration;
use tempfile::{TempDir, tempdir};
use test_r::{define_matrix_dimension, test, test_dep};
use uuid::Uuid;

test_r::enable!();

#[async_trait]
trait GetBlobStorage: Debug {
    async fn get_blob_storage(&self) -> TestStorage;
}

/// The storage of one test, and the RustFS container that the S3 storage uses while the test
/// runs.
struct TestStorage {
    storage: Arc<dyn BlobStorage + Send + Sync>,
    _s3_server: Option<DockerRustFs>,
}

impl TestStorage {
    fn new(storage: Arc<dyn BlobStorage + Send + Sync>) -> Self {
        Self {
            storage,
            _s3_server: None,
        }
    }
}

impl Deref for TestStorage {
    type Target = Arc<dyn BlobStorage + Send + Sync>;

    fn deref(&self) -> &Self::Target {
        &self.storage
    }
}

struct InMemoryTest;

impl Debug for InMemoryTest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "InMemoryTest")
    }
}

#[async_trait]
impl GetBlobStorage for InMemoryTest {
    async fn get_blob_storage(&self) -> TestStorage {
        TestStorage::new(Arc::new(memory::InMemoryBlobStorage::new()))
    }
}

#[test_dep(scope = PerWorker, tagged_as = "in_memory")]
fn in_memory() -> Arc<dyn GetBlobStorage + Send + Sync> {
    Arc::new(InMemoryTest)
}

struct FsTest {
    dir: TempDir,
    counter: AtomicU32,
}

impl Debug for FsTest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FsTest")
    }
}

#[async_trait]
impl GetBlobStorage for FsTest {
    async fn get_blob_storage(&self) -> TestStorage {
        let counter = self
            .counter
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let path = self.dir.path().join(format!("test-{counter}"));
        TestStorage::new(Arc::new(
            fs::FileSystemBlobStorage::new(&path).await.unwrap(),
        ))
    }
}

#[test_dep(scope = PerWorker, tagged_as = "fs")]
async fn fs() -> Arc<dyn GetBlobStorage + Send + Sync> {
    let dir = tempdir().unwrap();
    let counter = AtomicU32::new(0);
    Arc::new(FsTest { dir, counter })
}

/// An S3 storage on a new RustFS container. With `shared_bucket`, every namespace has the same
/// bucket and the keys hold namespace prefixes. Without it, each namespace has its own bucket, and
/// each level of the compressed oplog too.
struct S3Test {
    prefixed: Option<String>,
    shared_bucket: bool,
}

impl Debug for S3Test {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "S3Test")
    }
}

#[async_trait]
impl GetBlobStorage for S3Test {
    async fn get_blob_storage(&self) -> TestStorage {
        let s3_server = DockerRustFs::new().await;

        let mut config = S3BlobStorageConfig {
            retries: Default::default(),
            region: "us-east-1".to_string(),
            object_prefix: self.prefixed.clone().unwrap_or_default(),
            aws_endpoint_url: Some(s3_server.endpoint()),
            aws_credentials: Some(S3BlobStorageCredentialsConfig::new(
                s3_server.access_key_id(),
                s3_server.secret_access_key(),
                "test",
            )),
            aws_path_style: Some(true),
            compressed_oplog_buckets: vec![
                "oplog-archive-1".to_string(),
                "oplog-archive-2".to_string(),
            ],
            ..std::default::Default::default()
        };
        if self.shared_bucket {
            let bucket = "golem".to_string();
            config.namespace_prefixes = true;
            config.compilation_cache_bucket = bucket.clone();
            config.custom_data_bucket = bucket.clone();
            config.oplog_payload_bucket = bucket.clone();
            config.compressed_oplog_buckets = vec![bucket.clone(), bucket.clone()];
            config.initial_agent_files_bucket = bucket.clone();
            config.components_bucket = bucket.clone();
            config.filesystem_snapshots_bucket = bucket;
        }
        config.validate().unwrap();
        create_buckets(&s3_server, &config).await;
        TestStorage {
            storage: Arc::new(
                s3::S3BlobStorage::new(config, &[s3::S3StartupNamespace::InitialAgentFiles])
                    .await
                    .unwrap(),
            ),
            _s3_server: Some(s3_server),
        }
    }
}

async fn create_buckets(s3_server: &dyn S3Server, config: &S3BlobStorageConfig) {
    let region_provider = RegionProviderChain::default_provider().or_else("us-east-1");
    let creds = Credentials::new(
        s3_server.access_key_id(),
        s3_server.secret_access_key(),
        None,
        None,
        "test",
    );
    let sdk_config = aws_config::defaults(BehaviorVersion::latest())
        .region(region_provider)
        .endpoint_url(s3_server.endpoint())
        .credentials_provider(creds)
        .load()
        .await;

    let client = Client::from_conf(
        aws_sdk_s3::config::Builder::from(&sdk_config)
            .force_path_style(true)
            .build(),
    );
    let buckets = [
        &config.compilation_cache_bucket,
        &config.custom_data_bucket,
        &config.oplog_payload_bucket,
        &config.initial_agent_files_bucket,
        &config.components_bucket,
        &config.filesystem_snapshots_bucket,
    ]
    .into_iter()
    .chain(&config.compressed_oplog_buckets)
    .collect::<BTreeSet<_>>();
    for bucket in buckets {
        client.create_bucket().bucket(bucket).send().await.unwrap();
    }
}

#[test_dep(scope = PerWorker, tagged_as = "s3")]
async fn s3() -> Arc<dyn GetBlobStorage + Send + Sync> {
    Arc::new(S3Test {
        prefixed: None,
        shared_bucket: false,
    })
}

#[test_dep(scope = PerWorker, tagged_as = "s3_prefixed")]
async fn s3_prefixed() -> Arc<dyn GetBlobStorage + Send + Sync> {
    Arc::new(S3Test {
        prefixed: Some("random-prefix".to_string()),
        shared_bucket: false,
    })
}

#[test_dep(scope = PerWorker, tagged_as = "s3_shared_bucket")]
async fn s3_shared_bucket() -> Arc<dyn GetBlobStorage + Send + Sync> {
    Arc::new(S3Test {
        prefixed: None,
        shared_bucket: true,
    })
}

#[test_dep(scope = PerWorker, tagged_as = "s3_shared_bucket_prefixed")]
async fn s3_shared_bucket_prefixed() -> Arc<dyn GetBlobStorage + Send + Sync> {
    Arc::new(S3Test {
        prefixed: Some("random-prefix".to_string()),
        shared_bucket: true,
    })
}

struct SqliteTest;

impl Debug for SqliteTest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SqliteTest")
    }
}

#[async_trait]
impl GetBlobStorage for SqliteTest {
    async fn get_blob_storage(&self) -> TestStorage {
        let sqlx_pool_sqlite = SqlitePoolOptions::new()
            .min_connections(10)
            .max_connections(10)
            .connect("sqlite::memory:")
            .await
            .expect("Cannot create db options");

        let pool = SqlitePool::new(sqlx_pool_sqlite.clone(), sqlx_pool_sqlite.clone());
        TestStorage::new(Arc::new(SqliteBlobStorage::new(pool).await.unwrap()))
    }
}

#[test_dep(scope = PerWorker, tagged_as = "sqlite")]
async fn sqlite() -> Arc<dyn GetBlobStorage + Send + Sync> {
    Arc::new(SqliteTest)
}

#[test_dep(scope = PerWorker, tagged_as = "cc")]
fn compilation_cache() -> BlobStorageNamespace {
    BlobStorageNamespace::CompilationCache
}

#[test_dep(scope = PerWorker, tagged_as = "co")]
fn compressed_oplog() -> BlobStorageNamespace {
    BlobStorageNamespace::CompressedOplog {
        environment_id: EnvironmentId(
            Uuid::parse_str("4c8c5ff4-2a42-4e81-ac48-e63005f609fd").unwrap(),
        ),
        type_tag: Uuid::new_v4().as_u128() as u32,
        agent_mode: AgentMode::Durable,
        level: 0,
    }
}

#[test_dep(scope = PerWorker, tagged_as = "cs")]
fn custom_storage() -> BlobStorageNamespace {
    BlobStorageNamespace::CustomStorage {
        environment_id: EnvironmentId(
            Uuid::parse_str("4c8c5ff4-2a42-4e81-ac48-e63005f609fd").unwrap(),
        ),
    }
}

/// The agent of [`filesystem_snapshots`] and [`other_incarnation`].
fn snapshot_agent() -> AgentId {
    AgentId::from_parts(7, 0x2a)
}

/// The filesystem snapshots of one incarnation of one agent.
#[test_dep(scope = PerWorker, tagged_as = "fss")]
fn filesystem_snapshots() -> BlobStorageNamespace {
    filesystem_snapshots_of(
        "4c8c5ff4-2a42-4e81-ac48-e63005f609fd",
        snapshot_agent(),
        "5f1d6a2b-0c3e-4a7b-9d1f-6e2a3b4c5d6e",
    )
}

/// The filesystem snapshots namespace of the incarnation `fingerprint` of the agent `agent_id` in
/// the environment `environment`.
fn filesystem_snapshots_of(
    environment: &str,
    agent_id: AgentId,
    fingerprint: &str,
) -> BlobStorageNamespace {
    BlobStorageNamespace::FilesystemSnapshots {
        environment_id: EnvironmentId(Uuid::parse_str(environment).unwrap()),
        agent_id,
        fingerprint: AgentFingerprint(Uuid::parse_str(fingerprint).unwrap()),
    }
}

// The in-memory backend stands in for S3 in the tests of other crates, and a deployment can keep
// its blobs on any of the backends, so every backend must give the same answer.
define_matrix_dimension!(storage: Arc<dyn GetBlobStorage + Send + Sync> -> "in_memory", "fs", "s3", "s3_prefixed", "sqlite");
define_matrix_dimension!(ns: BlobStorageNamespace -> "cc", "co", "cs");
define_matrix_dimension!(s3_storage: Arc<dyn GetBlobStorage + Send + Sync> -> "s3", "s3_prefixed", "s3_shared_bucket");
// The separation of the namespaces must hold on every backend, and on S3 with a bucket of each
// namespace and with one bucket of all namespaces.
define_matrix_dimension!(layout_storage: Arc<dyn GetBlobStorage + Send + Sync> -> "in_memory", "fs", "s3", "s3_shared_bucket", "s3_shared_bucket_prefixed", "sqlite");

/// The paths that are at the root of a namespace, because none of them has a name in it.
const ROOT_PATHS: [&str; 4] = ["", ".", "./", "././"];

#[test]
#[test_r::timeout("120s")]
async fn s3_list_blobs_below_ignores_directory_markers(
    #[tagged_as("s3")] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[tagged_as("cs")] namespace: &BlobStorageNamespace,
) {
    test_s3_list_blobs_below_ignores_directory_markers(test, namespace).await;
}

#[test]
#[test_r::timeout("120s")]
async fn prefixed_s3_list_blobs_below_ignores_directory_markers(
    #[tagged_as("s3_prefixed")] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[tagged_as("cs")] namespace: &BlobStorageNamespace,
) {
    test_s3_list_blobs_below_ignores_directory_markers(test, namespace).await;
}

async fn test_s3_list_blobs_below_ignores_directory_markers(
    test: &Arc<dyn GetBlobStorage + Send + Sync>,
    namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let root = Path::new("recursive-list");
    storage
        .create_dir("recursive_list", "create-root", namespace.clone(), root)
        .await
        .unwrap();
    storage
        .create_dir(
            "recursive_list",
            "create-explicit",
            namespace.clone(),
            &root.join("explicit"),
        )
        .await
        .unwrap();
    storage
        .put_raw(
            "recursive_list",
            "put-explicit",
            namespace.clone(),
            &root.join("explicit/object"),
            &[1, 2, 3],
        )
        .await
        .unwrap();
    storage
        .put_raw(
            "recursive_list",
            "put-implicit",
            namespace.clone(),
            &root.join("implicit/deep/object"),
            &[4, 5, 6, 7],
        )
        .await
        .unwrap();

    let mut blobs = storage
        .list_blobs_below("recursive_list", "list", namespace.clone(), root)
        .await
        .unwrap()
        .into_iter()
        .map(|blob| (blob.path.to_path_buf(), blob.size))
        .collect::<Vec<_>>();
    blobs.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(
        blobs,
        vec![
            (root.join("explicit/object"), 3),
            (root.join("implicit/deep/object"), 4),
        ]
    );

    let mut explicit_entries = storage
        .list_dir(
            "recursive_list",
            "list-explicit",
            namespace.clone(),
            &root.join("explicit"),
        )
        .await
        .unwrap();
    explicit_entries.sort();
    assert_eq!(explicit_entries, vec![root.join("explicit/object")]);
}

#[test]
#[test_r::timeout("120s")]
async fn bounded_initial_file_ranges(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
) {
    let storage = test.get_blob_storage().await;
    let namespace = BlobStorageNamespace::InitialAgentFiles {
        environment_id: EnvironmentId::new(),
    };
    let path = Path::new("range-test");
    let size = BLOB_STREAM_CHUNK_SIZE * 35 + 19;
    let data: Vec<u8> = (0..size)
        .map(|i| ((i * 17 + i / 251) % 256) as u8)
        .collect();
    assert!(
        storage
            .get_range_stream("range", "missing", namespace.clone(), path, 0, 1)
            .await
            .unwrap()
            .is_none()
    );
    storage
        .put_raw("range", "put", namespace.clone(), path, &data)
        .await
        .unwrap();
    for (offset, length) in [
        (0, size),
        (size - 23, 17),
        (BLOB_STREAM_CHUNK_SIZE - 3, 11),
        (0, 0),
        (size, 0),
    ] {
        let opened = storage
            .get_range_stream(
                "range",
                "read",
                namespace.clone(),
                path,
                offset as u64,
                length as u64,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(opened.total_size, size as u64);
        let mut stream = opened.stream;
        let mut consumed = 0;
        while let Some(chunk) = stream.try_next().await.unwrap() {
            assert!(!chunk.is_empty());
            assert!(chunk.len() <= BLOB_STREAM_CHUNK_SIZE);
            assert_eq!(
                &chunk[..],
                &data[offset + consumed..offset + consumed + chunk.len()]
            );
            consumed += chunk.len();
        }
        assert_eq!(consumed, length);
    }
    for (offset, length) in [
        (size as u64, 1),
        (size as u64 + 1, 0),
        (0, size as u64 + 1),
        (u64::MAX, 2),
    ] {
        assert!(
            storage
                .get_range_stream("range", "invalid", namespace.clone(), path, offset, length)
                .await
                .is_err()
        );
    }
    let other = BlobStorageNamespace::InitialAgentFiles {
        environment_id: EnvironmentId::new(),
    };
    assert!(
        storage
            .get_range_stream("range", "other-env", other, path, 0, 1)
            .await
            .unwrap()
            .is_none()
    );
    // Dropping an unconsumed reader must release resources, including a SQLite connection.
    drop(
        storage
            .get_range_stream("range", "drop", namespace.clone(), path, 0, size as u64)
            .await
            .unwrap(),
    );
    storage
        .put_raw("range", "empty", namespace.clone(), Path::new("empty"), &[])
        .await
        .unwrap();
    let mut empty = storage
        .get_range_stream(
            "range",
            "empty",
            namespace.clone(),
            Path::new("empty"),
            0,
            0,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(empty.total_size, 0);
    assert!(empty.stream.try_next().await.unwrap().is_none());
    assert!(
        storage
            .get_range_stream(
                "range",
                "empty-invalid",
                namespace,
                Path::new("empty"),
                0,
                1
            )
            .await
            .is_err()
    );
}

#[test]
#[test_r::timeout("30s")]
async fn sqlite_range_drop_releases_pinned_connection() {
    let dir = tempdir().unwrap();
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(dir.path().join("blobs.db"))
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    let write_pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    let storage = SqliteBlobStorage::new(SqlitePool::new(pool.clone(), write_pool))
        .await
        .unwrap();
    let namespace = BlobStorageNamespace::InitialAgentFiles {
        environment_id: EnvironmentId::new(),
    };
    let path = Path::new("large");
    storage
        .put_raw(
            "range",
            "put",
            namespace.clone(),
            path,
            &vec![7; BLOB_STREAM_CHUNK_SIZE * 8],
        )
        .await
        .unwrap();
    let mut stream = storage
        .get_range_stream(
            "range",
            "read",
            namespace.clone(),
            path,
            0,
            (BLOB_STREAM_CHUNK_SIZE * 8) as u64,
        )
        .await
        .unwrap()
        .unwrap()
        .stream;
    assert_eq!(
        stream.try_next().await.unwrap().unwrap(),
        Bytes::from(vec![7; BLOB_STREAM_CHUNK_SIZE])
    );
    assert_eq!(pool.num_idle(), 0);
    tokio::time::timeout(
        Duration::from_secs(5),
        storage.put_raw(
            "range",
            "overwrite",
            namespace.clone(),
            path,
            &vec![9; BLOB_STREAM_CHUNK_SIZE * 8],
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let mut remaining = 0;
    while let Some(chunk) = stream.try_next().await.unwrap() {
        assert!(
            chunk.iter().all(|byte| *byte == 7),
            "reader must retain its old WAL snapshot"
        );
        remaining += chunk.len();
    }
    assert_eq!(remaining, BLOB_STREAM_CHUNK_SIZE * 7);
    let mut stream = storage
        .get_range_stream(
            "range",
            "new-snapshot",
            namespace,
            path,
            0,
            (BLOB_STREAM_CHUNK_SIZE * 8) as u64,
        )
        .await
        .unwrap()
        .unwrap()
        .stream;
    assert_eq!(
        stream.try_next().await.unwrap().unwrap(),
        Bytes::from(vec![9; BLOB_STREAM_CHUNK_SIZE])
    );
    assert_eq!(pool.num_idle(), 0);
    drop(stream);
    let connection = tokio::time::timeout(Duration::from_secs(5), pool.acquire())
        .await
        .unwrap()
        .unwrap();
    drop(connection);
}

#[test]
#[ignore = "SQLite allocator counters are process-global; run this test alone with --ignored"]
#[test_r::timeout("60s")]
async fn sqlite_range_native_memory_is_bounded() {
    let dir = tempdir().unwrap();
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(dir.path().join("blobs.db"))
        .create_if_missing(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    let storage = SqliteBlobStorage::new(SqlitePool::new(pool.clone(), pool.clone()))
        .await
        .unwrap();
    let environment_id = EnvironmentId::new();
    let total: i64 = 32 * 1024 * 1024;
    sqlx::query("PRAGMA cache_size = -512")
        .execute(&pool)
        .await
        .unwrap();
    let block = Bytes::from(vec![42; BLOB_STREAM_CHUNK_SIZE]);
    let blocks = total as usize / block.len();
    let mut hash = Sha256::new();
    for _ in 0..blocks {
        hash.update(&block);
    }
    let digest = format!("sha256:{:x}", hash.finalize());
    // SAFETY: This test runs alone with process-global SQLite allocator counters.
    let baseline = unsafe {
        libsqlite3_sys::sqlite3_memory_highwater(1);
        libsqlite3_sys::sqlite3_memory_used()
    };
    let input = futures::stream::iter((0..blocks).map(|_| Ok(block.clone()))).boxed();
    let (_, outcome) = storage.store_published_blob(&digest, input).await.unwrap();
    assert_eq!(outcome, PutIfAbsent::Written);
    let mut output = storage.read_published_blob(&digest).await.unwrap().unwrap();
    let mut hash = Sha256::new();
    while let Some(chunk) = output.try_next().await.unwrap() {
        assert!(chunk.len() <= BLOB_STREAM_CHUNK_SIZE);
        hash.update(chunk);
    }
    assert_eq!(format!("sha256:{:x}", hash.finalize()), digest);
    let growth = unsafe { libsqlite3_sys::sqlite3_memory_highwater(0) } - baseline;
    assert!(
        growth < 4 * 1024 * 1024,
        "SQLite allocated {growth} bytes for a {total}-byte published blob"
    );
    sqlx::query("INSERT INTO blob_storage (namespace, parent, name, value, size) VALUES (?, '', 'large', zeroblob(?), ?)")
        .bind(format!("initial_agent_files-{environment_id}")).bind(total).bind(total).execute(&pool).await.unwrap();
    for (offset, length) in [(total as u64 - 19, 13), (0, total as u64)] {
        // SAFETY: SQLite's allocator counters are thread-safe. This ignored test runs
        // alone so allocations from unrelated database tests cannot skew the peak.
        let baseline = unsafe { libsqlite3_sys::sqlite3_memory_used() };
        unsafe {
            libsqlite3_sys::sqlite3_memory_highwater(1);
        }
        let mut opened = storage
            .get_range_stream(
                "range",
                "memory",
                BlobStorageNamespace::InitialAgentFiles { environment_id },
                Path::new("large"),
                offset,
                length,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(opened.total_size, total as u64);
        let mut consumed = 0;
        while let Some(chunk) = opened.stream.try_next().await.unwrap() {
            assert!(chunk.len() <= BLOB_STREAM_CHUNK_SIZE);
            assert!(chunk.iter().all(|byte| *byte == 0));
            consumed += chunk.len() as u64;
        }
        assert_eq!(consumed, length);
        let growth = unsafe { libsqlite3_sys::sqlite3_memory_highwater(0) } - baseline;
        assert!(
            growth < 4 * 1024 * 1024,
            "SQLite allocated {growth} bytes for a {length}-byte range"
        );
    }
    pool.close().await;
}

#[test]
#[tracing::instrument]
async fn get_put_get_root(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    let path = Path::new("test-path");
    let data = Bytes::from("test-data").to_vec();

    let result1 = storage
        .get_raw("get_put_get_root", "get-raw", namespace.clone(), path)
        .await
        .unwrap();

    storage
        .put_raw(
            "get_put_get_root",
            "put-raw",
            namespace.clone(),
            path,
            &data,
        )
        .await
        .unwrap();

    let result2 = storage
        .get_raw("get_put_get_root", "get-raw-2", namespace.clone(), path)
        .await
        .unwrap();

    assert_eq!(result1, None);
    assert_eq!(result2, Some(data));
}

#[test]
#[tracing::instrument]
async fn get_put_get_new_dir(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    let path = Path::new("non-existing-dir/test-path");
    let data = Bytes::from("test-data").to_vec();

    let result1 = storage
        .get_raw("get_put_get_new_dir", "get-raw", namespace.clone(), path)
        .await
        .unwrap();

    storage
        .put_raw(
            "get_put_get_new_dir",
            "put-raw",
            namespace.clone(),
            path,
            &data,
        )
        .await
        .unwrap();

    let result2 = storage
        .get_raw("get_put_get_new_dir", "get-raw-2", namespace.clone(), path)
        .await
        .unwrap();

    assert_eq!(result1, None);
    assert_eq!(result2, Some(data));
}

#[test]
#[tracing::instrument]
async fn get_put_get_new_dir_streaming(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    let path = Path::new("non-existing-dir/test-path");

    let result1 = storage
        .get_stream("get_put_get_new_dir", "get-raw", namespace.clone(), path)
        .await
        .unwrap();

    let mut data = BytesMut::new();
    for n in 1..(10 * 1024 * 1024) {
        data.put_u8((n % 100) as u8);
    }
    let data = data.freeze().to_vec();

    let stream = (&data)
        .map_item(|i| i.map_err(widen_infallible))
        .map_error(widen_infallible)
        .erased();

    storage
        .put_stream(
            "get_put_get_new_dir",
            "put-raw",
            namespace.clone(),
            path,
            &stream,
        )
        .await
        .unwrap();

    let result2 = storage
        .get_stream("get_put_get_new_dir", "get-raw-2", namespace.clone(), path)
        .await
        .unwrap()
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .concat();

    assert!(result1.is_none());
    assert_eq!(result2, data.to_vec());
}

#[test]
async fn published_package_blob_is_verified_and_created_once(
    #[dimension(layout_storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
) {
    let storage = test.get_blob_storage().await;
    let bytes = vec![42; 3 * BLOB_STREAM_CHUNK_SIZE + 17];
    let digest = format!("sha256:{:x}", Sha256::digest(&bytes));
    let input = || {
        futures::stream::iter(
            bytes
                .chunks(BLOB_STREAM_CHUNK_SIZE)
                .map(|chunk| Ok(Bytes::copy_from_slice(chunk))),
        )
        .boxed()
    };
    let bad_input = || futures::stream::iter([Ok(Bytes::from_static(b"wrong"))]).boxed();

    assert!(
        storage
            .store_published_blob(&digest, bad_input())
            .await
            .is_err()
    );
    assert!(
        storage
            .read_published_blob(&digest)
            .await
            .unwrap()
            .is_none()
    );
    let (first, second) = tokio::join!(
        storage.store_published_blob(&digest, input()),
        storage.store_published_blob(&digest, input()),
    );
    let (_, first) = first.unwrap();
    let (_, second) = second.unwrap();
    assert_ne!(first, second);
    assert!(
        storage
            .store_published_blob(&digest, bad_input())
            .await
            .is_err()
    );
    let mut output = storage.read_published_blob(&digest).await.unwrap().unwrap();
    let mut hash = Sha256::new();
    let mut chunks = 0;
    while let Some(chunk) = output.try_next().await.unwrap() {
        chunks += 1;
        hash.update(chunk);
    }
    assert!(
        chunks > 1,
        "The backend returned the entire object as one chunk"
    );
    assert_eq!(format!("sha256:{:x}", hash.finalize()), digest);
    let source = Path::new(digest.strip_prefix("sha256:").unwrap());
    let destination = BlobStorageNamespace::ComponentUploads {
        account_id: AccountId::new(),
    };
    let path = Path::new("copied-package");
    storage
        .copy_between(
            "test",
            "copy",
            BlobStorageNamespace::PublishedBlobs,
            source,
            destination.clone(),
            path,
        )
        .await
        .unwrap();
    assert_eq!(
        storage
            .get_raw("test", "get", destination, path)
            .await
            .unwrap()
            .unwrap(),
        bytes
    );
}

#[test]
async fn published_package_blob_rejects_generic_mutation() {
    let storage = memory::InMemoryBlobStorage::new();
    let bytes = Bytes::from_static(b"verified bytes");
    let hex = format!("{:x}", Sha256::digest(&bytes));
    let path = Path::new(&hex);
    let digest = format!("sha256:{hex}");
    let published = BlobStorageNamespace::PublishedBlobs;
    let other = BlobStorageNamespace::ComponentUploads {
        account_id: AccountId::new(),
    };
    let target = Path::new("other");
    let stream = vec![1]
        .map_item(|item| item.map_err(widen_infallible))
        .map_error(widen_infallible)
        .erased();
    let label = "published_blobs_test";
    let (_, outcome) = storage
        .store_published_blob(&digest, futures::stream::iter([Ok(bytes)]).boxed())
        .await
        .unwrap();
    assert_eq!(outcome, PutIfAbsent::Written);
    storage
        .put_raw(label, "seed", other.clone(), target, b"overwrite")
        .await
        .unwrap();

    assert!(
        storage
            .put_raw(label, "put", published.clone(), path, b"overwrite")
            .await
            .is_err()
    );
    assert!(
        storage
            .put_raw_if_absent(
                label,
                "put_if_absent",
                published.clone(),
                target,
                b"overwrite"
            )
            .await
            .is_err()
    );
    assert!(
        storage
            .put_stream(label, "put_stream", published.clone(), path, &stream)
            .await
            .is_err()
    );
    assert!(
        storage
            .create_dir(label, "mkdir", published.clone(), target)
            .await
            .is_err()
    );
    assert!(
        storage
            .delete_dir(label, "rmdir", published.clone(), Path::new("."))
            .await
            .is_err()
    );
    assert!(
        storage
            .delete(label, "delete", published.clone(), path)
            .await
            .is_err()
    );
    assert!(
        storage
            .delete_many(
                label,
                "delete_many",
                published.clone(),
                &[path.to_path_buf()]
            )
            .await
            .is_err()
    );
    assert!(
        storage
            .copy(label, "copy", published.clone(), path, target)
            .await
            .is_err()
    );
    assert!(
        storage
            .copy_between(
                label,
                "copy_between",
                other,
                target,
                published.clone(),
                path
            )
            .await
            .is_err()
    );
    assert!(
        storage
            .r#move(label, "move", published, path, target)
            .await
            .is_err()
    );
    assert!(
        storage
            .read_published_blob(&digest)
            .await
            .unwrap()
            .is_some()
    );
}

#[test]
async fn published_package_blob_streams_large_archive() {
    let root = tempdir().unwrap();
    let storage = fs::FileSystemBlobStorage::new(root.path()).await.unwrap();
    // The 256 MiB input never exists as a single buffer, even in the test fixture.
    let block = Bytes::from(vec![0x4a; BLOB_STREAM_CHUNK_SIZE]);
    let block_count = 4096;
    let mut expected = Sha256::new();
    for _ in 0..block_count {
        expected.update(&block);
    }
    let digest = format!("sha256:{:x}", expected.finalize());
    let input = futures::stream::iter((0..block_count).map(|_| Ok(block.clone()))).boxed();
    let (_, result) = storage.store_published_blob(&digest, input).await.unwrap();
    assert_eq!(result, PutIfAbsent::Written);
    let mut read = storage.read_published_blob(&digest).await.unwrap().unwrap();
    let mut actual = Sha256::new();
    while let Some(chunk) = read.try_next().await.unwrap() {
        assert!(chunk.len() <= BLOB_STREAM_CHUNK_SIZE);
        actual.update(chunk);
    }
    assert_eq!(format!("sha256:{:x}", actual.finalize()), digest);
}

#[test]
#[tracing::instrument]
async fn create_delete_exists_dir(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    let path = Path::new("test-dir");

    let result1 = storage
        .exists(
            "create_delete_exists_dir",
            "exists",
            namespace.clone(),
            path,
        )
        .await
        .unwrap();
    storage
        .create_dir(
            "create_delete_exists_dir",
            "create-dir",
            namespace.clone(),
            path,
        )
        .await
        .unwrap();
    let result2 = storage
        .exists(
            "create_delete_exists_dir",
            "exists-2",
            namespace.clone(),
            path,
        )
        .await
        .unwrap();
    let delete_result1 = storage
        .delete_dir(
            "create_delete_exists_dir",
            "delete-dir",
            namespace.clone(),
            path,
        )
        .await
        .unwrap()
        .is_some();
    let result3 = storage
        .exists(
            "create_delete_exists_dir",
            "exists-3",
            namespace.clone(),
            path,
        )
        .await
        .unwrap();
    let delete_result2 = storage
        .delete_dir(
            "create_delete_exists_dir",
            "delete-dir",
            namespace.clone(),
            path,
        )
        .await
        .unwrap()
        .is_some();

    assert_eq!(result1, ExistsResult::DoesNotExist);
    assert_eq!(result2, ExistsResult::Directory);
    assert_eq!(result3, ExistsResult::DoesNotExist);
    assert_eq!(delete_result1, true);
    assert_eq!(delete_result2, false);
}

#[test]
#[tracing::instrument]
async fn create_delete_exists_dir_and_file(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    let path = Path::new("test-dir");

    let result1 = storage
        .exists(
            "create_delete_exists_dir_and_file",
            "exists",
            namespace.clone(),
            path,
        )
        .await
        .unwrap();
    storage
        .create_dir(
            "create_delete_exists_dir_and_file",
            "create-dir",
            namespace.clone(),
            path,
        )
        .await
        .unwrap();
    storage
        .put_raw(
            "create_delete_exists_dir_and_file",
            "put-raw",
            namespace.clone(),
            &join_blob_path("test-dir", "test-file").unwrap(),
            &Bytes::from("test-data"),
        )
        .await
        .unwrap();
    let result2 = storage
        .exists(
            "create_delete_exists_dir_and_file",
            "exists-2",
            namespace.clone(),
            path,
        )
        .await
        .unwrap();
    let result3 = storage
        .exists(
            "create_delete_exists_dir_and_file",
            "exists-3",
            namespace.clone(),
            &join_blob_path("test-dir", "test-file").unwrap(),
        )
        .await
        .unwrap();
    storage
        .delete_dir(
            "create_delete_exists_dir_and_file",
            "delete-dir",
            namespace.clone(),
            path,
        )
        .await
        .unwrap();
    let result4 = storage
        .exists(
            "create_delete_exists_dir_and_file",
            "exists-4",
            namespace.clone(),
            path,
        )
        .await
        .unwrap();

    assert_eq!(result1, ExistsResult::DoesNotExist);
    assert_eq!(result2, ExistsResult::Directory);
    assert_eq!(result3, ExistsResult::File);
    assert_eq!(result4, ExistsResult::DoesNotExist);
}

#[test]
#[tracing::instrument]
async fn in_memory_prefix_sibling_does_not_hide_descendants(
    #[tagged_as("in_memory")] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    storage
        .put_raw(
            "in_memory_prefix_sibling_does_not_hide_descendants",
            "put-sibling",
            namespace.clone(),
            Path::new("a-/blob"),
            b"data",
        )
        .await
        .unwrap();
    storage
        .put_raw(
            "in_memory_prefix_sibling_does_not_hide_descendants",
            "put-descendant",
            namespace.clone(),
            Path::new("a/b/blob"),
            b"data",
        )
        .await
        .unwrap();

    assert_eq!(
        storage
            .exists(
                "in_memory_prefix_sibling_does_not_hide_descendants",
                "exists",
                namespace.clone(),
                Path::new("a"),
            )
            .await
            .unwrap(),
        ExistsResult::Directory
    );
    storage
        .create_dir(
            "in_memory_prefix_sibling_does_not_hide_descendants",
            "create-dir",
            namespace.clone(),
            Path::new("a"),
        )
        .await
        .unwrap();
    assert!(
        storage
            .delete_dir(
                "in_memory_prefix_sibling_does_not_hide_descendants",
                "delete-dir",
                namespace.clone(),
                Path::new("a"),
            )
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        storage
            .get_raw(
                "in_memory_prefix_sibling_does_not_hide_descendants",
                "get-deleted",
                namespace.clone(),
                Path::new("a/b/blob"),
            )
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        storage
            .get_raw(
                "in_memory_prefix_sibling_does_not_hide_descendants",
                "get-sibling",
                namespace.clone(),
                Path::new("a-/blob"),
            )
            .await
            .unwrap(),
        Some(b"data".to_vec())
    );
}

#[test]
#[tracing::instrument]
async fn list_dir(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    let path = Path::new("test-dir");
    storage
        .create_dir("list_dir", "create-dir", namespace.clone(), path)
        .await
        .unwrap();
    storage
        .put_raw(
            "list_dir",
            "put-raw",
            namespace.clone(),
            &join_blob_path("test-dir", "test-file1").unwrap(),
            &Bytes::from("test-data1"),
        )
        .await
        .unwrap();
    storage
        .put_raw(
            "list_dir",
            "put-raw",
            namespace.clone(),
            &join_blob_path("test-dir", "test-file2").unwrap(),
            &Bytes::from("test-data2"),
        )
        .await
        .unwrap();
    storage
        .create_dir(
            "list_dir",
            "create-dir",
            namespace.clone(),
            &join_blob_path("test-dir", "inner-dir").unwrap(),
        )
        .await
        .unwrap();
    let mut entries = storage
        .list_dir("list_dir", "entries", namespace.clone(), path)
        .await
        .unwrap();

    entries.sort();

    assert_eq!(
        entries,
        vec![
            Path::new("test-dir/inner-dir").to_path_buf(),
            Path::new("test-dir/test-file1").to_path_buf(),
            Path::new("test-dir/test-file2").to_path_buf(),
        ]
    );
}

#[test]
#[tracing::instrument]
async fn delete_many(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    let path = Path::new("test-dir");
    storage
        .create_dir("list_dir", "create-dir", namespace.clone(), path)
        .await
        .unwrap();
    storage
        .put_raw(
            "delete_many",
            "put-raw",
            namespace.clone(),
            &join_blob_path("test-dir", "test-file1").unwrap(),
            &Bytes::from("test-data1"),
        )
        .await
        .unwrap();
    storage
        .put_raw(
            "delete_many",
            "put-raw",
            namespace.clone(),
            &join_blob_path("test-dir", "test-file2").unwrap(),
            &Bytes::from("test-data2"),
        )
        .await
        .unwrap();
    storage
        .put_raw(
            "delete_many",
            "put-raw",
            namespace.clone(),
            &join_blob_path("test-dir", "test-file3").unwrap(),
            &Bytes::from("test-data3"),
        )
        .await
        .unwrap();
    storage
        .create_dir(
            "delete_many",
            "create-dir",
            namespace.clone(),
            &join_blob_path("test-dir", "inner-dir").unwrap(),
        )
        .await
        .unwrap();
    storage
        .delete_many(
            "delete_many",
            "delete-many",
            namespace.clone(),
            &[
                join_blob_path("test-dir", "test-file1").unwrap(),
                join_blob_path("test-dir", "test-file3").unwrap(),
            ],
        )
        .await
        .unwrap();

    let mut entries = storage
        .list_dir("delete_many", "entries", namespace.clone(), path)
        .await
        .unwrap();

    entries.sort();

    assert_eq!(
        entries,
        vec![
            Path::new("test-dir/inner-dir").to_path_buf(),
            Path::new("test-dir/test-file2").to_path_buf(),
        ]
    );
}

#[test]
#[tracing::instrument]
async fn delete_many_reads_every_path_before_it_removes_a_blob(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    // The S3 backend makes the key of every path before it sends a request, so a path that
    // breaks a rule of a name removes no blob there. A backend that removes the blob of one
    // path at a time has to give the same answer, because the in-memory backend stands in for
    // S3 in the tests of other crates. The good path comes first, so a backend that reads each
    // path only when it removes its blob removes that blob and then gives the error.
    let storage = test.get_blob_storage().await;
    let label = "delete_many_reads_every_path_before_it_removes_a_blob";
    let good = Path::new("good");
    let bad = Path::new("../bad");

    storage
        .put_raw(label, "put-raw", namespace.clone(), good, b"payload")
        .await
        .unwrap();

    let rule = storage
        .delete_many(
            label,
            "delete-many",
            namespace.clone(),
            &[good.to_path_buf(), bad.to_path_buf()],
        )
        .await
        .err()
        .and_then(name_error);

    assert_eq!(
        (
            rule,
            storage
                .get_raw(label, "get-raw", namespace.clone(), good)
                .await
                .unwrap()
        ),
        (
            Some(BlobNameError::ParentDir {
                path: bad.to_path_buf()
            }),
            Some(b"payload".to_vec())
        )
    );
}

#[test]
#[tracing::instrument]
async fn list_dir_root(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    storage
        .put_raw(
            "list_dir_root",
            "put-raw",
            namespace.clone(),
            Path::new("test-file1"),
            &Bytes::from("test-data1"),
        )
        .await
        .unwrap();
    storage
        .put_raw(
            "list_dir_root",
            "put-raw-2",
            namespace.clone(),
            Path::new("test-file2"),
            &Bytes::from("test-data2"),
        )
        .await
        .unwrap();
    storage
        .create_dir(
            "list_dir_root",
            "create-dir",
            namespace.clone(),
            Path::new("inner-dir"),
        )
        .await
        .unwrap();
    let mut entries = storage
        .list_dir(
            "list_dir_root",
            "list-dir",
            namespace.clone(),
            Path::new(""),
        )
        .await
        .unwrap();

    entries.sort();

    assert_eq!(
        entries,
        vec![
            Path::new("inner-dir").to_path_buf(),
            Path::new("test-file1").to_path_buf(),
            Path::new("test-file2").to_path_buf(),
        ]
    );
}

#[test]
#[tracing::instrument]
async fn list_dir_root_only_subdirs(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    storage
        .create_dir(
            "list_dir_root",
            "create-dir",
            namespace.clone(),
            Path::new("inner-dir1"),
        )
        .await
        .unwrap();
    storage
        .create_dir(
            "list_dir_root",
            "create-dir",
            namespace.clone(),
            Path::new("inner-dir2"),
        )
        .await
        .unwrap();

    storage
        .put_raw(
            "list_dir_root",
            "put-raw",
            namespace.clone(),
            Path::new("inner-dir1/test-file1"),
            &Bytes::from("test-data1"),
        )
        .await
        .unwrap();
    storage
        .put_raw(
            "list_dir_root",
            "put-raw-2",
            namespace.clone(),
            Path::new("inner-dir2/test-file2"),
            &Bytes::from("test-data2"),
        )
        .await
        .unwrap();
    let mut entries = storage
        .list_dir(
            "list_dir_root",
            "list-dir",
            namespace.clone(),
            Path::new(""),
        )
        .await
        .unwrap();

    entries.sort();

    assert_eq!(
        entries,
        vec![
            Path::new("inner-dir1").to_path_buf(),
            Path::new("inner-dir2").to_path_buf(),
        ]
    );
}

#[test]
#[tracing::instrument]
async fn list_dir_gives_a_created_directory_below_the_path_at_any_depth(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    // Each backend keeps a record of a directory that `create_dir` made: a key in memory, a marker
    // object on S3, a row in SQLite and a marker file on the filesystem. Each of them reads every
    // such record below the path, so a directory two names below the path is in the list with
    // both names. A directory that only holds blobs has no record, so `dir/blobs` is not in the
    // list, and neither is the blob that is below it.
    let storage = test.get_blob_storage().await;

    storage
        .create_dir(
            "list_dir_gives_a_created_directory_below_the_path_at_any_depth",
            "create-dir",
            namespace.clone(),
            Path::new("dir/sub/deep"),
        )
        .await
        .unwrap();
    put_blobs(
        &storage,
        namespace,
        &[("dir/blob", 1), ("dir/blobs/nested", 1)],
    )
    .await;

    let mut entries = storage
        .list_dir(
            "list_dir_gives_a_created_directory_below_the_path_at_any_depth",
            "list-dir",
            namespace.clone(),
            Path::new("dir"),
        )
        .await
        .unwrap();
    entries.sort();

    assert_eq!(
        entries,
        vec![PathBuf::from("dir/blob"), PathBuf::from("dir/sub/deep"),]
    );
}

#[test]
#[tracing::instrument]
async fn list_dir_gives_a_blob_and_the_directory_of_its_path_one_time(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    // A blob and a directory that `create_dir` made can hold one path. Each backend then holds
    // the blob and the record of the directory as two entries. `list_dir` gives the path one
    // time.
    let storage = test.get_blob_storage().await;
    let label = "list_dir_gives_a_blob_and_the_directory_of_its_path_one_time";

    storage
        .create_dir(label, "create-dir", namespace.clone(), Path::new("a"))
        .await
        .unwrap();
    put_blobs(&storage, namespace, &[("a", 5)]).await;

    assert_eq!(
        storage
            .list_dir(label, "list-root", namespace.clone(), Path::new(""))
            .await
            .unwrap(),
        vec![PathBuf::from("a")]
    );

    // A delete of the blob removes no marker and no key of a directory, so the directory is
    // still there and the path stays in the list.
    storage
        .delete(label, "delete-blob", namespace.clone(), Path::new("a"))
        .await
        .unwrap();

    assert_eq!(
        storage
            .list_dir(label, "list-root", namespace.clone(), Path::new(""))
            .await
            .unwrap(),
        vec![PathBuf::from("a")]
    );
}

#[test]
#[tracing::instrument]
async fn a_blob_written_over_a_created_directory_is_a_blob_and_the_directory_stays(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "a_blob_written_over_a_created_directory_is_a_blob_and_the_directory_stays";
    let path = Path::new("a");

    storage
        .create_dir(label, "create-dir", namespace.clone(), path)
        .await
        .unwrap();
    storage
        .put_raw(label, "put-blob", namespace.clone(), path, b"hello")
        .await
        .unwrap();

    let written = (
        storage
            .get_raw(label, "get-blob", namespace.clone(), path)
            .await
            .unwrap(),
        storage
            .exists(label, "exists-blob", namespace.clone(), path)
            .await
            .unwrap(),
        storage
            .get_metadata(label, "metadata-blob", namespace.clone(), path)
            .await
            .unwrap()
            .map(|metadata| metadata.size),
        sorted_listing(&storage, namespace, "").await,
    );

    storage
        .delete(label, "delete-blob", namespace.clone(), path)
        .await
        .unwrap();

    let deleted = (
        storage
            .get_raw(label, "get-deleted", namespace.clone(), path)
            .await
            .unwrap(),
        storage
            .exists(label, "exists-deleted", namespace.clone(), path)
            .await
            .unwrap(),
        storage
            .get_metadata(label, "metadata-deleted", namespace.clone(), path)
            .await
            .unwrap()
            .map(|metadata| metadata.size),
        sorted_listing(&storage, namespace, "").await,
    );

    assert_eq!(
        (written, deleted),
        (
            (
                Some(b"hello".to_vec()),
                ExistsResult::File,
                Some(5),
                listed_blobs(&[("a", 5)]),
            ),
            (None, ExistsResult::Directory, Some(0), Vec::new()),
        )
    );
}

#[test]
#[tracing::instrument]
async fn a_blob_below_a_blob_is_a_second_blob(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "a_blob_below_a_blob_is_a_second_blob";
    let (upper, lower) = (Path::new("a"), Path::new("a/b"));
    let read = |path: &'static Path| {
        let storage = &storage;
        async move {
            (
                storage
                    .get_raw(label, "get-raw", namespace.clone(), path)
                    .await
                    .unwrap(),
                storage
                    .exists(label, "exists", namespace.clone(), path)
                    .await
                    .unwrap(),
            )
        }
    };

    storage
        .put_raw(label, "put-upper", namespace.clone(), upper, b"upper")
        .await
        .unwrap();
    storage
        .put_raw(label, "put-lower", namespace.clone(), lower, b"lower")
        .await
        .unwrap();
    let written = (read(upper).await, read(lower).await);

    storage
        .delete(label, "delete-upper", namespace.clone(), upper)
        .await
        .unwrap();
    let deleted = (read(upper).await, read(lower).await);

    assert_eq!(
        (written, deleted),
        (
            (
                (Some(b"upper".to_vec()), ExistsResult::File),
                (Some(b"lower".to_vec()), ExistsResult::File),
            ),
            (
                (None, ExistsResult::Directory),
                (Some(b"lower".to_vec()), ExistsResult::File),
            ),
        )
    );
}

#[test]
#[tracing::instrument]
async fn a_read_at_a_directory_finds_no_blob(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "a_read_at_a_directory_finds_no_blob";

    storage
        .create_dir(label, "create-dir", namespace.clone(), Path::new("made"))
        .await
        .unwrap();
    put_blobs(&storage, namespace, &[("implied/blob", 4)]).await;

    for directory in ["made", "implied"] {
        let path = Path::new(directory);
        let found = (
            storage
                .get_raw(label, "get-raw", namespace.clone(), path)
                .await
                .unwrap(),
            storage
                .get_stream(label, "get-stream", namespace.clone(), path)
                .await
                .unwrap()
                .is_some(),
            storage
                .get_raw_slice(label, "get-raw-slice", namespace.clone(), path, 0, 0)
                .await
                .unwrap(),
            storage
                .get_range_stream(label, "get-range-stream", namespace.clone(), path, 0, 0)
                .await
                .unwrap()
                .is_some(),
        );
        assert_eq!(found, (None, false, None, false), "{directory}");
    }
}

#[test]
#[tracing::instrument]
async fn put_raw_if_absent_writes_a_blob_at_the_path_of_a_directory(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "put_raw_if_absent_writes_a_blob_at_the_path_of_a_directory";

    storage
        .create_dir(label, "create-dir", namespace.clone(), Path::new("made"))
        .await
        .unwrap();
    put_blobs(&storage, namespace, &[("implied/blob", 4)]).await;

    for directory in ["made", "implied"] {
        let path = Path::new(directory);
        let written = storage
            .put_raw_if_absent(label, "put-if-absent", namespace.clone(), path, b"blob")
            .await
            .unwrap();
        let read = storage
            .get_raw(label, "get-raw", namespace.clone(), path)
            .await
            .unwrap();
        assert_eq!(
            (written, read),
            (PutIfAbsent::Written, Some(b"blob".to_vec())),
            "{directory}"
        );
    }
}

#[test]
#[tracing::instrument]
async fn list_dir_same_prefix(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    let path1 = Path::new("test-dir");
    let path2 = Path::new("test-dir2");
    let path3 = Path::new("test-dir3");
    storage
        .create_dir("list_dir", "create-dir", namespace.clone(), path1)
        .await
        .unwrap();
    storage
        .create_dir("list_dir", "create-dir-2", namespace.clone(), path2)
        .await
        .unwrap();
    storage
        .create_dir("list_dir", "create-dir-3", namespace.clone(), path3)
        .await
        .unwrap();
    storage
        .put_raw(
            "list_dir_same_prefix",
            "put-raw",
            namespace.clone(),
            &join_blob_path("test-dir", "test-file1").unwrap(),
            &Bytes::from("test-data1"),
        )
        .await
        .unwrap();
    storage
        .put_raw(
            "list_dir_same_prefix",
            "put-raw",
            namespace.clone(),
            &join_blob_path("test-dir", "test-file2").unwrap(),
            &Bytes::from("test-data2"),
        )
        .await
        .unwrap();
    storage
        .create_dir(
            "list_dir_same_prefix",
            "create-dir",
            namespace.clone(),
            &join_blob_path("test-dir", "inner-dir").unwrap(),
        )
        .await
        .unwrap();
    let mut entries = storage
        .list_dir("list_dir_same_prefix", "entries", namespace.clone(), path1)
        .await
        .unwrap();

    entries.sort();

    assert_eq!(
        entries,
        vec![
            Path::new("test-dir/inner-dir").to_path_buf(),
            Path::new("test-dir/test-file1").to_path_buf(),
            Path::new("test-dir/test-file2").to_path_buf(),
        ]
    );
}

#[test]
#[tracing::instrument]
async fn delete_dir_must_not_delete_siblings(
    #[tagged_as("sqlite")] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    let dir_a = Path::new("dir-a");

    storage
        .put_raw(
            "delete_dir_must_not_delete_siblings",
            "put-a",
            namespace.clone(),
            &join_blob_path("dir-a", "file-a").unwrap(),
            &Bytes::from("data-a"),
        )
        .await
        .unwrap();

    storage
        .put_raw(
            "delete_dir_must_not_delete_siblings",
            "put-b",
            namespace.clone(),
            &join_blob_path("dir-b", "file-b").unwrap(),
            &Bytes::from("data-b"),
        )
        .await
        .unwrap();

    storage
        .delete_dir(
            "delete_dir_must_not_delete_siblings",
            "delete-a",
            namespace.clone(),
            dir_a,
        )
        .await
        .unwrap();

    let remaining = storage
        .get_raw(
            "delete_dir_must_not_delete_siblings",
            "get-b",
            namespace.clone(),
            &join_blob_path("dir-b", "file-b").unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(remaining, Some(Bytes::from("data-b").to_vec()));
}

#[test]
#[tracing::instrument]
async fn fs_rejects_parent_traversal(
    #[tagged_as("fs")] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    let result = storage
        .put_raw(
            "fs_rejects_parent_traversal",
            "put-raw",
            namespace.clone(),
            Path::new("../../../../escape"),
            &Bytes::from("payload"),
        )
        .await;

    assert!(result.is_err());
}

#[test]
#[tracing::instrument]
async fn fs_list_blobs_below_fails_for_a_directory_that_it_cannot_read(
    #[tagged_as("fs")] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[tagged_as("cs")] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    // Writing a blob creates the directory of the namespace. Below it, the test lists a name of
    // 3000 bytes. The backend writes the name as 6000 hex characters in parts of at most 242
    // bytes, so the path on disk is longer than the filesystem accepts, and the directory read
    // gives an error that is not "not found" and not "not a directory".
    put_blobs(&storage, namespace, &[("blob", 1)]).await;
    let too_long = "x".repeat(3000);

    let result = storage
        .list_blobs_below(
            "fs_list_blobs_below_fails_for_a_directory_that_it_cannot_read",
            "list",
            namespace.clone(),
            Path::new(&too_long),
        )
        .await;

    assert!(result.is_err(), "{result:?}");
}

#[test]
#[tracing::instrument]
async fn reject_parent_traversal_in_put_raw(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    let result = storage
        .put_raw(
            "reject_parent_traversal_in_put_raw",
            "put-raw",
            namespace.clone(),
            Path::new("../escape"),
            &Bytes::from("payload"),
        )
        .await;

    assert!(result.is_err());
}

/// Gives the `BlobNameError` of an error of the blob storage, or `None` for another error.
///
/// `blob_store_error` in `golem_worker_executor::services::blob_store` downcasts the same way
/// and makes a `BlobStoreError::InvalidInput` of what it gets. `classify_blob_store_error` in
/// `golem_worker_executor::durable_host::blobstore` makes that permanent, so the guest gets the
/// error at once and the executor does not retry it.
fn name_error(error: Error) -> Option<BlobNameError> {
    error.downcast_ref::<BlobNameError>().cloned()
}

#[test]
#[tracing::instrument]
async fn a_path_that_starts_with_a_prefix_of_windows_is_not_relative(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    // `C:` names a drive on Windows and `\\` names a server, so a path that starts with one of
    // them names a place outside the namespace on that host. The rule reads the text of the
    // path and not the host, so each backend refuses the path on each operating system.
    let storage = test.get_blob_storage().await;
    let label = "a_path_that_starts_with_a_prefix_of_windows_is_not_relative";

    for name in ["C:/escape", "C:\\escape", "C:escape", "\\\\server\\share"] {
        let path = Path::new(name);
        let rule = BlobNameError::NotRelative {
            path: path.to_path_buf(),
        };

        let written = storage
            .put_raw(label, "put-raw", namespace.clone(), path, b"payload")
            .await
            .err()
            .and_then(name_error);
        let created = storage
            .create_dir(label, "create-dir", namespace.clone(), path)
            .await
            .err()
            .and_then(name_error);
        let read = storage
            .get_raw(label, "get-raw", namespace.clone(), path)
            .await
            .err()
            .and_then(name_error);

        assert_eq!(
            (written, created, read),
            (Some(rule.clone()), Some(rule.clone()), Some(rule)),
            "the name {name:?}"
        );
    }

    assert_eq!(
        storage
            .list_dir(label, "list-root", namespace.clone(), Path::new(""))
            .await
            .unwrap(),
        Vec::<PathBuf>::new(),
        "a name that breaks a rule left an entry behind"
    );
}

#[test]
#[tracing::instrument]
async fn a_name_that_breaks_a_rule_of_the_storage_gives_that_rule(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    // Each of these rules is a rule of S3 or of MinIO, and `normalized_blob_path` applies it,
    // so each backend gives the same error for the same name. The in-memory backend stands in
    // for S3 in the tests of other crates, so a name that passes there must be a name that S3
    // accepts.
    let storage = test.get_blob_storage().await;
    let label = "a_name_that_breaks_a_rule_of_the_storage_gives_that_rule";
    let names = [
        ("a\0b", BlobNameError::NulByte),
        (
            " .. ",
            BlobNameError::DotSegment {
                segment: " .. ".to_string(),
            },
        ),
        (
            "a\\..\\b",
            BlobNameError::DotSegment {
                segment: "..".to_string(),
            },
        ),
        (
            "dir/__dir_marker",
            BlobNameError::Reserved {
                marker: "__dir_marker",
            },
        ),
    ];

    for (name, rule) in names {
        let path = Path::new(name);

        let written = storage
            .put_raw(label, "put-raw", namespace.clone(), path, b"payload")
            .await
            .err()
            .and_then(name_error);
        let written_if_absent = storage
            .put_raw_if_absent(label, "put-if-absent", namespace.clone(), path, b"payload")
            .await
            .err()
            .and_then(name_error);
        let created = storage
            .create_dir(label, "create-dir", namespace.clone(), path)
            .await
            .err()
            .and_then(name_error);
        let read = storage
            .get_raw(label, "get-raw", namespace.clone(), path)
            .await
            .err()
            .and_then(name_error);

        assert_eq!(
            (written, written_if_absent, created, read),
            (
                Some(rule.clone()),
                Some(rule.clone()),
                Some(rule.clone()),
                Some(rule)
            ),
            "the name {name:?}"
        );
    }

    assert_eq!(
        storage
            .list_dir(label, "list-root", namespace.clone(), Path::new(""))
            .await
            .unwrap(),
        Vec::<PathBuf>::new(),
        "a name that breaks a rule left an entry behind"
    );
}

#[test]
#[tracing::instrument]
async fn filesystem_backslash_is_not_a_contract_path_separator(
    #[tagged_as("fs")] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let directory = Path::new("photos");
    let object = Path::new(r"photos/animals\cat.png");

    storage
        .put_raw(
            "backslash_is_not_a_contract_path_separator",
            "put-raw",
            namespace.clone(),
            object,
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    assert_eq!(
        storage
            .list_dir(
                "backslash_is_not_a_contract_path_separator",
                "list-dir",
                namespace.clone(),
                directory,
            )
            .await
            .unwrap(),
        vec![object.to_path_buf()]
    );
}

#[test]
#[tracing::instrument]
async fn filesystem_codec_preserves_long_and_casefold_colliding_names(
    #[tagged_as("fs")] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let directory = Path::new("photos");
    let long_name = "a".repeat(255);
    let objects = [
        join_blob_path("photos", "AAA").unwrap(),
        join_blob_path("photos", "AA[").unwrap(),
        join_blob_path("photos", &long_name).unwrap(),
    ];

    for (index, object) in objects.iter().enumerate() {
        storage
            .put_raw(
                "filesystem_codec_preserves_long_and_casefold_colliding_names",
                "put-raw",
                namespace.clone(),
                object,
                index.to_string().as_bytes(),
            )
            .await
            .unwrap();
    }

    let copy_source = join_blob_path("photos", "copy-source").unwrap();
    let move_source = join_blob_path("photos", "move-source").unwrap();
    let copy_destination = join_blob_path("photos", &"b".repeat(121)).unwrap();
    let move_destination = join_blob_path("photos", &"c".repeat(255)).unwrap();
    storage
        .put_raw(
            "filesystem_codec_preserves_long_and_casefold_colliding_names",
            "put-copy-source",
            namespace.clone(),
            &copy_source,
            b"copy",
        )
        .await
        .unwrap();
    storage
        .put_raw(
            "filesystem_codec_preserves_long_and_casefold_colliding_names",
            "put-move-source",
            namespace.clone(),
            &move_source,
            b"move",
        )
        .await
        .unwrap();
    storage
        .copy(
            "filesystem_codec_preserves_long_and_casefold_colliding_names",
            "copy",
            namespace.clone(),
            &copy_source,
            &copy_destination,
        )
        .await
        .unwrap();
    storage
        .r#move(
            "filesystem_codec_preserves_long_and_casefold_colliding_names",
            "move",
            namespace.clone(),
            &move_source,
            &move_destination,
        )
        .await
        .unwrap();

    assert_eq!(
        storage
            .get_raw(
                "filesystem_codec_preserves_long_and_casefold_colliding_names",
                "get-copy-destination",
                namespace.clone(),
                &copy_destination,
            )
            .await
            .unwrap(),
        Some(b"copy".to_vec())
    );
    assert_eq!(
        storage
            .get_raw(
                "filesystem_codec_preserves_long_and_casefold_colliding_names",
                "get-move-destination",
                namespace.clone(),
                &move_destination,
            )
            .await
            .unwrap(),
        Some(b"move".to_vec())
    );
    assert_eq!(
        storage
            .get_raw(
                "filesystem_codec_preserves_long_and_casefold_colliding_names",
                "get-move-source",
                namespace.clone(),
                &move_source,
            )
            .await
            .unwrap(),
        None
    );

    let mut listed = storage
        .list_dir(
            "filesystem_codec_preserves_long_and_casefold_colliding_names",
            "list-dir",
            namespace.clone(),
            directory,
        )
        .await
        .unwrap();
    listed.sort();

    let mut expected = objects.to_vec();
    expected.extend([copy_source, copy_destination, move_destination]);
    expected.sort();
    assert_eq!(listed, expected);
}

#[test]
#[tracing::instrument]
async fn delete_dir_escapes_like_wildcards(
    #[tagged_as("sqlite")] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    let wildcard_dir = Path::new("dir%name");

    storage
        .put_raw(
            "delete_dir_escapes_like_wildcards",
            "put-a",
            namespace.clone(),
            &join_blob_path("dir%name", "file-a").unwrap(),
            &Bytes::from("data-a"),
        )
        .await
        .unwrap();

    storage
        .put_raw(
            "delete_dir_escapes_like_wildcards",
            "put-b",
            namespace.clone(),
            &join_blob_path("dirXname", "file-b").unwrap(),
            &Bytes::from("data-b"),
        )
        .await
        .unwrap();

    storage
        .delete_dir(
            "delete_dir_escapes_like_wildcards",
            "delete-a",
            namespace.clone(),
            wildcard_dir,
        )
        .await
        .unwrap();

    let remaining = storage
        .get_raw(
            "delete_dir_escapes_like_wildcards",
            "get-b",
            namespace.clone(),
            &join_blob_path("dirXname", "file-b").unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(remaining, Some(Bytes::from("data-b").to_vec()));
}

#[test]
#[tracing::instrument]
async fn s3_copy_handles_reserved_characters_in_source_key(
    #[tagged_as("s3")] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    let from = Path::new("dir with spaces/source #file?.txt");
    let to = Path::new("target/renamed.txt");
    let payload = Bytes::from("copy-payload").to_vec();

    storage
        .put_raw(
            "s3_copy_handles_reserved_characters_in_source_key",
            "put-raw",
            namespace.clone(),
            from,
            &payload,
        )
        .await
        .unwrap();

    storage
        .copy(
            "s3_copy_handles_reserved_characters_in_source_key",
            "copy",
            namespace.clone(),
            from,
            to,
        )
        .await
        .unwrap();

    let copied = storage
        .get_raw(
            "s3_copy_handles_reserved_characters_in_source_key",
            "get-raw",
            namespace.clone(),
            to,
        )
        .await
        .unwrap();

    assert_eq!(copied, Some(payload));
}

#[test]
#[tracing::instrument]
async fn delete_dir_does_not_delete_file_with_same_path(
    #[tagged_as("sqlite")] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let file_path = Path::new("not-a-dir");

    storage
        .put_raw(
            "delete_dir_does_not_delete_file_with_same_path",
            "put-file",
            namespace.clone(),
            file_path,
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    let deleted = storage
        .delete_dir(
            "delete_dir_does_not_delete_file_with_same_path",
            "delete-dir",
            namespace.clone(),
            file_path,
        )
        .await
        .unwrap()
        .is_some();

    assert!(!deleted);

    let remaining = storage
        .get_raw(
            "delete_dir_does_not_delete_file_with_same_path",
            "get-file",
            namespace.clone(),
            file_path,
        )
        .await
        .unwrap();

    assert_eq!(remaining, Some(Bytes::from("payload").to_vec()));
}

// Regression test for https://github.com/golemcloud/golem/issues/3280
// clear() (delete_dir + create_dir) must leave the container directory intact so that a
// subsequent list_dir does not fail with "No such file or directory".
#[test]
#[tracing::instrument]
async fn clear_then_list_objects(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    let container = Path::new("my-container");

    storage
        .create_dir(
            "clear_then_list_objects",
            "create-dir",
            namespace.clone(),
            container,
        )
        .await
        .unwrap();
    storage
        .put_raw(
            "clear_then_list_objects",
            "put-raw-1",
            namespace.clone(),
            &join_blob_path("my-container", "obj1").unwrap(),
            &Bytes::from("data1"),
        )
        .await
        .unwrap();
    storage
        .put_raw(
            "clear_then_list_objects",
            "put-raw-2",
            namespace.clone(),
            &join_blob_path("my-container", "obj2").unwrap(),
            &Bytes::from("data2"),
        )
        .await
        .unwrap();

    storage
        .delete_dir(
            "clear_then_list_objects",
            "delete-dir",
            namespace.clone(),
            container,
        )
        .await
        .unwrap();
    storage
        .create_dir(
            "clear_then_list_objects",
            "create-dir",
            namespace.clone(),
            container,
        )
        .await
        .unwrap();

    let exists = storage
        .exists(
            "clear_then_list_objects",
            "exists",
            namespace.clone(),
            container,
        )
        .await
        .unwrap();
    assert_eq!(exists, ExistsResult::Directory);

    let entries = storage
        .list_dir(
            "clear_then_list_objects",
            "list-dir",
            namespace.clone(),
            container,
        )
        .await
        .unwrap();
    assert_eq!(entries, Vec::<PathBuf>::new());
}

#[test]
#[tracing::instrument]
async fn delete_dir_root_path_is_safe_noop(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let paths = [Path::new("keep-me"), Path::new("keep/me/too")];

    for root_path in ROOT_PATHS {
        for path in paths {
            storage
                .put_raw(
                    "delete_dir_root_path_is_safe_noop",
                    "put-file",
                    namespace.clone(),
                    path,
                    &Bytes::from("payload"),
                )
                .await
                .unwrap();
        }

        let deleted = storage
            .delete_dir(
                "delete_dir_root_path_is_safe_noop",
                "delete-root-dir",
                namespace.clone(),
                Path::new(root_path),
            )
            .await
            .unwrap()
            .is_some();

        assert!(!deleted, "delete_dir({root_path:?}) deleted a directory");

        for path in paths {
            let remaining = storage
                .get_raw(
                    "delete_dir_root_path_is_safe_noop",
                    "get-file",
                    namespace.clone(),
                    path,
                )
                .await
                .unwrap();

            assert_eq!(
                remaining,
                Some(Bytes::from("payload").to_vec()),
                "delete_dir({root_path:?}) removed {path:?}"
            );
        }
    }
}

#[test]
#[tracing::instrument]
async fn delete_dir_deletes_a_directory_that_only_holds_blobs(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let blob_path = Path::new("only/blob");

    // No create_dir: the directory `only` exists because a blob is below it.
    storage
        .put_raw(
            "delete_dir_deletes_a_directory_that_only_holds_blobs",
            "put-blob",
            namespace.clone(),
            blob_path,
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    let deleted = storage
        .delete_dir(
            "delete_dir_deletes_a_directory_that_only_holds_blobs",
            "delete-dir",
            namespace.clone(),
            Path::new("only"),
        )
        .await
        .unwrap()
        .is_some();

    assert!(deleted);

    let remaining = storage
        .get_raw(
            "delete_dir_deletes_a_directory_that_only_holds_blobs",
            "get-blob",
            namespace.clone(),
            blob_path,
        )
        .await
        .unwrap();

    assert_eq!(remaining, None);
}

#[test]
#[tracing::instrument]
async fn delete_dir_keeps_siblings_that_differ_only_in_case(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let create_dir = |op: &'static str, path: &'static str| {
        storage.create_dir(
            "delete_dir_keeps_siblings_that_differ_only_in_case",
            op,
            namespace.clone(),
            Path::new(path),
        )
    };
    let put = |op: &'static str, path: &'static str| {
        storage.put_raw(
            "delete_dir_keeps_siblings_that_differ_only_in_case",
            op,
            namespace.clone(),
            Path::new(path),
            path.as_bytes(),
        )
    };
    let get = |op: &'static str, path: &'static str| {
        storage.get_raw(
            "delete_dir_keeps_siblings_that_differ_only_in_case",
            op,
            namespace.clone(),
            Path::new(path),
        )
    };

    create_dir("create-dir", "foo").await.unwrap();
    put("put-a", "foo/a").await.unwrap();

    // A case-insensitive store maps `FOO` onto `foo`, so only a case-sensitive store gets the
    // sibling that differs only in case.
    let case_sensitive = storage
        .exists(
            "delete_dir_keeps_siblings_that_differ_only_in_case",
            "exists",
            namespace.clone(),
            Path::new("FOO/a"),
        )
        .await
        .unwrap()
        == ExistsResult::DoesNotExist;
    if case_sensitive {
        create_dir("create-sibling-dir", "FOO").await.unwrap();
        put("put-c", "FOO/x/c").await.unwrap();
    }

    storage
        .delete_dir(
            "delete_dir_keeps_siblings_that_differ_only_in_case",
            "delete-dir",
            namespace.clone(),
            Path::new("foo"),
        )
        .await
        .unwrap();

    assert_eq!(
        get("get-c", "FOO/x/c").await.unwrap(),
        case_sensitive.then(|| b"FOO/x/c".to_vec())
    );
    assert_eq!(get("get-a", "foo/a").await.unwrap(), None);
}

#[test]
#[tracing::instrument]
async fn delete_dir_deletes_nested_descendants(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let put = |op: &'static str, path: &'static str| {
        storage.put_raw(
            "delete_dir_deletes_nested_descendants",
            op,
            namespace.clone(),
            Path::new(path),
            path.as_bytes(),
        )
    };
    let get = |op: &'static str, path: &'static str| {
        storage.get_raw(
            "delete_dir_deletes_nested_descendants",
            op,
            namespace.clone(),
            Path::new(path),
        )
    };

    storage
        .create_dir(
            "delete_dir_deletes_nested_descendants",
            "create-dir",
            namespace.clone(),
            Path::new("nested"),
        )
        .await
        .unwrap();
    put("put-direct", "nested/direct").await.unwrap();
    put("put-below", "nested/below/deep").await.unwrap();

    let deleted = storage
        .delete_dir(
            "delete_dir_deletes_nested_descendants",
            "delete-dir",
            namespace.clone(),
            Path::new("nested"),
        )
        .await
        .unwrap()
        .is_some();

    assert!(deleted);
    assert_eq!(get("get-direct", "nested/direct").await.unwrap(), None);
    assert_eq!(get("get-below", "nested/below/deep").await.unwrap(), None);
}

#[test]
#[tracing::instrument]
async fn delete_dir_keeps_blobs_of_other_namespaces(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[tagged_as("cc")] deleted_namespace: &BlobStorageNamespace,
    #[tagged_as("cs")] kept_namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let directory = Path::new("shared");
    let blob = Path::new("shared/blob");

    storage
        .create_dir(
            "delete_dir_keeps_blobs_of_other_namespaces",
            "create-dir",
            deleted_namespace.clone(),
            directory,
        )
        .await
        .unwrap();
    storage
        .put_raw(
            "delete_dir_keeps_blobs_of_other_namespaces",
            "put-deleted",
            deleted_namespace.clone(),
            blob,
            &Bytes::from("payload"),
        )
        .await
        .unwrap();
    storage
        .put_raw(
            "delete_dir_keeps_blobs_of_other_namespaces",
            "put-kept",
            kept_namespace.clone(),
            blob,
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    let deleted = storage
        .delete_dir(
            "delete_dir_keeps_blobs_of_other_namespaces",
            "delete-dir",
            deleted_namespace.clone(),
            directory,
        )
        .await
        .unwrap()
        .is_some();

    let kept = storage
        .get_raw(
            "delete_dir_keeps_blobs_of_other_namespaces",
            "get-kept",
            kept_namespace.clone(),
            blob,
        )
        .await
        .unwrap();

    assert!(deleted);
    assert_eq!(kept, Some(Bytes::from("payload").to_vec()));
}

async fn put_blobs(
    storage: &Arc<dyn BlobStorage + Send + Sync>,
    namespace: &BlobStorageNamespace,
    blobs: &[(&str, usize)],
) {
    futures::stream::iter(blobs)
        .then(|(path, size)| async move {
            storage
                .put_raw(
                    "put_blobs",
                    "put-raw",
                    namespace.clone(),
                    Path::new(path),
                    &vec![7u8; *size],
                )
                .await
        })
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
}

async fn sorted_listing(
    storage: &Arc<dyn BlobStorage + Send + Sync>,
    namespace: &BlobStorageNamespace,
    path: &str,
) -> Vec<ListedBlob> {
    let mut listed = storage
        .list_blobs_below("sorted_listing", "list", namespace.clone(), Path::new(path))
        .await
        .unwrap()
        .into_vec();
    listed.sort();
    listed
}

fn listed_blobs(blobs: &[(&str, usize)]) -> Vec<ListedBlob> {
    let mut listed = blobs
        .iter()
        .map(|(path, size)| ListedBlob {
            path: Path::new(path).into(),
            size: *size as u64,
        })
        .collect::<Vec<_>>();
    listed.sort();
    listed
}

#[test]
#[tracing::instrument]
async fn list_blobs_below_finds_nested_blobs_with_sizes(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let below_tree = [("tree/a", 1), ("tree/x/b", 2), ("tree/x/y/c", 3)];
    let sibling = [("tree2/d", 4)];
    put_blobs(&storage, namespace, &below_tree).await;
    put_blobs(&storage, namespace, &sibling).await;
    storage
        .create_dir(
            "list_blobs_below_finds_nested_blobs_with_sizes",
            "create-dir",
            namespace.clone(),
            Path::new("tree/empty"),
        )
        .await
        .unwrap();
    // A case-insensitive store maps `TREE` onto `tree`, so only a case-sensitive store gets the
    // sibling that differs only in case.
    let case_sensitive = storage
        .exists(
            "list_blobs_below_finds_nested_blobs_with_sizes",
            "exists",
            namespace.clone(),
            Path::new("TREE/a"),
        )
        .await
        .unwrap()
        == ExistsResult::DoesNotExist;
    let case_sibling: &[(&str, usize)] = if case_sensitive {
        &[("TREE/x/e", 5)]
    } else {
        &[]
    };
    put_blobs(&storage, namespace, case_sibling).await;

    let listed_below_tree = sorted_listing(&storage, namespace, "tree").await;
    let listed_below_root = sorted_listing(&storage, namespace, "").await;
    let listed_below_missing = sorted_listing(&storage, namespace, "missing").await;
    let listed_below_blob = sorted_listing(&storage, namespace, "tree/a").await;

    assert_eq!(listed_below_tree, listed_blobs(&below_tree));
    assert_eq!(
        listed_below_root,
        listed_blobs(&[&below_tree[..], &sibling, case_sibling].concat())
    );
    assert_eq!(listed_below_missing, Vec::new());
    assert_eq!(listed_below_blob, Vec::new());
}

/// A different namespace, of the same kind when the namespace is environment-scoped.
fn in_another_environment(namespace: &BlobStorageNamespace) -> BlobStorageNamespace {
    let environment_id = EnvironmentId(Uuid::new_v4());
    match namespace.clone() {
        BlobStorageNamespace::CompilationCache => {
            BlobStorageNamespace::CustomStorage { environment_id }
        }
        BlobStorageNamespace::InitialAgentFiles { .. } => {
            BlobStorageNamespace::InitialAgentFiles { environment_id }
        }
        BlobStorageNamespace::CustomStorage { .. } => {
            BlobStorageNamespace::CustomStorage { environment_id }
        }
        BlobStorageNamespace::OplogPayload {
            agent_id,
            agent_mode,
            ..
        } => BlobStorageNamespace::OplogPayload {
            environment_id,
            agent_id,
            agent_mode,
        },
        BlobStorageNamespace::CompressedOplog {
            type_tag,
            agent_mode,
            level,
            ..
        } => BlobStorageNamespace::CompressedOplog {
            environment_id,
            type_tag,
            agent_mode,
            level,
        },
        BlobStorageNamespace::SealRecords {
            type_tag,
            agent_mode,
            ..
        } => BlobStorageNamespace::SealRecords {
            environment_id,
            type_tag,
            agent_mode,
        },
        BlobStorageNamespace::ComponentUploads { .. } => BlobStorageNamespace::ComponentUploads {
            account_id: AccountId::new(),
        },
        BlobStorageNamespace::PublishedBlobs => {
            panic!("Published blobs do not belong to an environment")
        }
        BlobStorageNamespace::FilesystemSnapshots {
            agent_id,
            fingerprint,
            ..
        } => BlobStorageNamespace::FilesystemSnapshots {
            environment_id,
            agent_id,
            fingerprint,
        },
    }
}

#[test]
#[tracing::instrument]
async fn list_blobs_below_stays_in_its_namespace(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let other_namespace = in_another_environment(namespace);
    let blobs = [("tree/a", 1)];
    let other_blobs = [("tree/b", 2)];
    put_blobs(&storage, namespace, &blobs).await;
    put_blobs(&storage, &other_namespace, &other_blobs).await;

    let listed_below_tree = sorted_listing(&storage, namespace, "tree").await;
    let listed_below_root = sorted_listing(&storage, namespace, "").await;
    let other_listed_below_tree = sorted_listing(&storage, &other_namespace, "tree").await;

    assert_eq!(listed_below_tree, listed_blobs(&blobs));
    assert_eq!(listed_below_root, listed_blobs(&blobs));
    assert_eq!(other_listed_below_tree, listed_blobs(&other_blobs));
}

/// One namespace of each kind, and the namespaces that differ from one of them only in the agent
/// mode or in the level, all in one environment. In one bucket without namespace prefixes, the
/// levels of a compressed oplog would have the same keys, and the keys of the custom storage of
/// the environment would hold the keys of the compilation cache, the initial agent files, the
/// components and the filesystem snapshots of it.
fn namespaces_of_one_environment() -> Vec<BlobStorageNamespace> {
    let environment = "0b6f0a52-9d4e-4f0c-8a39-2d0f7f6a1c11";
    let environment_id = EnvironmentId(Uuid::parse_str(environment).unwrap());
    let agent_id = snapshot_agent();
    let type_tag = agent_id.type_tag();
    let mut namespaces = vec![
        BlobStorageNamespace::CompilationCache,
        BlobStorageNamespace::CustomStorage { environment_id },
        BlobStorageNamespace::InitialAgentFiles { environment_id },
        BlobStorageNamespace::ComponentUploads {
            account_id: AccountId(environment_id.0),
        },
        filesystem_snapshots_of(
            environment,
            agent_id,
            "5f1d6a2b-0c3e-4a7b-9d1f-6e2a3b4c5d6e",
        ),
    ];
    for agent_mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        namespaces.push(BlobStorageNamespace::OplogPayload {
            environment_id,
            agent_id,
            agent_mode,
        });
        namespaces.push(BlobStorageNamespace::SealRecords {
            environment_id,
            type_tag,
            agent_mode,
        });
        for level in [0, 1] {
            namespaces.push(BlobStorageNamespace::CompressedOplog {
                environment_id,
                type_tag,
                agent_mode,
                level,
            });
        }
    }
    namespaces
}

/// Gives what each namespace holds: the content of the blob at each path, read one at a time,
/// and the blobs that a listing of the root finds.
async fn contents(
    storage: &Arc<dyn BlobStorage + Send + Sync>,
    namespaces: &[BlobStorageNamespace],
    paths: &[&str],
) -> Vec<(Vec<Option<Vec<u8>>>, Vec<ListedBlob>)> {
    let mut contents = Vec::new();
    for namespace in namespaces {
        let mut blobs = Vec::new();
        for path in paths {
            blobs.push(
                storage
                    .get_raw("contents", "get", namespace.clone(), Path::new(path))
                    .await
                    .unwrap(),
            );
        }
        contents.push((blobs, sorted_listing(storage, namespace, "").await));
    }
    contents
}

#[test]
#[tracing::instrument]
async fn each_namespace_of_an_environment_keeps_its_own_blobs(
    #[dimension(layout_storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
) {
    let storage = test.get_blob_storage().await;
    let namespaces = namespaces_of_one_environment();
    let paths = ["shared/blob", "shared/nested/blob"];
    // The blobs of the namespace at `index` have `index + 1` bytes, so no two namespaces have a
    // blob of the same size or content.
    let blob_of = |index: usize| vec![index as u8; index + 1];
    let expected = |index: usize| {
        (
            vec![Some(blob_of(index)); paths.len()],
            listed_blobs(&paths.map(|path| (path, index + 1))),
        )
    };
    let empty = || (vec![None; paths.len()], Vec::new());
    for (index, namespace) in namespaces.iter().enumerate() {
        for path in paths {
            storage
                .put_raw(
                    "each_namespace_of_an_environment_keeps_its_own_blobs",
                    "put",
                    namespace.clone(),
                    Path::new(path),
                    &blob_of(index),
                )
                .await
                .unwrap();
        }
    }

    let written = contents(&storage, &namespaces, &paths).await;
    let mut deleted = Vec::new();
    for (index, namespace) in namespaces.iter().enumerate() {
        storage
            .delete_dir(
                "each_namespace_of_an_environment_keeps_its_own_blobs",
                "delete-dir",
                namespace.clone(),
                Path::new("shared"),
            )
            .await
            .unwrap();
        deleted.push((index, contents(&storage, &namespaces, &paths).await));
    }

    // After the delete in the namespace at `index`, that namespace and those before it are
    // empty, and each namespace after it still holds its own blobs.
    let expected_deleted = (0..namespaces.len())
        .map(|index| {
            let after = (0..namespaces.len())
                .map(|other| {
                    if other <= index {
                        empty()
                    } else {
                        expected(other)
                    }
                })
                .collect::<Vec<_>>();
            (index, after)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        written,
        (0..namespaces.len()).map(expected).collect::<Vec<_>>()
    );
    assert_eq!(deleted, expected_deleted);
}

#[test]
#[tracing::instrument]
async fn a_delete_in_one_namespace_keeps_the_blob_at_the_same_path_of_the_others(
    #[dimension(layout_storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
) {
    let storage = test.get_blob_storage().await;
    let namespaces = namespaces_of_one_environment();
    let paths = ["blob", "other"];
    for namespace in &namespaces {
        for path in paths {
            storage
                .put_raw(
                    "a_delete_in_one_namespace_keeps_the_blob_at_the_same_path_of_the_others",
                    "put",
                    namespace.clone(),
                    Path::new(path),
                    &Bytes::from("payload"),
                )
                .await
                .unwrap();
        }
    }
    let (deleted_namespace, kept_namespaces) = namespaces.split_first().unwrap();

    storage
        .delete(
            "a_delete_in_one_namespace_keeps_the_blob_at_the_same_path_of_the_others",
            "delete",
            deleted_namespace.clone(),
            Path::new("blob"),
        )
        .await
        .unwrap();
    storage
        .delete_many(
            "a_delete_in_one_namespace_keeps_the_blob_at_the_same_path_of_the_others",
            "delete-many",
            deleted_namespace.clone(),
            &[PathBuf::from("other")],
        )
        .await
        .unwrap();

    let deleted = contents(&storage, std::slice::from_ref(deleted_namespace), &paths).await;
    let kept = contents(&storage, kept_namespaces, &paths).await;

    assert_eq!(deleted, vec![(vec![None, None], Vec::new())]);
    assert_eq!(
        kept,
        vec![
            (
                vec![Some(b"payload".to_vec()), Some(b"payload".to_vec())],
                listed_blobs(&[("blob", 7), ("other", 7)])
            );
            kept_namespaces.len()
        ]
    );
}

#[test]
#[tracing::instrument]
async fn get_raw_slice_uses_inclusive_ranges(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    put_blobs(&storage, namespace, &[("ranges/empty", 0)]).await;
    storage
        .put_raw(
            "get_raw_slice_uses_inclusive_ranges",
            "put-raw",
            namespace.clone(),
            Path::new("ranges/blob"),
            b"abcdef",
        )
        .await
        .unwrap();
    let read = |path: &'static str, start: u64, end: u64| {
        storage.get_raw_slice(
            "get_raw_slice_uses_inclusive_ranges",
            "get-raw-slice",
            namespace.clone(),
            Path::new(path),
            start,
            end,
        )
    };

    assert_eq!(
        read("ranges/blob", 1, 3).await.unwrap(),
        Some(b"bcd".to_vec())
    );
    assert_eq!(
        read("ranges/blob", 0, 5).await.unwrap(),
        Some(b"abcdef".to_vec())
    );
    assert_eq!(
        read("ranges/blob", 5, 5).await.unwrap(),
        Some(b"f".to_vec())
    );
    assert_eq!(read("ranges/missing", 0, 0).await.unwrap(), None);

    let outside = [
        ("ranges/blob", 0, 6),
        ("ranges/blob", 6, 6),
        ("ranges/blob", 3, 2),
        ("ranges/empty", 0, 0),
        ("ranges/missing", 3, 2),
        // A guest gives an offset as a `u64`. A negative offset reaches the host as the
        // value that it wraps to, which is at the top of the `u64` range. The Effect SDK
        // test doubles assert on these two ranges (`sdks/effect/test/blobstore.test.ts`).
        // The wrapped start is a start after the end, which each backend rejects as it
        // rejects `(3, 2)`, before the S3 backend sends a request. The wrapped end reaches
        // the backend. RustFS, which `S3Test` starts, parses each offset of the `Range`
        // header as a signed 64-bit number and answers 400 (`InvalidArgument`) for 2^64-1, so
        // the S3 backend puts no offset past 5 TiB, the size of the largest S3 object, in the
        // header (`range_header` in `s3.rs`). RustFS then answers 416.
        ("ranges/blob", u64::MAX, 2),
        ("ranges/blob", u64::MAX, u64::MAX),
    ];
    let range_errors = futures::stream::iter(outside)
        .then(|(path, start, end)| async move {
            let error = read(path, start, end).await.err();
            (
                path,
                error.and_then(|error| error.downcast_ref::<BlobRangeError>().copied()),
            )
        })
        .collect::<Vec<_>>()
        .await;

    assert_eq!(
        range_errors,
        outside
            .map(|(path, start, end)| (path, Some(BlobRangeError { start, end })))
            .to_vec()
    );
}

fn bulk_paths() -> Vec<PathBuf> {
    (0..2001)
        .map(|index| PathBuf::from(format!("bulk/{index:04}")))
        .collect()
}

async fn put_bulk_blobs(
    storage: &Arc<dyn BlobStorage + Send + Sync>,
    namespace: &BlobStorageNamespace,
    paths: &[PathBuf],
) {
    futures::stream::iter(paths.iter().cloned())
        .map(|path| async move {
            storage
                .put_raw(
                    "put_bulk_blobs",
                    "put-raw",
                    namespace.clone(),
                    &path,
                    b"bulk",
                )
                .await
        })
        .buffer_unordered(32)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
}

#[test]
#[tracing::instrument]
async fn delete_many_deletes_more_than_1000_blobs(
    #[dimension(s3_storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[tagged_as("cs")] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let paths = bulk_paths();
    put_bulk_blobs(&storage, namespace, &paths).await;
    let written = sorted_listing(&storage, namespace, "bulk").await.len();

    storage
        .delete_many(
            "delete_many_deletes_more_than_1000_blobs",
            "delete-many",
            namespace.clone(),
            &paths,
        )
        .await
        .unwrap();

    assert_eq!(
        (written, sorted_listing(&storage, namespace, "bulk").await),
        (2001, Vec::new())
    );
}

#[test]
#[tracing::instrument]
async fn delete_dir_deletes_more_than_1000_blobs(
    #[dimension(s3_storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[tagged_as("cs")] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    put_bulk_blobs(&storage, namespace, &bulk_paths()).await;
    let written = sorted_listing(&storage, namespace, "bulk").await.len();

    let deleted = storage
        .delete_dir(
            "delete_dir_deletes_more_than_1000_blobs",
            "delete-dir",
            namespace.clone(),
            Path::new("bulk"),
        )
        .await
        .unwrap()
        .is_some();

    assert_eq!(
        (
            written,
            deleted,
            sorted_listing(&storage, namespace, "bulk").await
        ),
        (2001, true, Vec::new())
    );
}

#[test]
#[tracing::instrument]
async fn a_leading_current_dir_names_the_same_blob(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let dotted = Path::new("./leading-dot-blob");
    let plain = Path::new("leading-dot-blob");
    let data = Bytes::from("leading-dot-payload").to_vec();

    storage
        .put_raw(
            "a_leading_current_dir_names_the_same_blob",
            "put-dotted",
            namespace.clone(),
            dotted,
            &data,
        )
        .await
        .unwrap();

    assert_eq!(
        storage
            .get_raw(
                "a_leading_current_dir_names_the_same_blob",
                "get-plain",
                namespace.clone(),
                plain,
            )
            .await
            .unwrap(),
        Some(data.clone())
    );
    assert_eq!(
        storage
            .get_raw(
                "a_leading_current_dir_names_the_same_blob",
                "get-dotted",
                namespace.clone(),
                dotted,
            )
            .await
            .unwrap(),
        Some(data.clone())
    );
    assert_eq!(
        storage
            .exists(
                "a_leading_current_dir_names_the_same_blob",
                "exists-plain",
                namespace.clone(),
                plain,
            )
            .await
            .unwrap(),
        ExistsResult::File
    );
    assert_eq!(
        storage
            .exists(
                "a_leading_current_dir_names_the_same_blob",
                "exists-dotted",
                namespace.clone(),
                dotted,
            )
            .await
            .unwrap(),
        ExistsResult::File
    );

    storage
        .delete(
            "a_leading_current_dir_names_the_same_blob",
            "delete-dotted",
            namespace.clone(),
            dotted,
        )
        .await
        .unwrap();

    assert_eq!(
        storage
            .get_raw(
                "a_leading_current_dir_names_the_same_blob",
                "get-deleted",
                namespace.clone(),
                plain,
            )
            .await
            .unwrap(),
        None
    );
}

#[test]
#[tracing::instrument]
async fn an_interior_current_dir_names_the_same_blob(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let dotted = Path::new("interior-dot-dir/./blob");
    let plain = Path::new("interior-dot-dir/blob");
    let data = Bytes::from("interior-dot-payload").to_vec();

    storage
        .put_raw(
            "an_interior_current_dir_names_the_same_blob",
            "put-dotted",
            namespace.clone(),
            dotted,
            &data,
        )
        .await
        .unwrap();

    assert_eq!(
        storage
            .get_raw(
                "an_interior_current_dir_names_the_same_blob",
                "get-plain",
                namespace.clone(),
                plain,
            )
            .await
            .unwrap(),
        Some(data.clone())
    );
    assert_eq!(
        storage
            .exists(
                "an_interior_current_dir_names_the_same_blob",
                "exists-dotted",
                namespace.clone(),
                dotted,
            )
            .await
            .unwrap(),
        ExistsResult::File
    );
    // A backend that keeps no entry for a directory that only holds blobs reports that directory
    // as missing. The two spellings of the directory must still agree.
    assert_eq!(
        storage
            .exists(
                "an_interior_current_dir_names_the_same_blob",
                "exists-dotted-dir",
                namespace.clone(),
                Path::new("interior-dot-dir/."),
            )
            .await
            .unwrap(),
        storage
            .exists(
                "an_interior_current_dir_names_the_same_blob",
                "exists-plain-dir",
                namespace.clone(),
                Path::new("interior-dot-dir"),
            )
            .await
            .unwrap(),
    );

    storage
        .delete(
            "an_interior_current_dir_names_the_same_blob",
            "delete-dotted",
            namespace.clone(),
            dotted,
        )
        .await
        .unwrap();

    assert_eq!(
        storage
            .get_raw(
                "an_interior_current_dir_names_the_same_blob",
                "get-deleted",
                namespace.clone(),
                plain,
            )
            .await
            .unwrap(),
        None
    );
}

#[test]
#[tracing::instrument]
async fn a_repeated_separator_names_the_same_blob(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let doubled = Path::new("repeated-sep-dir//blob");
    let plain = Path::new("repeated-sep-dir/blob");
    let data = Bytes::from("repeated-sep-payload").to_vec();

    storage
        .put_raw(
            "a_repeated_separator_names_the_same_blob",
            "put-doubled",
            namespace.clone(),
            doubled,
            &data,
        )
        .await
        .unwrap();

    assert_eq!(
        storage
            .get_raw(
                "a_repeated_separator_names_the_same_blob",
                "get-plain",
                namespace.clone(),
                plain,
            )
            .await
            .unwrap(),
        Some(data.clone())
    );
    assert_eq!(
        storage
            .exists(
                "a_repeated_separator_names_the_same_blob",
                "exists-doubled",
                namespace.clone(),
                doubled,
            )
            .await
            .unwrap(),
        ExistsResult::File
    );

    storage
        .delete(
            "a_repeated_separator_names_the_same_blob",
            "delete-doubled",
            namespace.clone(),
            doubled,
        )
        .await
        .unwrap();

    assert_eq!(
        storage
            .get_raw(
                "a_repeated_separator_names_the_same_blob",
                "get-deleted",
                namespace.clone(),
                plain,
            )
            .await
            .unwrap(),
        None
    );
}

#[test]
#[tracing::instrument]
async fn create_dir_at_a_root_path_leaves_nothing_behind(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
) {
    let storage = test.get_blob_storage().await;
    // The namespace is fresh, so a stray entry at its root can only come from this test. The S3
    // backend keeps one bucket for every environment, so a shared namespace would hide one.
    let namespace = BlobStorageNamespace::CustomStorage {
        environment_id: EnvironmentId(Uuid::new_v4()),
    };

    // One blob is at the root, so the root is there to list on every backend, and the listing
    // below has one thing that it must hold.
    storage
        .put_raw(
            "create_dir_at_a_root_path_leaves_nothing_behind",
            "put-blob",
            namespace.clone(),
            Path::new("only-blob"),
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    for root_path in ROOT_PATHS {
        storage
            .create_dir(
                "create_dir_at_a_root_path_leaves_nothing_behind",
                "create-root-dir",
                namespace.clone(),
                Path::new(root_path),
            )
            .await
            .unwrap_or_else(|err| panic!("create_dir({root_path:?}) failed: {err}"));

        // The listing of the root holds the one blob and nothing more. The S3 backend records a
        // directory with an object named `__dir_marker` inside it, and the name is now one that
        // the backend keeps for itself, so this test cannot read such an object back by its
        // name. The S3 unit test `create_dir_at_a_root_path_sends_no_request` states the same
        // thing for that backend, on the request that `create_dir` would have to send.
        let mut entries = storage
            .list_dir(
                "create_dir_at_a_root_path_leaves_nothing_behind",
                "list-root",
                namespace.clone(),
                Path::new(""),
            )
            .await
            .unwrap();
        entries.sort();

        assert_eq!(
            entries,
            vec![Path::new("only-blob").to_path_buf()],
            "create_dir({root_path:?}) left something at the root"
        );
    }
}

#[test]
#[tracing::instrument]
async fn exists_at_a_root_path_gives_a_directory(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    for root_path in ROOT_PATHS {
        let before = storage
            .exists(
                "exists_at_a_root_path_gives_a_directory",
                "exists-before",
                namespace.clone(),
                Path::new(root_path),
            )
            .await
            .unwrap();

        assert_eq!(
            before,
            ExistsResult::Directory,
            "exists({root_path:?}) before a write"
        );
    }

    storage
        .put_raw(
            "exists_at_a_root_path_gives_a_directory",
            "put-blob",
            namespace.clone(),
            Path::new("blob"),
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    for root_path in ROOT_PATHS {
        let after = storage
            .exists(
                "exists_at_a_root_path_gives_a_directory",
                "exists-after",
                namespace.clone(),
                Path::new(root_path),
            )
            .await
            .unwrap();

        assert_eq!(
            after,
            ExistsResult::Directory,
            "exists({root_path:?}) after a write"
        );
    }
}

#[test]
#[tracing::instrument]
async fn exists_on_a_directory_that_only_holds_blobs(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;

    // No create_dir: these directories exist because blobs are below them.
    for blob in [Path::new("only/blob"), Path::new("deep/nested/dirs/blob")] {
        storage
            .put_raw(
                "exists_on_a_directory_that_only_holds_blobs",
                "put-blob",
                namespace.clone(),
                blob,
                &Bytes::from("payload"),
            )
            .await
            .unwrap();
    }

    for directory in [
        Path::new("only"),
        Path::new("deep"),
        Path::new("deep/nested"),
        Path::new("deep/nested/dirs"),
    ] {
        let result = storage
            .exists(
                "exists_on_a_directory_that_only_holds_blobs",
                "exists-dir",
                namespace.clone(),
                directory,
            )
            .await
            .unwrap();

        assert_eq!(result, ExistsResult::Directory, "exists({directory:?})");
    }

    for blob in [Path::new("only/blob"), Path::new("deep/nested/dirs/blob")] {
        let result = storage
            .exists(
                "exists_on_a_directory_that_only_holds_blobs",
                "exists-blob",
                namespace.clone(),
                blob,
            )
            .await
            .unwrap();

        assert_eq!(result, ExistsResult::File, "exists({blob:?})");
    }

    let missing = storage
        .exists(
            "exists_on_a_directory_that_only_holds_blobs",
            "exists-missing",
            namespace.clone(),
            Path::new("deep/nested/other"),
        )
        .await
        .unwrap();

    assert_eq!(missing, ExistsResult::DoesNotExist);
}

#[test]
#[tracing::instrument]
async fn exists_on_a_blob_gives_a_file(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let blob = Path::new("not-a-dir");

    storage
        .put_raw(
            "exists_on_a_blob_gives_a_file",
            "put-blob",
            namespace.clone(),
            blob,
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    let result = storage
        .exists(
            "exists_on_a_blob_gives_a_file",
            "exists-blob",
            namespace.clone(),
            blob,
        )
        .await
        .unwrap();

    let missing = storage
        .exists(
            "exists_on_a_blob_gives_a_file",
            "exists-missing",
            namespace.clone(),
            Path::new("not-a-dir-either"),
        )
        .await
        .unwrap();

    assert_eq!(result, ExistsResult::File);
    assert_eq!(missing, ExistsResult::DoesNotExist);
}

#[test]
#[tracing::instrument]
async fn list_dir_of_a_path_with_nothing_gives_an_empty_list(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let empty: Vec<PathBuf> = Vec::new();

    // Nothing is written yet, so the root of the namespace holds nothing.
    for root_path in ROOT_PATHS {
        let entries = storage
            .list_dir(
                "list_dir_of_a_path_with_nothing_gives_an_empty_list",
                "list-root",
                namespace.clone(),
                Path::new(root_path),
            )
            .await
            .unwrap();

        assert_eq!(entries, empty, "list_dir({root_path:?}) before a write");
    }

    storage
        .put_raw(
            "list_dir_of_a_path_with_nothing_gives_an_empty_list",
            "put-blob",
            namespace.clone(),
            Path::new("blob"),
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    let entries = storage
        .list_dir(
            "list_dir_of_a_path_with_nothing_gives_an_empty_list",
            "list-missing-dir",
            namespace.clone(),
            Path::new("no-such-dir"),
        )
        .await
        .unwrap();

    assert_eq!(entries, empty, "list_dir(\"no-such-dir\")");
}

#[test]
#[tracing::instrument]
async fn exists_on_a_blob_that_also_has_blobs_below_gives_a_file(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "exists_on_a_blob_that_also_has_blobs_below_gives_a_file";

    storage
        .put_raw(
            label,
            "put-blob",
            namespace.clone(),
            Path::new("a"),
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    storage
        .put_raw(
            label,
            "put-below",
            namespace.clone(),
            Path::new("a/b"),
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    assert_eq!(
        storage
            .exists(label, "exists-blob", namespace.clone(), Path::new("a"))
            .await
            .unwrap(),
        ExistsResult::File
    );
}

#[test]
#[tracing::instrument]
async fn a_read_at_a_root_path_finds_no_blob(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "a_read_at_a_root_path_finds_no_blob";

    // A blob at the root of the namespace must not answer for the root itself.
    storage
        .put_raw(
            label,
            "put-blob",
            namespace.clone(),
            Path::new("blob"),
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    for root_path in ROOT_PATHS {
        let path = Path::new(root_path);

        assert_eq!(
            storage
                .get_raw(label, "get-raw", namespace.clone(), path)
                .await
                .unwrap(),
            None,
            "get_raw({root_path:?})"
        );

        assert!(
            storage
                .get_stream(label, "get-stream", namespace.clone(), path)
                .await
                .unwrap()
                .is_none(),
            "get_stream({root_path:?})"
        );

        assert!(
            storage
                .get_metadata(label, "get-metadata", namespace.clone(), path)
                .await
                .unwrap()
                .is_none(),
            "get_metadata({root_path:?})"
        );

        assert_eq!(
            storage
                .get_raw_slice(label, "get-raw-slice", namespace.clone(), path, 0, 1)
                .await
                .unwrap(),
            None,
            "get_raw_slice({root_path:?})"
        );

        // A length of zero and a length of one byte, because the S3 backend reads the head of
        // the object for the first and the object for the second.
        let range_streams = futures::stream::iter([0, 1])
            .then(|length| {
                storage.get_range_stream(
                    label,
                    "get-range-stream",
                    namespace.clone(),
                    path,
                    0,
                    length,
                )
            })
            .map(|stream| stream.unwrap().is_none())
            .collect::<Vec<_>>()
            .await;
        assert_eq!(
            range_streams,
            vec![true, true],
            "get_range_stream({root_path:?}, 0, 0 and 1)"
        );
    }
}

#[test]
#[tracing::instrument]
async fn a_write_at_a_root_path_is_an_error(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "a_write_at_a_root_path_is_an_error";
    let data = Bytes::from("payload").to_vec();

    for root_path in ROOT_PATHS {
        let path = Path::new(root_path);

        assert_eq!(
            storage
                .put_raw(label, "put-raw", namespace.clone(), path, &data)
                .await
                .err()
                .and_then(name_error),
            Some(BlobNameError::NoName {
                path: PathBuf::new()
            }),
            "put_raw({root_path:?})"
        );

        let stream = (&data)
            .map_item(|i| i.map_err(widen_infallible))
            .map_error(widen_infallible)
            .erased();

        assert_eq!(
            storage
                .put_stream(label, "put-stream", namespace.clone(), path, &stream)
                .await
                .err()
                .and_then(name_error),
            Some(BlobNameError::NoName {
                path: PathBuf::new()
            }),
            "put_stream({root_path:?})"
        );

        assert_eq!(
            storage
                .get_raw(label, "get-raw", namespace.clone(), path)
                .await
                .unwrap(),
            None,
            "a write at {root_path:?} left a blob behind"
        );
    }

    assert_eq!(
        storage
            .list_dir(label, "list-root", namespace.clone(), Path::new(""))
            .await
            .unwrap(),
        Vec::<PathBuf>::new()
    );
}

#[test]
#[tracing::instrument]
async fn a_delete_at_a_root_path_deletes_no_blob(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "a_delete_at_a_root_path_deletes_no_blob";

    storage
        .put_raw(
            label,
            "put-blob",
            namespace.clone(),
            Path::new("blob"),
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    for root_path in ROOT_PATHS {
        storage
            .delete(label, "delete", namespace.clone(), Path::new(root_path))
            .await
            .unwrap_or_else(|err| panic!("delete({root_path:?}) failed: {err}"));

        storage
            .delete_many(
                label,
                "delete-many",
                namespace.clone(),
                &[PathBuf::from(root_path)],
            )
            .await
            .unwrap_or_else(|err| panic!("delete_many([{root_path:?}]) failed: {err}"));

        assert_eq!(
            storage
                .get_raw(label, "get-blob", namespace.clone(), Path::new("blob"))
                .await
                .unwrap(),
            Some(Bytes::from("payload").to_vec()),
            "a delete at {root_path:?} removed a blob"
        );
    }
}

#[test]
#[tracing::instrument]
async fn a_copy_or_a_move_at_a_root_path_is_an_error(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "a_copy_or_a_move_at_a_root_path_is_an_error";

    storage
        .put_raw(
            label,
            "put-blob",
            namespace.clone(),
            Path::new("blob"),
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    for root_path in ROOT_PATHS {
        for (from, to) in [(root_path, "blob"), ("blob", root_path)] {
            assert_eq!(
                storage
                    .copy(
                        label,
                        "copy",
                        namespace.clone(),
                        Path::new(from),
                        Path::new(to)
                    )
                    .await
                    .err()
                    .and_then(name_error),
                Some(BlobNameError::NoName {
                    path: PathBuf::new()
                }),
                "copy({from:?}, {to:?})"
            );

            assert_eq!(
                storage
                    .r#move(
                        label,
                        "move",
                        namespace.clone(),
                        Path::new(from),
                        Path::new(to)
                    )
                    .await
                    .err()
                    .and_then(name_error),
                Some(BlobNameError::NoName {
                    path: PathBuf::new()
                }),
                "move({from:?}, {to:?})"
            );
        }

        assert_eq!(
            storage
                .get_raw(label, "get-blob", namespace.clone(), Path::new("blob"))
                .await
                .unwrap(),
            Some(Bytes::from("payload").to_vec()),
            "a copy or a move at {root_path:?} changed the blob"
        );

        assert_eq!(
            storage
                .get_raw(label, "get-root", namespace.clone(), Path::new(root_path))
                .await
                .unwrap(),
            None,
            "a copy or a move at {root_path:?} left a blob behind"
        );
    }
}

#[test]
#[tracing::instrument]
async fn a_directory_of_blobs_goes_when_its_last_blob_goes(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "a_directory_of_blobs_goes_when_its_last_blob_goes";

    // No create_dir: the directory `only` exists because a blob is below it.
    storage
        .put_raw(
            label,
            "put-blob",
            namespace.clone(),
            Path::new("only/blob"),
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    storage
        .delete(
            label,
            "delete-blob",
            namespace.clone(),
            Path::new("only/blob"),
        )
        .await
        .unwrap();

    assert_eq!(
        storage
            .exists(label, "exists-only", namespace.clone(), Path::new("only"))
            .await
            .unwrap(),
        ExistsResult::DoesNotExist
    );

    assert!(
        !storage
            .delete_dir(label, "delete-only", namespace.clone(), Path::new("only"))
            .await
            .unwrap()
            .is_some()
    );

    // A directory that create_dir made stays after its last blob goes.
    storage
        .create_dir(label, "create-kept", namespace.clone(), Path::new("kept"))
        .await
        .unwrap();

    storage
        .put_raw(
            label,
            "put-kept-blob",
            namespace.clone(),
            Path::new("kept/blob"),
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    storage
        .delete(
            label,
            "delete-kept-blob",
            namespace.clone(),
            Path::new("kept/blob"),
        )
        .await
        .unwrap();

    assert_eq!(
        storage
            .exists(label, "exists-kept", namespace.clone(), Path::new("kept"))
            .await
            .unwrap(),
        ExistsResult::Directory
    );

    assert!(
        storage
            .delete_dir(label, "delete-kept", namespace.clone(), Path::new("kept"))
            .await
            .unwrap()
            .is_some()
    );
}

#[test]
#[tracing::instrument]
async fn delete_dir_deletes_a_directory_further_up_that_only_holds_blobs(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "delete_dir_deletes_a_directory_further_up_that_only_holds_blobs";
    let blob_path = Path::new("a/b/c/blob");

    // No create_dir: the directories `a`, `a/b` and `a/b/c` exist because a blob is below them.
    storage
        .put_raw(
            label,
            "put-blob",
            namespace.clone(),
            blob_path,
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    assert!(
        storage
            .delete_dir(label, "delete-dir", namespace.clone(), Path::new("a"))
            .await
            .unwrap()
            .is_some()
    );

    assert_eq!(
        storage
            .get_raw(label, "get-blob", namespace.clone(), blob_path)
            .await
            .unwrap(),
        None
    );

    assert_eq!(
        storage
            .exists(label, "exists-dir", namespace.clone(), Path::new("a"))
            .await
            .unwrap(),
        ExistsResult::DoesNotExist
    );
}

#[test]
#[tracing::instrument]
async fn get_metadata_of_a_created_directory_gives_metadata(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "get_metadata_of_a_created_directory_gives_metadata";

    storage
        .create_dir(label, "create-dir", namespace.clone(), Path::new("made"))
        .await
        .unwrap();

    // A container of the blob store gets its time from here, so a directory that create_dir made
    // has metadata.
    assert!(
        storage
            .get_metadata(
                label,
                "get-metadata-dir",
                namespace.clone(),
                Path::new("made")
            )
            .await
            .unwrap()
            .is_some()
    );
}

#[test]
#[tracing::instrument]
async fn get_metadata_of_a_created_directory_gives_a_size_of_zero(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "get_metadata_of_a_created_directory_gives_a_size_of_zero";

    storage
        .create_dir(label, "create-dir", namespace.clone(), Path::new("made"))
        .await
        .unwrap();

    assert_eq!(
        storage
            .get_metadata(
                label,
                "get-metadata-dir",
                namespace.clone(),
                Path::new("made")
            )
            .await
            .unwrap()
            .unwrap()
            .size,
        0
    );
}

#[test]
#[tracing::instrument]
async fn get_metadata_of_a_directory_of_blobs_finds_no_blob(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "get_metadata_of_a_directory_of_blobs_finds_no_blob";

    // No create_dir: the directory `implied` exists because a blob is below it.
    storage
        .put_raw(
            label,
            "put-blob",
            namespace.clone(),
            Path::new("implied/blob"),
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    assert!(
        storage
            .get_metadata(
                label,
                "get-metadata-dir",
                namespace.clone(),
                Path::new("implied")
            )
            .await
            .unwrap()
            .is_none()
    );

    assert_eq!(
        storage
            .get_metadata(
                label,
                "get-metadata-blob",
                namespace.clone(),
                Path::new("implied/blob")
            )
            .await
            .unwrap()
            .unwrap()
            .size,
        "payload".len() as u64
    );
}

#[test]
#[tracing::instrument]
async fn a_copy_or_a_move_onto_itself_changes_nothing(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "a_copy_or_a_move_onto_itself_changes_nothing";

    storage
        .put_raw(
            label,
            "put-blob",
            namespace.clone(),
            Path::new("dir/blob"),
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    // Two forms of one path name the same blob.
    for (from, to) in [
        ("dir/blob", "dir/blob"),
        ("dir/blob", "./dir/blob"),
        ("./dir/blob", "dir/blob"),
    ] {
        storage
            .copy(
                label,
                "copy",
                namespace.clone(),
                Path::new(from),
                Path::new(to),
            )
            .await
            .unwrap_or_else(|err| panic!("copy({from:?}, {to:?}) failed: {err}"));

        storage
            .r#move(
                label,
                "move",
                namespace.clone(),
                Path::new(from),
                Path::new(to),
            )
            .await
            .unwrap_or_else(|err| panic!("move({from:?}, {to:?}) failed: {err}"));

        assert_eq!(
            storage
                .get_raw(label, "get-blob", namespace.clone(), Path::new("dir/blob"))
                .await
                .unwrap(),
            Some(Bytes::from("payload").to_vec()),
            "copy({from:?}, {to:?}) or move({from:?}, {to:?}) changed the blob"
        );
    }
}

#[test]
#[tracing::instrument]
async fn a_copy_or_a_move_onto_itself_needs_a_blob(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "a_copy_or_a_move_onto_itself_needs_a_blob";

    // Two forms of one path name the same blob.
    for (from, to) in [
        ("missing/blob", "missing/blob"),
        ("./missing/blob", "missing/blob"),
    ] {
        assert!(
            storage
                .copy(
                    label,
                    "copy",
                    namespace.clone(),
                    Path::new(from),
                    Path::new(to)
                )
                .await
                .is_err(),
            "copy({from:?}, {to:?})"
        );

        assert!(
            storage
                .r#move(
                    label,
                    "move",
                    namespace.clone(),
                    Path::new(from),
                    Path::new(to)
                )
                .await
                .is_err(),
            "move({from:?}, {to:?})"
        );
    }
}

#[test]
#[tracing::instrument]
async fn a_copy_or_a_move_to_another_path_writes_the_blob_there(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[dimension(ns)] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "a_copy_or_a_move_to_another_path_writes_the_blob_there";
    let read = |path: &'static str| {
        let storage = &storage;
        let namespace = namespace.clone();
        async move {
            storage
                .get_raw(label, "get-raw", namespace, Path::new(path))
                .await
                .unwrap()
        }
    };

    storage
        .put_raw(
            label,
            "put-blob",
            namespace.clone(),
            Path::new("a/x"),
            &Bytes::from("payload"),
        )
        .await
        .unwrap();

    storage
        .copy(
            label,
            "copy",
            namespace.clone(),
            Path::new("a/x"),
            Path::new("b/y"),
        )
        .await
        .unwrap();
    let after_copy = (read("a/x").await, read("b/y").await);

    storage
        .r#move(
            label,
            "move",
            namespace.clone(),
            Path::new("b/y"),
            Path::new("c/z"),
        )
        .await
        .unwrap();
    let after_move = (read("b/y").await, read("c/z").await);

    // The answer is true when the error downcasts to `BlobMissingError`.
    let missing_source = storage
        .copy(
            label,
            "copy-missing",
            namespace.clone(),
            Path::new("missing/blob"),
            Path::new("d/w"),
        )
        .await
        .map_err(|error| error.downcast_ref::<BlobMissingError>().is_some());

    let payload = Some(Bytes::from("payload").to_vec());
    assert_eq!(
        (after_copy, after_move, missing_source, read("d/w").await),
        (
            (payload.clone(), payload.clone()),
            (None, payload),
            Err(true),
            None
        )
    );
}

#[test]
#[tracing::instrument]
async fn put_raw_if_absent_writes_a_blob_where_the_path_has_none(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[tagged_as("fss")] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "put_raw_if_absent_writes_a_blob_where_the_path_has_none";
    let path = Path::new("dir/blob");

    let written = storage
        .put_raw_if_absent(label, "put-if-absent", namespace.clone(), path, b"first")
        .await
        .unwrap();
    let read = storage
        .get_raw(label, "get-raw", namespace.clone(), path)
        .await
        .unwrap();

    assert_eq!(
        (written, read),
        (PutIfAbsent::Written, Some(b"first".to_vec()))
    );
}

#[test]
#[tracing::instrument]
async fn put_raw_if_absent_keeps_the_blob_that_is_at_the_path(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[tagged_as("fss")] namespace: &BlobStorageNamespace,
) {
    // One blob comes from `put_raw` and one from `put_raw_if_absent`. The call refuses both, and
    // each keeps its first bytes.
    let storage = test.get_blob_storage().await;
    let label = "put_raw_if_absent_keeps_the_blob_that_is_at_the_path";
    let put = Path::new("put");
    let conditional = Path::new("dir/conditional");
    storage
        .put_raw(label, "put-raw", namespace.clone(), put, b"first")
        .await
        .unwrap();
    let first_conditional = storage
        .put_raw_if_absent(
            label,
            "put-if-absent",
            namespace.clone(),
            conditional,
            b"first",
        )
        .await
        .unwrap();

    let second_put = storage
        .put_raw_if_absent(label, "put-if-absent", namespace.clone(), put, b"second")
        .await
        .unwrap();
    let second_conditional = storage
        .put_raw_if_absent(
            label,
            "put-if-absent",
            namespace.clone(),
            conditional,
            b"second",
        )
        .await
        .unwrap();
    let read_put = storage
        .get_raw(label, "get-raw", namespace.clone(), put)
        .await
        .unwrap();
    let read_conditional = storage
        .get_raw(label, "get-raw", namespace.clone(), conditional)
        .await
        .unwrap();

    assert_eq!(
        (
            first_conditional,
            second_put,
            second_conditional,
            read_put,
            read_conditional
        ),
        (
            PutIfAbsent::Written,
            PutIfAbsent::AlreadyExists,
            PutIfAbsent::AlreadyExists,
            Some(b"first".to_vec()),
            Some(b"first".to_vec())
        )
    );
}

#[test]
#[tracing::instrument]
async fn put_raw_if_absent_writes_again_after_a_delete(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[tagged_as("fss")] namespace: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "put_raw_if_absent_writes_again_after_a_delete";
    let path = Path::new("blob");
    let first = storage
        .put_raw_if_absent(label, "put-if-absent", namespace.clone(), path, b"first")
        .await
        .unwrap();
    storage
        .delete(label, "delete", namespace.clone(), path)
        .await
        .unwrap();

    let second = storage
        .put_raw_if_absent(label, "put-if-absent", namespace.clone(), path, b"second")
        .await
        .unwrap();
    let read = storage
        .get_raw(label, "get-raw", namespace.clone(), path)
        .await
        .unwrap();

    assert_eq!(
        (first, second, read),
        (
            PutIfAbsent::Written,
            PutIfAbsent::Written,
            Some(b"second".to_vec())
        )
    );
}

#[test]
#[tracing::instrument]
async fn of_concurrent_put_raw_if_absent_calls_on_one_path_one_writes(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[tagged_as("fss")] namespace: &BlobStorageNamespace,
) {
    // Each call writes other bytes, so the blob tells which call wrote it. The calls run at the
    // same time. The filesystem backend writes on blocking threads, the SQLite pool has more than
    // one connection, and S3 gets the requests in parallel.
    let storage = test.get_blob_storage().await;
    let label = "of_concurrent_put_raw_if_absent_calls_on_one_path_one_writes";
    let path = Path::new("dir/blob");
    let payloads = (0..16)
        .map(|writer| format!("writer {writer}").into_bytes())
        .collect::<Vec<_>>();

    let results = futures::future::join_all(payloads.iter().map(|payload| {
        storage.put_raw_if_absent(label, "put-if-absent", namespace.clone(), path, payload)
    }))
    .await
    .into_iter()
    .collect::<Result<Vec<_>, _>>()
    .unwrap();
    let read = storage
        .get_raw(label, "get-raw", namespace.clone(), path)
        .await
        .unwrap();
    let writers = results
        .iter()
        .zip(&payloads)
        .filter(|(result, _)| **result == PutIfAbsent::Written)
        .map(|(_, payload)| payload.clone())
        .collect::<Vec<_>>();

    assert_eq!(
        (writers.len(), read.map(|read| writers.contains(&read))),
        (1, Some(true)),
        "{results:?}"
    );
}

#[test]
#[tracing::instrument]
async fn put_raw_if_absent_at_a_root_path_gives_the_no_name_error(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[tagged_as("fss")] namespace: &BlobStorageNamespace,
) {
    // A root path is a directory, and a blob cannot be where a directory is. Each backend gives
    // the error of the name, which is permanent, before it writes anything.
    let storage = test.get_blob_storage().await;
    let label = "put_raw_if_absent_at_a_root_path_gives_the_no_name_error";
    let storage = &storage;

    let errors = futures::future::join_all(ROOT_PATHS.map(|root_path| async move {
        storage
            .put_raw_if_absent(
                label,
                "put-if-absent",
                namespace.clone(),
                Path::new(root_path),
                b"payload",
            )
            .await
            .err()
            .and_then(name_error)
    }))
    .await;

    assert_eq!(
        errors,
        ROOT_PATHS.map(|_| Some(BlobNameError::NoName {
            path: PathBuf::new()
        }))
    );
}

#[test]
#[tracing::instrument]
async fn fs_put_raw_if_absent_gives_the_error_of_a_name_that_the_filesystem_refuses(
    #[tagged_as("fs")] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[tagged_as("fss")] namespace: &BlobStorageNamespace,
) {
    // The backend writes a name of 3000 bytes as 6000 hex characters in parts of at most 242
    // bytes, so the path on disk is longer than the filesystem that holds the storage accepts.
    // The write of the file fails with an error that is not "already exists". The call gives that
    // error and writes no blob.
    let storage = test.get_blob_storage().await;
    let label = "fs_put_raw_if_absent_gives_the_error_of_a_name_that_the_filesystem_refuses";
    let too_long = "x".repeat(3000);

    let written = storage
        .put_raw_if_absent(
            label,
            "put-if-absent",
            namespace.clone(),
            Path::new(&too_long),
            b"payload",
        )
        .await;
    let listed = sorted_listing(&storage, namespace, "").await;

    assert!(written.is_err(), "{written:?}");
    assert_eq!(listed, Vec::new());
}

#[test]
#[tracing::instrument]
async fn the_filesystem_snapshots_namespace_gives_each_agent_incarnation_its_own_location(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
) {
    // Each namespace holds a blob at the same path with its own bytes. The agents differ in their
    // ID, their environment or their incarnation. Two agent IDs differ only in their type tag, and
    // two differ only in their H. The last three namespaces are other kinds of namespace of the
    // same environment. The two oplog payload namespaces are of two agents that differ only in
    // their type tag.
    let storage = test.get_blob_storage().await;
    let label = "the_filesystem_snapshots_namespace_gives_each_agent_incarnation_its_own_location";
    let environment = "0a8cd1b1-5c35-4f0e-9c67-2bb4c0f0f3a1";
    let other_environment = "1b9de2c2-6d46-4a1f-8d78-3cc5d101a4b2";
    let agent = AgentId::from_parts(3, 0x51);
    let other_h_agent = AgentId::from_parts(3, 0x52);
    let other_type_agent = AgentId::from_parts(4, 0x51);
    let oplog_payload_of = |agent_id: AgentId| BlobStorageNamespace::OplogPayload {
        environment_id: EnvironmentId(Uuid::parse_str(environment).unwrap()),
        agent_id,
        agent_mode: AgentMode::Durable,
    };
    let fingerprint = "4e0a15f5-9a79-4d4c-8a0b-6ff8a434d7e5";
    let other_fingerprint = "5f1b26a6-ab8a-4e5d-9b1c-70a9b545e8f6";
    let namespaces = [
        filesystem_snapshots_of(environment, agent, fingerprint),
        filesystem_snapshots_of(environment, other_h_agent, fingerprint),
        filesystem_snapshots_of(other_environment, agent, fingerprint),
        filesystem_snapshots_of(environment, other_type_agent, fingerprint),
        filesystem_snapshots_of(environment, agent, other_fingerprint),
        oplog_payload_of(agent),
        oplog_payload_of(other_type_agent),
        BlobStorageNamespace::CustomStorage {
            environment_id: EnvironmentId(Uuid::parse_str(environment).unwrap()),
        },
    ];
    let path = Path::new("tree/blob");
    futures::stream::iter(namespaces.iter().enumerate())
        .then(|(index, namespace)| {
            let storage = storage.clone();
            async move {
                storage
                    .put_raw(
                        label,
                        "put-raw",
                        namespace.clone(),
                        path,
                        format!("namespace {index}").as_bytes(),
                    )
                    .await
            }
        })
        .try_collect::<Vec<_>>()
        .await
        .unwrap();

    let read = |namespace: BlobStorageNamespace| {
        let storage = storage.clone();
        async move {
            (
                storage
                    .get_raw(label, "get-raw", namespace.clone(), path)
                    .await
                    .unwrap(),
                sorted_listing(&storage, &namespace, "").await,
            )
        }
    };
    let before_delete = futures::stream::iter(namespaces.clone())
        .then(read)
        .collect::<Vec<_>>()
        .await;
    storage
        .delete(label, "delete", namespaces[0].clone(), path)
        .await
        .unwrap();
    let after_delete = futures::stream::iter(namespaces.clone())
        .then(read)
        .collect::<Vec<_>>()
        .await;

    let own_blob = |index: usize| {
        (
            Some(format!("namespace {index}").into_bytes()),
            listed_blobs(&[("tree/blob", format!("namespace {index}").len())]),
        )
    };
    assert_eq!(
        before_delete,
        (0..namespaces.len()).map(own_blob).collect::<Vec<_>>()
    );
    assert_eq!(
        after_delete,
        std::iter::once((None, Vec::new()))
            .chain((1..namespaces.len()).map(own_blob))
            .collect::<Vec<_>>()
    );
}

/// The namespace of another incarnation of the agent of [`filesystem_snapshots`], whose location
/// is in the same bucket under another prefix.
fn other_incarnation() -> BlobStorageNamespace {
    filesystem_snapshots_of(
        "4c8c5ff4-2a42-4e81-ac48-e63005f609fd",
        snapshot_agent(),
        "6a2e7b3c-1d4f-4b8c-ae20-7f3b4c5d6e7f",
    )
}

#[test]
#[tracing::instrument]
async fn copy_between_writes_the_blob_into_another_namespace_and_keeps_the_source(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
) {
    let storage = test.get_blob_storage().await;
    let label = "copy_between_writes_the_blob_into_another_namespace_and_keeps_the_source";
    let (source, same_bucket, other_bucket) = (
        filesystem_snapshots(),
        other_incarnation(),
        custom_storage(),
    );
    let blobs = [("data/ab/pack", "payload"), ("empty", "")];
    futures::stream::iter(blobs)
        .then(|(path, content)| {
            let (storage, source) = (&storage, &source);
            async move {
                storage
                    .put_raw(
                        label,
                        "put-raw",
                        source.clone(),
                        Path::new(path),
                        content.as_bytes(),
                    )
                    .await
            }
        })
        .try_collect::<Vec<_>>()
        .await
        .unwrap();

    let copied = futures::stream::iter([
        (same_bucket.clone(), "data/ab/pack", "data/ab/pack"),
        (same_bucket.clone(), "empty", "empty"),
        (other_bucket.clone(), "data/ab/pack", "elsewhere/pack"),
    ])
    .then(|(target, from, to)| {
        let (storage, source) = (&storage, &source);
        async move {
            storage
                .copy_between(
                    label,
                    "copy-between",
                    source.clone(),
                    Path::new(from),
                    target.clone(),
                    Path::new(to),
                )
                .await?;
            storage
                .get_raw(label, "get-raw", target, Path::new(to))
                .await
        }
    })
    .try_collect::<Vec<_>>()
    .await
    .unwrap();
    let kept = storage
        .get_raw(label, "get-raw", source, Path::new("data/ab/pack"))
        .await
        .unwrap();

    assert_eq!(
        (copied, kept),
        (
            vec![
                Some(b"payload".to_vec()),
                Some(Vec::new()),
                Some(b"payload".to_vec())
            ],
            Some(b"payload".to_vec())
        )
    );
}

#[test]
#[tracing::instrument]
async fn copy_between_from_a_missing_source_gives_blob_missing_error_and_writes_nothing(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
) {
    let storage = test.get_blob_storage().await;
    let label = "copy_between_from_a_missing_source_gives_blob_missing_error_and_writes_nothing";

    let copied = storage
        .copy_between(
            label,
            "copy-between",
            filesystem_snapshots(),
            Path::new("missing/blob"),
            other_incarnation(),
            Path::new("target"),
        )
        .await;
    let written = storage
        .get_raw(label, "get-raw", other_incarnation(), Path::new("target"))
        .await
        .unwrap();

    assert_eq!(
        (
            copied.map_err(|error| error.downcast_ref::<BlobMissingError>().is_some()),
            written
        ),
        (Err(true), None)
    );
}

#[test]
#[tracing::instrument]
async fn copy_between_from_a_directory_or_from_below_a_file_gives_blob_missing_error_and_writes_nothing(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
) {
    let storage = test.get_blob_storage().await;
    let label = "copy_between_from_a_directory_or_from_below_a_file_gives_blob_missing_error_and_writes_nothing";
    storage
        .put_raw(
            label,
            "put-raw",
            filesystem_snapshots(),
            Path::new("directory/blob"),
            b"payload",
        )
        .await
        .unwrap();

    let copied = futures::stream::iter([
        ("directory", "target/from-directory"),
        ("directory/blob/below", "target/from-below-a-file"),
    ])
    .then(|(from, to)| {
        let storage = &storage;
        async move {
            storage
                .copy_between(
                    label,
                    "copy-between",
                    filesystem_snapshots(),
                    Path::new(from),
                    other_incarnation(),
                    Path::new(to),
                )
                .await
                .map_err(|error| error.downcast_ref::<BlobMissingError>().is_some())
        }
    })
    .collect::<Vec<_>>()
    .await;
    let written = storage
        .exists(label, "exists", other_incarnation(), Path::new("target"))
        .await
        .unwrap();

    assert_eq!(
        (copied, written),
        (vec![Err(true), Err(true)], ExistsResult::DoesNotExist)
    );
}

#[test]
#[tracing::instrument]
async fn copy_between_at_a_root_path_is_an_error(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
) {
    let storage = test.get_blob_storage().await;
    let label = "copy_between_at_a_root_path_is_an_error";
    storage
        .put_raw(
            label,
            "put-raw",
            filesystem_snapshots(),
            Path::new("blob"),
            b"payload",
        )
        .await
        .unwrap();

    let errors = futures::stream::iter(
        ROOT_PATHS
            .iter()
            .flat_map(|root| [(*root, "blob"), ("blob", *root)]),
    )
    .then(|(from, to)| {
        let storage = &storage;
        async move {
            storage
                .copy_between(
                    label,
                    "copy-between",
                    filesystem_snapshots(),
                    Path::new(from),
                    other_incarnation(),
                    Path::new(to),
                )
                .await
                .err()
                .and_then(name_error)
        }
    })
    .collect::<Vec<_>>()
    .await;

    assert!(
        errors.iter().all(|error| *error
            == Some(BlobNameError::NoName {
                path: PathBuf::new()
            })),
        "{errors:?}"
    );
}

#[test]
#[tracing::instrument]
async fn copy_between_onto_the_same_path_in_the_same_namespace_changes_nothing(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
) {
    let storage = test.get_blob_storage().await;
    let label = "copy_between_onto_the_same_path_in_the_same_namespace_changes_nothing";
    storage
        .put_raw(
            label,
            "put-raw",
            filesystem_snapshots(),
            Path::new("blob"),
            b"payload",
        )
        .await
        .unwrap();
    let copy_onto_itself = |path: &'static str| {
        let storage = &storage;
        async move {
            storage
                .copy_between(
                    label,
                    "copy-between",
                    filesystem_snapshots(),
                    Path::new(path),
                    filesystem_snapshots(),
                    Path::new(path),
                )
                .await
        }
    };

    let present = copy_onto_itself("blob").await;
    let missing = copy_onto_itself("missing").await;
    let after = storage
        .get_raw(label, "get-raw", filesystem_snapshots(), Path::new("blob"))
        .await
        .unwrap();

    assert!(present.is_ok(), "{present:?}");
    assert!(
        missing
            .err()
            .is_some_and(|error| error.downcast_ref::<BlobMissingError>().is_some())
    );
    assert_eq!(after, Some(b"payload".to_vec()));
}

#[test]
#[tracing::instrument]
async fn copy_between_checks_each_name_before_it_becomes_a_key(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
) {
    let storage = test.get_blob_storage().await;
    let label = "copy_between_checks_each_name_before_it_becomes_a_key";
    storage
        .put_raw(
            label,
            "put-raw",
            filesystem_snapshots(),
            Path::new("blob"),
            b"payload",
        )
        .await
        .unwrap();

    let broken = futures::stream::iter([("a/../blob", "target"), ("blob", "a/../target")])
        .then(|(from, to)| {
            let storage = &storage;
            async move {
                storage
                    .copy_between(
                        label,
                        "copy-between",
                        filesystem_snapshots(),
                        Path::new(from),
                        other_incarnation(),
                        Path::new(to),
                    )
                    .await
                    .err()
                    .and_then(name_error)
                    .is_some()
            }
        })
        .collect::<Vec<_>>()
        .await;
    let written = storage
        .get_raw(label, "get-raw", other_incarnation(), Path::new("target"))
        .await
        .unwrap();

    assert_eq!((broken, written), (vec![true, true], None));
}

#[test]
#[tracing::instrument]
async fn a_delete_of_a_missing_blob_succeeds(
    #[dimension(storage)] test: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[tagged_as("fss")] snapshots: &BlobStorageNamespace,
    #[tagged_as("cs")] custom: &BlobStorageNamespace,
) {
    let storage = test.get_blob_storage().await;
    let label = "a_delete_of_a_missing_blob_succeeds";
    let path = Path::new("missing/blob");

    let deleted = (
        storage
            .delete(label, "delete", snapshots.clone(), path)
            .await
            .map_err(|error| error.to_string()),
        storage
            .delete(label, "delete", custom.clone(), path)
            .await
            .map_err(|error| error.to_string()),
    );

    assert_eq!(deleted, (Ok(()), Ok(())));
}

/// A name that the filesystem backend keeps in more than one part on disk. RustFS refuses a
/// name of more than 255 bytes, which AWS S3 accepts, so the name stays below that.
fn long_name() -> String {
    "l".repeat(250)
}

/// The paths that the agreement probe gives to each method: blobs, a blob over a created
/// directory, a blob below a blob, directories that `create_dir` made and directories that only
/// hold blobs, paths with nothing at them, other forms of those paths, and names that break a rule.
fn probed_paths() -> Vec<PathBuf> {
    let long = long_name();
    let mut paths = [
        "",
        ".",
        "./",
        "blob",
        "./blob",
        "blob/",
        "blob//",
        "made",
        "made/",
        "made/deep",
        "made/deep/er",
        "only",
        "only/blob",
        "a",
        "a/b",
        "a//b",
        "a/./b",
        "missing",
        "missing/below",
        "Case",
        "case",
        r"x\y",
        &long,
        "../up",
        "up/../down",
        "/absolute",
        "__dir_marker",
        "made/__dir_marker",
    ]
    .map(PathBuf::from)
    .to_vec();
    platform::append_non_utf8_path(&mut paths);
    paths
}

#[cfg(unix)]
mod platform {
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    pub(super) fn append_non_utf8_path(paths: &mut Vec<PathBuf>) {
        paths.push(PathBuf::from(std::ffi::OsStr::from_bytes(b"non\xFFutf8")));
    }
}

#[cfg(not(unix))]
mod platform {
    pub(super) fn append_non_utf8_path(_paths: &mut Vec<std::path::PathBuf>) {}
}

/// Gives the text of an answer that is the same on two backends that agree: a value as its debug
/// text, and an error as its kind. An error with no kind of the blob storage gives one text,
/// because each backend words such an error in its own way.
fn probe_answer<T: Debug>(result: Result<T, Error>) -> String {
    match result {
        Ok(value) => format!("{value:?}"),
        Err(error) => {
            if let Some(name) = error.downcast_ref::<BlobNameError>() {
                format!("Err({name:?})")
            } else if error.downcast_ref::<BlobMissingError>().is_some() {
                "Err(BlobMissingError)".to_string()
            } else if error.downcast_ref::<BlobRangeError>().is_some() {
                "Err(BlobRangeError)".to_string()
            } else {
                "Err(backend error)".to_string()
            }
        }
    }
}

/// The answers of the probe, each with the step that gave it.
struct Probe<'a> {
    storage: &'a Arc<dyn BlobStorage + Send + Sync>,
    namespace: BlobStorageNamespace,
    answers: Vec<(String, String)>,
}

impl Probe<'_> {
    fn record<T: Debug>(&mut self, step: String, result: Result<T, Error>) {
        self.answers.push((step, probe_answer(result)));
    }

    /// Records the answer of each method that reads at `path`. A blob is its text, a stream its
    /// length, metadata its size, and a listing its sorted paths.
    async fn read(&mut self, phase: &str, path: &Path) {
        let (storage, namespace) = (self.storage, self.namespace.clone());
        let label = "the_backends_give_the_same_answers";
        let raw = storage
            .get_raw(label, "get-raw", namespace.clone(), path)
            .await
            .map(|blob| blob.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()));
        self.record(format!("{phase}: get_raw({path:?})"), raw);
        let stream = match storage
            .get_stream(label, "get-stream", namespace.clone(), path)
            .await
        {
            Ok(Some(stream)) => stream
                .try_fold(0, |length, chunk| async move { Ok(length + chunk.len()) })
                .await
                .map(Some),
            Ok(None) => Ok(None),
            Err(error) => Err(error),
        };
        self.record(format!("{phase}: get_stream({path:?})"), stream);
        let range = match storage
            .get_range_stream(label, "get-range-stream", namespace.clone(), path, 0, 1)
            .await
        {
            Ok(Some(range)) => range
                .stream
                .try_fold(0, |length, chunk| async move { Ok(length + chunk.len()) })
                .await
                .map(|length| Some((range.total_size, length))),
            Ok(None) => Ok(None),
            Err(error) => Err(error),
        };
        self.record(format!("{phase}: get_range_stream({path:?}, 0, 1)"), range);
        let slice = storage
            .get_raw_slice(label, "get-raw-slice", namespace.clone(), path, 0, 0)
            .await;
        self.record(format!("{phase}: get_raw_slice({path:?}, 0, 0)"), slice);
        let metadata = storage
            .get_metadata(label, "get-metadata", namespace.clone(), path)
            .await
            .map(|metadata| metadata.map(|metadata| metadata.size));
        self.record(format!("{phase}: get_metadata({path:?})"), metadata);
        let exists = storage
            .exists(label, "exists", namespace.clone(), path)
            .await;
        self.record(format!("{phase}: exists({path:?})"), exists);
        let listed = storage
            .list_dir(label, "list-dir", namespace.clone(), path)
            .await
            .map(|mut listed| {
                listed.sort();
                listed
            });
        self.record(format!("{phase}: list_dir({path:?})"), listed);
        let blobs = storage
            .list_blobs_below(label, "list-blobs-below", namespace, path)
            .await
            .map(|listed| {
                let mut listed = listed.into_vec();
                listed.sort();
                listed
            });
        self.record(format!("{phase}: list_blobs_below({path:?})"), blobs);
    }

    async fn read_all(&mut self, phase: &str, paths: &[PathBuf]) {
        for path in paths {
            self.read(phase, path).await;
        }
    }
}

/// Runs the same steps on a storage and gives each answer with its step. The steps make one
/// layout, read every path of [`probed_paths`], and then give each path to each method that
/// changes the storage, reading every path again after each kind of change.
async fn probe_the_backend(
    storage: &Arc<dyn BlobStorage + Send + Sync>,
    namespace: &BlobStorageNamespace,
    other_namespace: &BlobStorageNamespace,
) -> Vec<(String, String)> {
    let label = "the_backends_give_the_same_answers";
    let paths = probed_paths();
    let mut probe = Probe {
        storage,
        namespace: namespace.clone(),
        answers: Vec::new(),
    };

    for directory in ["made", "made/deep/er"] {
        let made = storage
            .create_dir(label, "create-dir", namespace.clone(), Path::new(directory))
            .await;
        probe.record(format!("layout: create_dir({directory:?})"), made);
    }
    let long = long_name();
    for blob in [
        "blob",
        "only/blob",
        "made",
        "a",
        "a/b",
        "Case",
        "case",
        r"x\y",
        &long,
    ] {
        let written = storage
            .put_raw(
                label,
                "put-raw",
                namespace.clone(),
                Path::new(blob),
                blob.as_bytes(),
            )
            .await;
        probe.record(format!("layout: put_raw({blob:?})"), written);
    }
    probe.read_all("layout", &paths).await;

    for path in &paths {
        let written = storage
            .put_raw_if_absent(
                label,
                "put-if-absent",
                namespace.clone(),
                path,
                b"if-absent",
            )
            .await;
        probe.record(format!("put_raw_if_absent({path:?})"), written);
    }
    probe.read_all("after put_raw_if_absent", &paths).await;

    for path in &paths {
        let copied = storage
            .copy(label, "copy", namespace.clone(), path, Path::new("copied"))
            .await;
        probe.record(format!("copy({path:?}, \"copied\")"), copied);
        probe.read("after copy", Path::new("copied")).await;
        let between = storage
            .copy_between(
                label,
                "copy-between",
                namespace.clone(),
                path,
                other_namespace.clone(),
                Path::new("copied"),
            )
            .await;
        probe.record(format!("copy_between({path:?}, \"copied\")"), between);
    }

    for path in &paths {
        let moved = storage
            .r#move(label, "move", namespace.clone(), path, Path::new("moved"))
            .await;
        probe.record(format!("move({path:?}, \"moved\")"), moved);
        let restored = storage
            .r#move(
                label,
                "move-back",
                namespace.clone(),
                Path::new("moved"),
                path,
            )
            .await;
        probe.record(format!("move(\"moved\", {path:?})"), restored);
    }
    probe.read_all("after move", &paths).await;

    for path in &paths {
        let data = path.to_string_lossy().as_bytes().to_vec();
        let stream = (&data)
            .map_item(|i| i.map_err(widen_infallible))
            .map_error(widen_infallible)
            .erased();
        let written = storage
            .put_stream(label, "put-stream", namespace.clone(), path, &stream)
            .await;
        probe.record(format!("put_stream({path:?})"), written);
    }
    probe.read_all("after put_stream", &paths).await;

    for path in &paths {
        let deleted = storage
            .delete(label, "delete", namespace.clone(), path)
            .await;
        probe.record(format!("delete({path:?})"), deleted);
    }
    probe.read_all("after delete", &paths).await;

    for path in &paths {
        let made = storage
            .create_dir(label, "create-dir", namespace.clone(), path)
            .await;
        probe.record(format!("create_dir({path:?})"), made);
    }
    probe.read_all("after create_dir", &paths).await;

    for path in &paths {
        let deleted = storage
            .delete_dir(label, "delete-dir", namespace.clone(), path)
            .await;
        probe.record(format!("delete_dir({path:?})"), deleted);
    }
    probe.read_all("after delete_dir", &paths).await;

    put_blobs(storage, namespace, &[("blob", 1), ("a/b", 2)]).await;
    let names = paths
        .iter()
        .filter(|path| path.to_str().is_some_and(|path| !path.starts_with('/')))
        .cloned()
        .collect::<Vec<_>>();
    let deleted = storage
        .delete_many(label, "delete-many", namespace.clone(), &paths)
        .await;
    probe.record("delete_many(every path)".to_string(), deleted);
    let deleted = storage
        .delete_many(label, "delete-many", namespace.clone(), &names)
        .await;
    probe.record(
        "delete_many(every relative UTF-8 path)".to_string(),
        deleted,
    );
    probe.read_all("after delete_many", &paths).await;

    probe.namespace = other_namespace.clone();
    probe.read("the other namespace", Path::new("")).await;
    probe.read("the other namespace", Path::new("copied")).await;

    probe.answers
}

/// Runs the agreement probe on one backend, in a namespace of its own and with a second namespace
/// for `copy_between`.
async fn probe_the_backend_in_namespaces(
    test: &Arc<dyn GetBlobStorage + Send + Sync>,
) -> Vec<(String, String)> {
    let storage = test.get_blob_storage().await;
    probe_the_backend(
        &storage,
        &in_another_environment(&custom_storage()),
        &in_another_environment(&custom_storage()),
    )
    .await
}

/// Every backend gives the answer of the in-memory backend at every step of the probe. No
/// difference is allowed: the name of the object with which S3 records a directory is a reserved
/// name on every backend, so the probe holds that name too.
#[test]
#[test_r::timeout("600s")]
#[tracing::instrument]
async fn the_backends_give_the_same_answers(
    #[tagged_as("in_memory")] in_memory: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[tagged_as("fs")] fs: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[tagged_as("s3")] s3: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[tagged_as("s3_prefixed")] s3_prefixed: &Arc<dyn GetBlobStorage + Send + Sync>,
    #[tagged_as("sqlite")] sqlite: &Arc<dyn GetBlobStorage + Send + Sync>,
) {
    let reference = probe_the_backend_in_namespaces(in_memory).await;
    let mut differences = Vec::new();
    for (backend, test) in [
        ("fs", fs),
        ("s3", s3),
        ("s3_prefixed", s3_prefixed),
        ("sqlite", sqlite),
    ] {
        let answers = probe_the_backend_in_namespaces(test).await;
        assert_eq!(
            answers.iter().map(|(step, _)| step).collect::<Vec<_>>(),
            reference.iter().map(|(step, _)| step).collect::<Vec<_>>(),
            "{backend} ran other steps"
        );
        for ((step, expected), (_, answer)) in reference.iter().zip(&answers) {
            if answer != expected {
                differences.push(format!(
                    "{backend}: {step}: {answer} (in_memory: {expected})"
                ));
            }
        }
    }

    assert!(
        differences.is_empty(),
        "the backends disagree:\n{}",
        differences.join("\n")
    );
}

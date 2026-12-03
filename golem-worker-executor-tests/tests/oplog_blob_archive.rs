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

use async_trait::async_trait;
use aws_config::BehaviorVersion;
use aws_config::meta::region::RegionProviderChain;
use aws_sdk_s3::Client;
use aws_sdk_s3::config::Credentials;
use golem_common::model::agent::AgentMode;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::{LogLevel, OplogEntry, OplogIndex};
use golem_common::model::type_id::TypeId;
use golem_common::model::{AgentFingerprint, AgentId, OwnedAgentId, RetryConfig, ScanCursor};
use golem_service_base::config::{S3BlobStorageConfig, S3BlobStorageCredentialsConfig};
use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
use golem_service_base::storage::blob::{
    BlobMetadata, BlobRangeStream, BlobStorage, BlobStorageNamespace, ExistsResult, ListedBlob,
    NormalizedBlobPath, PutIfAbsent, agent_path_segment, s3,
};
use golem_test_framework::components::s3::{DockerRustFs, S3Server};
use golem_worker_executor::services::oplog::{BlobOplogArchiveService, OplogArchiveService};
use golem_worker_executor::storage::indexed::IndexedStorage;
use golem_worker_executor::storage::indexed::memory::InMemoryIndexedStorage;
use golem_worker_executor_test_utils::{
    BlobStorageDecorator, BlobStorageInner, DecoratedBlobStorage, WorkerExecutorTestDependencies,
};
use pretty_assertions::assert_eq;
use std::collections::BTreeSet;
use std::fmt::{Debug, Formatter};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use test_r::{define_matrix_dimension, inherit_test_dep, test, test_dep};
use tokio::sync::Mutex;

inherit_test_dep!(WorkerExecutorTestDependencies);

/// A scan page that holds every agent of a test.
const PAGE: u64 = 100;

fn log_entry(message: &str) -> OplogEntry {
    OplogEntry::log(
        None,
        LogLevel::Debug,
        "test".to_string(),
        message.to_string(),
        None,
    )
}

fn archive_service(
    blob_storage: Arc<dyn BlobStorage + Send + Sync>,
    indexed_storage: Arc<dyn IndexedStorage + Send + Sync>,
    level: usize,
) -> BlobOplogArchiveService {
    BlobOplogArchiveService::new(blob_storage, indexed_storage, level, RetryConfig::default())
}

#[async_trait]
trait GetBlobStorage: Debug + Send + Sync {
    async fn get_blob_storage(&self) -> Arc<dyn BlobStorage + Send + Sync>;
}

struct InMemoryTest;

impl Debug for InMemoryTest {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "InMemoryTest")
    }
}

#[async_trait]
impl GetBlobStorage for InMemoryTest {
    async fn get_blob_storage(&self) -> Arc<dyn BlobStorage + Send + Sync> {
        Arc::new(InMemoryBlobStorage::new())
    }
}

#[test_dep(scope = PerWorker, tagged_as = "in_memory")]
fn in_memory() -> Arc<dyn GetBlobStorage + Send + Sync> {
    Arc::new(InMemoryTest)
}

/// Spins up a fresh RustFS container per `get_blob_storage` call and keeps it
/// alive for the lifetime of this per-worker dependency, so the returned S3
/// blob storage remains usable for the whole test. With `shared_bucket`, the
/// levels of the compressed oplog and the custom data share one bucket, and the
/// keys hold namespace prefixes.
pub(crate) struct S3Test {
    s3_servers: Mutex<Vec<DockerRustFs>>,
    shared_bucket: bool,
}

impl Debug for S3Test {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "S3Test")
    }
}

#[async_trait]
impl GetBlobStorage for S3Test {
    async fn get_blob_storage(&self) -> Arc<dyn BlobStorage + Send + Sync> {
        Arc::new(self.s3_storage().await)
    }
}

impl S3Test {
    /// Gives an S3 blob storage on a new RustFS container, which this dependency keeps alive. The
    /// container has every configured bucket. With `shared_bucket`, two compressed oplog levels
    /// and the custom data of a guest share one bucket.
    pub(crate) async fn s3_storage(&self) -> s3::S3BlobStorage {
        let s3_server = DockerRustFs::new().await;

        let mut config = S3BlobStorageConfig {
            retries: Default::default(),
            region: "us-east-1".to_string(),
            object_prefix: String::new(),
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
            config.oplog_payload_bucket = bucket.clone();
            config.compressed_oplog_buckets = vec![bucket.clone(), bucket.clone()];
            config.custom_data_bucket = bucket;
        }
        config.validate().unwrap();
        create_buckets(&s3_server, &config).await;
        let storage = s3::S3BlobStorage::new(config, &[s3::S3StartupNamespace::OplogPayload])
            .await
            .unwrap();

        self.s3_servers.lock().await.push(s3_server);
        storage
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
    let buckets = config
        .compressed_oplog_buckets
        .iter()
        .chain([
            &config.custom_data_bucket,
            &config.oplog_payload_bucket,
            &config.compilation_cache_bucket,
            &config.initial_agent_files_bucket,
            &config.components_bucket,
            &config.filesystem_snapshots_bucket,
        ])
        .collect::<BTreeSet<_>>();
    for bucket in buckets {
        client.create_bucket().bucket(bucket).send().await.unwrap();
    }
}

pub(crate) fn new_s3_test() -> S3Test {
    S3Test {
        s3_servers: Mutex::new(Vec::new()),
        shared_bucket: false,
    }
}

fn new_shared_bucket_s3_test() -> S3Test {
    S3Test {
        s3_servers: Mutex::new(Vec::new()),
        shared_bucket: true,
    }
}

#[test_dep(scope = PerWorker, tagged_as = "s3")]
fn s3() -> Arc<dyn GetBlobStorage + Send + Sync> {
    Arc::new(new_s3_test())
}

#[test_dep(scope = PerWorker, tagged_as = "s3_shared_bucket")]
fn s3_shared_bucket() -> Arc<dyn GetBlobStorage + Send + Sync> {
    Arc::new(new_shared_bucket_s3_test())
}

define_matrix_dimension!(storage: Arc<dyn GetBlobStorage + Send + Sync> -> "in_memory", "s3");
define_matrix_dimension!(level_storage: Arc<dyn GetBlobStorage + Send + Sync> -> "in_memory", "s3", "s3_shared_bucket");

async fn append_worker(
    service: &BlobOplogArchiveService,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
) {
    let archive = service
        .open(owned_agent_id, agent_mode, None, AgentFingerprint::new())
        .await
        .unwrap();
    archive
        .append(&[(OplogIndex::INITIAL, log_entry("test"))])
        .await
        .unwrap();
}

async fn drain(
    service: &BlobOplogArchiveService,
    environment_id: &EnvironmentId,
    type_id: TypeId,
    modes: Option<AgentMode>,
    page_size: u64,
) -> Vec<OwnedAgentId> {
    let mut cursor = ScanCursor::default();
    let mut acc: Vec<OwnedAgentId> = Vec::new();
    loop {
        let (next_cursor, ids) = service
            .scan_for_type(environment_id, type_id, modes, cursor, page_size)
            .await
            .unwrap();
        assert!(ids.len() as u64 <= page_size);
        acc.extend(ids);
        if next_cursor.is_finished() {
            break;
        }
        cursor = next_cursor;
    }
    acc.sort_by_key(|owned| owned.agent_id);
    acc
}

/// The blob oplog archive holds the lowest-layer copies of ephemeral (and
/// archived durable) workers. This test verifies that `scan_for_type`
/// against the blob archive lists workers correctly and filters by agent mode,
/// running the same checks against both an in-memory backend and a real
/// S3-compatible (RustFS) backend.
#[test]
async fn blob_archive_scan_for_type_filters_by_mode(
    #[dimension(storage)] storage: &Arc<dyn GetBlobStorage + Send + Sync>,
) {
    let blob_storage = storage.get_blob_storage().await;

    // `compressed_oplog_buckets[0]` ("oplog-archive-1") corresponds to level 0.
    let service = archive_service(blob_storage, Arc::new(InMemoryIndexedStorage::new()), 0);

    let environment_id = EnvironmentId::new();
    let type_id = TypeId::try_from(7u32).unwrap();

    let make_owned = || OwnedAgentId::new(environment_id, &AgentId::random(type_id));

    let mut ephemeral = Vec::new();
    for _ in 0..5 {
        let owned = make_owned();
        append_worker(&service, &owned, AgentMode::Ephemeral).await;
        ephemeral.push(owned);
    }
    let mut durable = Vec::new();
    for _ in 0..3 {
        let owned = make_owned();
        append_worker(&service, &owned, AgentMode::Durable).await;
        durable.push(owned);
    }

    let mut expected_ephemeral = ephemeral.clone();
    expected_ephemeral.sort_by_key(|owned| owned.agent_id);
    let mut expected_durable = durable.clone();
    expected_durable.sort_by_key(|owned| owned.agent_id);
    let mut expected_both: Vec<OwnedAgentId> = ephemeral.into_iter().chain(durable).collect();
    expected_both.sort_by_key(|owned| owned.agent_id);

    assert_eq!(
        drain(
            &service,
            &environment_id,
            type_id,
            Some(AgentMode::Ephemeral),
            PAGE
        )
        .await,
        expected_ephemeral
    );
    assert_eq!(
        drain(
            &service,
            &environment_id,
            type_id,
            Some(AgentMode::Durable),
            PAGE
        )
        .await,
        expected_durable
    );
    assert_eq!(
        drain(&service, &environment_id, type_id, None, PAGE).await,
        expected_both
    );
    assert_eq!(
        drain(&service, &environment_id, type_id, None, 2).await,
        expected_both,
        "a scan in pages of two finds the same agents"
    );

    // A type with no archived workers yields an empty scan.
    let empty_type_id = TypeId::try_from(8u32).unwrap();
    assert_eq!(
        drain(&service, &environment_id, empty_type_id, None, PAGE).await,
        Vec::<OwnedAgentId>::new()
    );
}

/// Counts blob reads, writes and seal listings at the storage boundary.
#[derive(Debug, Default)]
pub struct ReadCounter {
    reads: AtomicUsize,
    writes: AtomicUsize,
    seal_lists: AtomicUsize,
}

impl ReadCounter {
    pub fn calls(&self) -> [usize; 3] {
        [
            self.reads.load(Ordering::SeqCst),
            self.writes.load(Ordering::SeqCst),
            self.seal_lists.load(Ordering::SeqCst),
        ]
    }

    fn write(&self) {
        self.writes.fetch_add(1, Ordering::SeqCst);
    }

    fn read(&self) {
        self.reads.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl BlobStorageDecorator<s3::S3BlobStorage> for ReadCounter {
    async fn list_page_at(
        &self,
        inner: &s3::S3BlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        prefix: &NormalizedBlobPath<'_>,
        start_after: Option<&NormalizedBlobPath<'_>>,
        max_keys: u32,
    ) -> anyhow::Result<Vec<golem_service_base::storage::blob::BlobPageEntry>> {
        if matches!(&namespace, BlobStorageNamespace::SealRecords { .. }) {
            self.seal_lists.fetch_add(1, Ordering::SeqCst);
        }
        self.read();
        BlobStorageInner::list_page_at(
            inner,
            target_label,
            op_label,
            namespace,
            prefix,
            start_after,
            max_keys,
        )
        .await
    }

    async fn put_raw_if_absent_once_at(
        &self,
        inner: &s3::S3BlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
        timeout: std::time::Duration,
    ) -> anyhow::Result<PutIfAbsent> {
        self.write();
        BlobStorageInner::put_raw_if_absent_once_at(
            inner,
            target_label,
            op_label,
            namespace,
            path,
            data,
            timeout,
        )
        .await
    }

    async fn get_raw_at(
        &self,
        inner: &s3::S3BlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        self.read();
        BlobStorageInner::get_raw_at(inner, target_label, op_label, namespace, path).await
    }

    async fn get_stream_at(
        &self,
        inner: &s3::S3BlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<futures::stream::BoxStream<'static, anyhow::Result<bytes::Bytes>>>>
    {
        self.read();
        BlobStorageInner::get_stream_at(inner, target_label, op_label, namespace, path).await
    }

    async fn get_range_stream_at(
        &self,
        inner: &s3::S3BlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        offset: u64,
        length: u64,
    ) -> anyhow::Result<Option<BlobRangeStream>> {
        self.read();
        BlobStorageInner::get_range_stream_at(
            inner,
            target_label,
            op_label,
            namespace,
            path,
            offset,
            length,
        )
        .await
    }

    async fn get_raw_slice_at(
        &self,
        inner: &s3::S3BlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        start: u64,
        end: u64,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        self.read();
        BlobStorageInner::get_raw_slice_at(
            inner,
            target_label,
            op_label,
            namespace,
            path,
            start,
            end,
        )
        .await
    }

    async fn get_metadata_at(
        &self,
        inner: &s3::S3BlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<BlobMetadata>> {
        self.read();
        BlobStorageInner::get_metadata_at(inner, target_label, op_label, namespace, path).await
    }

    async fn put_raw_at(
        &self,
        inner: &s3::S3BlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> anyhow::Result<()> {
        self.write();
        BlobStorageInner::put_raw_at(inner, target_label, op_label, namespace, path, data).await
    }

    async fn put_raw_if_absent_at(
        &self,
        inner: &s3::S3BlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> anyhow::Result<PutIfAbsent> {
        self.write();
        BlobStorageInner::put_raw_if_absent_at(inner, target_label, op_label, namespace, path, data)
            .await
    }

    async fn delete_at(
        &self,
        inner: &s3::S3BlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<()> {
        self.write();
        BlobStorageInner::delete_at(inner, target_label, op_label, namespace, path).await
    }

    async fn create_dir_at(
        &self,
        inner: &s3::S3BlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<()> {
        self.write();
        BlobStorageInner::create_dir_at(inner, target_label, op_label, namespace, path).await
    }

    async fn list_dir_at(
        &self,
        inner: &s3::S3BlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Vec<PathBuf>> {
        if matches!(&namespace, BlobStorageNamespace::SealRecords { .. }) {
            self.seal_lists.fetch_add(1, Ordering::SeqCst);
        }
        self.read();
        BlobStorageInner::list_dir_at(inner, target_label, op_label, namespace, path).await
    }

    async fn list_blobs_below_at(
        &self,
        inner: &s3::S3BlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Box<[ListedBlob]>> {
        if matches!(&namespace, BlobStorageNamespace::SealRecords { .. }) {
            self.seal_lists.fetch_add(1, Ordering::SeqCst);
        }
        self.read();
        BlobStorageInner::list_blobs_below_at(inner, target_label, op_label, namespace, path).await
    }

    async fn delete_dir_at(
        &self,
        inner: &s3::S3BlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<u64>> {
        self.write();
        BlobStorageInner::delete_dir_at(inner, target_label, op_label, namespace, path).await
    }

    async fn exists_at(
        &self,
        inner: &s3::S3BlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<ExistsResult> {
        self.read();
        BlobStorageInner::exists_at(inner, target_label, op_label, namespace, path).await
    }

    /// The S3 backend deletes many objects in one request.
    async fn delete_many_at(
        &self,
        inner: &s3::S3BlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        paths: &[NormalizedBlobPath<'_>],
    ) -> anyhow::Result<()> {
        self.write();
        BlobStorageInner::delete_many_at(inner, target_label, op_label, namespace, paths).await
    }

    async fn copy_between_at(
        &self,
        inner: &s3::S3BlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        from_namespace: BlobStorageNamespace,
        from: &NormalizedBlobPath<'_>,
        to_namespace: BlobStorageNamespace,
        to: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<bool> {
        self.write();
        BlobStorageInner::copy_between_at(
            inner,
            target_label,
            op_label,
            from_namespace,
            from,
            to_namespace,
            to,
        )
        .await
    }
}

/// The blob oplog archive finds its chunks through the manifest in the indexed storage and never
/// lists a directory, so on S3 too an object in the segment of the agent that the manifest does
/// not name is never read. The same rule holds on the local backends in the unit tests of the
/// archive.
#[test]
async fn an_unlisted_blob_object_is_never_read_on_s3() {
    // The test keeps the RustFS container of the storage until it ends.
    let s3 = new_s3_test();
    let storage = Arc::new(DecoratedBlobStorage::new(
        Arc::new(ReadCounter::default()),
        Arc::new(s3.s3_storage().await),
    ));
    let owned_agent_id = crate::fresh_owned_agent_id();
    let environment_id = owned_agent_id.environment_id;
    let agent_id = owned_agent_id.agent_id;
    let fingerprint = AgentFingerprint::new();
    storage
        .put_raw(
            "blob_oplog",
            "test",
            BlobStorageNamespace::CompressedOplog {
                environment_id,
                type_tag: agent_id.type_tag(),
                agent_mode: AgentMode::Durable,
                level: 0,
            },
            &Path::new("chunks")
                .join(agent_path_segment(&agent_id))
                .join(fingerprint.to_string())
                .join("2-unlisted"),
            b"not-an-oplog-chunk",
        )
        .await
        .unwrap();
    let service = archive_service(storage.clone(), Arc::new(InMemoryIndexedStorage::new()), 0);

    let exists = service
        .exists(&owned_agent_id, AgentMode::Durable)
        .await
        .unwrap();
    let archive = service
        .open(&owned_agent_id, AgentMode::Durable, None, fingerprint)
        .await
        .unwrap();
    let length = archive.length().await.unwrap();
    let read = archive.read_source(OplogIndex::INITIAL, 2).await.unwrap();
    let reads_before_a_chunk = storage.reads.load(Ordering::SeqCst);

    archive
        .append(&[
            (OplogIndex::INITIAL, log_entry("test")),
            (OplogIndex::from_u64(2), log_entry("test")),
        ])
        .await
        .unwrap();
    let appended = service
        .open(&owned_agent_id, AgentMode::Durable, None, fingerprint)
        .await
        .unwrap()
        .read_source(OplogIndex::INITIAL, 2)
        .await
        .unwrap();

    assert_eq!(
        ArchiveProbe {
            exists,
            length,
            read: read.len(),
            reads_before_a_chunk,
            appended: appended.len(),
        },
        ArchiveProbe {
            exists: false,
            length: 0,
            read: 0,
            reads_before_a_chunk: 0,
            appended: 2,
        },
        "the unlisted object is neither found nor read, and an append after it is read back"
    );
    // The chunk that the manifest names is read through the same storage, so the count of zero
    // above is a count of the reads of the archive.
    assert!(storage.reads.load(Ordering::SeqCst) > 0);
}

/// What `an_unlisted_blob_object_is_never_read_on_s3` observes of the archive: whether it exists,
/// its length, the entries read before and after an append, and the storage reads before the
/// archive has a chunk.
#[derive(Debug, PartialEq)]
struct ArchiveProbe {
    exists: bool,
    length: u64,
    read: usize,
    reads_before_a_chunk: usize,
    appended: usize,
}

/// Gives the messages of the first `count` log entries of the durable agent in the archive. A read
/// finds the chunk of its last index first, so `count` must not be larger than the number of
/// entries in the archive.
async fn durable_entries(
    service: &BlobOplogArchiveService,
    owned_agent_id: &OwnedAgentId,
    count: u64,
) -> Vec<String> {
    service
        .read_source(
            owned_agent_id,
            AgentMode::Durable,
            OplogIndex::INITIAL,
            count,
        )
        .await
        .unwrap()
        .into_values()
        .map(|entry| match entry {
            OplogEntry::Log { message, .. } => message,
            other => panic!("not a log entry: {other:?}"),
        })
        .collect()
}

/// Each level of the compressed oplog keeps the chunks of an agent apart from the other levels,
/// also when the levels share a bucket, and a delete of the agent at one level keeps the chunks of
/// the other level.
#[test]
async fn each_level_of_the_compressed_oplog_keeps_its_own_chunks(
    #[dimension(level_storage)] storage: &Arc<dyn GetBlobStorage + Send + Sync>,
) {
    let blob_storage = storage.get_blob_storage().await;
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let level = |level| archive_service(blob_storage.clone(), indexed_storage.clone(), level);
    let (first, second) = (level(0), level(1));
    let owned_agent_id = crate::fresh_owned_agent_id();
    let fingerprint = AgentFingerprint::new();
    first
        .open(&owned_agent_id, AgentMode::Durable, None, fingerprint)
        .await
        .unwrap()
        .append(&[(OplogIndex::INITIAL, log_entry("first"))])
        .await
        .unwrap();
    second
        .open(&owned_agent_id, AgentMode::Durable, None, fingerprint)
        .await
        .unwrap()
        .append(&[
            (OplogIndex::INITIAL, log_entry("second")),
            (OplogIndex::from_u64(2), log_entry("other")),
        ])
        .await
        .unwrap();

    let written = (
        durable_entries(&first, &owned_agent_id, 1).await,
        durable_entries(&second, &owned_agent_id, 2).await,
    );
    first
        .delete(&owned_agent_id, AgentMode::Durable, None)
        .await
        .unwrap();
    let after_delete = (
        durable_entries(&first, &owned_agent_id, 1).await,
        durable_entries(&second, &owned_agent_id, 2).await,
        second
            .exists(&owned_agent_id, AgentMode::Durable)
            .await
            .unwrap(),
    );

    assert_eq!(
        written,
        (
            vec!["first".to_string()],
            vec!["second".to_string(), "other".to_string()]
        ),
        "each level reads back its own chunks"
    );
    assert_eq!(
        after_delete,
        (
            Vec::<String>::new(),
            vec!["second".to_string(), "other".to_string()],
            true
        ),
        "a delete at level 0 keeps the chunks of level 1"
    );
}

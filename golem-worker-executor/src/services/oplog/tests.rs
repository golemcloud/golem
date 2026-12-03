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

use golem_common::model::InvocationId;
use golem_common::model::caller::Caller;

use super::*;
use crate::services::oplog::compressed::CompressedOplogArchiveService;
use crate::services::oplog::multilayer::{
    OplogArchive, OplogArchiveResult, OplogArchiveService, transfer_between_lower_layers,
};
use crate::services::oplog::rate_limited::RateLimitedOplog;
use crate::services::resource_limits::AtomicResourceEntry;
use crate::span_test_support::{Tracing, get_tracing_dependency as test_r_get_dep_tracing};
use crate::storage::indexed::memory::InMemoryIndexedStorage;
use crate::storage::indexed::sqlite::SqliteIndexedStorage;
use crate::storage::indexed::{
    AgentIndexedState, DeleteFence, EpochClaimToken, IndexedStorage, IndexedStorageError,
    IndexedStorageLabelledApi, IndexedStorageMetaNamespace, IndexedStorageNamespace, KeyEpochScope,
    ReconciledEpochClaim, ReleaseAgentResult, UnsealAgentResult, WriteFence,
};
use assert2::check;
use bytes::Bytes;
use futures::{FutureExt, StreamExt};
use golem_common::model::ShardEpoch;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::{AgentMode, OwnerKind};
use golem_common::model::card::{InvocationWalletPin, WalletVersionToken};
use golem_common::model::component::ComponentId;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::{AgentError, LogLevel, OplogErrorKind};
use golem_common::model::{AgentFingerprint, AgentMetadata, AgentStatusRecord, OwnedAgentId};
use golem_common::model::{AgentInvocationPayload, RetryConfig};
use golem_common::schema::{BinaryValuePayload, FromSchema, IntoTypedSchemaValue, SchemaValue};
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::error::worker_executor::{OplogFailure, WorkerExecutorError};
use golem_service_base::storage::blob::fs::FileSystemBlobStorage;
use golem_service_base::storage::blob::memory::InMemoryBlobStorage;
use golem_service_base::storage::blob::sqlite::SqliteBlobStorage;
use golem_service_base::storage::blob::{
    BlobMetadata, BlobStorage, BlobStorageBackend, BlobStorageNamespace, ExistsResult, ListedBlob,
    NormalizedBlobPath, PutIfAbsent, agent_path_segment,
};
use nonempty_collections::nev;
use std::collections::{HashSet, VecDeque};
use std::fmt::{Debug, Formatter};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex as StdMutex, RwLock};
use std::time::{Duration, Instant};
use test_r::test;
use tokio::sync::{Mutex, Notify, oneshot};
use tracing::{debug, info};
use uuid::Uuid;

mod sealed_scan;

struct TestSealScheduler;

#[async_trait]
impl crate::services::scheduler::SchedulerService for TestSealScheduler {
    async fn schedule(
        &self,
        _time: jiff::Timestamp,
        _action: golem_common::model::ScheduledAction,
    ) -> golem_common::model::ScheduleId {
        golem_common::model::ScheduleId::fresh()
    }

    async fn schedule_with_id(
        &self,
        id: golem_common::model::ScheduleId,
        _time: jiff::Timestamp,
        _action: golem_common::model::ScheduledAction,
    ) -> golem_common::model::ScheduleId {
        id
    }

    async fn cancel(&self, _id: golem_common::model::ScheduleId) {}
}

pub fn seal_service_for_tests(
    indexed: Arc<dyn IndexedStorage + Send + Sync>,
    blobs: Arc<dyn BlobStorage + Send + Sync>,
) -> (
    Arc<SealService>,
    Arc<dyn crate::services::scheduler::SchedulerService>,
) {
    use crate::services::golem_config::OplogConfig;
    use crate::services::shard::{ShardService, ShardServiceDefault};
    use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;
    use golem_common::model::ShardId;

    let shard = Arc::new(ShardServiceDefault::new());
    shard.install_unexpiring(
        1,
        &std::collections::HashMap::from([(ShardId::new(0), ShardEpoch(6))]),
    );
    let scheduler: Arc<dyn crate::services::scheduler::SchedulerService> =
        Arc::new(TestSealScheduler);
    let service = Arc::new(SealService::new(
        indexed,
        blobs,
        Arc::new(InMemoryKeyValueStorage::new()),
        shard,
        Arc::downgrade(&scheduler),
        OplogConfig {
            indexed_storage_layers: 2,
            blob_storage_layers: 1,
            ..Default::default()
        },
        RetryConfig::default(),
    ));
    (service, scheduler)
}

macro_rules! create_oplog_entry {
    ($agent_id:expr, $agent_mode:expr, $component_revision:expr, $env:expr,
     $environment_id:expr, $created_by:expr, $parent:expr, $component_size:expr,
     $memory_size:expr, $plugins:expr, $config:expr, $instance_id:expr $(,)?) => {
        OplogEntry::create(Box::new(golem_common::model::oplog::CreateParameters {
            standalone_tool: None,
            component_id: ComponentId(Uuid::from_u128(1)),
            agent_type_name: None,
            canonical_key: None,
            agent_id: $agent_id,
            owner_kind: OwnerKind::ComponentAgent,
            agent_mode: $agent_mode,
            component_revision: $component_revision,
            env: $env,
            environment_id: $environment_id,
            created_by: $created_by,
            parent: $parent,
            component_size: $component_size,
            initial_total_linear_memory_size: $memory_size,
            initial_active_plugins: $plugins,
            local_agent_config: $config,
            constructor_parameters: None,
            instance_id: $instance_id,
            create_request: golem_common::model::oplog::CreateRequest::new(
                golem_common::model::oplog::CreateRequestKind::GetOrCreate,
                None,
                golem_common::model::caller::Caller::anonymous(),
                &golem_common::model::invocation_context::InvocationContextStack::fresh_rounded(),
            ),
            never_live: false,
        }))
    };
}

pub(crate) fn create_test_entry(
    agent_id: AgentId,
    agent_mode: AgentMode,
    component_revision: ComponentRevision,
    environment_id: EnvironmentId,
    created_by: AccountId,
    instance_id: Uuid,
) -> OplogEntry {
    create_oplog_entry!(
        agent_id,
        agent_mode,
        component_revision,
        Vec::new(),
        environment_id,
        created_by,
        None,
        100,
        100,
        HashSet::new(),
        Vec::new(),
        instance_id,
    )
}

async fn assert_panics<T>(future: impl Future<Output = T>) {
    assert!(AssertUnwindSafe(future).catch_unwind().await.is_err());
}

/// Asserts that the read fails as an unreadable oplog instead of panicking, and gives the failure.
async fn assert_unreadable<T: Debug>(
    future: impl Future<Output = Result<T, UnreadableOplog>>,
) -> UnreadableOplog {
    AssertUnwindSafe(future)
        .catch_unwind()
        .await
        .unwrap_or_else(|_| panic!("an oplog read panicked"))
        .expect_err("the oplog read must fail")
}

#[derive(Debug, Default)]
struct ArchiveCallCounts {
    open: AtomicUsize,
    open_fresh: AtomicUsize,
    read: AtomicUsize,
    exists: AtomicUsize,
    get_last_index: AtomicUsize,
    archive_read: AtomicUsize,
    append: AtomicUsize,
    current_index: AtomicUsize,
    length: AtomicUsize,
    archive_last_index: AtomicUsize,
}

#[derive(Debug)]
struct RecordingArchiveService {
    inner: Arc<dyn OplogArchiveService>,
    calls: Arc<ArchiveCallCounts>,
}

#[derive(Debug)]
struct RecordingArchive {
    inner: Arc<dyn OplogArchive + Send + Sync>,
    calls: Arc<ArchiveCallCounts>,
}

#[async_trait::async_trait]
#[golem_async_trait::region_simple]
impl OplogArchiveService for RecordingArchiveService {
    fn open_after_claim(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        claim: &ReconciledEpochClaim,
        fingerprint: AgentFingerprint,
    ) -> OplogArchiveResult<Arc<dyn OplogArchive + Send + Sync>> {
        self.calls.open.fetch_add(1, Ordering::Relaxed);
        Ok(Arc::new(RecordingArchive {
            inner: self.inner.open_after_claim(id, mode, claim, fingerprint)?,
            calls: self.calls.clone(),
        }))
    }

    async fn open_with_claim(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        epoch: ShardEpoch,
        fingerprint: AgentFingerprint,
    ) -> OplogArchiveResult<(Arc<dyn OplogArchive + Send + Sync>, Option<EpochClaimToken>)> {
        self.calls.open.fetch_add(1, Ordering::Relaxed);
        let (inner, claim) = self
            .inner
            .open_with_claim(id, mode, epoch, fingerprint)
            .await?;
        Ok((
            Arc::new(RecordingArchive {
                inner,
                calls: self.calls.clone(),
            }),
            claim,
        ))
    }

    async fn get_last_index_claimed(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        claim: EpochClaimToken,
        observation: &AgentObservationSink,
    ) -> OplogArchiveResult<(OplogIndex, ReconciledEpochClaim)> {
        self.calls.get_last_index.fetch_add(1, Ordering::Relaxed);
        self.inner
            .get_last_index_claimed(id, mode, claim, observation)
            .await
    }

    async fn read_source_observed(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        idx: OplogIndex,
        n: u64,
        observation: &AgentObservationSink,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogReadError> {
        self.calls.read.fetch_add(1, Ordering::Relaxed);
        self.inner
            .read_source_observed(id, mode, idx, n, observation)
            .await
    }

    async fn exists_observed(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        observation: &AgentObservationSink,
    ) -> OplogArchiveResult<bool> {
        self.calls.exists.fetch_add(1, Ordering::Relaxed);
        self.inner.exists_observed(id, mode, observation).await
    }

    async fn get_last_index_observed(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        observation: &AgentObservationSink,
    ) -> OplogArchiveResult<OplogIndex> {
        self.calls.get_last_index.fetch_add(1, Ordering::Relaxed);
        self.inner
            .get_last_index_observed(id, mode, observation)
            .await
    }

    async fn open(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        shard_epoch: Option<ShardEpoch>,
        fingerprint: AgentFingerprint,
    ) -> OplogArchiveResult<Arc<dyn OplogArchive + Send + Sync>> {
        self.calls.open.fetch_add(1, Ordering::Relaxed);
        Ok(Arc::new(RecordingArchive {
            inner: self.inner.open(id, mode, shard_epoch, fingerprint).await?,
            calls: self.calls.clone(),
        }))
    }
    async fn open_fresh(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        shard_epoch: Option<ShardEpoch>,
        fingerprint: AgentFingerprint,
    ) -> OplogArchiveResult<Arc<dyn OplogArchive + Send + Sync>> {
        self.calls.open_fresh.fetch_add(1, Ordering::Relaxed);
        Ok(Arc::new(RecordingArchive {
            inner: self
                .inner
                .open_fresh(id, mode, shard_epoch, fingerprint)
                .await?,
            calls: self.calls.clone(),
        }))
    }
    async fn assert_owning_epoch(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        expected_epoch: ShardEpoch,
    ) -> Result<(), OplogError> {
        self.inner
            .assert_owning_epoch(id, mode, expected_epoch)
            .await
    }
    async fn delete(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        expected_epoch: Option<ShardEpoch>,
    ) -> Result<(), OplogError> {
        self.inner.delete(id, mode, expected_epoch).await
    }
    async fn read_source(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        idx: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogReadError> {
        self.calls.read.fetch_add(1, Ordering::Relaxed);
        self.inner.read_source(id, mode, idx, n).await
    }
    async fn exists(&self, id: &OwnedAgentId, mode: AgentMode) -> OplogArchiveResult<bool> {
        self.calls.exists.fetch_add(1, Ordering::Relaxed);
        self.inner.exists(id, mode).await
    }
    async fn scan_for_type(
        &self,
        environment_id: &EnvironmentId,
        type_id: golem_common::model::type_id::TypeId,
        modes: Option<AgentMode>,
        cursor: ScanCursor,
        count: u64,
    ) -> Result<(ScanCursor, Vec<OwnedAgentId>), WorkerExecutorError> {
        self.inner
            .scan_for_type(environment_id, type_id, modes, cursor, count)
            .await
    }
    async fn get_last_index(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
    ) -> OplogArchiveResult<OplogIndex> {
        self.calls.get_last_index.fetch_add(1, Ordering::Relaxed);
        self.inner.get_last_index(id, mode).await
    }
}

#[async_trait::async_trait]
#[golem_async_trait::region_simple]
impl OplogArchive for RecordingArchive {
    async fn read_source(
        &self,
        idx: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogReadError> {
        self.calls.archive_read.fetch_add(1, Ordering::Relaxed);
        self.inner.read_source(idx, n).await
    }
    async fn append(&self, chunk: &[(OplogIndex, OplogEntry)]) -> Result<u64, OplogError> {
        self.calls.append.fetch_add(1, Ordering::Relaxed);
        self.inner.append(chunk).await
    }
    async fn verify_persisted(
        &self,
        entries: &[(OplogIndex, OplogEntry)],
    ) -> OplogArchiveResult<()> {
        self.inner.verify_persisted(entries).await
    }
    async fn current_oplog_index(&self) -> OplogArchiveResult<OplogIndex> {
        self.calls.current_index.fetch_add(1, Ordering::Relaxed);
        self.inner.current_oplog_index().await
    }
    async fn drop_prefix(&self, idx: OplogIndex) -> Result<u64, OplogError> {
        self.inner.drop_prefix(idx).await
    }
    async fn length(&self) -> OplogArchiveResult<u64> {
        self.calls.length.fetch_add(1, Ordering::Relaxed);
        self.inner.length().await
    }
    async fn length_observed(&self, observation: &AgentObservationSink) -> OplogArchiveResult<u64> {
        self.calls.length.fetch_add(1, Ordering::Relaxed);
        self.inner.length_observed(observation).await
    }
    async fn get_last_index(&self) -> OplogArchiveResult<OplogIndex> {
        self.calls
            .archive_last_index
            .fetch_add(1, Ordering::Relaxed);
        self.inner.get_last_index().await
    }
    fn fence(&self) -> Option<OplogFence> {
        self.inner.fence()
    }
}

/// The type ID that the tag of every test agent ID of this module names.
pub(super) fn test_type_id() -> golem_common::model::type_id::TypeId {
    golem_common::model::type_id::TypeId::try_from(7u32).unwrap()
}

pub(crate) fn make_agent_metadata(
    agent_id: AgentId,
    created_by: AccountId,
    environment_id: EnvironmentId,
) -> AgentMetadata {
    AgentMetadata {
        standalone_tool: None,
        component_id: ComponentId(Uuid::from_u128(1)),
        agent_type_name: None,
        canonical_key: None,
        agent_id,
        owner_kind: OwnerKind::ComponentAgent,
        env: vec![],
        environment_id,
        created_by,
        created_by_email: AccountEmail::new("test@golem"),
        config: Vec::new(),
        created_at: Timestamp::now_utc(),
        parent: None,
        last_known_status: AgentStatusRecord::default(),
        constructor_parameters: None,
        fingerprint: AgentFingerprint::new(),
        agent_mode: AgentMode::Durable,
        create_request: golem_common::model::oplog::CreateRequest::new(
            golem_common::model::oplog::CreateRequestKind::GetOrCreate,
            None,
            golem_common::model::caller::Caller::anonymous(),
            &golem_common::model::invocation_context::InvocationContextStack::fresh_rounded(),
        ),
    }
}

fn invocation_wallet_pin() -> InvocationWalletPin {
    InvocationWalletPin {
        wallet_token: WalletVersionToken {
            wallet_id_hash: [0x42; 32],
            generation: 7,
        },
        pinned_card_ids: Vec::new(),
        scope_card_id: None,
    }
}

pub(crate) fn default_last_known_status()
-> read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord> {
    read_only_lock::arc_swap::ReadOnlyView::new(Arc::new(arc_swap::ArcSwap::from_pointee(
        AgentStatusRecord::default(),
    )))
}

pub(crate) fn default_execution_status(
    agent_mode: AgentMode,
) -> read_only_lock::std::ReadOnlyLock<ExecutionStatus> {
    read_only_lock::std::ReadOnlyLock::new(Arc::new(RwLock::new(ExecutionStatus::Suspended {
        agent_mode,
        timestamp: Timestamp::now_utc(),
    })))
}

/// Where a [`BlockingArchive`] holds each transfer through it until released.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PausePoint {
    /// Before the archive append reaches the storage.
    Append,
    /// Before only the first archive append reaches the storage; later appends pass through.
    FirstAppend,
    /// After the append landed, before the transfer verifies it and trims its source.
    Verify,
}

struct BlockingArchiveService {
    inner: Arc<dyn OplogArchiveService>,
    pause_at: PausePoint,
    paused: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    release: Arc<Notify>,
    append_finished: Arc<Notify>,
}

impl Debug for BlockingArchiveService {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockingArchiveService").finish()
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl OplogArchiveService for BlockingArchiveService {
    fn open_after_claim(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        claim: &ReconciledEpochClaim,
        fingerprint: AgentFingerprint,
    ) -> OplogArchiveResult<Arc<dyn OplogArchive + Send + Sync>> {
        Ok(Arc::new(BlockingArchive {
            inner: self.inner.open_after_claim(id, mode, claim, fingerprint)?,
            pause_at: self.pause_at,
            paused: self.paused.clone(),
            release: self.release.clone(),
            append_finished: self.append_finished.clone(),
        }))
    }

    async fn open_with_claim(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        epoch: ShardEpoch,
        fingerprint: AgentFingerprint,
    ) -> OplogArchiveResult<(Arc<dyn OplogArchive + Send + Sync>, Option<EpochClaimToken>)> {
        let (inner, claim) = self
            .inner
            .open_with_claim(id, mode, epoch, fingerprint)
            .await?;
        Ok((
            Arc::new(BlockingArchive {
                inner,
                pause_at: self.pause_at,
                paused: self.paused.clone(),
                release: self.release.clone(),
                append_finished: self.append_finished.clone(),
            }),
            claim,
        ))
    }

    async fn get_last_index_claimed(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        claim: EpochClaimToken,
        observation: &AgentObservationSink,
    ) -> OplogArchiveResult<(OplogIndex, ReconciledEpochClaim)> {
        self.inner
            .get_last_index_claimed(id, mode, claim, observation)
            .await
    }

    async fn read_source_observed(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        idx: OplogIndex,
        n: u64,
        observation: &AgentObservationSink,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogReadError> {
        self.inner
            .read_source_observed(id, mode, idx, n, observation)
            .await
    }

    async fn exists_observed(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        observation: &AgentObservationSink,
    ) -> OplogArchiveResult<bool> {
        self.inner.exists_observed(id, mode, observation).await
    }

    async fn get_last_index_observed(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        observation: &AgentObservationSink,
    ) -> OplogArchiveResult<OplogIndex> {
        self.inner
            .get_last_index_observed(id, mode, observation)
            .await
    }

    async fn open(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        shard_epoch: Option<ShardEpoch>,
        fingerprint: AgentFingerprint,
    ) -> OplogArchiveResult<Arc<dyn OplogArchive + Send + Sync>> {
        Ok(Arc::new(BlockingArchive {
            inner: self
                .inner
                .open(owned_agent_id, agent_mode, shard_epoch, fingerprint)
                .await?,
            pause_at: self.pause_at,
            paused: self.paused.clone(),
            release: self.release.clone(),
            append_finished: self.append_finished.clone(),
        }))
    }

    async fn open_fresh(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        shard_epoch: Option<ShardEpoch>,
        fingerprint: AgentFingerprint,
    ) -> OplogArchiveResult<Arc<dyn OplogArchive + Send + Sync>> {
        Ok(Arc::new(BlockingArchive {
            inner: self
                .inner
                .open_fresh(owned_agent_id, agent_mode, shard_epoch, fingerprint)
                .await?,
            pause_at: self.pause_at,
            paused: self.paused.clone(),
            release: self.release.clone(),
            append_finished: self.append_finished.clone(),
        }))
    }

    async fn assert_owning_epoch(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        expected_epoch: ShardEpoch,
    ) -> Result<(), OplogError> {
        self.inner
            .assert_owning_epoch(owned_agent_id, agent_mode, expected_epoch)
            .await
    }

    async fn delete(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        expected_epoch: Option<ShardEpoch>,
    ) -> Result<(), OplogError> {
        self.inner
            .delete(owned_agent_id, agent_mode, expected_epoch)
            .await
    }

    async fn read_source(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        idx: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogReadError> {
        self.inner
            .read_source(owned_agent_id, agent_mode, idx, n)
            .await
    }

    async fn exists(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
    ) -> OplogArchiveResult<bool> {
        self.inner.exists(owned_agent_id, agent_mode).await
    }

    async fn scan_for_type(
        &self,
        environment_id: &EnvironmentId,
        type_id: golem_common::model::type_id::TypeId,
        modes: Option<AgentMode>,
        cursor: ScanCursor,
        count: u64,
    ) -> Result<(ScanCursor, Vec<OwnedAgentId>), WorkerExecutorError> {
        self.inner
            .scan_for_type(environment_id, type_id, modes, cursor, count)
            .await
    }

    async fn get_last_index(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
    ) -> OplogArchiveResult<OplogIndex> {
        self.inner.get_last_index(owned_agent_id, agent_mode).await
    }
}

struct BlockingArchive {
    inner: Arc<dyn OplogArchive + Send + Sync>,
    pause_at: PausePoint,
    paused: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    release: Arc<Notify>,
    append_finished: Arc<Notify>,
}

impl BlockingArchive {
    /// Waits for the release when `point` is where this archive pauses, announcing the first
    /// arrival.
    async fn hold(&self, point: PausePoint) {
        let first_append = self.pause_at == PausePoint::FirstAppend;
        if point != self.pause_at && !(first_append && point == PausePoint::Append) {
            return;
        }
        let sender = self.paused.lock().await.take();
        if first_append && sender.is_none() {
            return;
        }
        if let Some(sender) = sender {
            let _ = sender.send(());
        }
        self.release.notified().await;
    }
}

impl Debug for BlockingArchive {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockingArchive").finish()
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl OplogArchive for BlockingArchive {
    async fn read_source(
        &self,
        idx: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogReadError> {
        self.inner.read_source(idx, n).await
    }

    async fn append(&self, chunk: &[(OplogIndex, OplogEntry)]) -> Result<u64, OplogError> {
        self.hold(PausePoint::Append).await;
        let result = self.inner.append(chunk).await;
        self.append_finished.notify_one();
        result
    }

    async fn verify_persisted(
        &self,
        entries: &[(OplogIndex, OplogEntry)],
    ) -> OplogArchiveResult<()> {
        self.hold(PausePoint::Verify).await;
        self.inner.verify_persisted(entries).await
    }

    async fn current_oplog_index(&self) -> OplogArchiveResult<OplogIndex> {
        self.inner.current_oplog_index().await
    }

    async fn drop_prefix(&self, last_dropped_id: OplogIndex) -> Result<u64, OplogError> {
        self.inner.drop_prefix(last_dropped_id).await
    }

    async fn length(&self) -> OplogArchiveResult<u64> {
        self.inner.length().await
    }

    async fn length_observed(&self, observation: &AgentObservationSink) -> OplogArchiveResult<u64> {
        self.inner.length_observed(observation).await
    }

    async fn get_last_index(&self) -> OplogArchiveResult<OplogIndex> {
        self.inner.get_last_index().await
    }

    fn fence(&self) -> Option<OplogFence> {
        self.inner.fence()
    }
}

#[derive(Debug)]
struct TransferTestArchive {
    role: &'static str,
    entries: std::sync::Mutex<BTreeMap<OplogIndex, OplogEntry>>,
    events: Arc<std::sync::Mutex<Vec<String>>>,
    fail_append: bool,
    fail_verification: bool,
}

impl TransferTestArchive {
    fn new(
        role: &'static str,
        entries: BTreeMap<OplogIndex, OplogEntry>,
        events: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> Self {
        Self {
            role,
            entries: std::sync::Mutex::new(entries),
            events,
            fail_append: false,
            fail_verification: false,
        }
    }

    fn record(&self, operation: &str) {
        self.events
            .lock()
            .unwrap()
            .push(format!("{}.{}", self.role, operation));
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl OplogArchive for TransferTestArchive {
    async fn read_source(
        &self,
        idx: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, OplogReadError> {
        self.record("read");
        if n == 0 {
            return Ok(BTreeMap::new());
        }
        Ok(self
            .entries
            .lock()
            .unwrap()
            .range(idx..=idx.range_end(n))
            .map(|(index, entry)| (*index, entry.clone()))
            .collect())
    }

    async fn append(&self, chunk: &[(OplogIndex, OplogEntry)]) -> Result<u64, OplogError> {
        self.record("append");
        if self.fail_append {
            return Err(OplogError::Maintenance(
                "injected archive append failure".to_string(),
            ));
        }
        self.entries.lock().unwrap().extend(chunk.iter().cloned());
        Ok(chunk.len() as u64)
    }

    async fn verify_persisted(
        &self,
        expected: &[(OplogIndex, OplogEntry)],
    ) -> OplogArchiveResult<()> {
        self.record("verify");
        if self.fail_verification {
            return Err(OplogArchiveError::Failed(
                "injected persisted verification failure".to_string(),
            ));
        }
        let entries = self.entries.lock().unwrap();
        assert!(
            expected
                .iter()
                .all(|(index, entry)| entries.get(index) == Some(entry)),
            "persisted entries differ"
        );
        Ok(())
    }

    async fn current_oplog_index(&self) -> OplogArchiveResult<OplogIndex> {
        Ok(self
            .entries
            .lock()
            .unwrap()
            .last_key_value()
            .map(|(index, _)| *index)
            .unwrap_or(OplogIndex::NONE))
    }

    async fn drop_prefix(&self, last_dropped_id: OplogIndex) -> Result<u64, OplogError> {
        self.record("drop");
        let mut entries = self.entries.lock().unwrap();
        let retained = entries.split_off(&last_dropped_id.next());
        let dropped = entries.len() as u64;
        *entries = retained;
        Ok(dropped)
    }

    async fn length(&self) -> OplogArchiveResult<u64> {
        Ok(self.entries.lock().unwrap().len() as u64)
    }

    async fn length_observed(
        &self,
        _observations: &AgentObservationSink,
    ) -> OplogArchiveResult<u64> {
        panic!("transfer fixtures do not support authority reads")
    }

    async fn get_last_index(&self) -> OplogArchiveResult<OplogIndex> {
        self.current_oplog_index().await
    }
}

#[derive(Debug, Clone, Copy)]
enum InjectedAppendFailure {
    None,
    IndeterminateBeforeWrite,
    TransientBeforeWrite,
    PermanentBeforeWrite,
    CommitThenIndeterminate,
    CommitDifferentThenIndeterminate,
    CommitPrefixThenIndeterminate,
    /// Refuses the write as a stale epoch would, naming the epoch one above whatever was
    /// asserted. Simulates the storage fencing the reconciliation probe `retry_oplog_append`
    /// repeats after a genuine indeterminate-write mismatch.
    Fenced,
    /// Stores the entry, lets a newer owner record its epoch on the key, and runs the append
    /// again: what a caller sees when the reply of a stored append is lost and the append is
    /// repeated after the shard has moved.
    RepeatedAfterTakeover,
    /// Reports a lost connection without storing the entry, and keeps the append for
    /// `land_held_appends` to store: a request that outlives the call that issued it.
    HeldThenIndeterminate,
}

/// An append `InjectedAppendFailure::HeldThenIndeterminate` kept back.
#[derive(Debug)]
struct HeldAppend {
    namespace: IndexedStorageNamespace,
    key: String,
    id: u64,
    value: Vec<u8>,
    shard_epoch: WriteFence,
}

impl InjectedAppendFailure {
    fn before_write_error(self, key: &str, fence: WriteFence) -> Option<IndexedStorageError> {
        let shard_epoch = match fence {
            WriteFence::Unfenced => None,
            WriteFence::Epoch(epoch) => Some(epoch),
        };
        match self {
            Self::IndeterminateBeforeWrite => Some(IndexedStorageError::Indeterminate(
                "injected connection loss".to_string(),
            )),
            Self::TransientBeforeWrite => Some(IndexedStorageError::Transient(
                "injected pool timeout".to_string(),
            )),
            Self::PermanentBeforeWrite => Some(IndexedStorageError::Other(
                "injected permanent failure".to_string(),
            )),
            Self::Fenced => Some(IndexedStorageError::Fenced {
                key: key.to_string(),
                expected: shard_epoch.unwrap_or_default(),
                actual: shard_epoch.map(|epoch| ShardEpoch(epoch.0 + 1)),
            }),
            _ => None,
        }
    }

    fn after_write_result(self) -> Result<(), IndexedStorageError> {
        match self {
            Self::None => Ok(()),
            Self::CommitThenIndeterminate
            | Self::CommitDifferentThenIndeterminate
            | Self::CommitPrefixThenIndeterminate => Err(IndexedStorageError::Indeterminate(
                "injected connection loss".to_string(),
            )),
            Self::IndeterminateBeforeWrite
            | Self::TransientBeforeWrite
            | Self::PermanentBeforeWrite
            | Self::Fenced
            | Self::RepeatedAfterTakeover
            | Self::HeldThenIndeterminate => unreachable!(),
        }
    }
}

#[derive(Debug)]
struct PausedIndexedRead {
    namespace: IndexedStorageNamespace,
    after: bool,
    started: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

/// `IndexedStorage` decorator counting read-type operations, used to prove at
/// the storage level that fresh oplog construction performs no reads before
/// its first append.
#[derive(Debug, Default)]
pub struct ReadCountingIndexedStorage {
    inner: InMemoryIndexedStorage,
    reads: AtomicUsize,
    pub lifecycle_calls: StdMutex<Vec<&'static str>>,
    epoch_claims: StdMutex<Vec<&'static str>>,
    paused_read: StdMutex<Option<PausedIndexedRead>>,
    paused_delete_agent: PausedBlobOperation<bool>,
    discard_compressed_appends: bool,
    read_error: RwLock<Option<IndexedStorageError>>,
    read_failures: StdMutex<VecDeque<IndexedStorageError>>,
    hidden_reads: AtomicUsize,
    append_failures: StdMutex<VecDeque<InjectedAppendFailure>>,
    append_many_failures: StdMutex<VecDeque<InjectedAppendFailure>>,
    held_appends: StdMutex<Vec<HeldAppend>>,
    append_attempts: AtomicUsize,
    append_many_attempts: AtomicUsize,
    append_many_batch_ptr: AtomicUsize,
    append_many_batch_changed: AtomicBool,
    fail_delete_once: AtomicBool,
    fail_drop_prefix_once: AtomicBool,
    fail_length_once: AtomicBool,
    fail_last_id_once: AtomicBool,
    fail_exists_once: AtomicBool,
    miss_closest_once: AtomicBool,
    primary_last_id_error: StdMutex<Option<IndexedStorageError>>,
    /// Fails every `last_id` of a compressed archive level with this error.
    archive_last_id_error: Option<IndexedStorageError>,
    /// Fails every epoch record of a compressed archive level with this error.
    archive_epoch_record_error: Option<IndexedStorageError>,
    /// Fails every length read of a compressed archive level with this error.
    archive_length_error: Option<IndexedStorageError>,
}

impl ReadCountingIndexedStorage {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub fn pause_next_delete_agent(
        &self,
        after_commit: bool,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (started, waiting) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        *self.paused_delete_agent.lock().unwrap() = Some((after_commit, started, resume));
        (waiting, release)
    }

    pub fn pause_next_read(
        &self,
        namespace: IndexedStorageNamespace,
        after: bool,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (started, waiting) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        let mut slot = self.paused_read.lock().unwrap();
        assert!(slot.is_none());
        *slot = Some(PausedIndexedRead {
            namespace,
            after,
            started,
            release: resume,
        });
        (waiting, release)
    }

    async fn wait_for_read(&self, namespace: &IndexedStorageNamespace, after: bool) {
        let pause = {
            let mut slot = self.paused_read.lock().unwrap();
            if slot
                .as_ref()
                .is_some_and(|pause| pause.namespace == *namespace && pause.after == after)
            {
                slot.take()
            } else {
                None
            }
        };
        if let Some(pause) = pause {
            let _ = pause.started.send(());
            let _ = pause.release.await;
        }
    }

    fn discarding_compressed_appends() -> Self {
        Self {
            discard_compressed_appends: true,
            ..Self::default()
        }
    }

    fn failing_reads(error: IndexedStorageError) -> Self {
        Self {
            read_error: RwLock::new(Some(error)),
            ..Self::default()
        }
    }

    pub(crate) fn set_read_error(&self, error: Option<IndexedStorageError>) {
        *self.read_error.write().unwrap() = error;
    }

    pub(crate) fn reads(&self) -> usize {
        self.reads.load(Ordering::Relaxed)
    }

    pub(crate) fn reset(&self) {
        self.reads.store(0, Ordering::Relaxed)
    }

    fn reset_append_observations(&self) {
        self.append_attempts.store(0, Ordering::Relaxed);
        self.append_many_attempts.store(0, Ordering::Relaxed);
        self.append_many_batch_ptr.store(0, Ordering::Relaxed);
        self.append_many_batch_changed
            .store(false, Ordering::Relaxed);
    }

    fn count_read(&self) {
        self.reads.fetch_add(1, Ordering::Relaxed);
    }

    fn inject_append_failure(&self, failure: InjectedAppendFailure) {
        self.append_failures.lock().unwrap().push_back(failure);
    }

    fn inject_append_many_failure(&self, failure: InjectedAppendFailure) {
        self.inject_append_many_failures([failure]);
    }

    fn inject_append_many_failures(
        &self,
        failures: impl IntoIterator<Item = InjectedAppendFailure>,
    ) {
        self.append_many_failures.lock().unwrap().extend(failures);
    }

    /// Stores the appends `InjectedAppendFailure::HeldThenIndeterminate` kept back, in the order
    /// they were issued.
    async fn land_held_appends(&self) -> Result<(), IndexedStorageError> {
        let held = std::mem::take(&mut *self.held_appends.lock().unwrap());
        for append in held {
            self.inner
                .append(
                    "test",
                    "land_held_append",
                    "entry",
                    append.namespace,
                    &append.key,
                    append.id,
                    append.value,
                    append.shard_epoch,
                )
                .await?;
        }
        Ok(())
    }

    fn fail_next_delete(&self) {
        self.fail_delete_once.store(true, Ordering::Relaxed);
    }

    fn fail_next_drop_prefix(&self) {
        self.fail_drop_prefix_once.store(true, Ordering::Relaxed);
    }

    fn fail_next_length(&self) {
        self.fail_length_once.store(true, Ordering::Relaxed);
    }

    pub(crate) fn fail_next_last_id(&self) {
        self.fail_last_id_once.store(true, Ordering::Relaxed);
    }

    pub(crate) fn fail_next_exists(&self) {
        self.fail_exists_once.store(true, Ordering::Relaxed);
    }

    /// Makes the next `closest` find nothing, as a read does that runs before a write still in
    /// flight has landed.
    fn miss_next_closest(&self) {
        self.miss_closest_once.store(true, Ordering::Relaxed);
    }

    fn append_attempts(&self) -> usize {
        self.append_attempts.load(Ordering::Relaxed)
    }

    fn append_many_attempts(&self) -> usize {
        self.append_many_attempts.load(Ordering::Relaxed)
    }

    fn append_many_reused_batch(&self) -> bool {
        !self.append_many_batch_changed.load(Ordering::Relaxed)
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl IndexedStorage for ReadCountingIndexedStorage {
    fn supports_release(&self) -> bool {
        self.inner.supports_release()
    }

    async fn claim_key_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        epoch: ShardEpoch,
    ) -> Result<crate::storage::indexed::EpochClaimToken, IndexedStorageError> {
        self.lifecycle_calls.lock().unwrap().push("claim_key_epoch");
        self.epoch_claims.lock().unwrap().push(api_name);
        if let (
            Some(error),
            IndexedStorageNamespace::CompressedOpLog { .. }
            | IndexedStorageNamespace::BlobOplogManifest { .. },
        ) = (&self.archive_epoch_record_error, &namespace)
        {
            return Err(error.clone());
        }
        self.inner
            .claim_key_epoch(svc_name, api_name, namespace, key, epoch)
            .await
    }

    async fn exists_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<bool, IndexedStorageError> {
        self.count_read();
        self.wait_for_read(&namespace, false).await;
        if self.fail_exists_once.swap(false, Ordering::Relaxed) {
            return Err(IndexedStorageError::Other(
                "injected indexed exists failure".to_string(),
            ));
        }
        let result = self
            .inner
            .exists_observed(svc_name, api_name, namespace.clone(), key, observation)
            .await;
        self.wait_for_read(&namespace, true).await;
        result
    }

    async fn read_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        start_id: u64,
        end_id: u64,
        observation: &AgentObservationSink,
    ) -> Result<Vec<(u64, Vec<u8>)>, IndexedStorageError> {
        self.count_read();
        self.wait_for_read(&namespace, false).await;
        if let Some(error) = &*self.read_error.read().unwrap() {
            return Err(error.clone());
        }
        if let Some(error) = self.read_failures.lock().unwrap().pop_front() {
            return Err(error);
        }
        let hide = self
            .hidden_reads
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok();
        let result = self
            .inner
            .read_observed(
                svc_name,
                api_name,
                entity_name,
                namespace.clone(),
                key,
                start_id,
                end_id,
                observation,
            )
            .await
            .map(|entries| if hide { Vec::new() } else { entries });
        self.wait_for_read(&namespace, true).await;
        result
    }

    async fn first_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        self.count_read();
        self.inner
            .first_observed(svc_name, api_name, entity_name, namespace, key, observation)
            .await
    }

    async fn last_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        self.count_read();
        self.inner
            .last_observed(svc_name, api_name, entity_name, namespace, key, observation)
            .await
    }

    async fn last_id_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<Option<u64>, IndexedStorageError> {
        self.count_read();
        self.wait_for_read(&namespace, false).await;
        if matches!(&namespace, IndexedStorageNamespace::OpLog { .. })
            && let Some(error) = self.primary_last_id_error.lock().unwrap().as_ref()
        {
            return Err(error.clone());
        }
        if self.fail_last_id_once.swap(false, Ordering::Relaxed) {
            return Err(IndexedStorageError::Other(
                "injected tail lookup failure".into(),
            ));
        }
        if let (Some(error), IndexedStorageNamespace::CompressedOpLog { .. }) =
            (&self.archive_last_id_error, &namespace)
        {
            return Err(error.clone());
        }
        let result = self
            .inner
            .last_id_observed(
                svc_name,
                api_name,
                entity_name,
                namespace.clone(),
                key,
                observation,
            )
            .await;
        self.wait_for_read(&namespace, true).await;
        result
    }

    async fn closest_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
        observation: &AgentObservationSink,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        self.count_read();
        self.wait_for_read(&namespace, false).await;
        if let Some(error) = &*self.read_error.read().unwrap() {
            return Err(error.clone());
        }
        if let Some(error) = self.read_failures.lock().unwrap().pop_front() {
            return Err(error);
        }
        let miss = self.miss_closest_once.swap(false, Ordering::Relaxed);
        let result = self
            .inner
            .closest_observed(
                svc_name,
                api_name,
                entity_name,
                namespace.clone(),
                key,
                id,
                observation,
            )
            .await
            .map(|entry| if miss { None } else { entry });
        self.wait_for_read(&namespace, true).await;
        result
    }

    async fn observe_agent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<crate::storage::indexed::AgentDataObservation, IndexedStorageError> {
        self.lifecycle_calls.lock().unwrap().push("observe_agent");
        self.inner
            .observe_agent(svc_name, api_name, owned_agent_id)
            .await
    }

    async fn mark_sealed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        state: &AgentIndexedState,
        epoch: ShardEpoch,
        fingerprint: AgentFingerprint,
        superseded_marker: Option<crate::storage::indexed::SealMarker>,
    ) -> Result<(), IndexedStorageError> {
        self.lifecycle_calls.lock().unwrap().push("mark_sealed");
        self.inner
            .mark_sealed(
                svc_name,
                api_name,
                state,
                epoch,
                fingerprint,
                superseded_marker,
            )
            .await
    }

    async fn release_agent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        state: &AgentIndexedState,
        epoch: ShardEpoch,
    ) -> Result<ReleaseAgentResult, IndexedStorageError> {
        self.lifecycle_calls.lock().unwrap().push("release_agent");
        self.inner
            .release_agent(svc_name, api_name, state, epoch)
            .await
    }

    async fn unseal_agent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        state: &AgentIndexedState,
        epoch: ShardEpoch,
        record_epoch: ShardEpoch,
        valid_until: std::time::SystemTime,
        fingerprint: AgentFingerprint,
    ) -> Result<UnsealAgentResult, IndexedStorageError> {
        self.lifecycle_calls.lock().unwrap().push("unseal_agent");
        self.inner
            .unseal_agent(
                svc_name,
                api_name,
                state,
                epoch,
                record_epoch,
                valid_until,
                fingerprint,
            )
            .await
    }

    async fn remove_key_epoch_if_empty(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        epoch: ShardEpoch,
    ) -> Result<bool, IndexedStorageError> {
        self.lifecycle_calls
            .lock()
            .unwrap()
            .push("remove_key_epoch_if_empty");
        self.inner
            .remove_key_epoch_if_empty(svc_name, api_name, namespace, key, epoch)
            .await
    }

    async fn set_key_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        shard_epoch: ShardEpoch,
        scope: KeyEpochScope<'_>,
        remove_if_absent: bool,
    ) -> Result<crate::storage::indexed::KeyEpochClaim, IndexedStorageError> {
        self.lifecycle_calls.lock().unwrap().push("set_key_epoch");
        self.epoch_claims.lock().unwrap().push(api_name);
        if let (
            Some(error),
            IndexedStorageNamespace::CompressedOpLog { .. }
            | IndexedStorageNamespace::BlobOplogManifest { .. },
        ) = (&self.archive_epoch_record_error, &namespace)
        {
            return Err(error.clone());
        }
        self.inner
            .set_key_epoch(
                svc_name,
                api_name,
                namespace,
                key,
                shard_epoch,
                scope,
                remove_if_absent,
            )
            .await
    }

    async fn delete_agent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        state: &AgentIndexedState,
        fence: DeleteFence,
    ) -> Result<(), IndexedStorageError> {
        self.lifecycle_calls.lock().unwrap().push("delete_agent");
        let mut pause = self.paused_delete_agent.lock().unwrap().take();
        if pause
            .as_ref()
            .is_some_and(|(after_commit, _, _)| !after_commit)
        {
            let (_, started, resume) = pause.take().unwrap();
            let _ = started.send(());
            let _ = resume.await;
        }
        if self.fail_delete_once.swap(false, Ordering::Relaxed) {
            return Err(IndexedStorageError::Other(
                "injected indexed delete failure".into(),
            ));
        }
        self.inner
            .delete_agent(svc_name, api_name, state, fence)
            .await?;
        if let Some((_, started, resume)) = pause {
            let _ = started.send(());
            let _ = resume.await;
        }
        Ok(())
    }

    async fn delete_with_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        fence: DeleteFence,
    ) -> Result<(), IndexedStorageError> {
        self.lifecycle_calls
            .lock()
            .unwrap()
            .push("delete_with_epoch");
        // A whole-key delete, as `delete` is: an archive level deletes its key with its record.
        if self.fail_delete_once.swap(false, Ordering::Relaxed) {
            return Err(IndexedStorageError::Other(
                "injected indexed delete failure".to_string(),
            ));
        }
        self.inner
            .delete_with_epoch(svc_name, api_name, namespace, key, fence)
            .await
    }

    async fn number_of_replicas(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
    ) -> Result<u8, IndexedStorageError> {
        self.lifecycle_calls
            .lock()
            .unwrap()
            .push("number_of_replicas");
        self.inner.number_of_replicas(svc_name, api_name).await
    }

    async fn wait_for_replicas(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        replicas: u8,
        timeout: Duration,
    ) -> Result<u8, IndexedStorageError> {
        self.lifecycle_calls
            .lock()
            .unwrap()
            .push("wait_for_replicas");
        self.inner
            .wait_for_replicas(svc_name, api_name, replicas, timeout)
            .await
    }

    async fn exists(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<bool, IndexedStorageError> {
        self.count_read();
        self.wait_for_read(&namespace, false).await;
        if self.fail_exists_once.swap(false, Ordering::Relaxed) {
            return Err(IndexedStorageError::Other(
                "injected indexed exists failure".to_string(),
            ));
        }
        let result = self
            .inner
            .exists(svc_name, api_name, namespace.clone(), key)
            .await;
        self.wait_for_read(&namespace, true).await;
        result
    }

    async fn scan_stable(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageMetaNamespace,
        prefix: Option<&str>,
        resume: Option<crate::storage::indexed::ScanResume>,
        count: u64,
    ) -> Result<(Option<crate::storage::indexed::ScanResume>, Vec<String>), IndexedStorageError>
    {
        self.count_read();
        self.inner
            .scan_stable(svc_name, api_name, namespace, prefix, resume, count)
            .await
    }

    async fn append(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
        mut value: Vec<u8>,
        shard_epoch: WriteFence,
    ) -> Result<(), IndexedStorageError> {
        self.append_attempts.fetch_add(1, Ordering::Relaxed);
        if self.discard_compressed_appends
            && matches!(&namespace, IndexedStorageNamespace::CompressedOpLog { .. })
        {
            return Ok(());
        }
        let failure = self
            .append_failures
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(InjectedAppendFailure::None);
        if let Some(error) = failure.before_write_error(key, shard_epoch) {
            return Err(error);
        }
        match failure {
            InjectedAppendFailure::RepeatedAfterTakeover => {
                let WriteFence::Epoch(epoch) = shard_epoch else {
                    panic!("a repeated append asserts an epoch");
                };
                self.inner
                    .append(
                        svc_name,
                        api_name,
                        entity_name,
                        namespace.clone(),
                        key,
                        id,
                        value.clone(),
                        shard_epoch,
                    )
                    .await?;
                self.inner
                    .set_key_epoch(
                        svc_name,
                        api_name,
                        namespace.clone(),
                        key,
                        ShardEpoch(epoch.0 + 1),
                        KeyEpochScope::Namespaces(&[]),
                        false,
                    )
                    .await?;
                return self
                    .inner
                    .append(
                        svc_name,
                        api_name,
                        entity_name,
                        namespace,
                        key,
                        id,
                        value,
                        shard_epoch,
                    )
                    .await;
            }
            InjectedAppendFailure::HeldThenIndeterminate => {
                self.held_appends.lock().unwrap().push(HeldAppend {
                    namespace,
                    key: key.to_string(),
                    id,
                    value,
                    shard_epoch,
                });
                return Err(IndexedStorageError::Indeterminate(
                    "injected connection loss".to_string(),
                ));
            }
            _ => {}
        }
        if matches!(
            failure,
            InjectedAppendFailure::CommitDifferentThenIndeterminate
        ) {
            value.push(0);
        }
        self.inner
            .append(
                svc_name,
                api_name,
                entity_name,
                namespace,
                key,
                id,
                value,
                shard_epoch,
            )
            .await?;
        failure.after_write_result()
    }

    async fn append_many(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: &IndexedStorageNamespace,
        key: &str,
        pairs: Arc<[(u64, Bytes)]>,
        shard_epoch: WriteFence,
    ) -> Result<(), IndexedStorageError> {
        self.append_many_attempts.fetch_add(1, Ordering::Relaxed);
        if self.discard_compressed_appends
            && matches!(namespace, IndexedStorageNamespace::CompressedOpLog { .. })
        {
            return Ok(());
        }
        let ptr = pairs.as_ptr() as usize;
        let previous_ptr = self
            .append_many_batch_ptr
            .compare_exchange(0, ptr, Ordering::Relaxed, Ordering::Relaxed)
            .unwrap_or_else(|previous| previous);
        if previous_ptr != 0 && previous_ptr != ptr {
            self.append_many_batch_changed
                .store(true, Ordering::Relaxed);
        }

        let failure = self
            .append_many_failures
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(InjectedAppendFailure::None);
        if let Some(error) = failure.before_write_error(key, shard_epoch) {
            return Err(error);
        }
        let pairs = if matches!(
            failure,
            InjectedAppendFailure::CommitDifferentThenIndeterminate
        ) {
            let mut different = pairs.to_vec();
            let first = different.first_mut().expect("non-empty injected batch");
            let mut value = first.1.to_vec();
            value.push(0);
            first.1 = Bytes::from(value);
            different.into()
        } else if matches!(
            failure,
            InjectedAppendFailure::CommitPrefixThenIndeterminate
        ) {
            vec![pairs.first().expect("non-empty injected batch").clone()].into()
        } else {
            pairs
        };
        self.inner
            .append_many(
                svc_name,
                api_name,
                entity_name,
                namespace,
                key,
                pairs,
                shard_epoch,
            )
            .await?;
        failure.after_write_result()
    }

    async fn move_if_absent(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        source_namespace: IndexedStorageNamespace,
        source_key: &str,
        target_namespace: IndexedStorageNamespace,
        target_key: &str,
        expected_last_id: u64,
        expected_epoch: WriteFence,
    ) -> Result<bool, IndexedStorageError> {
        self.lifecycle_calls.lock().unwrap().push("move_if_absent");
        self.inner
            .move_if_absent(
                svc_name,
                api_name,
                source_namespace,
                source_key,
                target_namespace,
                target_key,
                expected_last_id,
                expected_epoch,
            )
            .await
    }

    async fn length_observed(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        observation: &AgentObservationSink,
    ) -> Result<u64, IndexedStorageError> {
        self.count_read();
        if let (Some(error), IndexedStorageNamespace::CompressedOpLog { .. }) =
            (&self.archive_length_error, &namespace)
        {
            return Err(error.clone());
        }
        if self.fail_length_once.swap(false, Ordering::Relaxed) {
            return Err(IndexedStorageError::Other(
                "injected indexed length failure".to_string(),
            ));
        }
        self.wait_for_read(&namespace, false).await;
        let result = self
            .inner
            .length_observed(svc_name, api_name, namespace.clone(), key, observation)
            .await;
        self.wait_for_read(&namespace, true).await;
        result
    }

    async fn length(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<u64, IndexedStorageError> {
        self.count_read();
        if let (Some(error), IndexedStorageNamespace::CompressedOpLog { .. }) =
            (&self.archive_length_error, &namespace)
        {
            return Err(error.clone());
        }
        if self.fail_length_once.swap(false, Ordering::Relaxed) {
            return Err(IndexedStorageError::Other(
                "injected indexed length failure".to_string(),
            ));
        }
        self.wait_for_read(&namespace, false).await;
        let result = self
            .inner
            .length(svc_name, api_name, namespace.clone(), key)
            .await;
        self.wait_for_read(&namespace, true).await;
        result
    }

    async fn delete(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<(), IndexedStorageError> {
        self.lifecycle_calls.lock().unwrap().push("delete");
        if self.fail_delete_once.swap(false, Ordering::Relaxed) {
            return Err(IndexedStorageError::Other(
                "injected indexed delete failure".to_string(),
            ));
        }
        self.inner.delete(svc_name, api_name, namespace, key).await
    }

    async fn read(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        start_id: u64,
        end_id: u64,
    ) -> Result<Vec<(u64, Vec<u8>)>, IndexedStorageError> {
        self.count_read();
        self.wait_for_read(&namespace, false).await;
        if let Some(error) = self.read_error.read().unwrap().as_ref() {
            return Err(error.clone());
        }
        if let Some(error) = self.read_failures.lock().unwrap().pop_front() {
            return Err(error);
        }
        if self
            .hidden_reads
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok()
        {
            return Ok(Vec::new());
        }
        let result = self
            .inner
            .read(
                svc_name,
                api_name,
                entity_name,
                namespace.clone(),
                key,
                start_id,
                end_id,
            )
            .await;
        self.wait_for_read(&namespace, true).await;
        result
    }

    async fn first(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        self.count_read();
        self.inner
            .first(svc_name, api_name, entity_name, namespace, key)
            .await
    }

    async fn last(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        self.count_read();
        self.inner
            .last(svc_name, api_name, entity_name, namespace, key)
            .await
    }

    async fn last_id(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
    ) -> Result<Option<u64>, IndexedStorageError> {
        self.count_read();
        self.wait_for_read(&namespace, false).await;
        if matches!(&namespace, IndexedStorageNamespace::OpLog { .. })
            && let Some(error) = self.primary_last_id_error.lock().unwrap().as_ref()
        {
            return Err(error.clone());
        }
        if self.fail_last_id_once.swap(false, Ordering::Relaxed) {
            return Err(IndexedStorageError::Other(
                "injected tail lookup failure".into(),
            ));
        }
        if let (Some(error), IndexedStorageNamespace::CompressedOpLog { .. }) =
            (&self.archive_last_id_error, &namespace)
        {
            return Err(error.clone());
        }
        let result = self
            .inner
            .last_id(svc_name, api_name, entity_name, namespace.clone(), key)
            .await;
        self.wait_for_read(&namespace, true).await;
        result
    }

    async fn closest(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        entity_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        id: u64,
    ) -> Result<Option<(u64, Vec<u8>)>, IndexedStorageError> {
        self.count_read();
        self.wait_for_read(&namespace, false).await;
        if let Some(error) = self.read_error.read().unwrap().as_ref() {
            return Err(error.clone());
        }
        if let Some(error) = self.read_failures.lock().unwrap().pop_front() {
            return Err(error);
        }
        if self.miss_closest_once.swap(false, Ordering::Relaxed) {
            return Ok(None);
        }
        let result = self
            .inner
            .closest(svc_name, api_name, entity_name, namespace.clone(), key, id)
            .await;
        self.wait_for_read(&namespace, true).await;
        result
    }

    async fn drop_prefix(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        last_dropped_id: u64,
        expected_epoch: WriteFence,
    ) -> Result<(), IndexedStorageError> {
        self.lifecycle_calls.lock().unwrap().push("drop_prefix");
        if self.fail_drop_prefix_once.swap(false, Ordering::Relaxed) {
            return Err(IndexedStorageError::Other(
                "injected indexed drop-prefix failure".to_string(),
            ));
        }
        self.inner
            .drop_prefix(
                svc_name,
                api_name,
                namespace,
                key,
                last_dropped_id,
                expected_epoch,
            )
            .await
    }

    async fn delete_empty_with_epoch(
        &self,
        svc_name: &'static str,
        api_name: &'static str,
        namespace: IndexedStorageNamespace,
        key: &str,
        expected_epoch: WriteFence,
    ) -> Result<bool, IndexedStorageError> {
        self.lifecycle_calls
            .lock()
            .unwrap()
            .push("delete_empty_with_epoch");
        self.inner
            .delete_empty_with_epoch(svc_name, api_name, namespace, key, expected_epoch)
            .await
    }
}

type PausedBlobOperation<T> = StdMutex<
    Option<(
        T,
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
>;

/// `BlobStorage` decorator counting read-type operations and optionally failing a raw write.
#[derive(Debug)]
pub struct ReadCountingBlobStorage<B = InMemoryBlobStorage> {
    inner: B,
    reads: AtomicUsize,
    other_calls: AtomicUsize,
    seal_lists: StdMutex<Vec<(AgentMode, &'static str, &'static str)>>,
    fail_read_once: AtomicBool,
    puts: AtomicUsize,
    fail_put: Option<usize>,
    fail_delete_after: AtomicUsize,
    fail_delete_after_commit: AtomicUsize,
    fail_delete_dir_once: AtomicBool,
    pause_conditional_put: PausedBlobOperation<bool>,
    fail_conditional_put_after_commit: AtomicBool,
    pause_put: std::sync::Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
    pause_seal_list: PausedBlobOperation<usize>,
    pause_read: PausedBlobOperation<Option<BlobStorageNamespace>>,
}

impl ReadCountingBlobStorage {
    pub(crate) fn new() -> Self {
        Self::wrapping(InMemoryBlobStorage::new())
    }

    fn failing_on_put(fail_put: usize) -> Self {
        Self {
            fail_put: Some(fail_put),
            ..Self::new()
        }
    }
}

impl<B> ReadCountingBlobStorage<B> {
    /// Counts the reads of `inner`, and fails nothing.
    fn wrapping(inner: B) -> Self {
        Self {
            inner,
            reads: AtomicUsize::new(0),
            other_calls: AtomicUsize::new(0),
            seal_lists: StdMutex::new(Vec::new()),
            fail_read_once: AtomicBool::new(false),
            puts: AtomicUsize::new(0),
            fail_put: None,
            fail_delete_after: AtomicUsize::new(0),
            fail_delete_after_commit: AtomicUsize::new(0),
            fail_delete_dir_once: AtomicBool::new(false),
            pause_conditional_put: StdMutex::new(None),
            fail_conditional_put_after_commit: AtomicBool::new(false),
            pause_put: std::sync::Mutex::new(None),
            pause_seal_list: std::sync::Mutex::new(None),
            pause_read: std::sync::Mutex::new(None),
        }
    }

    pub fn pause_next_put(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *self.pause_put.lock().unwrap() = Some((started_tx, release_rx));
        (started_rx, release_tx)
    }

    pub fn pause_next_conditional_put(
        &self,
        after_commit: bool,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (started, waiting) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        *self.pause_conditional_put.lock().unwrap() = Some((after_commit, started, resume));
        (waiting, release)
    }

    pub fn fail_conditional_put_after_commit(&self) {
        self.fail_conditional_put_after_commit
            .store(true, Ordering::Relaxed);
    }

    pub fn pause_seal_list_after(
        &self,
        preceding_lists: usize,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *self.pause_seal_list.lock().unwrap() = Some((preceding_lists, started_tx, release_rx));
        (started_rx, release_tx)
    }

    pub fn fail_next_delete(&self) {
        self.fail_delete_after.store(1, Ordering::Relaxed);
    }

    pub fn fail_delete_after_commit(&self, successful_deletes: usize) {
        self.fail_delete_after_commit
            .store(successful_deletes + 1, Ordering::Relaxed);
    }

    pub fn fail_next_delete_dir(&self) {
        self.fail_delete_dir_once.store(true, Ordering::Relaxed);
    }

    pub fn pause_next_read(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *self.pause_read.lock().unwrap() = Some((None, started_tx, release_rx));
        (started_rx, release_tx)
    }

    pub fn pause_next_read_in(
        &self,
        namespace: BlobStorageNamespace,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (waiting, resume) = self.pause_next_read();
        self.pause_read.lock().unwrap().as_mut().unwrap().0 = Some(namespace);
        (waiting, resume)
    }

    pub fn fail_next_read(&self) {
        self.fail_read_once.store(true, Ordering::Relaxed);
    }

    pub(crate) fn reads(&self) -> usize {
        self.reads.load(Ordering::Relaxed)
    }

    pub fn seal_lists(&self) -> Vec<(AgentMode, &'static str, &'static str)> {
        self.seal_lists.lock().unwrap().clone()
    }

    pub fn put_attempts(&self) -> usize {
        self.puts.load(Ordering::Relaxed)
    }

    pub fn reset(&self) {
        self.reads.store(0, Ordering::Relaxed);
        self.seal_lists.lock().unwrap().clear();
    }

    fn count_read(&self) {
        self.reads.fetch_add(1, Ordering::Relaxed);
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl<B: BlobStorageBackend> BlobStorageBackend for ReadCountingBlobStorage<B> {
    async fn list_page_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        prefix: &NormalizedBlobPath<'_>,
        start_after: Option<&NormalizedBlobPath<'_>>,
        max_keys: u32,
    ) -> anyhow::Result<Vec<golem_service_base::storage::blob::BlobPageEntry>> {
        self.count_read();
        if let BlobStorageNamespace::SealRecords { agent_mode, .. } = &namespace {
            self.seal_lists
                .lock()
                .unwrap()
                .push((*agent_mode, target_label, op_label));
        }
        let pause = if matches!(&namespace, BlobStorageNamespace::SealRecords { .. }) {
            let mut pause = self.pause_seal_list.lock().unwrap();
            match pause.as_mut() {
                Some((0, _, _)) => pause.take(),
                Some((remaining, _, _)) => {
                    *remaining -= 1;
                    None
                }
                None => None,
            }
        } else {
            None
        };
        if let Some((_, started, resume)) = pause {
            let _ = started.send(());
            let _ = resume.await;
        }
        self.inner
            .list_page_at(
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
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
        timeout: std::time::Duration,
    ) -> anyhow::Result<PutIfAbsent> {
        self.other_calls.fetch_add(1, Ordering::Relaxed);
        self.puts.fetch_add(1, Ordering::Relaxed);
        let pause = self.pause_put.lock().unwrap().take();
        if let Some((started, release)) = pause {
            let _ = started.send(());
            let _ = release.await;
        }
        let pause = self.pause_conditional_put.lock().unwrap().take();
        let after_commit = match pause {
            Some((false, started, release)) => {
                let _ = started.send(());
                let _ = release.await;
                None
            }
            Some((true, started, release)) => Some((started, release)),
            None => None,
        };
        let outcome = self
            .inner
            .put_raw_if_absent_once_at(target_label, op_label, namespace, path, data, timeout)
            .await?;
        if let Some((started, release)) = after_commit {
            let _ = started.send(());
            let _ = release.await;
        }
        if self
            .fail_conditional_put_after_commit
            .swap(false, Ordering::Relaxed)
        {
            return Err(anyhow::anyhow!("injected lost conditional PUT reply"));
        }
        Ok(outcome)
    }

    async fn copy_between_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        from_namespace: BlobStorageNamespace,
        from: &NormalizedBlobPath<'_>,
        to_namespace: BlobStorageNamespace,
        to: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<bool> {
        self.other_calls.fetch_add(1, Ordering::Relaxed);
        self.inner
            .copy_between_at(
                target_label,
                op_label,
                from_namespace,
                from,
                to_namespace,
                to,
            )
            .await
    }

    async fn get_raw_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<Vec<u8>>, anyhow::Error> {
        self.count_read();
        let pause = {
            let mut slot = self.pause_read.lock().unwrap();
            if slot.as_ref().is_some_and(|(filter, _, _)| {
                filter.as_ref().is_none_or(|filter| *filter == namespace)
            }) {
                slot.take()
            } else {
                None
            }
        };
        if let Some((_, started, release)) = pause {
            let _ = started.send(());
            let _ = release.await;
        }
        if self.fail_read_once.swap(false, Ordering::Relaxed) {
            return Err(anyhow::anyhow!("injected blob read failure"));
        }
        self.inner
            .get_raw_at(target_label, op_label, namespace, path)
            .await
    }

    async fn get_range_stream_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        offset: u64,
        length: u64,
    ) -> Result<Option<golem_service_base::storage::blob::BlobRangeStream>, anyhow::Error> {
        self.count_read();
        self.inner
            .get_range_stream_at(target_label, op_label, namespace, path, offset, length)
            .await
    }

    async fn get_metadata_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<BlobMetadata>, anyhow::Error> {
        self.count_read();
        self.inner
            .get_metadata_at(target_label, op_label, namespace, path)
            .await
    }

    async fn put_raw_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> Result<(), anyhow::Error> {
        let put = self.puts.fetch_add(1, Ordering::Relaxed) + 1;
        let pause = self.pause_put.lock().unwrap().take();
        if let Some((started, release)) = pause {
            let _ = started.send(());
            let _ = release.await;
        }
        if self.fail_put == Some(put) {
            return Err(anyhow::anyhow!("injected blob write failure {put}"));
        }
        self.inner
            .put_raw_at(target_label, op_label, namespace, path, data)
            .await
    }

    async fn put_raw_if_absent_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        data: &[u8],
    ) -> Result<PutIfAbsent, anyhow::Error> {
        self.other_calls.fetch_add(1, Ordering::Relaxed);
        self.inner
            .put_raw_if_absent_at(target_label, op_label, namespace, path, data)
            .await
    }

    async fn delete_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<(), anyhow::Error> {
        self.other_calls.fetch_add(1, Ordering::Relaxed);
        if self
            .fail_delete_after
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                remaining.checked_sub(1)
            })
            == Ok(1)
        {
            return Err(anyhow::anyhow!("injected blob delete failure"));
        }
        let fail_after_commit = self.fail_delete_after_commit.try_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |remaining| remaining.checked_sub(1),
        ) == Ok(1);
        self.inner
            .delete_at(target_label, op_label, namespace, path)
            .await?;
        if fail_after_commit {
            Err(anyhow::anyhow!(
                "injected indeterminate blob delete failure"
            ))
        } else {
            Ok(())
        }
    }

    async fn create_dir_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<(), anyhow::Error> {
        self.other_calls.fetch_add(1, Ordering::Relaxed);
        self.inner
            .create_dir_at(target_label, op_label, namespace, path)
            .await
    }

    async fn list_dir_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Vec<PathBuf>, anyhow::Error> {
        self.count_read();
        self.inner
            .list_dir_at(target_label, op_label, namespace, path)
            .await
    }

    async fn list_blobs_below_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Box<[ListedBlob]>, anyhow::Error> {
        self.count_read();
        self.inner
            .list_blobs_below_at(target_label, op_label, namespace, path)
            .await
    }

    async fn delete_dir_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<Option<u64>, anyhow::Error> {
        self.other_calls.fetch_add(1, Ordering::Relaxed);
        if self.fail_delete_dir_once.swap(false, Ordering::Relaxed) {
            return Err(anyhow::anyhow!("injected blob directory delete failure"));
        }
        self.inner
            .delete_dir_at(target_label, op_label, namespace, path)
            .await
    }

    async fn exists_at(
        &self,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> Result<ExistsResult, anyhow::Error> {
        self.count_read();
        self.inner
            .exists_at(target_label, op_label, namespace, path)
            .await
    }
}

#[test]
async fn ephemeral_create_baseline_uses_lower_storage_and_checked_reads_find_it(
    _tracing: &Tracing,
) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage,
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let calls = Arc::new(ArchiveCallCounts::default());
    let lower1: Arc<dyn OplogArchiveService> = Arc::new(RecordingArchiveService {
        inner: Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        )),
        calls: calls.clone(),
    });
    let lower2: Arc<dyn OplogArchiveService> = Arc::new(RecordingArchiveService {
        inner: Arc::new(CompressedOplogArchiveService::new(
            indexed_storage,
            2,
            RetryConfig::default(),
        )),
        calls: calls.clone(),
    });
    let service = MultiLayerOplogService::new(primary.clone(), nev![lower1, lower2], 10, 10);
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 1);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let create_entry = create_test_entry(
        agent_id,
        AgentMode::Ephemeral,
        ComponentRevision::new(1).unwrap(),
        environment_id,
        account_id,
        Uuid::new_v4(),
    )
    .rounded();

    let mut metadata = make_agent_metadata(agent_id, account_id, environment_id);
    metadata.agent_mode = AgentMode::Ephemeral;
    let oplog = service
        .create(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Ephemeral,
            create_entry.clone(),
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            None,
        )
        .await
        .unwrap();

    assert!(
        !primary
            .exists(&owned_agent_id, AgentMode::Ephemeral)
            .await
            .unwrap()
    );
    assert_eq!(calls.exists.load(Ordering::Relaxed), 0);
    assert_eq!(calls.get_last_index.load(Ordering::Relaxed), 0);
    assert_eq!(calls.read.load(Ordering::Relaxed), 0);
    assert_eq!(calls.archive_read.load(Ordering::Relaxed), 0);
    assert!(calls.open.load(Ordering::Relaxed) >= 1);
    assert!(calls.append.load(Ordering::Relaxed) >= 1);
    assert!(calls.length.load(Ordering::Relaxed) >= 1);

    assert!(
        service
            .exists(&owned_agent_id, AgentMode::Ephemeral)
            .await
            .unwrap()
    );
    assert!(calls.exists.load(Ordering::Relaxed) >= 1);
    let entries = service
        .read_exact(
            &owned_agent_id,
            AgentMode::Ephemeral,
            OplogIndex::INITIAL,
            1,
            None,
        )
        .await
        .unwrap();
    assert_eq!(entries.get(&OplogIndex::INITIAL), Some(&create_entry));
    assert_eq!(calls.read.load(Ordering::Relaxed), 1);

    let archive_reads = calls.archive_read.load(Ordering::Relaxed);
    assert_unreadable(oplog.read_exact(OplogIndex::INITIAL, 2)).await;
    assert_eq!(calls.archive_read.load(Ordering::Relaxed), archive_reads);

    drop(oplog);
}

#[test]
async fn fresh_ephemeral_create_does_not_probe_lower_storage(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage,
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let calls = Arc::new(ArchiveCallCounts::default());
    let lower1: Arc<dyn OplogArchiveService> = Arc::new(RecordingArchiveService {
        inner: Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        )),
        calls: calls.clone(),
    });
    let lower2: Arc<dyn OplogArchiveService> = Arc::new(RecordingArchiveService {
        inner: Arc::new(CompressedOplogArchiveService::new(
            indexed_storage,
            2,
            RetryConfig::default(),
        )),
        calls: calls.clone(),
    });
    let service = MultiLayerOplogService::new(primary.clone(), nev![lower1, lower2], 10, 10);
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 2);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let create_entry = create_test_entry(
        agent_id,
        AgentMode::Ephemeral,
        ComponentRevision::new(1).unwrap(),
        environment_id,
        account_id,
        Uuid::new_v4(),
    )
    .rounded();

    let mut metadata = make_agent_metadata(agent_id, account_id, environment_id);
    metadata.agent_mode = AgentMode::Ephemeral;
    let oplog = service
        .create_fresh(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Ephemeral,
            create_entry.clone(),
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            None,
        )
        .await
        .unwrap();

    assert!(
        !primary
            .exists(&owned_agent_id, AgentMode::Ephemeral)
            .await
            .unwrap()
    );
    assert_eq!(calls.open.load(Ordering::Relaxed), 0);
    assert_eq!(calls.open_fresh.load(Ordering::Relaxed), 2);
    assert_eq!(calls.exists.load(Ordering::Relaxed), 0);
    assert_eq!(calls.get_last_index.load(Ordering::Relaxed), 0);
    assert_eq!(calls.read.load(Ordering::Relaxed), 0);
    assert_eq!(calls.archive_read.load(Ordering::Relaxed), 0);
    assert_eq!(calls.length.load(Ordering::Relaxed), 0);
    assert_eq!(calls.archive_last_index.load(Ordering::Relaxed), 0);
    assert_eq!(calls.append.load(Ordering::Relaxed), 1);

    assert!(
        service
            .exists(&owned_agent_id, AgentMode::Ephemeral)
            .await
            .unwrap()
    );
    let entries = service
        .read_exact(
            &owned_agent_id,
            AgentMode::Ephemeral,
            OplogIndex::INITIAL,
            1,
            None,
        )
        .await
        .unwrap();
    assert_eq!(entries.get(&OplogIndex::INITIAL), Some(&create_entry));
    assert_eq!(calls.read.load(Ordering::Relaxed), 1);

    for _ in 0..2 {
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(3),
                EphemeralOplog::try_archive_blocking(&oplog)
            )
            .await
            .expect("blocking archival hung after the last movable layer was empty"),
            Ok(Some(false))
        );
    }
    assert_eq!(
        service
            .read_exact(
                &owned_agent_id,
                AgentMode::Ephemeral,
                OplogIndex::INITIAL,
                1,
                None,
            )
            .await
            .unwrap()
            .get(&OplogIndex::INITIAL),
        Some(&create_entry)
    );
    drop(oplog);
}

/// Storage-level regression guard for `CompressedOplogArchive::open_fresh`:
/// even if the archive-service wrapper reports no reads, a future change that
/// adds an eager read to the fresh constructor must fail this test.
#[test]
#[test_r::timeout("30s")]
async fn fresh_ephemeral_create_with_compressed_layers_does_not_read_storage(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let lower1: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        indexed_storage.clone(),
        1,
        RetryConfig::default(),
    ));
    let lower2: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        indexed_storage.clone(),
        2,
        RetryConfig::default(),
    ));
    let service = MultiLayerOplogService::new(primary.clone(), nev![lower1, lower2], 10, 10);
    let (seal, _scheduler) = seal_service_for_tests(indexed_storage.clone(), blob_storage);
    service.set_seal_service(seal);
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 3);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let create_entry = create_test_entry(
        agent_id,
        AgentMode::Ephemeral,
        ComponentRevision::new(1).unwrap(),
        environment_id,
        account_id,
        Uuid::new_v4(),
    )
    .rounded();

    let mut metadata = make_agent_metadata(agent_id, account_id, environment_id);
    metadata.agent_mode = AgentMode::Ephemeral;
    indexed_storage.reset();
    let oplog = service
        .create_fresh(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Ephemeral,
            create_entry.clone(),
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            Some(ShardEpoch(6)),
        )
        .await
        .unwrap();

    assert_eq!(indexed_storage.reads(), 0);
    assert_eq!(oplog.shard_epoch(), Some(ShardEpoch(6)));
    // As on main, opening two lower layers claims each layer once, never for deletion.
    assert_eq!(
        indexed_storage.epoch_claims.lock().unwrap().as_slice(),
        ["set_key_epoch", "set_key_epoch"]
    );
    oplog.add(OplogEntry::suspend()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(indexed_storage.epoch_claims.lock().unwrap().len(), 2);

    let entries = service
        .read_exact(
            &owned_agent_id,
            AgentMode::Ephemeral,
            OplogIndex::INITIAL,
            1,
            None,
        )
        .await
        .unwrap();
    assert_eq!(entries.get(&OplogIndex::INITIAL), Some(&create_entry));
    assert!(indexed_storage.reads() > 0);

    indexed_storage.epoch_claims.lock().unwrap().clear();
    indexed_storage.lifecycle_calls.lock().unwrap().clear();
    assert_eq!(
        EphemeralOplog::try_archive_blocking(&oplog).await.unwrap(),
        Some(false)
    );
    assert_eq!(
        indexed_storage.lifecycle_calls.lock().unwrap().as_slice(),
        ["drop_prefix", "delete_empty_with_epoch"]
    );
    // Retirement trims the source, not the agent: main and this path make zero epoch claims.
    assert!(indexed_storage.epoch_claims.lock().unwrap().is_empty());
    oplog.stop_and_wait().await.unwrap();
    let closed = oplog.closed();
    drop(oplog);
    closed.await.unwrap();
    assert!(indexed_storage.epoch_claims.lock().unwrap().is_empty());
    assert!(
        !indexed_storage
            .lifecycle_calls
            .lock()
            .unwrap()
            .contains(&"delete_agent")
    );
}

#[test]
async fn primary_fresh_ephemeral_create_does_not_read_storage(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let blob_storage = Arc::new(ReadCountingBlobStorage::new());
    let service = PrimaryOplogService::new(
        indexed_storage.clone(),
        blob_storage.clone(),
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let (seal, _scheduler) = seal_service_for_tests(indexed_storage.clone(), blob_storage.clone());
    service.set_seal_service(seal);
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 4);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let create_entry = create_test_entry(
        agent_id,
        AgentMode::Ephemeral,
        ComponentRevision::new(1).unwrap(),
        environment_id,
        account_id,
        Uuid::new_v4(),
    )
    .rounded();
    let mut metadata = make_agent_metadata(agent_id, account_id, environment_id);
    metadata.agent_mode = AgentMode::Ephemeral;

    indexed_storage.reset();
    indexed_storage.lifecycle_calls.lock().unwrap().clear();
    indexed_storage.reset_append_observations();
    blob_storage.reset();
    let oplog = service
        .create_fresh(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Ephemeral,
            create_entry.clone(),
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            None,
        )
        .await
        .unwrap();

    assert_eq!(indexed_storage.reads(), 0);
    assert!(indexed_storage.lifecycle_calls.lock().unwrap().is_empty());
    assert_eq!(indexed_storage.append_attempts(), 1);
    assert_eq!(indexed_storage.append_many_attempts(), 0);
    assert_eq!(blob_storage.reads(), 0);
    assert_eq!(blob_storage.puts.load(Ordering::Relaxed), 0);
    assert_eq!(blob_storage.other_calls.load(Ordering::Relaxed), 0);

    oplog.add(OplogEntry::suspend()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(indexed_storage.reads(), 0);
    assert!(indexed_storage.lifecycle_calls.lock().unwrap().is_empty());
    assert_eq!(indexed_storage.append_attempts(), 1);
    assert_eq!(indexed_storage.append_many_attempts(), 1);
    assert_eq!(blob_storage.reads(), 0);
    assert_eq!(blob_storage.puts.load(Ordering::Relaxed), 0);
    assert_eq!(blob_storage.other_calls.load(Ordering::Relaxed), 0);

    let entries = service
        .read_exact(
            &owned_agent_id,
            AgentMode::Ephemeral,
            OplogIndex::INITIAL,
            1,
            None,
        )
        .await
        .unwrap();
    assert_eq!(entries.get(&OplogIndex::INITIAL), Some(&create_entry));
    assert!(indexed_storage.reads() > 0);

    drop(oplog);
}

#[test]
#[test_r::timeout("30s")]
async fn archive_initialization_count_latches_an_intervening_absence() {
    let indexed = Arc::new(ReadCountingIndexedStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            100,
            100,
            1024,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let metadata = make_agent_metadata(
        AgentId::from_parts(7, 2286),
        AccountId::new(),
        EnvironmentId::new(),
    );
    let target = metadata.owned_agent_id();
    let fingerprint = metadata.fingerprint;
    let initial = create_test_entry(
        target.agent_id,
        AgentMode::Durable,
        ComponentRevision::INITIAL,
        target.environment_id,
        metadata.created_by,
        fingerprint.0,
    );
    let writer = primary
        .create_fresh(
            &mut primary.lock_lifecycle(&target.agent_id).await,
            &mut OpenContext::default(),
            &target,
            AgentMode::Durable,
            initial.clone(),
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let primary_namespace = IndexedStorageNamespace::OpLog {
        owned_agent_id: target.clone(),
        agent_mode: AgentMode::Durable,
    };
    let archive_namespace = IndexedStorageNamespace::CompressedOpLog {
        owned_agent_id: target.clone(),
        agent_mode: AgentMode::Durable,
        level: 1,
    };
    let observations = Arc::new(AgentObservationSink::new());
    assert!(
        indexed
            .with("test", "initial_presence")
            .exists_observed(
                primary_namespace.clone(),
                &target.storage_key(),
                &observations,
            )
            .await
            .unwrap()
    );
    let service = MultiLayerOplogService::new(
        primary,
        nev![
            Arc::new(CompressedOplogArchiveService::new(
                indexed.clone(),
                1,
                RetryConfig::default()
            )) as Arc<dyn OplogArchiveService>,
            Arc::new(CompressedOplogArchiveService::new(
                indexed.clone(),
                2,
                RetryConfig::default()
            )) as Arc<dyn OplogArchiveService>,
        ],
        100,
        100,
    );
    let closed = Arc::new(AtomicBool::new(false));
    let close = closed.clone();
    let (before_count, resume_count) = indexed.pause_next_read(archive_namespace.clone(), false);
    let opening_target = target.clone();
    let opening_observations = observations.clone();
    let opening = tokio::spawn(async move {
        MultiLayerOplog::new(
            opening_target,
            AgentMode::Durable,
            writer,
            service,
            Box::new(move || {
                close.store(true, Ordering::Release);
            }),
            None,
            fingerprint,
            Some(&opening_observations),
        )
        .await
    });
    before_count.await.unwrap();
    indexed
        .inner
        .delete(
            "test",
            "remove",
            primary_namespace.clone(),
            &target.storage_key(),
        )
        .await
        .unwrap();
    let (after_count, resume_watermarks) = indexed.pause_next_read(archive_namespace, true);
    resume_count.send(()).unwrap();
    after_count.await.unwrap();
    // Restore exactly the first observation before the watermark reads. Only COUNT can retain
    // the intervening absence; comparing the acquisition and final snapshots misses it.
    indexed
        .inner
        .append(
            "test",
            "restore",
            "entry",
            primary_namespace,
            &target.storage_key(),
            1,
            serialize(&initial).unwrap(),
            WriteFence::Unfenced,
        )
        .await
        .unwrap();
    resume_watermarks.send(()).unwrap();
    let error = opening
        .await
        .unwrap()
        .expect_err("an invalidated initialization must expose no owner");
    assert!(OplogReadAttempt::is_invalidated_error(&error));
    assert!(!observations.is_stable());
    assert!(closed.load(Ordering::Acquire));
}

#[test]
async fn cold_never_sealed_load_and_loaded_append_keep_storage_call_budgets() {
    let indexed = Arc::new(ReadCountingIndexedStorage::new());
    let blobs = Arc::new(ReadCountingBlobStorage::new());
    let (seal, _scheduler) = seal_service_for_tests(indexed.clone(), blobs.clone());
    let metadata = make_agent_metadata(
        AgentId::from_parts(7, 2285),
        AccountId::new(),
        EnvironmentId::new(),
    );
    let target = metadata.owned_agent_id();
    let initial = create_test_entry(
        target.agent_id,
        AgentMode::Durable,
        ComponentRevision::INITIAL,
        target.environment_id,
        metadata.created_by,
        metadata.fingerprint.0,
    );
    let creating = PrimaryOplogService::new(
        indexed.clone(),
        blobs.clone(),
        100,
        100,
        1024,
        32,
        RetryConfig::default(),
    )
    .await;
    creating.set_seal_service(seal.clone());
    let writer = creating
        .create_fresh(
            &mut creating.lock_lifecycle(&target.agent_id).await,
            &mut OpenContext::default(),
            &target,
            AgentMode::Durable,
            initial,
            metadata.clone(),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(ShardEpoch(6)),
        )
        .await
        .unwrap();
    writer.stop_and_wait().await.unwrap();
    drop(writer);
    drop(creating);

    let service = PrimaryOplogService::new(
        indexed.clone(),
        blobs.clone(),
        100,
        100,
        1024,
        32,
        RetryConfig::default(),
    )
    .await;
    service.set_seal_service(seal.clone());
    indexed.reset();
    indexed.lifecycle_calls.lock().unwrap().clear();
    blobs.reset();
    let attempt = seal
        .begin_read_attempt(&target, Some(AgentMode::Durable))
        .await
        .unwrap();
    assert!(!attempt.is_selected());
    assert_eq!(indexed.reads(), 0);
    assert!(indexed.lifecycle_calls.lock().unwrap().is_empty());
    assert_eq!(blobs.reads(), 0);
    assert_eq!(
        attempt
            .get_last_index(&service, &target, AgentMode::Durable)
            .await
            .unwrap(),
        OplogIndex::INITIAL
    );
    assert!(attempt.is_present());
    assert_eq!(indexed.reads(), 1);
    assert!(indexed.lifecycle_calls.lock().unwrap().is_empty());
    assert_eq!(blobs.reads(), 0);
    assert!(blobs.seal_lists().is_empty());
    let mut lifecycle = service.lock_lifecycle(&target.agent_id).await;
    let mut context = OpenContext {
        attempt: Some(Arc::new(attempt)),
        ..Default::default()
    };
    let writer = service
        .open(
            &mut lifecycle,
            &mut context,
            &target,
            AgentMode::Durable,
            None,
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(ShardEpoch(6)),
        )
        .await
        .unwrap();
    drop(lifecycle);
    assert_eq!(indexed.reads(), 2);
    assert_eq!(
        indexed.lifecycle_calls.lock().unwrap().as_slice(),
        ["claim_key_epoch"]
    );
    assert_eq!(blobs.reads(), 0);

    indexed.reset();
    indexed.lifecycle_calls.lock().unwrap().clear();
    indexed.reset_append_observations();
    blobs.reset();
    let puts = blobs.puts.load(Ordering::Relaxed);
    let other_blob_calls = blobs.other_calls.load(Ordering::Relaxed);
    writer.add(OplogEntry::suspend()).await.unwrap();
    writer.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(indexed.reads(), 0);
    assert!(indexed.lifecycle_calls.lock().unwrap().is_empty());
    assert_eq!(indexed.append_attempts(), 0);
    assert_eq!(indexed.append_many_attempts(), 1);
    assert_eq!(blobs.reads(), 0);
    assert_eq!(blobs.puts.load(Ordering::Relaxed), puts);
    assert_eq!(blobs.other_calls.load(Ordering::Relaxed), other_blob_calls);
    writer.stop_and_wait().await.unwrap();
}

#[test]
async fn staged_create_and_write_perform_only_the_indexed_append() {
    let indexed = Arc::new(ReadCountingIndexedStorage::new());
    let blobs = Arc::new(ReadCountingBlobStorage::new());
    let service = PrimaryOplogService::new(
        indexed.clone(),
        blobs.clone(),
        100,
        100,
        1024,
        32,
        RetryConfig::default(),
    )
    .await;
    let (seal, _scheduler) = seal_service_for_tests(indexed.clone(), blobs.clone());
    service.set_seal_service(seal);
    let metadata = make_agent_metadata(
        AgentId::from_parts(7, 2284),
        AccountId::new(),
        EnvironmentId::new(),
    );
    let target = metadata.owned_agent_id();
    let stage_id = Uuid::new_v4();
    indexed.reset();
    indexed.lifecycle_calls.lock().unwrap().clear();
    indexed.reset_append_observations();
    blobs.reset();

    let stage = service
        .create_staged(&target, AgentMode::Durable, stage_id, metadata)
        .await
        .unwrap();
    assert_eq!(indexed.reads(), 0);
    assert!(indexed.lifecycle_calls.lock().unwrap().is_empty());
    assert_eq!(indexed.append_attempts(), 0);
    assert_eq!(indexed.append_many_attempts(), 0);
    stage.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(
        indexed.append_many_attempts(),
        0,
        "an empty commit needs no ownership probe"
    );
    stage.add(OplogEntry::suspend()).await.unwrap();
    stage.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(indexed.reads(), 0);
    assert!(indexed.lifecycle_calls.lock().unwrap().is_empty());
    assert_eq!(indexed.append_attempts(), 0);
    assert_eq!(indexed.append_many_attempts(), 1);
    assert_eq!(blobs.reads(), 0);
    assert_eq!(blobs.puts.load(Ordering::Relaxed), 0);
    assert_eq!(blobs.other_calls.load(Ordering::Relaxed), 0);

    let namespace = IndexedStorageNamespace::StagedOpLog {
        owned_agent_id: target.clone(),
        agent_mode: AgentMode::Durable,
    };
    assert!(
        indexed
            .inner
            .exists(
                "test",
                "synthetic_stage_key",
                namespace.clone(),
                &format!("{}/{stage_id}", target.environment_id.0),
            )
            .await
            .unwrap()
    );
    assert!(
        !indexed
            .inner
            .exists(
                "test",
                "no_logical_stage_key",
                namespace,
                &target.storage_key(),
            )
            .await
            .unwrap()
    );
    assert!(
        !indexed
            .inner
            .observe_agent("test", "no_target_data", &target)
            .await
            .unwrap()
            .has_data
    );
    stage.stop_and_wait().await.unwrap();
}

#[test]
async fn staged_oplog_is_hidden_through_flush_and_published_without_cache_or_blob_aliases(
    _tracing: &Tracing,
) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            16,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let archive: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        indexed_storage.clone(),
        1,
        RetryConfig::default(),
    ));
    let service = MultiLayerOplogService::new(primary.clone(), nev![archive], 1, 1);
    let (seal, _scheduler) = seal_service_for_tests(indexed_storage, blob_storage);
    service.set_seal_service(seal);
    let agent = AgentId::from_parts(7, 5);
    let owned = OwnedAgentId::new(EnvironmentId::new(), &agent);
    let metadata = make_agent_metadata(agent, AccountId::new(), owned.environment_id);
    let create = create_test_entry(
        agent,
        AgentMode::Durable,
        ComponentRevision::INITIAL,
        owned.environment_id,
        metadata.created_by,
        metadata.fingerprint.0,
    )
    .rounded();
    let stage_id = Uuid::new_v4();
    assert!(
        service
            .create_staged(&owned, AgentMode::Ephemeral, stage_id, metadata.clone())
            .await
            .is_err()
    );
    assert!(
        service
            .publish_staged(
                &owned,
                AgentMode::Ephemeral,
                StagePublication::for_tests(stage_id),
                OplogIndex::INITIAL
            )
            .await
            .is_err()
    );
    let stage = service
        .create_staged(&owned, AgentMode::Durable, stage_id, metadata.clone())
        .await
        .unwrap();
    assert!(
        !service
            .staged_exists(&owned, AgentMode::Durable, stage_id)
            .await
            .unwrap()
    );
    let orphan_id = Uuid::new_v4();
    let entries = [
        create.clone(),
        OplogEntry::suspend().rounded(),
        OplogEntry::recovery_succeeded().rounded(),
    ];
    for entry in &entries {
        stage.add(entry.clone()).await.unwrap();
        stage.commit(CommitLevel::Always).await.unwrap();
        assert!(
            service
                .staged_exists(&owned, AgentMode::Durable, stage_id)
                .await
                .unwrap()
        );
        assert!(!service.exists(&owned, AgentMode::Durable).await.unwrap());
        assert_eq!(
            service
                .get_last_index(&owned, AgentMode::Durable, None)
                .await
                .unwrap(),
            OplogIndex::NONE
        );
        assert!(
            service
                .scan_for_type(
                    &owned.environment_id,
                    test_type_id(),
                    Some(AgentMode::Durable),
                    ScanCursor::default(),
                    100,
                )
                .await
                .unwrap()
                .agent_ids
                .is_empty()
        );
    }
    let orphan = service
        .create_staged(&owned, AgentMode::Durable, orphan_id, metadata.clone())
        .await
        .unwrap();
    orphan.add(OplogEntry::exited()).await.unwrap();
    orphan.commit(CommitLevel::Always).await.unwrap();
    orphan.stop_and_wait().await.unwrap();
    drop(orphan);
    assert_eq!(
        stage
            .read_exact(OplogIndex::INITIAL, 3)
            .await
            .unwrap()
            .into_values()
            .collect::<Vec<_>>(),
        entries
    );
    let payload = stage.upload_raw_payload(vec![7; 4096]).await.unwrap();
    let RawOplogPayload::External {
        payload_id,
        md5_hash,
    } = payload
    else {
        panic!("expected external payload")
    };
    stage.stop_and_wait().await.unwrap();
    drop(stage);
    let lifecycle = service.lock_lifecycle(&owned.agent_id).await;
    assert!(
        service
            .publish_staged(
                &owned,
                AgentMode::Durable,
                StagePublication::for_tests(stage_id),
                OplogIndex::from_u64(3)
            )
            .await
            .unwrap()
    );
    drop(lifecycle);
    assert!(
        !service
            .staged_exists(&owned, AgentMode::Durable, stage_id)
            .await
            .unwrap()
    );
    assert_eq!(
        service
            .read_exact(&owned, AgentMode::Durable, OplogIndex::INITIAL, 3, None)
            .await
            .unwrap()
            .into_values()
            .collect::<Vec<_>>(),
        entries
    );
    service
        .discard_staged(&owned, AgentMode::Durable, orphan_id)
        .await
        .unwrap();
    let reopened = service
        .open(
            &mut service.lock_lifecycle(&owned.agent_id).await,
            &mut OpenContext::default(),
            &owned,
            AgentMode::Durable,
            None,
            metadata.clone(),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        reopened.current_oplog_index().await,
        OplogIndex::from_u64(3)
    );
    assert_eq!(
        reopened
            .download_raw_payload(payload_id.clone(), md5_hash.clone())
            .await
            .unwrap(),
        vec![7; 4096]
    );

    let losing_id = Uuid::new_v4();
    let losing = service
        .create_staged(&owned, AgentMode::Durable, losing_id, metadata)
        .await
        .unwrap();
    losing.add(OplogEntry::suspend()).await.unwrap();
    losing.commit(CommitLevel::Always).await.unwrap();
    losing.stop_and_wait().await.unwrap();
    drop(losing);
    assert_eq!(
        reopened.current_oplog_index().await,
        OplogIndex::from_u64(3)
    );
    let lifecycle = service.lock_lifecycle(&owned.agent_id).await;
    assert!(
        !service
            .publish_staged(
                &owned,
                AgentMode::Durable,
                StagePublication::for_tests(losing_id),
                OplogIndex::INITIAL
            )
            .await
            .unwrap()
    );
    drop(lifecycle);
    MultiLayerOplog::try_archive_blocking(&reopened)
        .await
        .unwrap();
    assert_eq!(
        primary
            .get_last_index(&owned, AgentMode::Durable, None)
            .await
            .unwrap(),
        OplogIndex::NONE
    );
    let lifecycle = service.lock_lifecycle(&owned.agent_id).await;
    assert!(
        !service
            .publish_staged(
                &owned,
                AgentMode::Durable,
                StagePublication::for_tests(losing_id),
                OplogIndex::INITIAL
            )
            .await
            .unwrap()
    );
    drop(lifecycle);
    service
        .discard_staged(&owned, AgentMode::Durable, losing_id)
        .await
        .unwrap();
    assert_eq!(
        reopened
            .download_raw_payload(payload_id, md5_hash)
            .await
            .unwrap(),
        vec![7; 4096]
    );
    assert_eq!(
        service
            .read_exact(&owned, AgentMode::Durable, OplogIndex::INITIAL, 3, None)
            .await
            .unwrap()
            .into_values()
            .collect::<Vec<_>>(),
        entries
    );
}

#[test]
async fn missing_external_payload_is_classified_as_corrupt_history(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let service = PrimaryOplogService::new(
        indexed_storage,
        Arc::new(InMemoryBlobStorage::new()),
        1,
        1,
        16,
        32,
        RetryConfig::default(),
    )
    .await;
    let agent = AgentId::from_parts(7, 6);
    let owned = OwnedAgentId::new(EnvironmentId::new(), &agent);
    let payload_id = PayloadId::new();

    let error = service
        .download_raw_payload_classified(
            &owned,
            AgentMode::Durable,
            payload_id.clone(),
            vec![0; 16],
        )
        .await
        .expect_err("a referenced but absent payload must not be treated as a backend outage");

    assert!(matches!(
        error,
        RawOplogPayloadDownloadError::Missing(missing) if missing == payload_id
    ));
}

#[test]
async fn a_layered_oplog_length_counts_every_layer(_tracing: &Tracing) {
    use crate::services::oplog::retention::RetentionOplogService;
    use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;

    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let lower: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        indexed_storage,
        1,
        RetryConfig::default(),
    ));
    let service = Arc::new(MultiLayerOplogService::new(
        primary.clone(),
        nev![lower.clone()],
        1000,
        1000,
    ));
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 7);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = service
        .open(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    for _ in 0..3 {
        oplog
            .add_and_commit(OplogEntry::recovery_succeeded().rounded())
            .await
            .unwrap();
    }
    MultiLayerOplog::try_archive_blocking(&oplog).await.unwrap();
    for _ in 0..2 {
        oplog
            .add_and_commit(OplogEntry::recovery_succeeded().rounded())
            .await
            .unwrap();
    }
    let archived = lower
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await
        .unwrap();
    let primary_length = primary
        .open(
            &mut primary.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap()
        .length()
        .await
        .unwrap();
    assert!(
        archived > 0 && primary_length > 0,
        "each layer must hold an entry"
    );

    let expected = primary_length + archived;
    assert_eq!(oplog.length().await.unwrap(), expected);
    assert_ne!(oplog.current_oplog_index().await.as_u64(), expected);
    let service = RetentionOplogService::new(service, Arc::new(InMemoryKeyValueStorage::new()));
    let full = service
        .open(
            &mut service.lock_lifecycle(&agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    assert_eq!(full.length().await.unwrap(), expected);
    assert_eq!(full.try_length().await.unwrap(), expected);
}

#[test]
async fn primary_uses_agent_mode_commit_threshold(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let service = PrimaryOplogService::new(
        indexed_storage,
        Arc::new(InMemoryBlobStorage::new()),
        100,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let service = &service;

    let open = |agent_mode, agent_name: &str| {
        let agent_id = crate::test_agent_id(agent_name);
        let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
        let mut metadata = make_agent_metadata(agent_id, account_id, environment_id);
        metadata.agent_mode = agent_mode;
        async move {
            service
                .open(
                    &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
                    &mut OpenContext::default(),
                    &owned_agent_id,
                    agent_mode,
                    None,
                    metadata,
                    default_last_known_status(),
                    default_execution_status(agent_mode),
                    None,
                )
                .await
                .unwrap()
        }
    };

    let durable = open(AgentMode::Durable, "durable-threshold").await;
    let ephemeral = open(AgentMode::Ephemeral, "ephemeral-threshold").await;
    for oplog in [&durable, &ephemeral] {
        oplog.add(OplogEntry::suspend().rounded()).await.unwrap();
        oplog.add(OplogEntry::exited().rounded()).await.unwrap();
    }

    assert_eq!(durable.length().await.unwrap(), 0);
    assert_eq!(ephemeral.length().await.unwrap(), 2);
}

/// Storage-level zero-read contract for the blob archive backend, whose fresh
/// construction diverges most from the checked path (a real `exists`/`list_dir`
/// call is bypassed).
#[test]
async fn fresh_ephemeral_create_with_blob_layers_does_not_read_storage(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let blob_storage = Arc::new(ReadCountingBlobStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let lower1: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        indexed_storage.clone(),
        1,
        RetryConfig::default(),
    ));
    let lower2: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        indexed_storage.clone(),
        2,
        RetryConfig::default(),
    ));
    let service = MultiLayerOplogService::new(primary.clone(), nev![lower1, lower2], 10, 10);
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 8);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let create_entry = create_test_entry(
        agent_id,
        AgentMode::Ephemeral,
        ComponentRevision::new(1).unwrap(),
        environment_id,
        account_id,
        Uuid::new_v4(),
    )
    .rounded();

    let mut metadata = make_agent_metadata(agent_id, account_id, environment_id);
    metadata.agent_mode = AgentMode::Ephemeral;
    let fingerprint = metadata.fingerprint;
    indexed_storage.reset();
    blob_storage.reset();
    let oplog = service
        .create_fresh(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Ephemeral,
            create_entry.clone(),
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            None,
        )
        .await
        .unwrap();

    assert_eq!(indexed_storage.reads(), 0);
    assert_eq!(blob_storage.reads(), 0);

    let entries = service
        .read_exact(
            &owned_agent_id,
            AgentMode::Ephemeral,
            OplogIndex::INITIAL,
            1,
            None,
        )
        .await
        .unwrap();
    assert_eq!(entries.get(&OplogIndex::INITIAL), Some(&create_entry));
    assert!(blob_storage.reads() > 0);

    let chunks = blob_storage
        .list_blobs_below(
            "test",
            "test",
            BlobStorageNamespace::CompressedOplog {
                environment_id,
                type_tag: agent_id.type_tag(),
                agent_mode: AgentMode::Ephemeral,
                level: 1,
            },
            &Path::new("chunks")
                .join(agent_path_segment(&agent_id))
                .join(fingerprint.to_string()),
        )
        .await
        .unwrap();
    assert_eq!(chunks.len(), 1);

    drop(oplog);
}

fn append_reconciliation_retry_config() -> RetryConfig {
    RetryConfig {
        max_attempts: 3,
        min_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        multiplier: 1.0,
        max_jitter_factor: None,
    }
}

async fn append_reconciliation_service(
    indexed_storage: Arc<ReadCountingIndexedStorage>,
) -> Arc<PrimaryOplogService> {
    Arc::new(
        PrimaryOplogService::new(
            indexed_storage,
            Arc::new(InMemoryBlobStorage::new()),
            100,
            100,
            100,
            32,
            append_reconciliation_retry_config(),
        )
        .await,
    )
}

async fn create_append_reconciliation_oplog(
    service: &PrimaryOplogService,
    name: &str,
) -> Arc<dyn Oplog> {
    create_append_reconciliation_oplog_with_epoch(service, name, None).await
}

async fn create_append_reconciliation_oplog_with_epoch(
    service: &PrimaryOplogService,
    name: &str,
    shard_epoch: Option<ShardEpoch>,
) -> Arc<dyn Oplog> {
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = crate::test_agent_id(name);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    service
        .create_fresh(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogEntry::grow_memory(1),
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            shard_epoch,
        )
        .await
        .unwrap()
}

#[test]
async fn lifecycle_reader_blocks_delete_and_late_drop_cannot_remove_replacement(
    _tracing: &Tracing,
) {
    let service = Arc::new(
        PrimaryOplogService::new(
            Arc::new(InMemoryIndexedStorage::new()),
            Arc::new(InMemoryBlobStorage::new()),
            100,
            100,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 9);
    let id = OwnedAgentId::new(environment_id, &agent_id);
    let metadata = make_agent_metadata(agent_id, account_id, environment_id);
    let original = OplogEntry::recovery_succeeded().rounded();
    let mut read_guard = service.lock_lifecycle(&agent_id).await;
    let old = service
        .create_fresh(
            &mut read_guard,
            &mut OpenContext::default(),
            &id,
            AgentMode::Durable,
            original.clone(),
            metadata.clone(),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let stale = old.clone();
    let (entered_tx, entered_rx) = oneshot::channel();
    let delete = tokio::spawn({
        let service = service.clone();
        let id = id.clone();
        let fingerprint = metadata.fingerprint;
        async move {
            let lock = service.lock_lifecycle(&id.agent_id);
            tokio::pin!(lock);
            assert!(futures::poll!(&mut lock).is_pending());
            entered_tx.send(()).unwrap();
            let mut guard = lock.await;
            old.stop_and_wait().await.unwrap();
            service
                .delete(&mut guard, &id, AgentMode::Durable, fingerprint, None)
                .await
                .unwrap();
            let next_lifecycle = service.lock_lifecycle(&id.agent_id);
            tokio::pin!(next_lifecycle);
            assert!(futures::poll!(&mut next_lifecycle).is_pending());
        }
    });
    entered_rx.await.unwrap();
    assert_eq!(stale.read(OplogIndex::INITIAL).await.unwrap(), original);
    drop(read_guard);
    delete.await.unwrap();

    let mut guard = service.lock_lifecycle(&agent_id).await;
    assert!(!service.exists(&id, AgentMode::Durable).await.unwrap());
    let replacement_entry = OplogEntry::grow_memory(7).rounded();
    let replacement = service
        .create_fresh(
            &mut guard,
            &mut OpenContext::default(),
            &id,
            AgentMode::Durable,
            replacement_entry.clone(),
            metadata.clone(),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    drop(stale);
    let reopened = service
        .open(
            &mut guard,
            &mut OpenContext::default(),
            &id,
            AgentMode::Durable,
            None,
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&replacement, &reopened));
    assert_eq!(
        reopened.read(OplogIndex::INITIAL).await.unwrap(),
        replacement_entry
    );
    assert_eq!(
        reopened
            .add(OplogEntry::recovery_succeeded())
            .await
            .unwrap(),
        OplogIndex::from_u64(2)
    );
    reopened.commit(CommitLevel::Always).await.unwrap();
    reopened.stop_and_wait().await.unwrap();
}

#[test]
async fn stopped_actor_failure_does_not_poison_reopen(_tracing: &Tracing) {
    let service = PrimaryOplogService::new(
        Arc::new(InMemoryIndexedStorage::new()),
        Arc::new(InMemoryBlobStorage::new()),
        100,
        100,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let agent_id = AgentId::from_parts(7, 10);
    let environment_id = EnvironmentId::new();
    let id = OwnedAgentId::new(environment_id, &agent_id);
    let metadata = make_agent_metadata(agent_id, AccountId::new(), environment_id);
    let initial = OplogEntry::recovery_succeeded().rounded();
    let mut guard = service.lock_lifecycle(&agent_id).await;
    let old = service
        .create_fresh(
            &mut guard,
            &mut OpenContext::default(),
            &id,
            AgentMode::Durable,
            initial.clone(),
            metadata.clone(),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    assert_panics(old.add_pair(
        OplogEntry::recovery_succeeded(),
        Box::new(|_| panic!("injected actor failure")),
    ))
    .await;
    assert!(old.stop_and_wait().await.is_err());
    let reopened = service
        .open(
            &mut guard,
            &mut OpenContext::default(),
            &id,
            AgentMode::Durable,
            None,
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(&old, &reopened));
    assert_eq!(reopened.read(OplogIndex::INITIAL).await.unwrap(), initial);
    assert_eq!(
        reopened
            .add(OplogEntry::recovery_succeeded())
            .await
            .unwrap(),
        OplogIndex::from_u64(2)
    );
    reopened.commit(CommitLevel::Always).await.unwrap();
    drop(old);
    reopened.stop_and_wait().await.unwrap();
}

#[test]
#[test_r::timeout("30s")]
async fn reopened_oplog_joins_old_root_children_before_stopping_its_writer(_tracing: &Tracing) {
    use crate::worker::tasks::TaskScope;

    for mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        let storage = Arc::new(InMemoryIndexedStorage::new());
        let primary = Arc::new(
            PrimaryOplogService::new(
                storage.clone(),
                Arc::new(InMemoryBlobStorage::new()),
                100,
                100,
                100,
                32,
                RetryConfig::default(),
            )
            .await,
        );
        let archive: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
            storage,
            1,
            RetryConfig::default(),
        ));
        let service = MultiLayerOplogService::new(primary, nev![archive], 100, 100);
        let agent_id = AgentId::from_parts(7, 11);
        let environment_id = EnvironmentId::new();
        let id = OwnedAgentId::new(environment_id, &agent_id);
        let mut metadata = make_agent_metadata(agent_id, AccountId::new(), environment_id);
        metadata.agent_mode = mode;
        let mut guard = service.lock_lifecycle(&agent_id).await;
        let old = service
            .create_fresh(
                &mut guard,
                &mut OpenContext::default(),
                &id,
                mode,
                OplogEntry::recovery_succeeded(),
                metadata.clone(),
                default_last_known_status(),
                default_execution_status(mode),
                None,
            )
            .await
            .unwrap();
        let reopened = service
            .open(
                &mut guard,
                &mut OpenContext::default(),
                &id,
                mode,
                None,
                metadata.clone(),
                default_last_known_status(),
                default_execution_status(mode),
                None,
            )
            .await
            .unwrap();
        let (started, started_rx) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();
        let root = tokio::spawn({
            let old = old.clone();
            async move {
                let scope = TaskScope::default();
                let owner = old.task_owner().expect("production oplog has a task owner");
                scope.bind(owner).unwrap();
                scope
                    .run(async {
                        let writer = old.clone();
                        let job = tokio::spawn(async move {
                            started.send(()).unwrap();
                            release_rx.await.unwrap();
                            assert_eq!(
                                writer.add(OplogEntry::recovery_succeeded()).await.unwrap(),
                                OplogIndex::from_u64(2)
                            );
                            writer.commit(CommitLevel::Always).await.unwrap();
                        });
                        owner.finish_on_drop(job).await.unwrap();
                    })
                    .await
            }
        });
        started_rx.await.unwrap();
        let stop = reopened.stop_and_wait();
        tokio::pin!(stop);
        assert!(futures::poll!(stop.as_mut()).is_pending());
        assert!(root.await.unwrap().is_none());
        assert!(futures::poll!(stop.as_mut()).is_pending());
        release.send(()).unwrap();
        stop.await.unwrap();
        assert_eq!(
            service.get_last_index(&id, mode, None).await.unwrap(),
            OplogIndex::from_u64(2)
        );
        assert!(
            TaskScope::default()
                .bind(old.task_owner().unwrap())
                .is_err()
        );
        let replacement = service
            .open(
                &mut guard,
                &mut OpenContext::default(),
                &id,
                mode,
                None,
                metadata,
                default_last_known_status(),
                default_execution_status(mode),
                None,
            )
            .await
            .unwrap();
        assert!(
            TaskScope::default()
                .bind(replacement.task_owner().unwrap())
                .is_ok()
        );
        replacement.stop_and_wait().await.unwrap();
    }
}

#[test]
async fn explicit_commit_reports_threshold_commits_once_and_preserves_add_receipts(
    _tracing: &Tracing,
) {
    let service = PrimaryOplogService::new(
        Arc::new(InMemoryIndexedStorage::new()),
        Arc::new(InMemoryBlobStorage::new()),
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 12);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let create_entry = create_test_entry(
        agent_id,
        AgentMode::Durable,
        ComponentRevision::new(1).unwrap(),
        environment_id,
        account_id,
        Uuid::new_v4(),
    )
    .rounded();
    let oplog = service
        .create_fresh(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            create_entry,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let entries = [
        OplogEntry::suspend().rounded(),
        OplogEntry::exited().rounded(),
        OplogEntry::restart().rounded(),
    ];
    let receipts = entries
        .iter()
        .cloned()
        .map(|entry| oplog.enqueue_add(entry))
        .collect::<Vec<_>>();
    let mut expected = BTreeMap::new();
    for (receipt, entry) in receipts.into_iter().zip(entries) {
        expected.insert(receipt.await.unwrap(), entry);
    }

    assert_eq!(oplog.commit(CommitLevel::Always).await.unwrap(), expected);
    assert!(oplog.commit(CommitLevel::Always).await.unwrap().is_empty());
}

#[test]
async fn synchronously_enqueued_pair_is_atomic_ordered_and_independent_of_receipt(
    _tracing: &Tracing,
) {
    let service = PrimaryOplogService::new(
        Arc::new(InMemoryIndexedStorage::new()),
        Arc::new(InMemoryBlobStorage::new()),
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 13);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = service
        .create_fresh(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            create_test_entry(
                agent_id,
                AgentMode::Durable,
                ComponentRevision::new(1).unwrap(),
                environment_id,
                account_id,
                Uuid::new_v4(),
            )
            .rounded(),
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let pair = oplog.enqueue_add_pair(
        OplogEntry::suspend().rounded(),
        Box::new(|_| OplogEntry::exited().rounded()),
    );
    drop(pair);
    let later = oplog
        .enqueue_add(OplogEntry::restart().rounded())
        .await
        .unwrap();

    let entries = oplog
        .read_exact(OplogIndex::INITIAL.next(), 3)
        .await
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();
    assert_eq!(
        entries.iter().map(|(idx, _)| *idx).collect::<Vec<_>>(),
        vec![later.previous().previous(), later.previous(), later]
    );
    assert!(matches!(entries[0].1, OplogEntry::Suspend { .. }));
    assert!(matches!(entries[1].1, OplogEntry::Exited { .. }));
    assert!(matches!(entries[2].1, OplogEntry::Restart { .. }));
}

#[test]
async fn archiving_auto_committed_entries_does_not_consume_explicit_commit_report(
    _tracing: &Tracing,
) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let archive: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        indexed_storage,
        1,
        RetryConfig::default(),
    ));
    let service = MultiLayerOplogService::new(primary, nev![archive], 2, 10);
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 14);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = service
        .create_fresh(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogEntry::grow_memory(1),
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let entries = [
        OplogEntry::suspend().rounded(),
        OplogEntry::exited().rounded(),
        OplogEntry::restart().rounded(),
    ];
    let mut expected = BTreeMap::new();
    for entry in entries {
        let index = oplog.add(entry.clone()).await.unwrap();
        expected.insert(index, entry);
    }

    MultiLayerOplog::try_archive_blocking(&oplog).await.unwrap();

    assert_eq!(oplog.commit(CommitLevel::Always).await.unwrap(), expected);
    assert!(oplog.commit(CommitLevel::Always).await.unwrap().is_empty());

    let mut before_commit = BTreeMap::new();
    for entry in [
        OplogEntry::interrupted().rounded(),
        OplogEntry::resumed().rounded(),
    ] {
        before_commit.insert(oplog.add(entry.clone()).await.unwrap(), entry);
    }
    let mut commit = std::pin::pin!(oplog.commit(CommitLevel::Always));
    assert!(futures::poll!(commit.as_mut()).is_pending());

    // The primary processes the queued commit before these adds. Do not poll the outer
    // commit again until the later entries have automatically committed.
    let mut after_commit = BTreeMap::new();
    for entry in [
        OplogEntry::suspend().rounded(),
        OplogEntry::restart().rounded(),
    ] {
        after_commit.insert(oplog.add(entry.clone()).await.unwrap(), entry);
    }
    assert_eq!(commit.await.unwrap(), before_commit);
    MultiLayerOplog::try_archive_blocking(&oplog).await.unwrap();
    assert_eq!(
        oplog.commit(CommitLevel::Always).await.unwrap(),
        after_commit
    );
    assert!(oplog.commit(CommitLevel::Always).await.unwrap().is_empty());
}

#[test]
async fn a_failed_commit_report_keeps_the_explicit_commit_in_the_next_report(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = PrimaryOplogService::new(
        indexed_storage.clone(),
        Arc::new(InMemoryBlobStorage::new()),
        1,
        1,
        100,
        1,
        RetryConfig::default(),
    )
    .await;
    let oplog = create_append_reconciliation_oplog(&service, "failed-commit-report").await;
    let listener: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
    oplog.set_auto_commit_listener(Arc::downgrade(&listener));
    let expected: BTreeMap<_, _> = futures::stream::iter(1..=5)
        .then(|delta| {
            let oplog = oplog.clone();
            async move {
                let entry = OplogEntry::grow_memory(delta).rounded();
                (oplog.add(entry.clone()).await.unwrap(), entry)
            }
        })
        .collect()
        .await;
    assert_eq!(expected.len(), 5);
    indexed_storage
        .read_failures
        .lock()
        .unwrap()
        .push_back(IndexedStorageError::Other("injected read failure".into()));
    assert!(matches!(
        oplog.commit(CommitLevel::Always).await,
        Err(OplogError::Unreadable(_))
    ));
    assert_eq!(
        oplog.commit(CommitLevel::ReportOnly).await.unwrap(),
        expected
    );
}

#[test]
async fn report_only_returns_retained_threshold_commits_without_reading_storage(
    _tracing: &Tracing,
) {
    const RETAINED_BATCHES: usize = 4;
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = PrimaryOplogService::new(
        indexed_storage.clone(),
        Arc::new(InMemoryBlobStorage::new()),
        1,
        1,
        100,
        RETAINED_BATCHES,
        RetryConfig::default(),
    )
    .await;
    let oplog = create_append_reconciliation_oplog(&service, "report-only-threshold-commits").await;
    let notifications = Arc::new(AtomicUsize::new(0));
    let listener: Arc<dyn Fn() + Send + Sync> = {
        let notifications = notifications.clone();
        Arc::new(move || {
            notifications.fetch_add(1, Ordering::SeqCst);
        })
    };
    oplog.set_auto_commit_listener(Arc::downgrade(&listener));
    indexed_storage.reset();

    // A threshold of one commits every second add; the fifth entry stays buffered.
    let mut entries = BTreeMap::new();
    for delta in 1..=5 {
        let entry = OplogEntry::grow_memory(delta).rounded();
        entries.insert(oplog.add(entry.clone()).await.unwrap(), entry);
    }
    let fifth = *entries.keys().nth(4).unwrap();
    let buffered = entries.split_off(&fifth);
    assert_eq!(notifications.load(Ordering::SeqCst), 2);

    assert_eq!(
        oplog.commit(CommitLevel::ReportOnly).await.unwrap(),
        entries
    );
    assert_eq!(indexed_storage.reads(), 0);
    assert!(
        oplog
            .commit(CommitLevel::ReportOnly)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(oplog.commit(CommitLevel::Always).await.unwrap(), buffered);

    // Beyond the retention bound the oldest commits are read back, and the report stays complete.
    let mut entries = BTreeMap::new();
    for delta in 0..(2 * (RETAINED_BATCHES as u64 + 3)) {
        let entry = OplogEntry::grow_memory(delta).rounded();
        entries.insert(oplog.add(entry.clone()).await.unwrap(), entry);
    }
    assert_eq!(
        oplog.commit(CommitLevel::ReportOnly).await.unwrap(),
        entries
    );
    assert!(indexed_storage.reads() > 0);

    // Without a live listener nothing is retained, and the report reads the range back.
    drop(listener);
    let mut entries = BTreeMap::new();
    for delta in 0..4 {
        let entry = OplogEntry::grow_memory(delta).rounded();
        entries.insert(oplog.add(entry.clone()).await.unwrap(), entry);
    }
    let reads = indexed_storage.reads();
    assert_eq!(
        oplog.commit(CommitLevel::ReportOnly).await.unwrap(),
        entries
    );
    assert!(indexed_storage.reads() > reads);
}

#[test]
async fn wait_for_replicas_does_not_consume_explicit_commit_report(_tracing: &Tracing) {
    let service = PrimaryOplogService::new(
        Arc::new(InMemoryIndexedStorage::new()),
        Arc::new(InMemoryBlobStorage::new()),
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let oplog =
        create_append_reconciliation_oplog(&service, "replica-barrier-commit-reporting").await;
    let entries = [
        OplogEntry::suspend().rounded(),
        OplogEntry::exited().rounded(),
        OplogEntry::restart().rounded(),
    ];
    let mut expected = BTreeMap::new();
    for entry in entries {
        let index = oplog.add(entry.clone()).await.unwrap();
        expected.insert(index, entry);
    }

    assert!(
        oplog
            .wait_for_replicas(1, Duration::from_secs(1))
            .await
            .unwrap()
    );

    assert_eq!(oplog.commit(CommitLevel::Always).await.unwrap(), expected);
    assert!(oplog.commit(CommitLevel::Always).await.unwrap().is_empty());
}

#[test]
async fn initial_append_committed_then_indeterminate_is_reconciled(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = append_reconciliation_service(indexed_storage.clone()).await;
    indexed_storage.inject_append_failure(InjectedAppendFailure::CommitThenIndeterminate);

    let oplog = create_append_reconciliation_oplog(&service, "reconcile-initial-append").await;

    assert_eq!(oplog.current_oplog_index().await, OplogIndex::INITIAL);
    assert_eq!(indexed_storage.append_attempts(), 1);
    assert_eq!(indexed_storage.reads(), 1);
}

#[test]
async fn retried_append_many_accepts_only_the_same_serialized_batch(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = append_reconciliation_service(indexed_storage.clone()).await;
    let oplog = create_append_reconciliation_oplog(&service, "reconcile-append-many").await;
    indexed_storage.reset();
    indexed_storage.reset_append_observations();
    indexed_storage.inject_append_many_failure(InjectedAppendFailure::CommitThenIndeterminate);

    oplog.add(OplogEntry::suspend()).await.expect("oplog write");
    oplog.add(OplogEntry::exited()).await.expect("oplog write");
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");

    assert_eq!(oplog.current_oplog_index().await, OplogIndex::from_u64(3));
    assert_eq!(indexed_storage.append_many_attempts(), 1);
    assert_eq!(indexed_storage.reads(), 1);
    assert!(indexed_storage.append_many_reused_batch());
}

#[test]
async fn invocation_return_and_registrations_survive_indeterminate_batch_writes(
    _tracing: &Tracing,
) {
    use crate::durable_host::durable_stream::{
        DurableStreamStore, ProducerOutputRegistration, ProducerOutputSource,
        ProducerRegistrationRequest,
    };
    use golem_common::model::durable_stream::{
        SessionStreamRole, StreamInvocationId, StreamRegistrationCoordinate,
        StreamRegistrationInvocation, StreamRootKind, StreamSessionMapping, StreamSourceKind,
    };
    use golem_schema::schema::SchemaFingerprintV1;

    for (failure, attempts) in [
        (InjectedAppendFailure::IndeterminateBeforeWrite, 2),
        (InjectedAppendFailure::CommitThenIndeterminate, 1),
    ] {
        let storage = Arc::new(ReadCountingIndexedStorage::new());
        let service = append_reconciliation_service(storage.clone()).await;
        let oplog = create_append_reconciliation_oplog(&service, "return-registration-batch").await;
        let invocation = StreamInvocationId {
            callee_environment_id: EnvironmentId::new(),
            callee: crate::test_agent_id("return-registration-batch"),
            callee_fingerprint: AgentFingerprint(Uuid::new_v4()),
            idempotency_key: test_invocation_id("return-registration-batch".to_string()),
        };
        let producer = DurableStreamStore::load(
            oplog.clone(),
            invocation.callee_environment_id,
            invocation.callee,
            invocation.callee_fingerprint,
            None,
        )
        .await
        .unwrap();
        storage.reset();
        storage.reset_append_observations();
        storage.inject_append_many_failure(failure);
        let registered = producer
            .register_invocation_return(
                None,
                invocation.clone(),
                vec![17; 256],
                vec![ProducerOutputRegistration {
                    transport_stream_id: 7,
                    source: ProducerOutputSource::New(ProducerRegistrationRequest {
                        coordinate: StreamRegistrationCoordinate::Root {
                            invocation_id: invocation.clone(),
                            root_kind: StreamRootKind::MethodResult,
                            recursive_value_path: vec![],
                        },
                        source_invocation: StreamRegistrationInvocation::Local(
                            invocation.idempotency_key,
                        ),
                        entity_parent_start_index: None,
                        component_revision: ComponentRevision::INITIAL,
                        element_schema_fingerprint: SchemaFingerprintV1([3; 32]),
                        source_kind: StreamSourceKind::InvocationOutput,
                        session_mapping: Some(StreamSessionMapping {
                            session_key: invocation.clone(),
                            attachment_id:
                                golem_common::model::durable_stream::AttachmentId::primary(
                                    invocation.callee_environment_id,
                                    &invocation.callee,
                                    &invocation.idempotency_key,
                                )
                                .unwrap(),
                            role: SessionStreamRole::Output,
                        }),
                    }),
                    cancellation_epoch: None,
                    role: SessionStreamRole::Output,
                }],
                None,
                Some("produce".into()),
                ComponentRevision::INITIAL,
            )
            .await
            .unwrap();
        assert_eq!(oplog.current_oplog_index().await, OplogIndex::from_u64(3));
        let entries = oplog.read_exact(OplogIndex::from_u64(2), 2).await.unwrap();
        assert!(matches!(
            entries[&OplogIndex::from_u64(2)],
            OplogEntry::StreamRegistered { .. }
        ));
        assert!(
            matches!(entries[&registered.oplog_index], OplogEntry::AgentInvocationReturned { invocation_id, .. } if invocation_id == invocation.idempotency_key)
        );
        assert_eq!(registered.returned_value.stream_bindings.len(), 1);
        assert!(storage.append_many_reused_batch());
        assert_eq!(
            storage.append_many_attempts(),
            attempts,
            "registration and return must commit as one batch, even when the first attempt is indeterminate"
        );
    }
}

#[test]
async fn indeterminate_append_before_write_retries_after_empty_read_back(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = append_reconciliation_service(indexed_storage.clone()).await;
    let oplog = create_append_reconciliation_oplog(&service, "uncommitted-append-retry").await;
    indexed_storage.reset();
    indexed_storage.reset_append_observations();
    indexed_storage.inject_append_many_failure(InjectedAppendFailure::IndeterminateBeforeWrite);

    let entry = OplogEntry::suspend().rounded();
    oplog.add(entry.clone()).await.expect("oplog write");
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");

    assert_eq!(indexed_storage.append_many_attempts(), 2);
    assert_eq!(indexed_storage.reads(), 1);
    assert!(indexed_storage.append_many_reused_batch());
    assert_eq!(oplog.read(OplogIndex::from_u64(2)).await.unwrap(), entry);
}

#[test]
async fn exhausted_retries_after_committed_indeterminate_append_reconcile(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = append_reconciliation_service(indexed_storage.clone()).await;
    let oplog = create_append_reconciliation_oplog(&service, "exhausted-append-retries").await;
    indexed_storage.reset();
    indexed_storage.reset_append_observations();
    indexed_storage.hidden_reads.store(2, Ordering::Relaxed);
    indexed_storage.inject_append_many_failures([
        InjectedAppendFailure::CommitThenIndeterminate,
        InjectedAppendFailure::TransientBeforeWrite,
        InjectedAppendFailure::TransientBeforeWrite,
    ]);

    oplog.add(OplogEntry::suspend()).await.expect("oplog write");
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");

    assert_eq!(indexed_storage.append_many_attempts(), 3);
    assert_eq!(indexed_storage.reads(), 3);
}

#[test]
async fn permanent_retry_failure_after_committed_indeterminate_append_reconciles(
    _tracing: &Tracing,
) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = append_reconciliation_service(indexed_storage.clone()).await;
    let oplog = create_append_reconciliation_oplog(&service, "permanent-after-indeterminate").await;
    indexed_storage.reset();
    indexed_storage.reset_append_observations();
    indexed_storage.hidden_reads.store(1, Ordering::Relaxed);
    indexed_storage.inject_append_many_failures([
        InjectedAppendFailure::CommitThenIndeterminate,
        InjectedAppendFailure::PermanentBeforeWrite,
    ]);

    oplog.add(OplogEntry::suspend()).await.expect("oplog write");
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");

    assert_eq!(indexed_storage.append_many_attempts(), 2);
    assert_eq!(indexed_storage.reads(), 2);
    assert_eq!(oplog.current_oplog_index().await, OplogIndex::from_u64(2));
}

#[test]
async fn reconciliation_retries_read_failures_without_resubmitting_append(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = append_reconciliation_service(indexed_storage.clone()).await;
    let oplog = create_append_reconciliation_oplog(&service, "read-failure-reconciliation").await;
    indexed_storage.reset();
    indexed_storage.reset_append_observations();
    indexed_storage.inject_append_many_failure(InjectedAppendFailure::CommitThenIndeterminate);
    indexed_storage
        .read_failures
        .lock()
        .unwrap()
        .push_back(IndexedStorageError::Transient(
            "connection lost during read-back".to_string(),
        ));

    oplog.add(OplogEntry::suspend()).await.expect("oplog write");
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");

    assert_eq!(indexed_storage.append_many_attempts(), 1);
    assert_eq!(indexed_storage.reads(), 2);
}

#[test]
async fn conflict_after_initially_empty_reconciliation_accepts_exact_batch(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = append_reconciliation_service(indexed_storage.clone()).await;
    let oplog = create_append_reconciliation_oplog(&service, "late-commit-reconciliation").await;
    indexed_storage.reset();
    indexed_storage.reset_append_observations();
    indexed_storage.inject_append_many_failure(InjectedAppendFailure::CommitThenIndeterminate);
    indexed_storage.hidden_reads.store(1, Ordering::Relaxed);

    oplog.add(OplogEntry::suspend()).await.expect("oplog write");
    oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");

    assert_eq!(indexed_storage.append_many_attempts(), 2);
    assert_eq!(indexed_storage.reads(), 2);
    assert!(indexed_storage.append_many_reused_batch());
}

#[test]
async fn direct_identical_append_conflict_from_second_writer_remains_fatal(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let first_service = append_reconciliation_service(indexed_storage.clone()).await;
    let second_service = append_reconciliation_service(indexed_storage.clone()).await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 15);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let first_oplog = first_service
        .create_fresh(
            &mut first_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogEntry::grow_memory(1),
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let second_oplog = second_service
        .open(
            &mut second_service
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            Some(OplogIndex::INITIAL),
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let entry = OplogEntry::suspend();
    first_oplog.add(entry.clone()).await.expect("oplog write");
    second_oplog.add(entry).await.expect("oplog write");
    first_oplog
        .commit(CommitLevel::Always)
        .await
        .expect("oplog write");
    indexed_storage.reset();
    indexed_storage.reset_append_observations();

    assert_panics(second_oplog.commit(CommitLevel::Always)).await;

    assert_eq!(indexed_storage.append_many_attempts(), 1);
    assert_eq!(indexed_storage.reads(), 0);
}

#[test]
async fn incomplete_read_back_after_indeterminate_append_remains_fatal(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = append_reconciliation_service(indexed_storage.clone()).await;
    let oplog = create_append_reconciliation_oplog(&service, "incomplete-append-read-back").await;
    indexed_storage.reset();
    indexed_storage.reset_append_observations();
    indexed_storage
        .inject_append_many_failure(InjectedAppendFailure::CommitPrefixThenIndeterminate);

    oplog.add(OplogEntry::suspend()).await.expect("oplog write");
    oplog.add(OplogEntry::exited()).await.expect("oplog write");
    assert_panics(oplog.commit(CommitLevel::Always)).await;

    assert_eq!(indexed_storage.append_many_attempts(), 1);
    assert_eq!(indexed_storage.reads(), 1);
}

#[test]
async fn differing_read_back_after_indeterminate_append_remains_fatal(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = append_reconciliation_service(indexed_storage.clone()).await;
    let oplog = create_append_reconciliation_oplog(&service, "different-append-read-back").await;
    indexed_storage.reset();
    indexed_storage.reset_append_observations();
    indexed_storage
        .inject_append_many_failure(InjectedAppendFailure::CommitDifferentThenIndeterminate);

    oplog.add(OplogEntry::suspend()).await.expect("oplog write");
    assert_panics(oplog.commit(CommitLevel::Always)).await;

    assert_eq!(indexed_storage.append_many_attempts(), 1);
    assert_eq!(indexed_storage.reads(), 1);
}

/// Same mismatch as `differing_read_back_after_indeterminate_append_remains_fatal`, except this
/// writer asserts a shard epoch and the mismatch is explained: a new owner already wrote those
/// indices. The reconciliation probe this fences must return `Fenced` and let the caller
/// give up the agent, rather than panicking and aborting the whole - otherwise still live -
/// executor process (`panic = "abort"`).
#[test]
async fn differing_read_back_on_a_moved_shard_is_fenced_instead_of_panicking(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = append_reconciliation_service(indexed_storage.clone()).await;
    let oplog = create_append_reconciliation_oplog_with_epoch(
        &service,
        "different-append-read-back-fenced",
        Some(ShardEpoch(5)),
    )
    .await;
    indexed_storage.reset();
    indexed_storage.reset_append_observations();
    indexed_storage.inject_append_many_failures([
        InjectedAppendFailure::CommitDifferentThenIndeterminate,
        InjectedAppendFailure::Fenced,
    ]);

    oplog.add(OplogEntry::suspend()).await.expect("oplog write");
    let result = oplog.commit(CommitLevel::Always).await;

    assert!(
        matches!(result, Err(OplogError::Fenced(_))),
        "expected the reconciliation probe to surface a fence instead of panicking, got {result:?}"
    );
    // The original attempt, then the reconciliation probe once the read-back mismatched.
    assert_eq!(indexed_storage.append_many_attempts(), 2);
}

#[test]
async fn a_delete_that_outlived_the_shard_leaves_the_oplog_to_its_new_owner(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage,
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let archive = Arc::new(CompressedOplogArchiveService::new(
        indexed_storage.clone(),
        1,
        RetryConfig::default(),
    ));
    let service = MultiLayerOplogService::new(primary.clone(), nev![archive], 100, 1);
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 16);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let metadata = make_agent_metadata(agent_id, account_id, environment_id);
    let oplog = service
        .create(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogEntry::recovery_succeeded(),
            metadata.clone(),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(ShardEpoch(5)),
        )
        .await
        .unwrap();
    oplog
        .add_and_commit(OplogEntry::recovery_succeeded())
        .await
        .unwrap();
    let last = oplog.current_oplog_index().await;
    drop(oplog);

    // The shard moves on and another executor takes the oplog over at the next epoch, while this
    // one is still working through a deletion it accepted at epoch 5.
    indexed_storage
        .set_key_epoch(
            "oplog",
            "set_key_epoch",
            IndexedStorageNamespace::OpLog {
                owned_agent_id: owned_agent_id.clone(),
                agent_mode: AgentMode::Durable,
            },
            &owned_agent_id.storage_key(),
            ShardEpoch(6),
            KeyEpochScope::Namespaces(&[]),
            false,
        )
        .await
        .unwrap();

    let result = service
        .delete(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &owned_agent_id,
            AgentMode::Durable,
            metadata.fingerprint,
            Some(ShardEpoch(5)),
        )
        .await;

    match result {
        Err(OplogError::Fenced(fence)) => {
            assert_eq!(fence.expected_epoch, ShardEpoch(5));
            assert_eq!(fence.actual_epoch, Some(ShardEpoch(6)));
        }
        other => panic!("expected the delete to be fenced, got {other:?}"),
    }
    assert!(
        service
            .exists(&owned_agent_id, AgentMode::Durable)
            .await
            .unwrap(),
        "a refused delete removes nothing"
    );
    assert_eq!(
        primary
            .get_last_index(&owned_agent_id, AgentMode::Durable, None)
            .await
            .unwrap(),
        last
    );
}

#[test]
async fn open_add_and_read_back(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let oplog_service = PrimaryOplogService::new(
        indexed_storage,
        blob_storage,
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 17);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let entry1 = OplogEntry::grow_memory(12).rounded();
    let entry2 = OplogEntry::suspend().rounded();
    let entry3 = OplogEntry::exited().rounded();

    let last_oplog_idx = oplog.current_oplog_index().await;
    oplog.add(entry1.clone()).await.unwrap();
    oplog.add(entry2.clone()).await.unwrap();
    oplog.add(entry3.clone()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    let r1 = oplog.read(last_oplog_idx.next()).await.unwrap();
    let r2 = oplog.read(last_oplog_idx.next().next()).await.unwrap();
    let r3 = oplog
        .read(last_oplog_idx.next().next().next())
        .await
        .unwrap();

    assert_eq!(r1, entry1);
    assert_eq!(r2, entry2);
    assert_eq!(r3, entry3);

    let entries = oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            last_oplog_idx.next(),
            3,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        entries.into_values().collect::<Vec<_>>(),
        vec![entry1, entry2, entry3]
    );
    assert_unreadable(oplog.read_exact(last_oplog_idx.next(), 4)).await;
}

#[test]
async fn primary_read_range_overflow_fails_without_storage_io(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let oplog_service = PrimaryOplogService::new(
        indexed_storage.clone(),
        Arc::new(InMemoryBlobStorage::new()),
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 18);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let start = OplogIndex::from_u64(u64::MAX);

    assert_unreadable(oplog_service.read_exact(
        &owned_agent_id,
        AgentMode::Durable,
        start,
        2,
        None,
    ))
    .await;

    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            Some(OplogIndex::NONE),
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    assert_unreadable(oplog.read_exact(start, 2)).await;
    assert_eq!(indexed_storage.reads(), 0);
}

#[test]
async fn primary_storage_read_failures_return_from_all_read_paths(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::failing_reads(
        IndexedStorageError::Other("injected permanent read failure".to_string()),
    ));
    let oplog_service = PrimaryOplogService::new(
        indexed_storage.clone(),
        Arc::new(InMemoryBlobStorage::new()),
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 19);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);

    assert_unreadable(oplog_service.read_exact(
        &owned_agent_id,
        AgentMode::Durable,
        OplogIndex::INITIAL,
        1,
        None,
    ))
    .await;

    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            Some(OplogIndex::INITIAL),
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    assert_unreadable(oplog.read_exact(OplogIndex::INITIAL, 1)).await;
    drop(oplog);

    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            Some(OplogIndex::INITIAL),
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    assert_unreadable(Oplog::read(oplog.as_ref(), OplogIndex::INITIAL)).await;
    oplog.add(OplogEntry::suspend()).await.unwrap();
    oplog.add(OplogEntry::suspend()).await.unwrap();
    assert!(matches!(
        oplog.commit(CommitLevel::ReportOnly).await,
        Err(OplogError::Unreadable(_))
    ));
    assert_eq!(indexed_storage.reads(), 4);
}

#[test]
async fn exhausted_primary_read_retries_remain_transient(_tracing: &Tracing) {
    let failures = [IndexedStorageError::Transient(
        "injected transient read failure".to_string(),
    )];
    for failure in failures {
        let described = format!("{failure:?}");
        let indexed_storage = Arc::new(ReadCountingIndexedStorage::failing_reads(failure));
        let retry_config = RetryConfig {
            max_attempts: 3,
            min_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            multiplier: 1.0,
            max_jitter_factor: None,
        };
        let oplog_service = PrimaryOplogService::new(
            indexed_storage.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            100,
            32,
            retry_config,
        )
        .await;
        let agent_id = AgentId::from_parts(7, 20);
        let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &agent_id);

        let error = assert_unreadable(oplog_service.read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            OplogIndex::INITIAL,
            1,
            None,
        ))
        .await;
        assert!(error.is_transient(), "{described}: {error:?}");
        assert!(
            !matches!(
                WorkerExecutorError::from(error),
                WorkerExecutorError::OplogFailed { .. }
            ),
            "{described}"
        );
        assert_eq!(indexed_storage.reads(), 3, "{described}");
    }
}

#[test]
async fn primary_post_claim_open_returns_the_failed_horizon_read(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = append_reconciliation_service(storage.clone()).await;
    let (agent_id, owner, metadata) = archive_open_agent("primary-post-claim-read");
    let mode = AgentMode::Durable;
    let mut lifecycle = service.lock_lifecycle(&agent_id).await;

    *storage.primary_last_id_error.lock().unwrap() = Some(IndexedStorageError::Transient(
        "injected horizon outage".into(),
    ));
    let error = service
        .open(
            &mut lifecycle,
            &mut OpenContext::default(),
            &owner,
            mode,
            Some(OplogIndex::NONE),
            metadata.clone(),
            default_last_known_status(),
            default_execution_status(mode),
            Some(ShardEpoch(1)),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        WorkerExecutorError::RecoveryRequired { .. }
    ));
    assert!(error.to_string().contains("get_last_index"));
    assert!(error.to_string().contains(&owner.storage_key()));
    assert_eq!(storage.reads(), 3);

    *storage.primary_last_id_error.lock().unwrap() = None;
    service
        .open(
            &mut lifecycle,
            &mut OpenContext::default(),
            &owner,
            mode,
            Some(OplogIndex::NONE),
            metadata,
            default_last_known_status(),
            default_execution_status(mode),
            Some(ShardEpoch(1)),
        )
        .await
        .unwrap();
    assert_eq!(storage.reads(), 4);
}

#[test]
async fn primary_create_refuses_to_append_when_the_existence_probe_fails(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = append_reconciliation_service(storage.clone()).await;
    let (agent_id, owner, metadata) = archive_open_agent("primary-create-read");
    let mode = AgentMode::Durable;
    let create = create_test_entry(
        agent_id,
        mode,
        ComponentRevision::INITIAL,
        owner.environment_id,
        metadata.created_by,
        metadata.fingerprint.0,
    );
    storage.fail_next_exists();
    let error = service
        .create(
            &mut service.lock_lifecycle(&agent_id).await,
            &mut OpenContext::default(),
            &owner,
            mode,
            create,
            metadata,
            default_last_known_status(),
            default_execution_status(mode),
            Some(ShardEpoch(1)),
        )
        .await
        .unwrap_err();
    assert_oplog_failed(&error, &owner, &["create_exists", &owner.storage_key()]);
    assert_eq!(storage.reads(), 1);
    assert_eq!(storage.append_attempts(), 0);
    assert!(!service.exists(&owner, mode).await.unwrap());
}

#[test]
async fn primary_exists_returns_the_failed_read(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = append_reconciliation_service(storage.clone()).await;
    let (_, owner, _) = archive_open_agent("primary-exists-read");
    storage.fail_next_exists();
    let error = assert_unreadable(service.exists(&owner, AgentMode::Durable)).await;
    assert_eq!(error.agent_id, owner.agent_id);
    assert!(matches!(error.error, OplogReadError::SourceFailure { .. }));
    let message = error.to_string();
    assert!(message.contains("exists") && message.contains(&owner.storage_key()));
    assert_eq!(storage.reads(), 1);
}

#[test]
async fn primary_handle_length_returns_the_failed_read(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = append_reconciliation_service(storage.clone()).await;
    let oplog = create_append_reconciliation_oplog(&service, "primary-length-read").await;
    storage.fail_next_length();
    let error = assert_unreadable(oplog.length()).await;
    assert_eq!(error.agent_id, crate::test_agent_id("primary-length-read"));
    assert!(matches!(error.error, OplogReadError::SourceFailure { .. }));
    assert!(error.to_string().contains("length"));
    assert_eq!(storage.reads(), 1);
    assert_eq!(oplog.length().await.unwrap(), 1);
}

#[test]
#[test_r::timeout("10s")]
async fn oplog_horizon_preserves_primary_read_failure_classification(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingIndexedStorage::new());
    let service =
        cold_ambiguity_service(storage.clone(), Arc::new(InMemoryBlobStorage::new()), None).await;
    let (agent_id, owner, metadata) = archive_open_agent("primary-horizon-read");
    let mode = AgentMode::Durable;
    let create = create_test_entry(
        agent_id,
        mode,
        ComponentRevision::INITIAL,
        owner.environment_id,
        metadata.created_by,
        metadata.fingerprint.0,
    );
    let _oplog = service
        .create_fresh(
            &mut service.lock_lifecycle(&agent_id).await,
            &mut OpenContext::default(),
            &owner,
            mode,
            create,
            metadata,
            default_last_known_status(),
            default_execution_status(mode),
            None,
        )
        .await
        .unwrap();

    storage.reset();
    *storage.primary_last_id_error.lock().unwrap() =
        Some(IndexedStorageError::Transient("injected outage".into()));
    let error = assert_unreadable(service.get_last_index(&owner, mode, None)).await;
    assert_eq!(error.agent_id, agent_id);
    assert!(matches!(
        error.error,
        OplogReadError::SourceUnavailable {
            source: OplogReadSource::Primary,
            ..
        }
    ));
    assert_eq!(storage.reads(), 3);

    storage.reset();
    *storage.primary_last_id_error.lock().unwrap() =
        Some(IndexedStorageError::Other("injected schema failure".into()));
    let error = assert_unreadable(service.get_last_index(&owner, mode, None)).await;
    assert_eq!(error.agent_id, agent_id);
    assert!(matches!(
        error.error,
        OplogReadError::SourceFailure {
            source: OplogReadSource::Primary,
            ..
        }
    ));
    assert_eq!(storage.reads(), 1);

    *storage.primary_last_id_error.lock().unwrap() = None;
    assert_eq!(
        service.get_last_index(&owner, mode, None).await.unwrap(),
        OplogIndex::INITIAL
    );
}

#[test]
async fn primary_decode_failure_names_the_entry_without_exposing_its_bytes(_tracing: &Tracing) {
    assert_primary_decode_diagnostic(
        b"\xffprivate payload".to_vec(),
        "unknown serialization version: 255",
    )
    .await;
}

#[test]
async fn primary_invalid_data_names_the_codec_version_and_entry(_tracing: &Tracing) {
    assert_primary_decode_diagnostic(vec![3], "serialization version 3").await;
}

async fn assert_primary_decode_diagnostic(bytes: Vec<u8>, diagnostic: &str) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let oplog_service = PrimaryOplogService::new(
        indexed_storage.clone(),
        Arc::new(InMemoryBlobStorage::new()),
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let environment_id = EnvironmentId::new();
    let agent_id = crate::test_agent_id("unknown-version");
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let index = OplogIndex::from_u64(7);
    indexed_storage
        .with_entity("test", "corrupt", "entry")
        .append_raw(
            IndexedStorageNamespace::OpLog {
                owned_agent_id: owned_agent_id.clone(),
                agent_mode: AgentMode::Durable,
            },
            &owned_agent_id.storage_key(),
            index.into(),
            bytes,
            WriteFence::Unfenced,
        )
        .await
        .unwrap();
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            Some(index),
            make_agent_metadata(agent_id, AccountId::new(), environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let errors = [
        assert_unreadable(oplog_service.read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            index,
            1,
            None,
        ))
        .await,
        assert_unreadable(oplog.read_exact(index, 1)).await,
        assert_unreadable(oplog.read_source(index, 1)).await,
        assert_unreadable(Oplog::read(oplog.as_ref(), index)).await,
    ];
    errors.into_iter().for_each(|error| {
        assert_eq!(error.agent_id, agent_id);
        assert!(
            matches!(
                &error.error,
                OplogReadError::Corruption {
                    source: OplogReadSource::Primary,
                    detail,
                } if detail.starts_with("failed to decode oplog entry 7: ")
            ),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.contains(diagnostic), "{message}");
        assert!(message.contains("entry 7"), "{message}");
        assert!(!message.contains("private payload"), "{message}");
    });
}

#[test]
async fn durable_stream_batch_uses_payload_threshold_for_each_record(_tracing: &Tracing) {
    use golem_common::base_model::durable_stream::{
        LocalStreamId, StreamInvocationId, StreamItemsPayload, StreamItemsRecord, StreamOffset,
        StreamRegisteredRecord, StreamRegistrationInvocation, StreamRegistrationRecordCoordinate,
        StreamRootKind, StreamSessionFinishedRecord, StreamSessionRecord, StreamSourceKind,
        StreamTerminal, StreamTerminalAuthor, StreamTerminalRecord,
    };
    use golem_common::model::component::ComponentRevision;
    use golem_schema::schema::SchemaFingerprintV1;

    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let oplog_service = PrimaryOplogService::new(
        indexed_storage,
        blob_storage,
        100,
        100,
        1000,
        32,
        RetryConfig::default(),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 21);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let producer_fingerprint = AgentFingerprint(Uuid::new_v4());
    let invocation_id = StreamInvocationId {
        callee_environment_id: environment_id,
        callee: agent_id,
        callee_fingerprint: producer_fingerprint,
        idempotency_key: test_invocation_id("stream-invocation".to_string()),
    };
    let added = oplog
        .add_durable_stream_batch(Box::new(move |registration_index| {
            let stream_id = LocalStreamId(registration_index);
            let item_index = registration_index.next();
            let end_index = item_index.next();
            let cancel_index = end_index.next();
            vec![
                DurableStreamOplogRecord::Registered(
                    None,
                    Box::new(StreamRegisteredRecord {
                        format_version: 1,
                        coordinate: StreamRegistrationRecordCoordinate::Root {
                            invocation: StreamRegistrationInvocation::Local(
                                invocation_id.idempotency_key,
                            ),
                            root_kind: StreamRootKind::MethodResult,
                            recursive_value_path: Vec::new(),
                        },
                        source_invocation: StreamRegistrationInvocation::Local(
                            invocation_id.idempotency_key,
                        ),
                        component_revision: ComponentRevision::INITIAL,
                        element_schema_fingerprint: SchemaFingerprintV1([7; 32]),
                        source_kind: StreamSourceKind::InvocationOutput,
                        session_role: None,
                    }),
                ),
                DurableStreamOplogRecord::Items(
                    None,
                    StreamItemsRecord {
                        format_version: 1,
                        stream_id,
                        first_sequence: 0,
                        nested_stream_ids: Vec::new(),
                        newly_registered_stream_ids: Vec::new(),
                        payload: StreamItemsPayload::Values(vec![vec![42; 1024]]),
                        offsets: vec![StreamOffset::new(item_index, 0)],
                    },
                ),
                DurableStreamOplogRecord::Terminal(
                    None,
                    StreamTerminalRecord {
                        format_version: 1,
                        stream_id,
                        sequence: 1,
                        offset: StreamOffset::new(end_index, 0),
                        authored_by: StreamTerminalAuthor::Guest,
                        origin: golem_common::model::durable_stream::StreamTerminalOrigin::Source,
                        terminal: StreamTerminal::Finished,
                    },
                ),
                DurableStreamOplogRecord::Terminal(
                    None,
                    StreamTerminalRecord {
                        format_version: 1,
                        stream_id,
                        sequence: 1,
                        offset: StreamOffset::new(cancel_index, 0),
                        authored_by: StreamTerminalAuthor::Protocol,
                        origin: golem_common::model::durable_stream::StreamTerminalOrigin::Control,
                        terminal: StreamTerminal::ConsumerCancelled { details: Some("test cancellation".to_string()) },
                    },
                ),
                DurableStreamOplogRecord::Session(
                    None,
                    Box::new(StreamSessionRecord::Finished(StreamSessionFinishedRecord {
                        format_version: 1,
                        session_key: golem_common::model::durable_stream::StreamRegistrationInvocation::Local(
                            invocation_id.idempotency_key,
                        ),
                        result: Err(golem_common::model::durable_stream::SessionFailure::Protocol("9".repeat(1024))),
                    })),
                ),
            ]
        }))
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    assert_eq!(added.len(), 5);
    for (_, entry) in added {
        match entry {
            OplogEntry::StreamRegistered { record, .. } => {
                assert!(matches!(&record, OplogPayload::SerializedInline { .. }));
                oplog.download_payload(record).await.unwrap();
            }
            OplogEntry::StreamItems { record, .. } => {
                assert!(matches!(
                    &record,
                    OplogPayload::External {
                        cached: Some(_),
                        ..
                    }
                ));
                let record = oplog.download_payload(record).await.unwrap();
                assert_eq!(
                    record.payload,
                    StreamItemsPayload::Values(vec![vec![42; 1024]])
                );
            }
            OplogEntry::StreamTerminal { record, .. } => {
                assert!(matches!(&record, OplogPayload::SerializedInline { .. }));
                oplog.download_payload(record).await.unwrap();
            }
            OplogEntry::StreamSession { record, .. } => {
                assert!(matches!(
                    &record,
                    OplogPayload::External {
                        cached: Some(_),
                        ..
                    }
                ));
                let StreamSessionRecord::Finished(record) =
                    oplog.download_payload(record).await.unwrap()
                else {
                    panic!("expected finished session");
                };
                assert_eq!(
                    record.result,
                    Err(
                        golem_common::model::durable_stream::SessionFailure::Protocol(
                            "9".repeat(1024)
                        )
                    )
                );
            }
            _ => panic!("durable stream batch appended a non-stream entry"),
        }
    }
}

#[test]
#[test_r::timeout("30s")]
async fn ephemeral_durable_stream_batch_keeps_terminals_inline_atomically(_tracing: &Tracing) {
    use golem_common::base_model::durable_stream::{
        LocalStreamId, StreamInvocationId, StreamOffset, StreamSessionFinishedRecord,
        StreamSessionRecord, StreamTerminal, StreamTerminalAuthor, StreamTerminalRecord,
    };
    use golem_common::model::component::ComponentRevision;

    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage,
            100,
            0,
            usize::MAX,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let archive: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        indexed_storage,
        1,
        RetryConfig::default(),
    ));
    let service = MultiLayerOplogService::new(primary, nev![archive], 100, 0);
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 22);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let mut metadata = make_agent_metadata(agent_id, account_id, environment_id);
    metadata.agent_mode = AgentMode::Ephemeral;
    let oplog = service
        .create(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Ephemeral,
            create_test_entry(
                agent_id,
                AgentMode::Ephemeral,
                ComponentRevision::INITIAL,
                environment_id,
                account_id,
                Uuid::new_v4(),
            )
            .rounded(),
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            None,
        )
        .await
        .unwrap();
    let session_key = StreamInvocationId {
        callee_environment_id: environment_id,
        callee: agent_id,
        callee_fingerprint: AgentFingerprint(Uuid::new_v4()),
        idempotency_key: test_invocation_id("ephemeral-terminal-session".to_string()),
    };

    let added = oplog
        .add_durable_stream_batch(Box::new(move |first_index| {
            vec![
                DurableStreamOplogRecord::Terminal(
                    None,
                    StreamTerminalRecord {
                        format_version: 1,
                        stream_id: LocalStreamId(first_index),
                        sequence: 0,
                        offset: StreamOffset::new(first_index, 0),
                        authored_by: StreamTerminalAuthor::Guest,
                        origin: golem_common::model::durable_stream::StreamTerminalOrigin::Source,
                        terminal: StreamTerminal::Finished,
                    },
                ),
                DurableStreamOplogRecord::Session(
                    None,
                    Box::new(StreamSessionRecord::Finished(StreamSessionFinishedRecord {
                        format_version: 1,
                        session_key: golem_common::model::durable_stream::StreamRegistrationInvocation::Local(session_key.idempotency_key),
                        result: Err(golem_common::model::durable_stream::SessionFailure::Protocol("[".repeat(1024))),
                    })),
                ),
            ]
        }))
        .await
        .unwrap();

    assert_eq!(added.len(), 2);
    assert_eq!(added[1].0, added[0].0.next());
    assert_eq!(oplog.current_oplog_index().await, OplogIndex::from_u64(3));
    let resident = oplog.read_exact(added[0].0, 2).await.unwrap();
    assert_eq!(resident, added.iter().cloned().collect());
    // Threshold handoff is asynchronous; protocol publication uses an explicit barrier.
    oplog.commit(CommitLevel::Always).await.unwrap();
    let persisted = service
        .read_exact(
            &owned_agent_id,
            AgentMode::Ephemeral,
            OplogIndex::INITIAL,
            3,
            None,
        )
        .await
        .unwrap();
    assert_eq!(persisted.len(), 3);
    assert!(matches!(
        persisted[&OplogIndex::INITIAL],
        OplogEntry::Create { .. }
    ));
    assert!(matches!(
        persisted[&added[0].0],
        OplogEntry::StreamTerminal { .. }
    ));
    let OplogEntry::StreamSession { record, .. } = &persisted[&added[1].0] else {
        panic!("persisted terminal batch must end with a session record");
    };
    let StreamSessionRecord::Finished(finished) =
        oplog.download_payload(record.clone()).await.unwrap()
    else {
        panic!("persisted terminal batch must end with Finished");
    };
    assert_eq!(
        finished.result,
        Err(golem_common::model::durable_stream::SessionFailure::Protocol("[".repeat(1024)))
    );
    assert!(matches!(
        &added[0].1,
        OplogEntry::StreamTerminal {
            record: OplogPayload::Inline(_),
            ..
        }
    ));
    let session_payload = match &added[1].1 {
        OplogEntry::StreamSession {
            record: payload @ OplogPayload::Inline(_),
            ..
        } => payload.clone(),
        other => panic!("expected inline Finished session, got {other:?}"),
    };
    let StreamSessionRecord::Finished(finished) =
        oplog.download_payload(session_payload).await.unwrap()
    else {
        panic!("expected finished session");
    };
    assert_eq!(
        finished.result,
        Err(golem_common::model::durable_stream::SessionFailure::Protocol("[".repeat(1024)))
    );
}

#[test]
#[test_r::timeout("30s")]
async fn blocked_durable_stream_batch_prepares_before_atomic_commit_and_append(_tracing: &Tracing) {
    use crate::durable_host::durable_stream::tests::consumer_item_record;
    use crate::durable_host::durable_stream::{DurableStreamStore, StreamStoreError};
    use golem_common::base_model::durable_stream::{
        LocalStreamId, LocalStreamReaderId, StreamConsumerItemValueRecord,
        StreamConsumerObservation, StreamInvocationId, StreamOffset, StreamRegistrationInvocation,
        StreamSessionFinishedRecord, StreamSessionRecord, StreamTerminal, StreamTerminalAuthor,
        StreamTerminalRecord,
    };

    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(ReadCountingBlobStorage::new());
    let (put_started, release_put) = blob_storage.pause_next_put();
    let service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage,
            blob_storage,
            0,
            0,
            512,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 23);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = service
        .open(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let producer_fingerprint = AgentFingerprint(Uuid::new_v4());
    let producer = DurableStreamStore::load(
        oplog.clone(),
        environment_id,
        agent_id,
        producer_fingerprint,
        None,
    )
    .await
    .unwrap();
    let generated = Arc::new(AtomicUsize::new(0));
    let produced = generated.clone();
    let session_key = StreamInvocationId {
        callee_environment_id: environment_id,
        callee: owned_agent_id.agent_id,
        callee_fingerprint: producer_fingerprint,
        idempotency_key: test_invocation_id("blocked-terminal-session".to_string()),
    };
    let observed = consumer_item_record(
        StreamRegistrationInvocation::Local(session_key.idempotency_key),
        LocalStreamReaderId {
            introducing_oplog_index: OplogIndex::INITIAL,
            binding_slot: 0,
        },
        StreamOffset::new(OplogIndex::INITIAL, 0),
        0,
        vec![17],
        false,
    );
    let batch_oplog = oplog.clone();
    let batch = tokio::spawn(async move {
        batch_oplog
            .add_durable_stream_batch(Box::new(move |first_index| {
                let finished_produced = produced.clone();
                let terminals = (0..2).map(move |position| {
                    produced.fetch_add(1, Ordering::SeqCst);
                    DurableStreamOplogRecord::Terminal(
                        None,
                        StreamTerminalRecord {
                            format_version: 1,
                            stream_id: LocalStreamId(OplogIndex::from_u64(
                                first_index.as_u64() + position,
                            )),
                            sequence: position,
                            offset: StreamOffset::new(
                                OplogIndex::from_u64(first_index.as_u64() + position),
                                0,
                            ),
                            authored_by: StreamTerminalAuthor::Guest,
                            origin: golem_common::model::durable_stream::StreamTerminalOrigin::Source,
                            terminal: StreamTerminal::Finished,
                        },
                    )
                });
                terminals
                    .chain(std::iter::once_with(move || {
                        finished_produced.fetch_add(1, Ordering::SeqCst);
                        DurableStreamOplogRecord::Session(
                            None,
                            Box::new(StreamSessionRecord::Finished(StreamSessionFinishedRecord {
                                format_version: 1,
                                session_key: golem_common::model::durable_stream::StreamRegistrationInvocation::Local(
                                    session_key.idempotency_key,
                                ),
                                result: Err(golem_common::model::durable_stream::SessionFailure::Protocol("I".repeat(1024))),
                            })),
                        )
                    }))
                    .collect()
            }))
            .await
    });
    put_started.await.unwrap();

    assert_eq!(generated.load(Ordering::SeqCst), 3);
    assert!(
        service
            .read_source(
                &owned_agent_id,
                AgentMode::Durable,
                OplogIndex::INITIAL,
                3,
                None
            )
            .await
            .unwrap()
            .is_empty(),
        "the blocked first upload must not expose a partial reference"
    );
    let competing_commit = oplog.commit(CommitLevel::Always);
    tokio::pin!(competing_commit);
    assert!(futures::poll!(&mut competing_commit).is_pending());
    let competing_append = oplog.add(OplogEntry::suspend().rounded());
    tokio::pin!(competing_append);
    assert!(futures::poll!(&mut competing_append).is_pending());

    // Guest reads prepare an ordinary observation while the actor is blocked behind the commit.
    let inline = tokio::time::timeout(
        Duration::from_secs(1),
        oplog.upload_raw_payload(vec![5; 512]),
    )
    .await
    .expect("an inline payload must not wait for the blocked oplog actor")
    .unwrap();
    let RawOplogPayload::SerializedInline(inline) = inline else {
        panic!("a payload at the inline threshold must stay inline");
    };
    assert_eq!(inline, vec![5; 512]);
    let external = oplog.upload_raw_payload(vec![6; 513]);
    tokio::pin!(external);
    assert!(futures::poll!(&mut external).is_pending());
    let prepared = tokio::time::timeout(
        Duration::from_secs(1),
        producer.prepare_consumer_observation(None, observed.clone()),
    )
    .await
    .expect("an ordinary consumer observation must not wait for the blocked oplog actor")
    .unwrap();
    let mut reobservation = observed;
    let StreamSessionRecord::ConsumerItemValue(StreamConsumerItemValueRecord {
        reobserves,
        observation,
        ..
    }) = &mut reobservation
    else {
        unreachable!()
    };
    *reobserves = Some(OplogIndex::INITIAL);
    *observation = StreamConsumerObservation::Guest {
        parent_start_index: None,
        invocation: None,
    };
    let validated = producer.prepare_consumer_observation(None, reobservation);
    tokio::pin!(validated);
    assert!(futures::poll!(&mut validated).is_pending());

    release_put.send(()).unwrap();
    let added = batch.await.unwrap().unwrap();
    competing_commit.await.unwrap();
    let competing_index = competing_append.await.unwrap();
    assert!(matches!(
        external.await.unwrap(),
        RawOplogPayload::External { .. }
    ));
    // The re-observation still reads its original, which is the agent's `Create` entry here.
    assert!(matches!(
        validated.await,
        Err(StreamStoreError::CorruptHistory(_))
    ));
    drop(prepared);

    assert_eq!(generated.load(Ordering::SeqCst), 3);
    assert_eq!(added.len(), 3);
    assert_eq!(added[0].0, OplogIndex::INITIAL);
    assert_eq!(added[1].0, added[0].0.next());
    assert_eq!(added[2].0, added[1].0.next());
    assert_eq!(competing_index, added[2].0.next());
    assert!(matches!(
        &added[2].1,
        OplogEntry::StreamSession {
            record: OplogPayload::External {
                cached: Some(_),
                ..
            },
            ..
        }
    ));
    let committed = service
        .read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            OplogIndex::INITIAL,
            4,
            None,
        )
        .await
        .unwrap();
    assert_eq!(committed.len(), 4);
    assert!(matches!(
        committed[&competing_index],
        OplogEntry::Suspend { .. }
    ));
}

#[test]
async fn durable_stream_producer_recovers_from_sqlite_storage_restart(_tracing: &Tracing) {
    use crate::durable_host::durable_stream::{
        CommittedProducerStreamEventPayload, DurableStreamStore, ProducerRegistrationRequest,
    };
    use golem_common::base_model::durable_stream::{
        StreamInvocationId, StreamItemsPayload, StreamRegistrationCoordinate,
        StreamRegistrationInvocation, StreamRootKind, StreamSourceKind, StreamTerminal,
        StreamTerminalAuthor,
    };
    use golem_common::model::component::ComponentRevision;
    use golem_schema::schema::SchemaFingerprintV1;

    let tempdir = tempfile::TempDir::new().expect("Cannot create temp dir");
    let config = golem_common::config::DbSqliteConfig {
        database: tempdir
            .path()
            .join("durable-stream.db")
            .to_string_lossy()
            .into_owned(),
        max_connections: 4,
        foreign_keys: false,
    };
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 24);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let producer_fingerprint = AgentFingerprint(Uuid::new_v4());
    let invocation_id = StreamInvocationId {
        callee_environment_id: environment_id,
        callee: agent_id,
        callee_fingerprint: producer_fingerprint,
        idempotency_key: test_invocation_id("durable-stream-invocation".to_string()),
    };
    let registration = ProducerRegistrationRequest {
        coordinate: StreamRegistrationCoordinate::Root {
            invocation_id: invocation_id.clone(),
            root_kind: StreamRootKind::MethodResult,
            recursive_value_path: Vec::new(),
        },
        source_invocation: StreamRegistrationInvocation::Local(invocation_id.idempotency_key),
        component_revision: ComponentRevision::INITIAL,
        element_schema_fingerprint: SchemaFingerprintV1([7; 32]),
        source_kind: StreamSourceKind::InvocationOutput,
        session_mapping: None,
        entity_parent_start_index: None,
    };

    let indexed_storage: Arc<dyn IndexedStorage + Send + Sync> = Arc::new(
        SqliteIndexedStorage::configured(&config, 3, 3)
            .await
            .unwrap(),
    );
    let service = PrimaryOplogService::new(
        indexed_storage,
        blob_storage.clone(),
        100,
        100,
        128,
        32,
        RetryConfig::default(),
    )
    .await;
    let oplog = service
        .open(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let producer =
        DurableStreamStore::load(oplog, environment_id, agent_id, producer_fingerprint, None)
            .await
            .unwrap();
    let handle = producer
        .register(None, registration.clone())
        .await
        .unwrap()
        .value;
    producer
        .write_items(
            None,
            handle.stream_id,
            0,
            StreamItemsPayload::Values(vec![vec![42]]),
        )
        .await
        .unwrap();
    producer
        .end(
            None,
            handle.stream_id,
            1,
            StreamTerminalAuthor::Guest,
            StreamTerminal::Finished,
        )
        .await
        .unwrap();
    drop(producer);
    drop(service);

    let indexed_storage: Arc<dyn IndexedStorage + Send + Sync> = Arc::new(
        SqliteIndexedStorage::configured(&config, 3, 3)
            .await
            .unwrap(),
    );
    let restarted_service = PrimaryOplogService::new(
        indexed_storage,
        blob_storage,
        100,
        100,
        128,
        32,
        RetryConfig::default(),
    )
    .await;
    let restarted_oplog = restarted_service
        .open(
            &mut restarted_service
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let restarted = DurableStreamStore::load(
        restarted_oplog.clone(),
        environment_id,
        agent_id,
        producer_fingerprint,
        None,
    )
    .await
    .unwrap();
    assert!(
        restarted
            .register(None, registration)
            .await
            .unwrap()
            .replayed
    );
    assert!(
        restarted
            .write_items(
                None,
                handle.stream_id,
                0,
                StreamItemsPayload::Values(vec![vec![42]]),
            )
            .await
            .unwrap()
            .replayed
    );
    assert!(
        restarted
            .end(
                None,
                handle.stream_id,
                1,
                StreamTerminalAuthor::Guest,
                StreamTerminal::Finished
            )
            .await
            .unwrap()
            .replayed
    );
    assert_eq!(
        restarted_oplog.current_oplog_index().await,
        OplogIndex::from_u64(3)
    );

    let mut reader = restarted.catch_up(handle, None).await.unwrap();
    assert_eq!(
        reader.next().await.unwrap().unwrap().payload,
        CommittedProducerStreamEventPayload::Value(vec![42])
    );
    assert_eq!(
        reader.next().await.unwrap().unwrap().payload,
        CommittedProducerStreamEventPayload::Terminal(StreamTerminal::Finished)
    );
    assert!(reader.next().await.unwrap().is_none());
}

#[test]
async fn open_add_and_read_back_many(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let oplog_service = PrimaryOplogService::new(
        indexed_storage.clone(),
        blob_storage,
        100,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 25);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let entry1 = OplogEntry::grow_memory(12).rounded();
    let entry2 = OplogEntry::suspend().rounded();
    let entry3 = OplogEntry::exited().rounded();
    let entry4 = OplogEntry::interrupted().rounded();
    let entry5 = OplogEntry::recovery_succeeded().rounded();

    oplog.add(entry1.clone()).await.unwrap();
    oplog.add(entry2.clone()).await.unwrap();
    oplog.add(entry3.clone()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    oplog.add(entry4.clone()).await.unwrap();
    oplog.add(entry5.clone()).await.unwrap(); // uncommitted entries

    let read_count = indexed_storage.read_count();
    let buffered_entries = oplog
        .read_exact(OplogIndex::from_u64(4), 2)
        .await
        .unwrap()
        .into_values()
        .collect::<Vec<_>>();

    assert_eq!(buffered_entries, vec![entry4.clone(), entry5.clone()]);
    assert_eq!(indexed_storage.read_count(), read_count);

    assert_eq!(
        oplog.read(OplogIndex::from_u64(4)).await.unwrap(),
        entry4.clone()
    );
    assert_eq!(
        oplog.read(OplogIndex::from_u64(5)).await.unwrap(),
        entry5.clone()
    );
    assert_eq!(indexed_storage.read_count(), read_count);

    let entries = oplog
        .read_exact(OplogIndex::INITIAL, 5)
        .await
        .unwrap()
        .into_values()
        .collect::<Vec<_>>();

    assert_eq!(
        entries,
        vec![entry1, entry2, entry3, entry4, entry5.clone()]
    );
    assert_eq!(indexed_storage.read_count(), read_count + 1);

    let entry = oplog
        .read_exact(OplogIndex::from_u64(5), 1)
        .await
        .unwrap()
        .into_values()
        .collect::<Vec<_>>();

    assert_eq!(entry, vec![entry5]);
    assert_eq!(indexed_storage.read_count(), read_count + 1);

    let read_count = indexed_storage.read_count();
    assert!(
        oplog
            .read_exact(OplogIndex::from_u64(5), 0)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(indexed_storage.read_count(), read_count);
}

#[test]
async fn open_add_and_read_back_ephemeral(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = Arc::new(
        CompressedOplogArchiveService::new(indexed_storage.clone(), 1, RetryConfig::default()),
    );
    let tertiary_layer: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        indexed_storage.clone(),
        2,
        RetryConfig::default(),
    ));
    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer.clone(), tertiary_layer.clone()],
        10,
        10,
    ));

    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 26);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            None,
        )
        .await
        .unwrap();

    let entry1 = OplogEntry::grow_memory(12).rounded();
    let entry2 = OplogEntry::suspend().rounded();
    let entry3 = OplogEntry::exited().rounded();

    let last_oplog_idx = oplog.current_oplog_index().await;
    oplog.add(entry1.clone()).await.unwrap();
    oplog.add(entry2.clone()).await.unwrap();
    oplog.add(entry3.clone()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    let r1 = oplog.read(last_oplog_idx.next()).await.unwrap();
    let r2 = oplog.read(last_oplog_idx.next().next()).await.unwrap();
    let r3 = oplog
        .read(last_oplog_idx.next().next().next())
        .await
        .unwrap();

    assert_eq!(r1, entry1);
    assert_eq!(r2, entry2);
    assert_eq!(r3, entry3);

    let entries = oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            last_oplog_idx.next(),
            3,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        entries.into_values().collect::<Vec<_>>(),
        vec![entry1, entry2, entry3]
    );
    assert_unreadable(oplog_service.read_exact(
        &owned_agent_id,
        AgentMode::Durable,
        last_oplog_idx.next(),
        4,
        None,
    ))
    .await;
}

#[test]
async fn open_add_and_read_back_many_ephemeral(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = Arc::new(
        CompressedOplogArchiveService::new(indexed_storage.clone(), 1, RetryConfig::default()),
    );
    let tertiary_layer: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        indexed_storage.clone(),
        2,
        RetryConfig::default(),
    ));
    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer.clone(), tertiary_layer.clone()],
        10,
        10,
    ));

    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 27);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            None,
        )
        .await
        .unwrap();

    let entry1 = OplogEntry::grow_memory(12).rounded();
    let entry2 = OplogEntry::suspend().rounded();
    let entry3 = OplogEntry::exited().rounded();
    let entry4 = OplogEntry::interrupted().rounded();

    oplog.add(entry1.clone()).await.unwrap();
    oplog.add(entry2.clone()).await.unwrap();
    oplog.add(entry3.clone()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    oplog.add(entry4.clone()).await.unwrap(); // uncommitted

    let entries = oplog
        .read_exact(OplogIndex::INITIAL, 4)
        .await
        .unwrap()
        .into_values()
        .collect::<Vec<_>>();

    assert_eq!(entries, vec![entry1, entry2, entry3, entry4]);
}

#[test]
async fn ephemeral_read_exact_committed_only(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = Arc::new(
        CompressedOplogArchiveService::new(indexed_storage.clone(), 1, RetryConfig::default()),
    );
    let tertiary_layer: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        indexed_storage.clone(),
        2,
        RetryConfig::default(),
    ));
    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer.clone(), tertiary_layer.clone()],
        10,
        10,
    ));

    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 28);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            None,
        )
        .await
        .unwrap();

    let entry1 = OplogEntry::suspend().rounded();
    let entry2 = OplogEntry::exited().rounded();
    let entry3 = OplogEntry::interrupted().rounded();

    oplog.add(entry1.clone()).await.unwrap();
    oplog.add(entry2.clone()).await.unwrap();
    oplog.add(entry3.clone()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    // All committed, no buffer entries
    let entries = oplog
        .read_exact(OplogIndex::INITIAL, 3)
        .await
        .unwrap()
        .into_values()
        .collect::<Vec<_>>();

    assert_eq!(entries, vec![entry1, entry2, entry3]);
}

#[test]
async fn ephemeral_read_exact_uncommitted_only(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = Arc::new(
        CompressedOplogArchiveService::new(indexed_storage.clone(), 1, RetryConfig::default()),
    );
    let tertiary_layer: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        indexed_storage.clone(),
        2,
        RetryConfig::default(),
    ));
    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer.clone(), tertiary_layer.clone()],
        1000, // high limit so nothing auto-commits
        1000,
    ));

    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 29);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            None,
        )
        .await
        .unwrap();

    let entry1 = OplogEntry::suspend().rounded();
    let entry2 = OplogEntry::exited().rounded();

    oplog.add(entry1.clone()).await.unwrap();
    oplog.add(entry2.clone()).await.unwrap();
    // No commit — entries only in the buffer

    let entries = oplog
        .read_exact(OplogIndex::INITIAL, 2)
        .await
        .unwrap()
        .into_values()
        .collect::<Vec<_>>();

    assert_eq!(entries, vec![entry1, entry2]);
}

#[test]
async fn ephemeral_read_exact_partial_range(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = Arc::new(
        CompressedOplogArchiveService::new(indexed_storage.clone(), 1, RetryConfig::default()),
    );
    let tertiary_layer: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        indexed_storage.clone(),
        2,
        RetryConfig::default(),
    ));
    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer.clone(), tertiary_layer.clone()],
        10,
        1000, // high ephemeral limit so nothing auto-commits from buffer
    ));

    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 30);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            None,
        )
        .await
        .unwrap();

    let timestamp = Timestamp::now_utc();
    let mut entries = Vec::new();
    for i in 0..10 {
        let entry = OplogEntry::Error {
            timestamp,
            entity_parent_start_index: None,
            kind: OplogErrorKind::Invocation,
            invocation_id: Some(test_invocation_id("invocation".to_string())),
            error: AgentError::Unknown(i.to_string()),
            retry_from: OplogIndex::NONE,
            retry_policy_state: None,
            retry_at: None,
            retrying_start_index: None,
        }
        .rounded();
        oplog.add(entry.clone()).await.unwrap();
        entries.push(entry);
    }
    oplog.commit(CommitLevel::Always).await.unwrap();

    // Add 2 more uncommitted
    let uncommitted1 = OplogEntry::interrupted().rounded();
    let uncommitted2 = OplogEntry::suspend().rounded();
    oplog.add(uncommitted1.clone()).await.unwrap();
    oplog.add(uncommitted2.clone()).await.unwrap();
    entries.push(uncommitted1);
    entries.push(uncommitted2);

    // Read a sub-range from the middle spanning committed and uncommitted
    let mid_entries = oplog
        .read_exact(OplogIndex::from_u64(8), 4)
        .await
        .unwrap()
        .into_values()
        .collect::<Vec<_>>();
    assert_eq!(mid_entries, entries[7..11].to_vec());

    // Read just the first 3
    let first3 = oplog
        .read_exact(OplogIndex::INITIAL, 3)
        .await
        .unwrap()
        .into_values()
        .collect::<Vec<_>>();
    assert_eq!(first3, entries[0..3].to_vec());

    // Read the last 2 (uncommitted only)
    let last2 = oplog
        .read_exact(OplogIndex::from_u64(11), 2)
        .await
        .unwrap()
        .into_values()
        .collect::<Vec<_>>();
    assert_eq!(last2, entries[10..12].to_vec());

    // Read all
    let all = oplog
        .read_exact(OplogIndex::INITIAL, 12)
        .await
        .unwrap()
        .into_values()
        .collect::<Vec<_>>();
    assert_eq!(all, entries);
}

#[test]
async fn ephemeral_read_exact_across_archive_layers(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = Arc::new(
        CompressedOplogArchiveService::new(indexed_storage.clone(), 1, RetryConfig::default()),
    );
    let tertiary_layer: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        indexed_storage.clone(),
        2,
        RetryConfig::default(),
    ));
    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer.clone(), tertiary_layer.clone()],
        10,
        10,
    ));

    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 31);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            None,
        )
        .await
        .unwrap();

    let timestamp = Timestamp::now_utc();
    let mut entries: Vec<OplogEntry> = (0..100)
        .map(|i| {
            OplogEntry::Error {
                timestamp,
                entity_parent_start_index: None,
                kind: OplogErrorKind::Invocation,
                invocation_id: Some(test_invocation_id("invocation".to_string())),
                error: AgentError::Unknown(i.to_string()),
                retry_from: OplogIndex::NONE,
                retry_policy_state: None,
                retry_at: None,
                retrying_start_index: None,
            }
            .rounded()
        })
        .collect();

    let initial_oplog_idx = oplog.current_oplog_index().await;

    for entry in &entries {
        oplog.add(entry.clone()).await.unwrap();
    }
    oplog.commit(CommitLevel::Always).await.unwrap();

    // Add 2 uncommitted entries
    let uncommitted1 = OplogEntry::interrupted().rounded();
    let uncommitted2 = OplogEntry::suspend().rounded();
    oplog.add(uncommitted1.clone()).await.unwrap();
    oplog.add(uncommitted2.clone()).await.unwrap();
    entries.push(uncommitted1);
    entries.push(uncommitted2);

    // Wait for background archiving to move entries between layers
    tokio::time::sleep(Duration::from_secs(2)).await;

    let secondary_length = secondary_layer
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await;
    let tertiary_length = tertiary_layer
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await;

    info!("secondary_length: {:?}", secondary_length);
    info!("tertiary_length: {:?}", tertiary_length);

    // Read first 10 — should come from lower layers
    let first10 = oplog
        .read_exact(initial_oplog_idx.next(), 10)
        .await
        .unwrap()
        .into_values()
        .collect::<Vec<_>>();
    assert_eq!(first10, entries[..10].to_vec());

    // Read last 10 — includes uncommitted entries from buffer
    let last10 = oplog
        .read_exact(oplog.current_oplog_index().await.subtract(10).next(), 10)
        .await
        .unwrap()
        .into_values()
        .collect::<Vec<_>>();
    let original_last10 = entries
        .iter()
        .rev()
        .take(10)
        .rev()
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(last10, original_last10);

    // Read all entries
    let all = oplog
        .read_exact(initial_oplog_idx.next(), entries.len() as u64)
        .await
        .unwrap()
        .into_values()
        .collect::<Vec<_>>();
    assert_eq!(all, entries);
}

#[test]
async fn ephemeral_read_exact_zero_returns_empty(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = Arc::new(
        CompressedOplogArchiveService::new(indexed_storage.clone(), 1, RetryConfig::default()),
    );
    let tertiary_layer: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        indexed_storage.clone(),
        2,
        RetryConfig::default(),
    ));
    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer.clone(), tertiary_layer.clone()],
        10,
        10,
    ));

    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 32);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            None,
        )
        .await
        .unwrap();

    oplog.add(OplogEntry::suspend().rounded()).await.unwrap();

    let entries = oplog.read_exact(OplogIndex::INITIAL, 0).await.unwrap();
    assert!(entries.is_empty());
}

#[test]
async fn entries_with_small_payload(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let oplog_service = PrimaryOplogService::new(
        indexed_storage,
        blob_storage,
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 33);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);

    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let last_oplog_idx = oplog.current_oplog_index().await;
    let (start_idx, end_idx) = oplog
        .add_completed_host_call(
            HostFunctionName::Custom("f1".to_string()),
            &HostRequest::Custom("request".to_string().into_typed_schema_value().unwrap()),
            &HostResponse::Custom("response".to_string().into_typed_schema_value().unwrap()),
            DurableFunctionType::ReadRemote,
            None,
            None,
        )
        .await
        .unwrap();
    let entry_start = oplog.read(start_idx).await.unwrap().rounded();
    let entry_end = oplog.read(end_idx).await.unwrap().rounded();
    let invocation_id = InvocationId(Uuid::new_v4());
    let entry2 = oplog
        .add_agent_invocation_started(
            AgentInvocation::AgentMethod {
                idempotency_key: invocation_id,
                method_name: "f2".to_string(),
                allow_streams: false,
                input: SchemaValue::Record {
                    fields: vec![SchemaValue::String("request".to_string())],
                }
                .try_into()
                .unwrap(),
                invocation_context: InvocationContextStack::fresh_rounded(),
                caller: Caller::anonymous(),
                scope_card: None,
            },
            InvocationContextStack::fresh_rounded(),
            invocation_wallet_pin(),
        )
        .await
        .unwrap()
        .rounded();
    let entry3 = oplog
        .add_agent_invocation_finished(
            invocation_id,
            &AgentInvocationResult::AgentMethod {
                output: SchemaValue::Record {
                    fields: vec![SchemaValue::String("response".to_string())],
                },
            },
            None,
            Some("f2".to_string()),
            42,
            ComponentRevision::INITIAL,
            false,
        )
        .await
        .unwrap();
    let entry3 = oplog.read(entry3).await.unwrap().rounded();

    let desc = oplog
        .create_snapshot_based_update_description(
            ComponentRevision::new(11).unwrap(),
            vec![1, 2, 3],
            "application/octet-stream".to_string(),
            None,
        )
        .await
        .unwrap();
    let entry4 = OplogEntry::PendingUpdate {
        timestamp: Timestamp::now_utc(),
        description: desc.clone(),
        update_attempt_index: None,
        requester: Box::new(golem_common::model::caller::Caller::anonymous()),
    }
    .rounded();
    oplog.add(entry4.clone()).await.unwrap();

    oplog.commit(CommitLevel::Always).await.unwrap();

    let r_start = oplog.read(last_oplog_idx.next()).await.unwrap().rounded();
    let r_end = oplog
        .read(last_oplog_idx.next().next())
        .await
        .unwrap()
        .rounded();
    let r2 = oplog
        .read(last_oplog_idx.next().next().next())
        .await
        .unwrap()
        .rounded();
    let r3 = oplog
        .read(last_oplog_idx.next().next().next().next())
        .await
        .unwrap()
        .rounded();
    let r4 = oplog
        .read(last_oplog_idx.next().next().next().next().next())
        .await
        .unwrap()
        .rounded();

    assert_eq!(r_start, entry_start);
    assert_eq!(r_end, entry_end);
    assert_eq!(r2, entry2);
    assert_eq!(r3, entry3);
    assert_eq!(r4, entry4);

    let entries = oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            last_oplog_idx.next(),
            5,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        entries
            .into_values()
            .map(|entry| entry.rounded())
            .collect::<Vec<_>>(),
        vec![
            entry_start.clone(),
            entry_end.clone(),
            entry2.clone(),
            entry3.clone(),
            entry4.clone(),
        ]
    );

    let p1 = match entry_end {
        OplogEntry::End {
            response: Some(payload),
            ..
        } => {
            let response = oplog_service
                .download_payload(&owned_agent_id, AgentMode::Durable, payload)
                .await
                .unwrap();
            match response {
                HostResponse::Custom(vnt) => String::from_value(vnt.value()).unwrap(),
                _ => panic!("unexpected response"),
            }
        }
        _ => panic!("unexpected entry"),
    };
    let p2 = match entry2 {
        OplogEntry::AgentInvocationStarted {
            operation, payload, ..
        } => {
            let payload = oplog_service
                .download_payload(&owned_agent_id, AgentMode::Durable, payload)
                .await
                .unwrap()
                .with_operation(*operation)
                .unwrap();
            match payload {
                AgentInvocationPayload::AgentMethod {
                    method_name,
                    input: golem_common::model::agent::AgentMethodInput::Native(input),
                    ..
                } if method_name == "f2" => match input
                    .decode(|_, _| Err("unexpected stream".into()))
                    .unwrap()
                {
                    SchemaValue::Record { fields } => match fields.into_iter().next() {
                        Some(SchemaValue::String(value)) => value,
                        _ => panic!("unexpected element"),
                    },
                    _ => panic!("unexpected data value"),
                },
                _ => panic!("unexpected payload"),
            }
        }
        _ => panic!("unexpected entry"),
    };
    let p3 = match entry3 {
        OplogEntry::AgentInvocationFinished {
            result: golem_common::model::oplog::FinishedResult::Payload(result),
            ..
        } => {
            let result: AgentInvocationResult = oplog_service
                .download_payload(&owned_agent_id, AgentMode::Durable, result)
                .await
                .unwrap();
            match result {
                AgentInvocationResult::AgentMethod { output } => match output {
                    SchemaValue::Record { fields } => match fields.into_iter().next() {
                        Some(SchemaValue::String(value)) => value,
                        _ => panic!("unexpected element"),
                    },
                    _ => panic!("unexpected data value"),
                },
                _ => panic!("unexpected result"),
            }
        }
        _ => panic!("unexpected entry"),
    };
    let (p4, p4_mime) = oplog
        .get_upload_description_payload(desc)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(p1, "response");
    assert_eq!(p2, "request");
    assert_eq!(p3, "response");
    assert_eq!(p4, vec![1, 2, 3]);
    assert_eq!(p4_mime, "application/octet-stream");
}

#[test]
async fn completed_host_call_response_upload_failure_writes_no_start(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(ReadCountingBlobStorage::failing_on_put(2));
    let oplog_service = PrimaryOplogService::new(
        indexed_storage,
        blob_storage,
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 34);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let before = oplog.current_oplog_index().await;

    let result = oplog
        .add_completed_host_call(
            HostFunctionName::Custom("completed-call".to_string()),
            &HostRequest::Custom(vec![1u8; 1024].into_typed_schema_value().unwrap()),
            &HostResponse::Custom(vec![2u8; 1024].into_typed_schema_value().unwrap()),
            DurableFunctionType::WriteRemote,
            Some(OplogIndex::INITIAL),
            None,
        )
        .await;

    assert!(result.is_err());
    assert_eq!(oplog.current_oplog_index().await, before);
    assert_unreadable(oplog_service.read_exact(
        &owned_agent_id,
        AgentMode::Durable,
        before.next(),
        10,
        None,
    ))
    .await;

    let parent = OplogIndex::INITIAL;
    let function_name = HostFunctionName::Custom("completed-call".to_string());
    let (start_index, end_index) = oplog
        .add_completed_host_call(
            function_name.clone(),
            &HostRequest::Custom(vec![1u8; 1024].into_typed_schema_value().unwrap()),
            &HostResponse::Custom(vec![2u8; 1024].into_typed_schema_value().unwrap()),
            DurableFunctionType::WriteRemote,
            Some(parent),
            None,
        )
        .await
        .unwrap();

    assert_eq!(start_index, before.next());
    assert_eq!(end_index, start_index.next());
    assert!(matches!(
        oplog.read(start_index).await.unwrap(),
        OplogEntry::Start {
            parent_start_index: Some(entry_parent),
            function_name: entry_function_name,
            ..
        } if entry_parent == parent && entry_function_name == function_name
    ));
    assert!(matches!(
        oplog.read(end_index).await.unwrap(),
        OplogEntry::End {
            start_index: entry_start_index,
            ..
        } if entry_start_index == start_index
    ));
}

#[test]
async fn invocation_start_records_executing_context_for_processor_and_method(_tracing: &Tracing) {
    use crate::model::InvocationContext;
    use golem_common::model::invocation_context::AttributeValue;

    let oplog_service = PrimaryOplogService::new(
        Arc::new(InMemoryIndexedStorage::new()),
        Arc::new(InMemoryBlobStorage::new()),
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 35);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let metadata = make_agent_metadata(agent_id, account_id, environment_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            metadata.clone(),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let invocations = [
        AgentInvocation::ProcessOplogEntries {
            idempotency_key: InvocationId(Uuid::new_v4()),
            account_id,
            config: Vec::new(),
            metadata: metadata.into(),
            first_entry_index: OplogIndex::INITIAL,
            entries: Vec::new(),
            caller: golem_common::model::caller::Caller::anonymous(),
        },
        AgentInvocation::AgentMethod {
            idempotency_key: InvocationId(Uuid::new_v4()),
            method_name: "run".to_string(),
            allow_streams: false,
            input: SchemaValue::Tuple {
                elements: Vec::new(),
            }
            .try_into()
            .unwrap(),
            invocation_context: InvocationContextStack::fresh_rounded(),
            caller: Caller::anonymous(),
            scope_card: None,
        },
    ];
    for invocation in invocations {
        let mut executing_context = InvocationContextStack::fresh_rounded();
        executing_context.trace_states = vec!["vendor=recorded".to_string()];
        let invocation_span = executing_context.spans.first().start_span(None);
        invocation_span.set_attribute(
            "name".to_string(),
            AttributeValue::String("invoke-exported-function".to_string()),
        );
        executing_context.push(invocation_span.clone());
        let idempotency_key = *invocation.idempotency_key().unwrap();
        let start_index = oplog
            .add_agent_invocation_started_with_index(
                invocation,
                executing_context.clone(),
                invocation_wallet_pin(),
            )
            .await
            .unwrap();
        oplog.commit(CommitLevel::Always).await.unwrap();

        let OplogEntry::AgentInvocationStarted {
            invocation_id: recorded_key,
            trace_id,
            trace_states,
            invocation_context,
            ..
        } = oplog.read(start_index).await.unwrap()
        else {
            panic!("expected AgentInvocationStarted");
        };
        assert_eq!(recorded_key, idempotency_key);
        assert_eq!(trace_id, executing_context.trace_id);
        assert_eq!(trace_states, executing_context.trace_states);
        let restored =
            InvocationContextStack::from_oplog_data(trace_id, trace_states, invocation_context);
        let (restored, current_span_id) = InvocationContext::from_stack(restored).unwrap();
        assert_eq!(&current_span_id, invocation_span.span_id());
        assert_eq!(
            restored
                .get(invocation_span.span_id())
                .unwrap()
                .parent()
                .unwrap()
                .span_id(),
            executing_context.spans.last().span_id(),
        );
        assert_eq!(
            restored
                .get_attribute(invocation_span.span_id(), "name", false)
                .unwrap(),
            Some(AttributeValue::String(
                "invoke-exported-function".to_string()
            )),
        );
    }
}

#[test]
async fn owned_invocation_payload_upload_failure_writes_no_entry(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(ReadCountingBlobStorage::failing_on_put(1));
    let oplog_service = PrimaryOplogService::new(
        indexed_storage,
        blob_storage,
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 36);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let before = oplog.current_oplog_index().await;

    let result = oplog
        .add_agent_invocation_started_with_index(
            AgentInvocation::AgentMethod {
                idempotency_key: InvocationId(Uuid::new_v4()),
                method_name: "large-input".to_string(),
                allow_streams: false,
                input: SchemaValue::Binary(BinaryValuePayload {
                    bytes: vec![1_u8; 1024],
                    mime_type: None,
                })
                .try_into()
                .unwrap(),
                invocation_context: InvocationContextStack::fresh_rounded(),
                caller: Caller::anonymous(),
                scope_card: None,
            },
            InvocationContextStack::fresh_rounded(),
            invocation_wallet_pin(),
        )
        .await;

    assert!(result.is_err());
    assert_eq!(oplog.current_oplog_index().await, before);
}

/// Builds a new service, including new archive handles, over the same backing stores.
async fn cold_ambiguity_service(
    indexed: Arc<ReadCountingIndexedStorage>,
    blobs: Arc<dyn BlobStorage + Send + Sync>,
    archive: Option<Arc<dyn OplogArchiveService>>,
) -> MultiLayerOplogService {
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed.clone(),
            blobs,
            100,
            1,
            16,
            32,
            append_reconciliation_retry_config(),
        )
        .await,
    );
    let archive = archive.unwrap_or_else(|| {
        Arc::new(CompressedOplogArchiveService::new(
            indexed,
            1,
            immediate_archive_retry_config(1),
        ))
    });
    MultiLayerOplogService::new(primary, nev![archive], 10_000, 10_000)
}

#[test]
#[test_r::timeout("30s")]
async fn external_payload_indeterminate_append_survives_cold_takeover(_tracing: &Tracing) {
    for failure in [
        InjectedAppendFailure::IndeterminateBeforeWrite,
        InjectedAppendFailure::CommitThenIndeterminate,
    ] {
        let indexed = Arc::new(ReadCountingIndexedStorage::new());
        let blobs = Arc::new(ReadCountingBlobStorage::new());
        let service = cold_ambiguity_service(indexed.clone(), blobs.clone(), None).await;
        let (_, owned, metadata) = archive_open_agent("cold-payload-takeover");
        let initial = OplogEntry::recovery_succeeded().rounded();
        let old = service
            .create_fresh(
                &mut service.lock_lifecycle(&owned.agent_id).await,
                &mut OpenContext::default(),
                &owned,
                AgentMode::Durable,
                initial.clone(),
                metadata.clone(),
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                Some(ShardEpoch(5)),
            )
            .await
            .unwrap();
        let value = AgentInvocationPayload::AgentMethod {
            method_name: "cold-payload".to_string(),
            allow_streams: false,
            input: SchemaValue::List {
                elements: (0..513).map(|i| SchemaValue::U8((i % 251) as u8)).collect(),
            }
            .try_into()
            .unwrap(),
            caller: Caller::anonymous(),
            scope_card: None,
        };
        let (operation, payload) = old.upload_request(value.clone()).await.unwrap();
        assert!(matches!(payload, OplogPayload::External { .. }));
        let context = InvocationContextStack::fresh_rounded();
        let spans = context.to_oplog_data();
        let pending = OplogEntry::pending_agent_invocation(
            None,
            test_invocation_id("cold-payload".to_string()),
            Box::new(operation),
            payload,
            context.trace_id,
            context.trace_states,
            spans,
        )
        .rounded();
        let second = old.add(pending.clone()).await.unwrap();
        let marker = OplogEntry::grow_memory(37).rounded();
        let third = old.add(marker.clone()).await.unwrap();
        indexed.reset_append_observations();
        indexed.inject_append_many_failure(failure);
        // Even a committed append is retried when the first reconciliation read misses it.
        indexed.hidden_reads.store(1, Ordering::Relaxed);
        old.commit(CommitLevel::Always).await.unwrap();
        assert_eq!(indexed.append_many_attempts(), 2);
        assert!(old.commit(CommitLevel::Always).await.unwrap().is_empty());

        let cold_service = cold_ambiguity_service(indexed.clone(), blobs.clone(), None).await;
        let cold = cold_service
            .open(
                &mut cold_service.lock_lifecycle(&owned.agent_id).await,
                &mut OpenContext::default(),
                &owned,
                AgentMode::Durable,
                None,
                metadata,
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                Some(ShardEpoch(6)),
            )
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&old, &cold));
        assert_eq!(cold.current_oplog_index().await, third);
        let expected = BTreeMap::from([
            (OplogIndex::INITIAL, initial),
            (second, pending),
            (third, marker),
        ]);
        assert_eq!(
            cold.read_exact(OplogIndex::INITIAL, 3).await.unwrap(),
            expected
        );
        assert_eq!(cold.length().await.unwrap(), 3);
        let OplogEntry::PendingAgentInvocation {
            operation, payload, ..
        } = cold.read(second).await.unwrap()
        else {
            panic!("cold owner lost the payload entry");
        };
        assert_eq!(
            cold.download_request(*operation, payload).await.unwrap(),
            value
        );
        assert_eq!(blobs.puts.load(Ordering::Relaxed), 1);
        old.add(OplogEntry::exited().rounded()).await.unwrap();
        assert!(matches!(
            old.commit(CommitLevel::Always).await,
            Err(OplogError::Fenced(_))
        ));
        let next = OplogEntry::grow_memory(91).rounded();
        assert_eq!(cold.add(next.clone()).await.unwrap(), third.next());
        cold.commit(CommitLevel::Always).await.unwrap();
        assert_eq!(cold.read(third.next()).await.unwrap(), next);
        assert_eq!(cold.length().await.unwrap(), 4);
    }
}

#[test]
#[test_r::timeout("30s")]
async fn late_archive_publication_survives_cold_reopen_and_retry(_tracing: &Tracing) {
    let indexed = Arc::new(ReadCountingIndexedStorage::new());
    let blobs: Arc<dyn BlobStorage + Send + Sync> = Arc::new(ReadCountingBlobStorage::new());
    let archive_service = blob_archive(indexed.clone(), blobs.clone(), 1);
    let (_, owned, metadata) = archive_open_agent("cold-late-publication");
    let fingerprint = metadata.fingerprint;
    let archive = archive_service
        .open_fresh(
            &owned,
            AgentMode::Durable,
            Some(ShardEpoch(5)),
            metadata.fingerprint,
        )
        .await
        .unwrap();
    let expected = transfer_test_entries();
    let entries = expected.clone().into_iter().collect::<Vec<_>>();
    indexed.inject_append_failure(InjectedAppendFailure::HeldThenIndeterminate);
    assert!(archive.append(&entries).await.is_err());
    assert_eq!(indexed.held_appends.lock().unwrap().len(), 1);
    assert_eq!(blob_objects(&blobs, &owned, 1).await, 1);

    // The request really lands after its caller observed failure, not merely after a stale read.
    indexed.land_held_appends().await.unwrap();
    let cold_archive_service = Arc::new(blob_archive(indexed.clone(), blobs.clone(), 1));
    let cold_service =
        cold_ambiguity_service(indexed, blobs.clone(), Some(cold_archive_service.clone())).await;
    let cold = cold_service
        .open(
            &mut cold_service.lock_lifecycle(&owned.agent_id).await,
            &mut OpenContext::default(),
            &owned,
            AgentMode::Durable,
            None,
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(ShardEpoch(6)),
        )
        .await
        .unwrap();
    assert_eq!(cold.current_oplog_index().await, OplogIndex::from_u64(2));
    assert_eq!(
        cold.read_exact(OplogIndex::INITIAL, 2).await.unwrap(),
        expected
    );

    let retry = cold_archive_service
        .open(&owned, AgentMode::Durable, Some(ShardEpoch(6)), fingerprint)
        .await
        .unwrap();
    retry.append(&entries).await.unwrap();
    assert_eq!(retry.length().await.unwrap(), 1);
    assert_eq!(blob_objects(&blobs, &owned, 1).await, 1);
    assert_eq!(
        cold.read_exact(OplogIndex::INITIAL, 2).await.unwrap(),
        expected
    );
    assert_eq!(cold.length().await.unwrap(), 1);
    let next = OplogEntry::grow_memory(83).rounded();
    assert_eq!(
        cold.add(next.clone()).await.unwrap(),
        OplogIndex::from_u64(3)
    );
    cold.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(cold.read(OplogIndex::from_u64(3)).await.unwrap(), next);
}

#[test]
#[test_r::timeout("30s")]
async fn late_archive_publication_after_cold_takeover_is_fenced(_tracing: &Tracing) {
    let indexed = Arc::new(ReadCountingIndexedStorage::new());
    let blobs: Arc<dyn BlobStorage + Send + Sync> = Arc::new(ReadCountingBlobStorage::new());
    let (_, owned, metadata) = archive_open_agent("cold-late-publication-after-takeover");
    let old = blob_archive(indexed.clone(), blobs.clone(), 1)
        .open_fresh(
            &owned,
            AgentMode::Durable,
            Some(ShardEpoch(5)),
            metadata.fingerprint,
        )
        .await
        .unwrap();
    let expected = transfer_test_entries();
    let entries = expected.clone().into_iter().collect::<Vec<_>>();
    indexed.inject_append_failure(InjectedAppendFailure::HeldThenIndeterminate);
    assert!(old.append(&entries).await.is_err());
    assert_eq!(indexed.held_appends.lock().unwrap().len(), 1);

    // This independent owner records its epoch before the old manifest request arrives.
    let cold_archive_service = Arc::new(blob_archive(indexed.clone(), blobs.clone(), 1));
    let new_owner = cold_archive_service
        .open(
            &owned,
            AgentMode::Durable,
            Some(ShardEpoch(6)),
            metadata.fingerprint,
        )
        .await
        .unwrap();
    let landed = indexed.land_held_appends().await;
    assert!(
        matches!(landed, Err(IndexedStorageError::Fenced { .. })),
        "the epoch-5 manifest must not land after epoch-6 takeover: {landed:?}"
    );
    assert_eq!(new_owner.length().await.unwrap(), 0);
    assert!(
        new_owner
            .read_source(OplogIndex::INITIAL, 2)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        old.append(&entries).await,
        Err(OplogError::Fenced(_))
    ));

    new_owner.append(&entries).await.unwrap();
    new_owner.append(&entries).await.unwrap();
    assert_eq!(new_owner.length().await.unwrap(), 1);
    let cold_service = cold_ambiguity_service(indexed, blobs, Some(cold_archive_service)).await;
    let cold = cold_service
        .open(
            &mut cold_service.lock_lifecycle(&owned.agent_id).await,
            &mut OpenContext::default(),
            &owned,
            AgentMode::Durable,
            None,
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(ShardEpoch(6)),
        )
        .await
        .unwrap();
    assert_eq!(cold.current_oplog_index().await, OplogIndex::from_u64(2));
    assert_eq!(
        cold.read_exact(OplogIndex::INITIAL, 2).await.unwrap(),
        expected
    );
    assert_eq!(cold.length().await.unwrap(), 1);
}

#[test]
#[test_r::timeout("30s")]
async fn deferred_writer_failure_shutdown_preserves_cold_committed_prefix(_tracing: &Tracing) {
    let indexed = Arc::new(ReadCountingIndexedStorage::new());
    let blobs = Arc::new(InMemoryBlobStorage::new());
    let service = cold_ambiguity_service(indexed.clone(), blobs.clone(), None).await;
    let (_, owned, mut metadata) = archive_open_agent("cold-deferred-failure");
    metadata.agent_mode = AgentMode::Ephemeral;
    let initial = OplogEntry::recovery_succeeded().rounded();
    let baseline = service
        .create_fresh(
            &mut service.lock_lifecycle(&owned.agent_id).await,
            &mut OpenContext::default(),
            &owned,
            AgentMode::Ephemeral,
            initial.clone(),
            metadata.clone(),
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            Some(ShardEpoch(4)),
        )
        .await
        .unwrap();
    let committed = OplogEntry::grow_memory(29).rounded();
    let second = baseline.add(committed.clone()).await.unwrap();
    baseline.commit(CommitLevel::Always).await.unwrap();
    baseline
        .executor_shutdown_handle()
        .close_and_wait()
        .await
        .unwrap();

    let (paused_tx, paused_rx) = oneshot::channel();
    let release = Arc::new(Notify::new());
    let gated = Arc::new(BlockingArchiveService {
        inner: Arc::new(CompressedOplogArchiveService::new(
            indexed.clone(),
            1,
            immediate_archive_retry_config(1),
        )),
        pause_at: PausePoint::FirstAppend,
        paused: Arc::new(Mutex::new(Some(paused_tx))),
        release: release.clone(),
        append_finished: Arc::new(Notify::new()),
    });
    let writer_service = cold_ambiguity_service(indexed.clone(), blobs.clone(), Some(gated)).await;
    let writer = writer_service
        .open(
            &mut writer_service.lock_lifecycle(&owned.agent_id).await,
            &mut OpenContext::default(),
            &owned,
            AgentMode::Ephemeral,
            None,
            metadata.clone(),
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            Some(ShardEpoch(5)),
        )
        .await
        .unwrap();
    let failed = writer
        .add(OplogEntry::grow_memory(47).rounded())
        .await
        .unwrap();
    assert_eq!(failed, second.next());
    assert_eq!(writer.commit(CommitLevel::Deferred).await.unwrap().len(), 1);
    paused_rx.await.unwrap();
    writer
        .add(OplogEntry::grow_memory(71).rounded())
        .await
        .unwrap();
    assert_eq!(writer.commit(CommitLevel::Deferred).await.unwrap().len(), 1);
    writer
        .add(OplogEntry::grow_memory(97).rounded())
        .await
        .unwrap();
    indexed.inject_append_failure(InjectedAppendFailure::PermanentBeforeWrite);
    release.notify_one();
    assert!(matches!(
        writer.commit(CommitLevel::Always).await,
        Err(OplogError::ArchiveWrite(_))
    ));
    let shutdown = writer.executor_shutdown_handle();
    shutdown.fence();
    assert!(shutdown.close_and_wait().await.is_err());

    let cold_service = cold_ambiguity_service(indexed, blobs, None).await;
    let cold = cold_service
        .open(
            &mut cold_service.lock_lifecycle(&owned.agent_id).await,
            &mut OpenContext::default(),
            &owned,
            AgentMode::Ephemeral,
            None,
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            Some(ShardEpoch(6)),
        )
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(&writer, &cold));
    assert_eq!(cold.current_oplog_index().await, second);
    assert_eq!(cold.length().await.unwrap(), 2);
    assert_eq!(
        cold.read_exact(OplogIndex::INITIAL, 2).await.unwrap(),
        BTreeMap::from([(OplogIndex::INITIAL, initial), (second, committed),])
    );
    assert!(
        cold_service
            .read_source(&owned, AgentMode::Ephemeral, failed, 3, None)
            .await
            .unwrap()
            .is_empty()
    );
    // Deferred acknowledges handoff, not persistence. The before-write failure leaves the failed
    // and queued batches absent; a later observation must not skip that gap or replace the prefix.
    let next = OplogEntry::grow_memory(113).rounded();
    assert_eq!(cold.add(next.clone()).await.unwrap(), failed);
    cold.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(cold.read(failed).await.unwrap(), next);
    assert_eq!(cold.length().await.unwrap(), 3);
}

#[test]
async fn pending_and_started_share_payload_across_cold_reads(_tracing: &Tracing) {
    for inline_limit in [1, 1_000_000] {
        let blob_storage = Arc::new(ReadCountingBlobStorage::new());
        let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
        let service = PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            100,
            1,
            inline_limit,
            32,
            RetryConfig::default(),
        )
        .await;
        let account_id = AccountId::new();
        let environment_id = EnvironmentId::new();
        let agent_id = crate::test_agent_id(&format!("shared-{inline_limit}"));
        let owned = OwnedAgentId::new(environment_id, &agent_id);
        let metadata = make_agent_metadata(agent_id, account_id, environment_id);
        let oplog = service
            .open(
                &mut service.lock_lifecycle(&owned.agent_id).await,
                &mut OpenContext::default(),
                &owned,
                AgentMode::Durable,
                None,
                metadata,
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                None,
            )
            .await
            .unwrap();
        let key = test_invocation_id("shared-payload".to_string());
        let input = SchemaValue::Record {
            fields: vec![SchemaValue::List {
                elements: (0..10_000)
                    .map(|i| SchemaValue::U8((i % 251) as u8))
                    .collect(),
            }],
        };
        let payload_value = AgentInvocationPayload::AgentMethod {
            method_name: "large-input".to_string(),
            allow_streams: false,
            input: input.try_into().unwrap(),
            caller: Caller::anonymous(),
            scope_card: None,
        };
        let (operation, payload) = oplog.upload_request(payload_value.clone()).await.unwrap();
        let uploads = blob_storage.puts.load(Ordering::Relaxed);
        assert_eq!(uploads, usize::from(inline_limit == 1));
        let pending_context = InvocationContextStack::fresh_rounded();
        let pending_spans = pending_context.to_oplog_data();
        let pending = oplog
            .add(OplogEntry::pending_agent_invocation(
                None,
                key,
                Box::new(operation.clone()),
                payload,
                pending_context.trace_id,
                pending_context.trace_states,
                pending_spans,
            ))
            .await
            .unwrap();
        oplog.commit(CommitLevel::Always).await.unwrap();

        // Read persisted entries, not the resident oplog buffer or typed payload cache.
        let OplogEntry::PendingAgentInvocation {
            operation: pending_operation,
            payload,
            ..
        } = service
            .read_exact(&owned, AgentMode::Durable, pending, 1, None)
            .await
            .unwrap()
            .remove(&pending)
            .unwrap()
        else {
            panic!("missing committed Pending")
        };
        assert_eq!(*pending_operation, operation);
        assert_eq!(
            oplog
                .download_request(operation.clone(), payload.clone())
                .await
                .unwrap(),
            payload_value
        );
        let executing_context = InvocationContextStack::fresh_rounded();
        let pin = invocation_wallet_pin();
        let started = oplog
            .add_agent_invocation_started_from_pending(
                key,
                operation.clone(),
                payload.clone(),
                executing_context.clone(),
                pin.clone(),
            )
            .await
            .unwrap();
        indexed_storage
            .inject_append_many_failures([InjectedAppendFailure::CommitThenIndeterminate]);
        oplog.commit(CommitLevel::Always).await.unwrap();
        assert_eq!(blob_storage.puts.load(Ordering::Relaxed), uploads);

        let OplogEntry::AgentInvocationStarted {
            invocation_id: idempotency_key,
            operation: recorded_operation,
            payload: recorded,
            trace_id,
            wallet_pin,
            ..
        } = service
            .read_exact(&owned, AgentMode::Durable, started, 1, None)
            .await
            .unwrap()
            .remove(&started)
            .unwrap()
        else {
            panic!("missing committed Started")
        };
        assert_eq!(recorded, payload);
        assert_eq!(*recorded_operation, operation);
        assert_eq!(idempotency_key, key);
        assert_eq!(trace_id, executing_context.trace_id);
        assert_eq!(*wallet_pin, pin);
        assert_eq!(
            oplog
                .download_request(operation.clone(), recorded.clone())
                .await
                .unwrap(),
            payload_value
        );
        oplog
            .add_agent_invocation_started_from_pending(
                key,
                operation.clone(),
                recorded.clone(),
                executing_context,
                invocation_wallet_pin(),
            )
            .await
            .unwrap();
        indexed_storage.inject_append_many_failures([InjectedAppendFailure::Fenced]);
        assert!(matches!(
            oplog.commit(CommitLevel::Always).await,
            Err(OplogError::Fenced(_))
        ));
        assert_eq!(
            service
                .get_last_index(&owned, AgentMode::Durable, None)
                .await
                .unwrap(),
            started
        );
        assert_eq!(blob_storage.puts.load(Ordering::Relaxed), uploads);
        assert_eq!(
            oplog.download_request(operation, recorded).await.unwrap(),
            payload_value
        );
    }
}

#[test]
async fn entries_with_large_payload(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let oplog_service = PrimaryOplogService::new(
        indexed_storage,
        blob_storage,
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 37);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let large_payload1 = vec![0u8; 1024 * 1024];
    let large_payload2 = vec![1u8; 1024 * 1024];
    let large_payload3 = vec![2u8; 1024 * 1024];
    let large_payload4 = vec![3u8; 1024 * 1024];

    let last_oplog_idx = oplog.current_oplog_index().await;
    let (start_idx, end_idx) = oplog
        .add_completed_host_call(
            HostFunctionName::Custom("f1".to_string()),
            &HostRequest::Custom("request".to_string().into_typed_schema_value().unwrap()),
            &HostResponse::Custom(large_payload1.clone().into_typed_schema_value().unwrap()),
            DurableFunctionType::ReadRemote,
            None,
            None,
        )
        .await
        .unwrap();
    let entry_start = oplog.read(start_idx).await.unwrap().rounded();
    let entry_end = oplog.read(end_idx).await.unwrap().rounded();
    let invocation_id = InvocationId(Uuid::new_v4());
    let entry2 = oplog
        .add_agent_invocation_started(
            AgentInvocation::AgentMethod {
                idempotency_key: invocation_id,
                method_name: "f2".to_string(),
                allow_streams: false,
                input: SchemaValue::Record {
                    fields: vec![SchemaValue::Binary(BinaryValuePayload {
                        bytes: large_payload2.clone(),
                        mime_type: None,
                    })],
                }
                .try_into()
                .unwrap(),
                invocation_context: InvocationContextStack::fresh_rounded(),
                caller: Caller::anonymous(),
                scope_card: None,
            },
            InvocationContextStack::fresh_rounded(),
            invocation_wallet_pin(),
        )
        .await
        .unwrap()
        .rounded();
    let entry3 = oplog
        .add_agent_invocation_finished(
            invocation_id,
            &AgentInvocationResult::AgentMethod {
                output: SchemaValue::Record {
                    fields: vec![SchemaValue::Binary(BinaryValuePayload {
                        bytes: large_payload3.clone(),
                        mime_type: None,
                    })],
                },
            },
            None,
            Some("f2".to_string()),
            42,
            ComponentRevision::INITIAL,
            false,
        )
        .await
        .unwrap();
    let entry3 = oplog.read(entry3).await.unwrap().rounded();

    let desc = oplog
        .create_snapshot_based_update_description(
            ComponentRevision::new(11).unwrap(),
            large_payload4.clone(),
            "application/octet-stream".to_string(),
            None,
        )
        .await
        .unwrap();
    let entry4 = OplogEntry::PendingUpdate {
        timestamp: Timestamp::now_utc(),
        description: desc.clone(),
        update_attempt_index: None,
        requester: Box::new(golem_common::model::caller::Caller::anonymous()),
    }
    .rounded();
    oplog.add(entry4.clone()).await.unwrap();

    oplog.commit(CommitLevel::Always).await.unwrap();

    let r_start = oplog.read(last_oplog_idx.next()).await.unwrap().rounded();
    let r_end = oplog
        .read(last_oplog_idx.next().next())
        .await
        .unwrap()
        .rounded();
    let r2 = oplog
        .read(last_oplog_idx.next().next().next())
        .await
        .unwrap()
        .rounded();
    let r3 = oplog
        .read(last_oplog_idx.next().next().next().next())
        .await
        .unwrap()
        .rounded();
    let r4 = oplog
        .read(last_oplog_idx.next().next().next().next().next())
        .await
        .unwrap()
        .rounded();

    assert_eq!(r_start, entry_start);
    assert_eq!(r_end, entry_end);
    assert_eq!(r2, entry2);
    assert_eq!(r3, entry3);
    assert_eq!(r4, entry4);

    let entries = oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            last_oplog_idx.next(),
            5,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        entries
            .into_values()
            .map(|entry| entry.rounded())
            .collect::<Vec<_>>(),
        vec![
            entry_start.clone(),
            entry_end.clone(),
            entry2.clone(),
            entry3.clone(),
            entry4.clone(),
        ]
    );

    let p1 = match entry_end {
        OplogEntry::End {
            response: Some(payload),
            ..
        } => {
            let response = oplog_service
                .download_payload(&owned_agent_id, AgentMode::Durable, payload)
                .await
                .unwrap();
            match response {
                HostResponse::Custom(vnt) => Vec::<u8>::from_value(vnt.value()).unwrap(),
                _ => panic!("unexpected response"),
            }
        }
        _ => panic!("unexpected entry"),
    };
    let p2 = match entry2 {
        OplogEntry::AgentInvocationStarted {
            operation, payload, ..
        } => {
            let payload = oplog_service
                .download_payload(&owned_agent_id, AgentMode::Durable, payload)
                .await
                .unwrap()
                .with_operation(*operation)
                .unwrap();
            match payload {
                AgentInvocationPayload::AgentMethod {
                    method_name,
                    input: golem_common::model::agent::AgentMethodInput::Native(input),
                    ..
                } if method_name == "f2" => match input
                    .decode(|_, _| Err("unexpected stream".into()))
                    .unwrap()
                {
                    SchemaValue::Record { fields } => match fields.into_iter().next() {
                        Some(SchemaValue::Binary(BinaryValuePayload { bytes, .. })) => bytes,
                        _ => panic!("unexpected element"),
                    },
                    _ => panic!("unexpected data value"),
                },
                _ => panic!("unexpected payload"),
            }
        }
        _ => panic!("unexpected entry"),
    };
    let p3 = match entry3 {
        OplogEntry::AgentInvocationFinished {
            result: golem_common::model::oplog::FinishedResult::Payload(result),
            ..
        } => {
            let result: AgentInvocationResult = oplog_service
                .download_payload(&owned_agent_id, AgentMode::Durable, result)
                .await
                .unwrap();
            match result {
                AgentInvocationResult::AgentMethod { output } => match output {
                    SchemaValue::Record { fields } => match fields.into_iter().next() {
                        Some(SchemaValue::Binary(BinaryValuePayload { bytes, .. })) => bytes,
                        _ => panic!("unexpected element"),
                    },
                    _ => panic!("unexpected data value"),
                },
                _ => panic!("unexpected result"),
            }
        }
        _ => panic!("unexpected entry"),
    };
    let (p4, p4_mime) = oplog
        .get_upload_description_payload(desc)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(p1, large_payload1);
    assert_eq!(p2, large_payload2);
    assert_eq!(p3, large_payload3);
    assert_eq!(p4, large_payload4);
    assert_eq!(p4_mime, "application/octet-stream");
}

#[test]
async fn multilayer_transfers_entries_after_limit_reached_1(_tracing: &Tracing) {
    multilayer_transfers_entries_after_limit_reached(315, 5, 1, 3, false).await;
}

#[test]
async fn multilayer_transfers_entries_after_limit_reached_2(_tracing: &Tracing) {
    multilayer_transfers_entries_after_limit_reached(12, 2, 1, 0, false).await;
}

#[test]
async fn multilayer_transfers_entries_after_limit_reached_3(_tracing: &Tracing) {
    multilayer_transfers_entries_after_limit_reached(10000, 0, 0, 100, false).await;
}

#[test]
async fn blob_multilayer_transfers_entries_after_limit_reached_1(_tracing: &Tracing) {
    multilayer_transfers_entries_after_limit_reached(315, 5, 1, 3, true).await;
}

#[test]
async fn blob_multilayer_transfers_entries_after_limit_reached_2(_tracing: &Tracing) {
    multilayer_transfers_entries_after_limit_reached(12, 2, 1, 0, true).await;
}

#[test]
async fn blob_multilayer_transfers_entries_after_limit_reached_3(_tracing: &Tracing) {
    multilayer_transfers_entries_after_limit_reached(10000, 0, 0, 100, true).await;
}

async fn multilayer_transfers_entries_after_limit_reached(
    n: u64,
    expected_1: u64,
    expected_2: u64,
    expected_3: u64,
    use_blob: bool,
) {
    let indexed_storage: Arc<dyn IndexedStorage + Send + Sync> =
        Arc::new(InMemoryIndexedStorage::new());

    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = if use_blob {
        Arc::new(BlobOplogArchiveService::new(
            blob_storage.clone(),
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        ))
    } else {
        Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        ))
    };
    let tertiary_layer: Arc<dyn OplogArchiveService> = if use_blob {
        Arc::new(BlobOplogArchiveService::new(
            blob_storage.clone(),
            indexed_storage.clone(),
            2,
            RetryConfig::default(),
        ))
    } else {
        Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            2,
            RetryConfig::default(),
        ))
    };
    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer.clone(), tertiary_layer.clone()],
        10,
        10,
    ));

    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 38);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);

    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let mut entries = Vec::new();

    for i in 0..n {
        // One simple Start entry per iteration; the test only cares about
        // per-entry layer transfer behaviour, not the Start/End pairing.
        let request = oplog
            .upload_payload(&HostRequest::Custom(i.into_typed_schema_value().unwrap()))
            .await
            .unwrap();
        let entry = OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: None,
            function_name: HostFunctionName::Custom("test-function".to_string()),
            invocation_id: None,
            observational_owner: None,
            request: Some(request),
            durable_function_type: DurableFunctionType::ReadLocal,
            span_started: None,
            denial: None,
        }
        .rounded();
        oplog.add(entry.clone()).await.unwrap();
        oplog.commit(CommitLevel::Always).await.unwrap();
        entries.push(entry);
    }

    let start = Instant::now();
    loop {
        let primary_length = primary_oplog_service
            .open(
                &mut primary_oplog_service
                    .lock_lifecycle(&owned_agent_id.agent_id)
                    .await,
                &mut OpenContext::default(),
                &owned_agent_id,
                AgentMode::Durable,
                None,
                make_agent_metadata(agent_id, account_id, environment_id),
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                None,
            )
            .await
            .unwrap()
            .length()
            .await
            .unwrap();

        let secondary_length = secondary_layer
            .open(
                &owned_agent_id,
                AgentMode::Durable,
                None,
                archive_fingerprint(),
            )
            .await
            .unwrap()
            .length()
            .await;
        if primary_length == expected_1 && secondary_length == Ok(expected_2) {
            break;
        }
        let elapsed = start.elapsed();
        if elapsed.as_secs() > 120 {
            panic!("Timeout");
        } else {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    debug!("Fetching information to evaluate the test");

    let primary_length = primary_oplog_service
        .open(
            &mut primary_oplog_service
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap()
        .length()
        .await
        .unwrap();
    let secondary_length = secondary_layer
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await;
    let tertiary_length = tertiary_layer
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await;

    let all_entries = oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            OplogIndex::INITIAL,
            n,
            None,
        )
        .await
        .unwrap();

    assert_eq!(all_entries.len(), entries.len());
    assert_eq!(primary_length, expected_1);
    assert_eq!(secondary_length, Ok(expected_2));
    assert_eq!(tertiary_length, Ok(expected_3));
    assert_eq!(
        all_entries.keys().cloned().collect::<Vec<_>>(),
        (1..=n).map(OplogIndex::from_u64).collect::<Vec<_>>()
    );
    check!(all_entries.values().cloned().collect::<Vec<_>>() == entries);
}

#[test]
async fn read_from_archive(_tracing: &Tracing) {
    read_from_archive_impl(false).await;
}

#[test]
async fn blob_read_from_archive(_tracing: &Tracing) {
    read_from_archive_impl(true).await;
}

async fn read_from_archive_impl(use_blob: bool) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = if use_blob {
        Arc::new(BlobOplogArchiveService::new(
            blob_storage.clone(),
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        ))
    } else {
        Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        ))
    };
    let tertiary_layer: Arc<dyn OplogArchiveService> = if use_blob {
        Arc::new(BlobOplogArchiveService::new(
            blob_storage.clone(),
            indexed_storage.clone(),
            2,
            RetryConfig::default(),
        ))
    } else {
        Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            2,
            RetryConfig::default(),
        ))
    };
    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer.clone(), tertiary_layer.clone()],
        10,
        10,
    ));
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 39);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);

    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let timestamp = Timestamp::now_utc();
    let mut entries: Vec<OplogEntry> = (0..100)
        .map(|i| {
            OplogEntry::Error {
                timestamp,
                entity_parent_start_index: None,
                kind: OplogErrorKind::Invocation,
                invocation_id: Some(test_invocation_id("invocation".to_string())),
                error: AgentError::Unknown(i.to_string()),
                retry_from: OplogIndex::NONE,
                retry_policy_state: None,
                retry_at: None,
                retrying_start_index: None,
            }
            .rounded()
        })
        .collect();

    let initial_oplog_idx = oplog.current_oplog_index().await;

    for entry in &entries {
        oplog.add(entry.clone()).await.unwrap();
    }
    oplog.commit(CommitLevel::Always).await.unwrap();
    let uncommitted1 = OplogEntry::interrupted().rounded();
    let uncommitted2 = OplogEntry::suspend().rounded();
    oplog.add(uncommitted1.clone()).await.unwrap();
    oplog.add(uncommitted2.clone()).await.unwrap();

    entries.push(uncommitted1);
    entries.push(uncommitted2);

    tokio::time::sleep(Duration::from_secs(2)).await;

    let primary_length = primary_oplog_service
        .open(
            &mut primary_oplog_service
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap()
        .length()
        .await
        .unwrap();
    let secondary_length = secondary_layer
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await;
    let tertiary_length = tertiary_layer
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await;

    info!("primary_length: {}", primary_length);
    info!("secondary_length: {:?}", secondary_length);
    info!("tertiary_length: {:?}", tertiary_length);

    let first10 = oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            initial_oplog_idx.next(),
            10,
            None,
        )
        .await
        .unwrap();
    let original_first10 = entries.iter().take(10).cloned().collect::<Vec<_>>();

    assert_eq!(first10.into_values().collect::<Vec<_>>(), original_first10);

    let last10 = oplog
        .read_exact(oplog.current_oplog_index().await.subtract(10).next(), 10)
        .await
        .unwrap()
        .into_values()
        .collect::<Vec<_>>();

    let original_last10 = entries.into_iter().rev().take(10).rev().collect::<Vec<_>>();
    assert_eq!(last10, original_last10);
}

#[test]
async fn read_initial_from_archive(_tracing: &Tracing) {
    crate::services::oplog::tests::read_initial_from_archive_impl(false).await;
}

#[test]
async fn blob_read_initial_from_archive(_tracing: &Tracing) {
    crate::services::oplog::tests::read_initial_from_archive_impl(true).await;
}

#[test]
async fn ephemeral_read_initial_from_archive(_tracing: &Tracing) {
    crate::services::oplog::tests::ephemeral_read_initial_from_archive_impl(false).await;
}

#[test]
async fn blob_ephemeral_read_initial_from_archive(_tracing: &Tracing) {
    crate::services::oplog::tests::ephemeral_read_initial_from_archive_impl(true).await;
}

async fn read_initial_from_archive_impl(use_blob: bool) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_inner: Arc<dyn OplogArchiveService> = if use_blob {
        Arc::new(BlobOplogArchiveService::new(
            blob_storage.clone(),
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        ))
    } else {
        Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        ))
    };
    let tertiary_inner: Arc<dyn OplogArchiveService> = if use_blob {
        Arc::new(BlobOplogArchiveService::new(
            blob_storage.clone(),
            indexed_storage.clone(),
            2,
            RetryConfig::default(),
        ))
    } else {
        Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            2,
            RetryConfig::default(),
        ))
    };
    let secondary_calls = Arc::new(ArchiveCallCounts::default());
    let tertiary_calls = Arc::new(ArchiveCallCounts::default());
    let secondary_layer: Arc<dyn OplogArchiveService> = Arc::new(RecordingArchiveService {
        inner: secondary_inner,
        calls: secondary_calls.clone(),
    });
    let tertiary_layer: Arc<dyn OplogArchiveService> = Arc::new(RecordingArchiveService {
        inner: tertiary_inner,
        calls: tertiary_calls.clone(),
    });
    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer.clone(), tertiary_layer.clone()],
        10,
        10,
    ));
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 40);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);

    let timestamp = Timestamp::now_utc();
    let create_component_id = ComponentId(Uuid::new_v4());
    let create_entry = OplogEntry::Create {
        timestamp,
        parameters: Box::new(golem_common::model::oplog::CreateParameters {
            standalone_tool: None,
            owner_kind: OwnerKind::ComponentAgent,
            agent_id: AgentId::from_parts(7, 41),
            component_id: create_component_id,
            agent_type_name: None,
            canonical_key: None,
            agent_mode: AgentMode::Durable,
            component_revision: ComponentRevision::new(1).unwrap(),
            env: vec![],
            local_agent_config: Vec::new(),
            environment_id,
            created_by: account_id,
            parent: None,
            component_size: 0,
            initial_total_linear_memory_size: 0,
            initial_active_plugins: HashSet::new(),
            constructor_parameters: None,
            instance_id: Uuid::new_v4(),
            create_request: golem_common::model::oplog::CreateRequest::new(
                golem_common::model::oplog::CreateRequestKind::GetOrCreate,
                None,
                golem_common::model::caller::Caller::anonymous(),
                &golem_common::model::invocation_context::InvocationContextStack::fresh_rounded(),
            ),
            never_live: false,
        }),
    }
    .rounded();

    let oplog = oplog_service
        .create(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            create_entry.clone(),
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    // The create entry is in the primary oplog now
    let read1 = oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            OplogIndex::INITIAL,
            1,
            None,
        )
        .await
        .unwrap()
        .into_iter()
        .next();
    let last_index_1 = oplog_service
        .get_last_index(&owned_agent_id, AgentMode::Durable, None)
        .await
        .unwrap();
    assert_eq!(secondary_calls.read.load(Ordering::Relaxed), 0);
    assert_eq!(tertiary_calls.read.load(Ordering::Relaxed), 0);

    // Archiving it to the secondary
    let more = MultiLayerOplog::try_archive_blocking(&oplog).await;

    // Reading it again, now it needs to be fetched from the secondary layer
    let read2 = oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            OplogIndex::INITIAL,
            1,
            None,
        )
        .await
        .unwrap()
        .into_iter()
        .next();
    let last_index_2 = oplog_service
        .get_last_index(&owned_agent_id, AgentMode::Durable, None)
        .await
        .unwrap();
    assert_eq!(secondary_calls.read.load(Ordering::Relaxed), 1);
    assert_eq!(tertiary_calls.read.load(Ordering::Relaxed), 0);

    // Archiving it to the tertiary
    MultiLayerOplog::try_archive_blocking(&oplog).await.unwrap();

    // Reading it again, now it needs to be fetched from the tertiary layer
    let read3 = oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            OplogIndex::INITIAL,
            1,
            None,
        )
        .await
        .unwrap()
        .into_iter()
        .next();
    let last_index_3 = oplog_service
        .get_last_index(&owned_agent_id, AgentMode::Durable, None)
        .await
        .unwrap();
    assert_eq!(secondary_calls.read.load(Ordering::Relaxed), 2);
    assert_eq!(tertiary_calls.read.load(Ordering::Relaxed), 1);

    assert_eq!(more, Ok(Some(true)));
    assert_eq!(read1, Some((OplogIndex::INITIAL, create_entry.clone())));
    assert_eq!(read2, Some((OplogIndex::INITIAL, create_entry.clone())));
    assert_eq!(read3, Some((OplogIndex::INITIAL, create_entry)));

    assert_eq!(last_index_1, OplogIndex::INITIAL);
    assert_eq!(last_index_2, OplogIndex::INITIAL);
    assert_eq!(last_index_3, OplogIndex::INITIAL);

    // With every movable layer empty there is no transfer to wait for
    let nothing_left = tokio::time::timeout(
        Duration::from_secs(10),
        MultiLayerOplog::try_archive_blocking(&oplog),
    )
    .await;
    assert_eq!(nothing_left, Ok(Ok(Some(false))));
}

async fn ephemeral_read_initial_from_archive_impl(use_blob: bool) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = if use_blob {
        Arc::new(BlobOplogArchiveService::new(
            blob_storage.clone(),
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        ))
    } else {
        Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        ))
    };
    let tertiary_layer: Arc<dyn OplogArchiveService> = if use_blob {
        Arc::new(BlobOplogArchiveService::new(
            blob_storage.clone(),
            indexed_storage.clone(),
            2,
            RetryConfig::default(),
        ))
    } else {
        Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            2,
            RetryConfig::default(),
        ))
    };
    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer.clone(), tertiary_layer.clone()],
        10,
        10,
    ));
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 42);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);

    let timestamp = Timestamp::now_utc();
    let create_component_id = ComponentId(Uuid::new_v4());
    let create_entry = OplogEntry::Create {
        timestamp,
        parameters: Box::new(golem_common::model::oplog::CreateParameters {
            standalone_tool: None,
            owner_kind: OwnerKind::ComponentAgent,
            agent_id: AgentId::from_parts(7, 41),
            component_id: create_component_id,
            agent_type_name: None,
            canonical_key: None,
            agent_mode: AgentMode::Ephemeral,
            component_revision: ComponentRevision::new(1).unwrap(),
            env: vec![],
            local_agent_config: Vec::new(),
            environment_id,
            created_by: account_id,
            parent: None,
            component_size: 0,
            initial_total_linear_memory_size: 0,
            initial_active_plugins: HashSet::new(),
            constructor_parameters: None,
            instance_id: Uuid::new_v4(),
            create_request: golem_common::model::oplog::CreateRequest::new(
                golem_common::model::oplog::CreateRequestKind::GetOrCreate,
                None,
                golem_common::model::caller::Caller::anonymous(),
                &golem_common::model::invocation_context::InvocationContextStack::fresh_rounded(),
            ),
            never_live: false,
        }),
    }
    .rounded();

    let oplog = oplog_service
        .create(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Ephemeral,
            create_entry.clone(),
            AgentMetadata {
                agent_mode: AgentMode::Ephemeral,
                ..make_agent_metadata(agent_id, account_id, environment_id)
            },
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            None,
        )
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    let read_before_archive = oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Ephemeral,
            OplogIndex::INITIAL,
            1,
            None,
        )
        .await
        .unwrap()
        .into_iter()
        .next();
    let more = EphemeralOplog::try_archive_blocking(&oplog).await;
    let read_after_archive = oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Ephemeral,
            OplogIndex::INITIAL,
            1,
            None,
        )
        .await
        .unwrap()
        .into_iter()
        .next();

    assert_eq!(more, Ok(Some(false)));
    assert_eq!(
        read_before_archive,
        Some((OplogIndex::INITIAL, create_entry.clone()))
    );
    assert_eq!(
        read_after_archive,
        Some((OplogIndex::INITIAL, create_entry))
    );

    // With every movable layer empty there is no transfer to wait for
    let nothing_left = tokio::time::timeout(
        Duration::from_secs(10),
        EphemeralOplog::try_archive_blocking(&oplog),
    )
    .await;
    assert_eq!(nothing_left, Ok(Ok(Some(false))));
}

#[test]
async fn write_after_archive(_tracing: &Tracing) {
    write_after_archive_impl(false, Reopen::No).await;
}

#[test]
async fn blob_write_after_archive(_tracing: &Tracing) {
    write_after_archive_impl(true, Reopen::No).await;
}

#[test]
async fn write_after_archive_reopen(_tracing: &Tracing) {
    write_after_archive_impl(false, Reopen::Yes).await;
}

#[test]
async fn blob_write_after_archive_reopen(_tracing: &Tracing) {
    write_after_archive_impl(true, Reopen::Yes).await;
}

#[test]
async fn write_after_archive_reopen_full(_tracing: &Tracing) {
    write_after_archive_impl(false, Reopen::Full).await;
}

#[test]
async fn blob_write_after_archive_reopen_full(_tracing: &Tracing) {
    write_after_archive_impl(true, Reopen::Full).await;
}

fn transfer_test_entries() -> BTreeMap<OplogIndex, OplogEntry> {
    [
        (
            OplogIndex::INITIAL,
            OplogEntry::recovery_succeeded().rounded(),
        ),
        (OplogIndex::from_u64(2), OplogEntry::suspend().rounded()),
    ]
    .into_iter()
    .collect()
}

#[test]
async fn archive_transfer_verifies_destination_before_deleting_source(_tracing: &Tracing) {
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let expected = transfer_test_entries();
    let source = Arc::new(TransferTestArchive::new(
        "source",
        expected.clone(),
        events.clone(),
    ));
    let target = Arc::new(TransferTestArchive::new(
        "target",
        BTreeMap::new(),
        events.clone(),
    ));

    transfer_between_lower_layers(
        0,
        OplogIndex::from_u64(2),
        nev![
            source.clone() as Arc<dyn OplogArchive + Send + Sync>,
            target.clone() as Arc<dyn OplogArchive + Send + Sync>
        ],
    )
    .await
    .unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "source.read".to_string(),
            "target.append".to_string(),
            "target.verify".to_string(),
            "source.drop".to_string(),
        ]
    );
    assert_eq!(*target.entries.lock().unwrap(), expected);
    assert!(source.entries.lock().unwrap().is_empty());
}

#[test]
async fn archive_transfer_verification_failure_preserves_source(_tracing: &Tracing) {
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let expected = transfer_test_entries();
    let source = Arc::new(TransferTestArchive::new(
        "source",
        expected.clone(),
        events.clone(),
    ));
    let mut target = TransferTestArchive::new("target", BTreeMap::new(), events.clone());
    target.fail_verification = true;
    let target = Arc::new(target);

    assert!(
        transfer_between_lower_layers(
            0,
            OplogIndex::from_u64(2),
            nev![
                source.clone() as Arc<dyn OplogArchive + Send + Sync>,
                target as Arc<dyn OplogArchive + Send + Sync>
            ],
        )
        .await
        .is_err()
    );
    assert_eq!(*source.entries.lock().unwrap(), expected);
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "source.read".to_string(),
            "target.append".to_string(),
            "target.verify".to_string(),
        ]
    );
}

#[test]
async fn archive_transfer_append_failure_preserves_source(_tracing: &Tracing) {
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let expected = transfer_test_entries();
    let source = Arc::new(TransferTestArchive::new(
        "source",
        expected.clone(),
        events.clone(),
    ));
    let mut target = TransferTestArchive::new("target", BTreeMap::new(), events.clone());
    target.fail_append = true;
    let target = Arc::new(target);

    assert!(
        transfer_between_lower_layers(
            0,
            OplogIndex::from_u64(2),
            nev![
                source.clone() as Arc<dyn OplogArchive + Send + Sync>,
                target as Arc<dyn OplogArchive + Send + Sync>
            ],
        )
        .await
        .is_err()
    );
    assert_eq!(*source.entries.lock().unwrap(), expected);
    assert_eq!(
        *events.lock().unwrap(),
        vec!["source.read".to_string(), "target.append".to_string()]
    );
}

fn immediate_archive_retry_config(max_attempts: u32) -> RetryConfig {
    RetryConfig {
        max_attempts,
        min_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        multiplier: 1.0,
        max_jitter_factor: None,
    }
}

#[test]
async fn transient_compressed_archive_failure_retries_without_losing_source(_tracing: &Tracing) {
    let expected = transfer_test_entries();
    let source = Arc::new(TransferTestArchive::new(
        "source",
        expected.clone(),
        Arc::new(std::sync::Mutex::new(Vec::new())),
    ));
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    indexed_storage.inject_append_failure(InjectedAppendFailure::TransientBeforeWrite);
    let service = CompressedOplogArchiveService::new(
        indexed_storage.clone(),
        1,
        immediate_archive_retry_config(2),
    );
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 43));
    let target = service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();

    transfer_between_lower_layers(
        0,
        OplogIndex::from_u64(2),
        nev![
            source.clone() as Arc<dyn OplogArchive + Send + Sync>,
            target.clone()
        ],
    )
    .await
    .unwrap();

    assert_eq!(indexed_storage.append_attempts(), 2);
    assert!(source.entries.lock().unwrap().is_empty());
    assert_eq!(
        target.read_source(OplogIndex::INITIAL, 2).await.unwrap(),
        expected
    );
}

#[test]
async fn indeterminate_compressed_archive_write_reconciles_before_dropping_source(
    _tracing: &Tracing,
) {
    let expected = transfer_test_entries();
    let source = Arc::new(TransferTestArchive::new(
        "source",
        expected.clone(),
        Arc::new(std::sync::Mutex::new(Vec::new())),
    ));
    let storage = Arc::new(ReadCountingIndexedStorage::new());
    storage.inject_append_failure(InjectedAppendFailure::CommitThenIndeterminate);
    let service = CompressedOplogArchiveService::new(storage, 1, immediate_archive_retry_config(1));
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 44));
    let target = service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();

    transfer_between_lower_layers(
        0,
        OplogIndex::from_u64(2),
        nev![
            source.clone() as Arc<dyn OplogArchive + Send + Sync>,
            target.clone()
        ],
    )
    .await
    .unwrap();

    assert!(source.entries.lock().unwrap().is_empty());
    assert_eq!(
        target.read_source(OplogIndex::INITIAL, 2).await.unwrap(),
        expected
    );
}

#[test]
async fn partial_compressed_archive_write_can_be_retried_without_data_loss(_tracing: &Tracing) {
    let timestamp = Timestamp::now_utc();
    let expected = (1..=4097)
        .map(|index| {
            (
                OplogIndex::from_u64(index),
                OplogEntry::RecoverySucceeded { timestamp }.rounded(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let source = Arc::new(TransferTestArchive::new(
        "source",
        expected.clone(),
        Arc::new(std::sync::Mutex::new(Vec::new())),
    ));
    let storage = Arc::new(ReadCountingIndexedStorage::new());
    storage.inject_append_failure(InjectedAppendFailure::None);
    storage.inject_append_failure(InjectedAppendFailure::PermanentBeforeWrite);
    let service = CompressedOplogArchiveService::new(storage, 1, immediate_archive_retry_config(1));
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 45));
    let target = service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    let layers = nev![
        source.clone() as Arc<dyn OplogArchive + Send + Sync>,
        target.clone()
    ];
    let last = OplogIndex::from_u64(expected.len() as u64);

    assert!(
        transfer_between_lower_layers(0, last, layers.clone())
            .await
            .is_err()
    );
    assert_eq!(*source.entries.lock().unwrap(), expected);

    transfer_between_lower_layers(0, last, layers)
        .await
        .unwrap();
    assert!(source.entries.lock().unwrap().is_empty());
    assert_eq!(
        target
            .read_source(OplogIndex::INITIAL, expected.len() as u64)
            .await
            .unwrap(),
        expected
    );
}

#[test]
async fn permanent_archive_failure_isolated_from_other_agents(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    indexed_storage.inject_append_failure(InjectedAppendFailure::PermanentBeforeWrite);
    let service =
        CompressedOplogArchiveService::new(indexed_storage, 1, immediate_archive_retry_config(2));
    let environment_id = EnvironmentId::new();

    let failed_entries = transfer_test_entries();
    let failed_source = Arc::new(TransferTestArchive::new(
        "failed-source",
        failed_entries.clone(),
        Arc::new(std::sync::Mutex::new(Vec::new())),
    ));
    let failed_target = service
        .open_fresh(
            &OwnedAgentId::new(environment_id, &AgentId::from_parts(7, 1)),
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    let error = transfer_between_lower_layers(
        0,
        OplogIndex::from_u64(2),
        nev![
            failed_source.clone() as Arc<dyn OplogArchive + Send + Sync>,
            failed_target
        ],
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("injected permanent failure"));
    assert_eq!(*failed_source.entries.lock().unwrap(), failed_entries);

    let healthy_entries = transfer_test_entries();
    let healthy_source = Arc::new(TransferTestArchive::new(
        "healthy-source",
        healthy_entries.clone(),
        Arc::new(std::sync::Mutex::new(Vec::new())),
    ));
    let healthy_target = service
        .open_fresh(
            &OwnedAgentId::new(environment_id, &AgentId::from_parts(7, 2)),
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    transfer_between_lower_layers(
        0,
        OplogIndex::from_u64(2),
        nev![
            healthy_source.clone() as Arc<dyn OplogArchive + Send + Sync>,
            healthy_target.clone()
        ],
    )
    .await
    .unwrap();
    assert!(healthy_source.entries.lock().unwrap().is_empty());
    assert_eq!(
        healthy_target
            .read_source(OplogIndex::INITIAL, 2)
            .await
            .unwrap(),
        healthy_entries
    );
}

#[test]
async fn background_archive_failure_isolated_from_other_open_agent_oplogs(_tracing: &Tracing) {
    let primary = Arc::new(
        PrimaryOplogService::new(
            Arc::new(InMemoryIndexedStorage::new()),
            Arc::new(InMemoryBlobStorage::new()),
            100,
            100,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let archive_storage = Arc::new(ReadCountingIndexedStorage::new());
    let archive = Arc::new(CompressedOplogArchiveService::new(
        archive_storage.clone(),
        1,
        immediate_archive_retry_config(1),
    ));
    let service = MultiLayerOplogService::new(primary, nev![archive], 100, 100);
    let environment_id = EnvironmentId::new();
    let account_id = AccountId::new();

    async fn create_agent(
        service: &MultiLayerOplogService,
        environment_id: EnvironmentId,
        account_id: AccountId,
        name: &str,
    ) -> Arc<dyn Oplog> {
        let agent_id = crate::test_agent_id(name);
        let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
        service
            .create(
                &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
                &mut OpenContext::default(),
                &owned_agent_id,
                AgentMode::Durable,
                create_test_entry(
                    agent_id,
                    AgentMode::Durable,
                    ComponentRevision::new(1).unwrap(),
                    environment_id,
                    account_id,
                    Uuid::new_v4(),
                ),
                make_agent_metadata(agent_id, account_id, environment_id),
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                None,
            )
            .await
            .unwrap()
    }

    let failed = create_agent(
        &service,
        environment_id,
        account_id,
        "failed-background-archive",
    )
    .await;
    failed.commit(CommitLevel::Always).await.unwrap();
    archive_storage.inject_append_failure(InjectedAppendFailure::PermanentBeforeWrite);
    assert!(
        MultiLayerOplog::try_archive_blocking(&failed)
            .await
            .unwrap_err()
            .to_string()
            .contains("injected permanent failure")
    );
    let failed_index = failed.add(OplogEntry::recovery_succeeded()).await.unwrap();
    failed.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(failed_index, OplogIndex::from_u64(2));

    let healthy = create_agent(
        &service,
        environment_id,
        account_id,
        "healthy-background-archive",
    )
    .await;
    healthy.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(
        MultiLayerOplog::try_archive_blocking(&healthy).await,
        Ok(Some(false))
    );
    assert!(matches!(
        healthy.read(OplogIndex::INITIAL).await.unwrap(),
        OplogEntry::Create { .. }
    ));
}

#[test]
async fn primary_archive_drop_failure_does_not_stop_the_agent_oplog(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let oplog_service = PrimaryOplogService::new(
        indexed_storage.clone(),
        Arc::new(InMemoryBlobStorage::new()),
        1,
        1,
        100,
        32,
        immediate_archive_retry_config(1),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 46);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .create(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            create_test_entry(
                agent_id,
                AgentMode::Durable,
                ComponentRevision::new(1).unwrap(),
                environment_id,
                account_id,
                Uuid::new_v4(),
            ),
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    indexed_storage.fail_next_drop_prefix();

    assert!(oplog.try_drop_prefix(OplogIndex::INITIAL).await.is_err());

    let next = oplog.add(OplogEntry::recovery_succeeded()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(next, OplogIndex::from_u64(2));
}

#[test]
async fn primary_length_failure_during_open_does_not_fail_the_agent(_tracing: &Tracing) {
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let retry_config = immediate_archive_retry_config(1);
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            100,
            100,
            32,
            retry_config.clone(),
        )
        .await,
    );
    let lower = Arc::new(CompressedOplogArchiveService::new(
        indexed_storage.clone(),
        1,
        retry_config,
    ));
    let service = MultiLayerOplogService::new(primary, nev![lower], 10, 10);
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 47);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    indexed_storage.fail_next_length();

    let oplog = service
        .create(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            create_test_entry(
                agent_id,
                AgentMode::Durable,
                ComponentRevision::new(1).unwrap(),
                environment_id,
                account_id,
                Uuid::new_v4(),
            ),
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let next = oplog.add(OplogEntry::recovery_succeeded()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(next, OplogIndex::from_u64(2));
}

/// A blob archive level over `blob_storage`, its manifest kept in `manifests`.
fn blob_archive(
    manifests: Arc<dyn IndexedStorage + Send + Sync>,
    blob_storage: Arc<dyn BlobStorage + Send + Sync>,
    level: usize,
) -> BlobOplogArchiveService {
    BlobOplogArchiveService::new(
        blob_storage,
        manifests,
        level,
        immediate_archive_retry_config(1),
    )
}

fn archive_fingerprint() -> AgentFingerprint {
    AgentFingerprint(Uuid::from_u128(1))
}

#[test]
async fn blob_archive_write_failure_preserves_transfer_source(_tracing: &Tracing) {
    let expected = transfer_test_entries();
    let source = Arc::new(TransferTestArchive::new(
        "source",
        expected.clone(),
        Arc::new(std::sync::Mutex::new(Vec::new())),
    ));
    let service = blob_archive(
        Arc::new(InMemoryIndexedStorage::new()),
        Arc::new(ReadCountingBlobStorage::failing_on_put(1)),
        1,
    );
    let target = service
        .open_fresh(
            &OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 48)),
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();

    let error = transfer_between_lower_layers(
        0,
        OplogIndex::from_u64(2),
        nev![
            source.clone() as Arc<dyn OplogArchive + Send + Sync>,
            target
        ],
    )
    .await
    .unwrap_err();

    assert!(error.to_string().contains("injected blob write failure"));
    assert_eq!(*source.entries.lock().unwrap(), expected);
}

#[test]
async fn blob_archive_failed_prefix_drop_remains_retryable(_tracing: &Tracing) {
    let expected = transfer_test_entries();
    let manifests = Arc::new(ReadCountingIndexedStorage::new());
    let service = blob_archive(
        manifests.clone(),
        Arc::new(ReadCountingBlobStorage::new()),
        1,
    );
    let target = service
        .open_fresh(
            &OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 49)),
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    let entries = expected.clone().into_iter().collect::<Vec<_>>();
    target.append(&entries).await.unwrap();
    manifests.fail_next_drop_prefix();

    assert!(target.drop_prefix(OplogIndex::from_u64(2)).await.is_err());
    assert_eq!(
        target.read_source(OplogIndex::INITIAL, 2).await.unwrap(),
        expected,
        "a failed manifest trim must leave the chunks listed for retry"
    );
    assert_eq!(
        target.drop_prefix(OplogIndex::from_u64(2)).await.unwrap(),
        1,
        "retry must drop the retained chunks"
    );
}

#[test]
async fn blob_archive_object_delete_failure_does_not_fail_the_drop(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingBlobStorage::new());
    let service = blob_archive(Arc::new(InMemoryIndexedStorage::new()), storage.clone(), 1);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 50));
    let archive = service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    archive
        .append(&transfer_test_entries().into_iter().collect::<Vec<_>>())
        .await
        .unwrap();
    storage.fail_next_delete();

    assert_eq!(
        archive.drop_prefix(OplogIndex::from_u64(2)).await.unwrap(),
        1,
        "the manifest no longer lists the chunk, so its object is only garbage"
    );
    let reopened = service
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    assert_eq!(reopened.length().await.unwrap(), 0);
    assert!(
        reopened
            .read_source(OplogIndex::INITIAL, 2)
            .await
            .unwrap()
            .is_empty(),
        "an object the manifest does not list is never read"
    );
}

/// A blob container whose bytes do not decode is corrupt data, not a storage outage: the read
/// fails for good, so the agent is not retried forever over bytes that never change.
#[test]
async fn a_listed_blob_chunk_that_does_not_decode_is_corruption(_tracing: &Tracing) {
    let storage: Arc<dyn BlobStorage + Send + Sync> = Arc::new(ReadCountingBlobStorage::new());
    let service = blob_archive(Arc::new(InMemoryIndexedStorage::new()), storage.clone(), 1);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 51));
    service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .append(&transfer_test_entries().into_iter().collect::<Vec<_>>())
        .await
        .unwrap();

    let namespace = BlobStorageNamespace::CompressedOplog {
        environment_id: owned_agent_id.environment_id(),
        type_tag: owned_agent_id.agent_id.type_tag(),
        agent_mode: AgentMode::Durable,
        level: 1,
    };
    let objects = storage
        .list_dir(
            "blob_oplog",
            "test",
            namespace.clone(),
            &Path::new("chunks")
                .join(agent_path_segment(&owned_agent_id.agent_id))
                .join(archive_fingerprint().to_string()),
        )
        .await
        .unwrap();
    assert_eq!(objects.len(), 1);
    let bytes = storage
        .get_raw("blob_oplog", "test", namespace.clone(), &objects[0])
        .await
        .unwrap()
        .unwrap();
    for corrupt in [&bytes[..bytes.len() / 2], &[][..], &[255][..]] {
        storage
            .put_raw(
                "blob_oplog",
                "test",
                namespace.clone(),
                &objects[0],
                corrupt,
            )
            .await
            .unwrap();

        let error = service
            .open(
                &owned_agent_id,
                AgentMode::Durable,
                None,
                archive_fingerprint(),
            )
            .await
            .unwrap()
            .read_source(OplogIndex::INITIAL, 2)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, OplogReadError::Corruption { source, detail }
                if *source == OplogReadSource::Archive(1)
                    && detail.contains("failed to decode the compressed oplog chunk")),
            "{error:?}"
        );
        assert!(!error.is_transient());
    }
}

#[test]
async fn missing_listed_blob_chunk_is_reported_as_corruption(_tracing: &Tracing) {
    let storage: Arc<dyn BlobStorage + Send + Sync> = Arc::new(ReadCountingBlobStorage::new());
    let service = blob_archive(Arc::new(InMemoryIndexedStorage::new()), storage.clone(), 1);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 52));
    service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .append(&transfer_test_entries().into_iter().collect::<Vec<_>>())
        .await
        .unwrap();

    let namespace = BlobStorageNamespace::CompressedOplog {
        environment_id: owned_agent_id.environment_id(),
        type_tag: owned_agent_id.agent_id.type_tag(),
        agent_mode: AgentMode::Durable,
        level: 1,
    };
    let objects = storage
        .list_dir(
            "blob_oplog",
            "test",
            namespace.clone(),
            &Path::new("chunks")
                .join(agent_path_segment(&owned_agent_id.agent_id))
                .join(archive_fingerprint().to_string()),
        )
        .await
        .unwrap();
    assert_eq!(objects.len(), 1);
    storage
        .delete("blob_oplog", "test", namespace, &objects[0])
        .await
        .unwrap();

    assert!(
        service
            .open(
                &owned_agent_id,
                AgentMode::Durable,
                None,
                archive_fingerprint()
            )
            .await
            .unwrap()
            .read_source(OplogIndex::INITIAL, 2)
            .await
            .unwrap_err()
            .to_string()
            .contains("is missing"),
        "a listed chunk whose object is gone must be reported as corruption"
    );
}

#[test]
async fn blob_archive_retry_after_a_failed_source_trim_reuses_the_listed_chunk(_tracing: &Tracing) {
    let expected = [
        (
            OplogIndex::INITIAL,
            OplogEntry::recovery_succeeded().rounded(),
        ),
        (OplogIndex::from_u64(2), OplogEntry::suspend().rounded()),
        (
            OplogIndex::from_u64(3),
            OplogEntry::recovery_succeeded().rounded(),
        ),
        (OplogIndex::from_u64(4), OplogEntry::suspend().rounded()),
    ]
    .into_iter()
    .collect::<BTreeMap<_, _>>();
    let storage: Arc<dyn BlobStorage + Send + Sync> = Arc::new(ReadCountingBlobStorage::new());
    let source_manifests = Arc::new(ReadCountingIndexedStorage::new());
    let source_service = blob_archive(source_manifests.clone(), storage.clone(), 1);
    let target_service = blob_archive(Arc::new(InMemoryIndexedStorage::new()), storage.clone(), 2);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 53));
    let source = source_service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    let entries = expected.clone().into_iter().collect::<Vec<_>>();
    source.append(&entries[..2]).await.unwrap();
    source.append(&entries[2..]).await.unwrap();
    let target = target_service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    source_manifests.fail_next_drop_prefix();

    assert!(
        transfer_between_lower_layers(0, OplogIndex::from_u64(4), nev![source, target],)
            .await
            .is_err()
    );

    // The first attempt listed the chunk in the target before its source trim failed. The retry
    // uploads the chunk again, and the storage answers that its index is held. That answer is
    // final, so the retry discards its copy. It succeeds because the listed chunk holds the same
    // entries.
    let reopened_source = source_service
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    let reopened_target = target_service
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    transfer_between_lower_layers(
        0,
        OplogIndex::from_u64(4),
        nev![reopened_source.clone(), reopened_target.clone()],
    )
    .await
    .unwrap();

    assert_eq!(reopened_source.length().await.unwrap(), 0);
    assert_eq!(
        reopened_target
            .read_source(OplogIndex::INITIAL, 4)
            .await
            .unwrap(),
        expected
    );
    assert_eq!(reopened_target.length().await.unwrap(), 1);
    assert_eq!(
        blob_objects(&storage, &owned_agent_id, 2).await,
        1,
        "the retry's copy of an already listed chunk must be deleted"
    );
}

#[test]
async fn blob_archive_append_reconciles_with_a_chunk_already_listed(_tracing: &Tracing) {
    let entries = [
        (
            OplogIndex::INITIAL,
            OplogEntry::recovery_succeeded().rounded(),
        ),
        (OplogIndex::from_u64(2), OplogEntry::suspend().rounded()),
        (
            OplogIndex::from_u64(3),
            OplogEntry::recovery_succeeded().rounded(),
        ),
        (OplogIndex::from_u64(4), OplogEntry::suspend().rounded()),
    ];
    let storage: Arc<dyn BlobStorage + Send + Sync> = Arc::new(ReadCountingBlobStorage::new());
    let service = blob_archive(Arc::new(InMemoryIndexedStorage::new()), storage.clone(), 1);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 54));
    let archive = service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    archive.append(&entries).await.unwrap();

    // A retry carrying a suffix of what the listed chunk holds is already covered by it.
    archive.append(&entries[2..]).await.unwrap();
    assert_eq!(archive.length().await.unwrap(), 1);
    assert_eq!(blob_objects(&storage, &owned_agent_id, 1).await, 1);

    // A different entry under the same index is not: the append fails and lists nothing new.
    let conflicting = [(
        OplogIndex::from_u64(4),
        OplogEntry::recovery_succeeded().rounded(),
    )];
    assert!(archive.append(&conflicting).await.is_err());
    assert_eq!(blob_objects(&storage, &owned_agent_id, 1).await, 1);
    assert_eq!(
        service
            .open(
                &owned_agent_id,
                AgentMode::Durable,
                None,
                archive_fingerprint()
            )
            .await
            .unwrap()
            .read_source(OplogIndex::INITIAL, 4)
            .await
            .unwrap(),
        entries.into_iter().collect::<BTreeMap<_, _>>()
    );
}

#[test]
async fn blob_archive_keeps_the_object_of_a_listing_that_lands_late(_tracing: &Tracing) {
    let expected = transfer_test_entries();
    let entries = expected.clone().into_iter().collect::<Vec<_>>();
    let manifests = Arc::new(ReadCountingIndexedStorage::new());
    let storage: Arc<dyn BlobStorage + Send + Sync> = Arc::new(ReadCountingBlobStorage::new());
    let service = blob_archive(manifests.clone(), storage.clone(), 1);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 55));
    let archive = service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();

    // The manifest append reports a lost connection, and the check that follows runs before the
    // entry has landed. Whether the chunk is listed is unknown, so its object must stay.
    manifests.inject_append_failure(InjectedAppendFailure::CommitThenIndeterminate);
    manifests.miss_next_closest();
    assert!(archive.append(&entries).await.is_err());
    assert_eq!(
        blob_objects(&storage, &owned_agent_id, 1).await,
        1,
        "the object of a listing that may still land was deleted"
    );
    assert_eq!(
        service
            .open(
                &owned_agent_id,
                AgentMode::Durable,
                None,
                archive_fingerprint()
            )
            .await
            .unwrap()
            .read_source(OplogIndex::INITIAL, 2)
            .await
            .unwrap(),
        expected,
        "the chunk listed late must be readable"
    );

    // The transfer's retry finds the chunk listed and discards its own copy.
    archive.append(&entries).await.unwrap();
    assert_eq!(archive.length().await.unwrap(), 1);
    assert_eq!(blob_objects(&storage, &owned_agent_id, 1).await, 1);
}

#[test]
async fn blob_archive_retries_past_a_listing_that_never_landed(_tracing: &Tracing) {
    let expected = transfer_test_entries();
    let entries = expected.clone().into_iter().collect::<Vec<_>>();
    let manifests = Arc::new(ReadCountingIndexedStorage::new());
    let storage: Arc<dyn BlobStorage + Send + Sync> = Arc::new(ReadCountingBlobStorage::new());
    let service = blob_archive(manifests.clone(), storage.clone(), 1);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 56));
    let archive = service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();

    manifests.inject_append_failure(InjectedAppendFailure::IndeterminateBeforeWrite);
    assert!(archive.append(&entries).await.is_err());
    assert_eq!(archive.length().await.unwrap(), 0);

    // The retry lists a chunk of its own. The first attempt's object stays behind unlisted, and
    // is never read.
    archive.append(&entries).await.unwrap();
    assert_eq!(archive.length().await.unwrap(), 1);
    assert_eq!(blob_objects(&storage, &owned_agent_id, 1).await, 2);
    assert_eq!(
        service
            .open(
                &owned_agent_id,
                AgentMode::Durable,
                None,
                archive_fingerprint()
            )
            .await
            .unwrap()
            .read_source(OplogIndex::INITIAL, 2)
            .await
            .unwrap(),
        expected
    );
}

#[test]
async fn blob_archive_keeps_the_object_of_a_listing_refused_when_repeated(_tracing: &Tracing) {
    let expected = transfer_test_entries();
    let entries = expected.clone().into_iter().collect::<Vec<_>>();
    let manifests = Arc::new(ReadCountingIndexedStorage::new());
    let storage: Arc<dyn BlobStorage + Send + Sync> = Arc::new(ReadCountingBlobStorage::new());
    let service = blob_archive(manifests.clone(), storage.clone(), 1);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 57));
    let archive = service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            Some(ShardEpoch(5)),
            archive_fingerprint(),
        )
        .await
        .unwrap();

    // The manifest entry is stored and its reply lost. A newer owner records its epoch, and the
    // append runs again and is refused. The refusal is of the second run only: the chunk is
    // listed, so its object must stay.
    manifests.inject_append_failure(InjectedAppendFailure::RepeatedAfterTakeover);
    assert!(matches!(
        archive.append(&entries).await,
        Err(OplogError::Fenced(_))
    ));
    assert_eq!(
        blob_objects(&storage, &owned_agent_id, 1).await,
        1,
        "the object of a listed chunk was deleted"
    );
    assert_eq!(
        service
            .open(
                &owned_agent_id,
                AgentMode::Durable,
                Some(ShardEpoch(6)),
                archive_fingerprint()
            )
            .await
            .unwrap()
            .read_source(OplogIndex::INITIAL, 2)
            .await
            .unwrap(),
        expected,
        "the new owner must read the chunk the manifest lists"
    );
}

#[test]
async fn blob_archive_keeps_the_object_of_a_refused_listing_it_cannot_look_up(_tracing: &Tracing) {
    let entries = transfer_test_entries().into_iter().collect::<Vec<_>>();
    let manifests = Arc::new(ReadCountingIndexedStorage::new());
    let storage: Arc<dyn BlobStorage + Send + Sync> = Arc::new(ReadCountingBlobStorage::new());
    let service = blob_archive(manifests.clone(), storage.clone(), 1);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 58));
    let archive = service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            Some(ShardEpoch(5)),
            archive_fingerprint(),
        )
        .await
        .unwrap();

    // The manifest entry is refused, and the read that tells whether the manifest lists the
    // object fails. Without that answer the object must stay.
    manifests.inject_append_failure(InjectedAppendFailure::Fenced);
    manifests
        .read_failures
        .lock()
        .unwrap()
        .push_back(IndexedStorageError::Other(
            "injected manifest read failure".to_string(),
        ));
    assert!(matches!(
        archive.append(&entries).await,
        Err(OplogError::Fenced(_))
    ));
    assert_eq!(
        blob_objects(&storage, &owned_agent_id, 1).await,
        1,
        "an object that may be listed was deleted"
    );
}

#[test]
async fn blob_archive_keeps_its_object_when_another_is_listed_for_the_chunk(_tracing: &Tracing) {
    let expected = transfer_test_entries();
    let entries = expected.clone().into_iter().collect::<Vec<_>>();
    let manifests = Arc::new(ReadCountingIndexedStorage::new());
    let storage: Arc<dyn BlobStorage + Send + Sync> = Arc::new(ReadCountingBlobStorage::new());
    let service = blob_archive(manifests.clone(), storage.clone(), 1);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 59));
    let archive = service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            Some(ShardEpoch(5)),
            archive_fingerprint(),
        )
        .await
        .unwrap();
    archive.append(&entries).await.unwrap();

    // A second attempt's manifest append reports a lost connection while its request is still on
    // its way. The check that follows finds the first attempt's chunk listed, with the same
    // entries, so the attempt succeeds. Its own entry may still land, so its object must stay.
    manifests.inject_append_failure(InjectedAppendFailure::HeldThenIndeterminate);
    archive.append(&entries).await.unwrap();
    assert_eq!(
        blob_objects(&storage, &owned_agent_id, 1).await,
        2,
        "the object of a listing that may still land was deleted"
    );

    // A trim takes the listed chunk out of the manifest, which frees its index. The request
    // then arrives and lists the second attempt's chunk.
    assert_eq!(
        archive.drop_prefix(OplogIndex::from_u64(2)).await.unwrap(),
        1
    );
    manifests.land_held_appends().await.unwrap();
    assert_eq!(
        service
            .open(
                &owned_agent_id,
                AgentMode::Durable,
                Some(ShardEpoch(5)),
                archive_fingerprint()
            )
            .await
            .unwrap()
            .read_source(OplogIndex::INITIAL, 2)
            .await
            .unwrap(),
        expected,
        "the chunk listed after the trim must be readable"
    );
}

#[test]
async fn blob_archive_keeps_its_object_when_a_repeated_listing_meets_a_held_index(
    _tracing: &Tracing,
) {
    let entries = transfer_test_entries().into_iter().collect::<Vec<_>>();
    let manifests = Arc::new(ReadCountingIndexedStorage::new());
    let storage: Arc<dyn BlobStorage + Send + Sync> = Arc::new(ReadCountingBlobStorage::new());
    let service = BlobOplogArchiveService::new(
        storage.clone(),
        manifests.clone(),
        1,
        immediate_archive_retry_config(2),
    );
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 60));
    let archive = service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    archive.append(&entries).await.unwrap();

    // A second attempt's manifest append fails in a way that permits a repeat, and the repeat is
    // told that the index is held. That answer is final for the repeat only: what was sent first
    // may still store the entry, so the object must stay.
    manifests.inject_append_failure(InjectedAppendFailure::TransientBeforeWrite);
    archive.append(&entries).await.unwrap();
    assert_eq!(archive.length().await.unwrap(), 1);
    assert_eq!(
        blob_objects(&storage, &owned_agent_id, 1).await,
        2,
        "the object of a listing that may still land was deleted"
    );
}

#[test]
async fn blob_archive_indeterminate_object_delete_does_not_fail_the_transfer(_tracing: &Tracing) {
    let expected = transfer_test_entries();
    let storage = Arc::new(ReadCountingBlobStorage::new());
    let manifests = Arc::new(InMemoryIndexedStorage::new());
    let source_service = blob_archive(manifests.clone(), storage.clone(), 1);
    let target_service = blob_archive(manifests, storage.clone(), 2);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 61));
    let source = source_service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    let target = target_service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    source
        .append(&expected.clone().into_iter().collect::<Vec<_>>())
        .await
        .unwrap();
    storage.fail_delete_after_commit(0);

    transfer_between_lower_layers(
        0,
        OplogIndex::from_u64(2),
        nev![source.clone(), target.clone()],
    )
    .await
    .unwrap();

    assert_eq!(source.length().await.unwrap(), 0);
    assert_eq!(
        target.read_source(OplogIndex::INITIAL, 2).await.unwrap(),
        expected
    );
}

#[test]
async fn blob_archive_read_racing_a_drop_sees_the_layer_boundary(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingBlobStorage::new());
    let service = blob_archive(Arc::new(InMemoryIndexedStorage::new()), storage.clone(), 1);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 62));
    service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .append(&[(
            OplogIndex::INITIAL,
            OplogEntry::recovery_succeeded().rounded(),
        )])
        .await
        .unwrap();
    let archive = service
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    assert_eq!(archive.length().await.unwrap(), 1);

    // The reader has picked the chunk from the manifest and is about to fetch its object when the
    // chunk is dropped: the object is gone and so is its manifest entry, which is the layer's
    // boundary, not corruption.
    let (read_started, release_read) = storage.pause_next_read();
    let reader = {
        let archive = archive.clone();
        tokio::spawn(async move { archive.read_source(OplogIndex::INITIAL, 1).await })
    };
    read_started.await.unwrap();
    assert_eq!(archive.drop_prefix(OplogIndex::INITIAL).await.unwrap(), 1);
    release_read.send(()).unwrap();

    assert!(reader.await.unwrap().unwrap().is_empty());
}

#[test]
async fn blob_prefix_drop_does_not_delete_the_whole_directory(_tracing: &Tracing) {
    for agent_mode in [AgentMode::Durable, AgentMode::Ephemeral] {
        let storage = Arc::new(ReadCountingBlobStorage::new());
        let service = blob_archive(Arc::new(InMemoryIndexedStorage::new()), storage.clone(), 1);
        let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 63));
        let target = service
            .open_fresh(&owned_agent_id, agent_mode, None, archive_fingerprint())
            .await
            .unwrap();
        target
            .append(&transfer_test_entries().into_iter().collect::<Vec<_>>())
            .await
            .unwrap();
        storage.fail_next_delete_dir();

        assert_eq!(
            target.drop_prefix(OplogIndex::from_u64(2)).await.unwrap(),
            1
        );
        assert!(
            service
                .delete(&owned_agent_id, agent_mode, None)
                .await
                .is_err(),
            "the injected recursive delete failure must remain unused by prefix cleanup"
        );
    }
}

#[test]
async fn compressed_archive_cleanup_failure_does_not_fail_completed_drop(_tracing: &Tracing) {
    let entries = transfer_test_entries();
    let storage = Arc::new(ReadCountingIndexedStorage::new());
    let service =
        CompressedOplogArchiveService::new(storage.clone(), 1, immediate_archive_retry_config(1));
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 64));
    let target = service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    target
        .append(&entries.into_iter().collect::<Vec<_>>())
        .await
        .unwrap();
    storage.fail_next_delete();

    assert_eq!(
        target.drop_prefix(OplogIndex::from_u64(2)).await.unwrap(),
        1
    );
    let reopened = service
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    assert!(
        reopened
            .read_source(OplogIndex::INITIAL, 2)
            .await
            .unwrap()
            .is_empty(),
        "empty-key cleanup is best effort after source entries were successfully deleted"
    );
}

#[test]
async fn ephemeral_compressed_prefix_drop_does_not_delete_the_whole_key(_tracing: &Tracing) {
    let entries = transfer_test_entries();
    let storage = Arc::new(ReadCountingIndexedStorage::new());
    let service =
        CompressedOplogArchiveService::new(storage.clone(), 1, immediate_archive_retry_config(1));
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 65));
    let target = service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Ephemeral,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    target
        .append(&entries.into_iter().collect::<Vec<_>>())
        .await
        .unwrap();
    storage.fail_next_delete();

    target.drop_prefix(OplogIndex::from_u64(2)).await.unwrap();
    assert!(
        service
            .delete(&owned_agent_id, AgentMode::Ephemeral, None)
            .await
            .is_err(),
        "the injected whole-key delete failure must remain unused by prefix cleanup"
    );
}

#[test]
async fn emptied_compressed_archive_accepts_the_same_chunk_id_on_retry(_tracing: &Tracing) {
    let entries = transfer_test_entries().into_iter().collect::<Vec<_>>();
    let storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = CompressedOplogArchiveService::new(storage, 1, immediate_archive_retry_config(1));
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 66));
    let target = service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Ephemeral,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();

    target.append(&entries).await.unwrap();
    target.drop_prefix(OplogIndex::from_u64(2)).await.unwrap();
    target.append(&entries).await.unwrap();

    assert_eq!(
        target
            .read_source(OplogIndex::INITIAL, entries.len() as u64)
            .await
            .unwrap(),
        entries.into_iter().collect()
    );
}

#[test]
async fn archive_service_delete_failures_are_returned_for_retry(_tracing: &Tracing) {
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 67);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);

    let indexed_storage = Arc::new(ReadCountingIndexedStorage::new());
    let compressed = CompressedOplogArchiveService::new(
        indexed_storage.clone(),
        1,
        immediate_archive_retry_config(1),
    );
    indexed_storage.fail_next_delete();
    assert!(
        compressed
            .delete(&owned_agent_id, AgentMode::Durable, None)
            .await
            .unwrap_err()
            .to_string()
            .contains("injected indexed delete failure")
    );
    compressed
        .delete(&owned_agent_id, AgentMode::Durable, None)
        .await
        .unwrap();

    let blob_storage = Arc::new(ReadCountingBlobStorage::new());
    let blob = blob_archive(
        Arc::new(InMemoryIndexedStorage::new()),
        blob_storage.clone(),
        2,
    );
    blob_storage.fail_next_delete_dir();
    assert!(
        blob.delete(&owned_agent_id, AgentMode::Durable, None)
            .await
            .unwrap_err()
            .to_string()
            .contains("injected blob directory delete failure")
    );
    blob.delete(&owned_agent_id, AgentMode::Durable, None)
        .await
        .unwrap();
}

#[test]
async fn multilayer_partial_delete_stays_retryable(_tracing: &Tracing) {
    let primary = Arc::new(
        PrimaryOplogService::new(
            Arc::new(InMemoryIndexedStorage::new()),
            Arc::new(InMemoryBlobStorage::new()),
            100,
            100,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let archive_storage = Arc::new(ReadCountingIndexedStorage::new());
    let archive = Arc::new(CompressedOplogArchiveService::new(
        archive_storage.clone(),
        1,
        immediate_archive_retry_config(1),
    ));
    let service = MultiLayerOplogService::new(primary, nev![archive.clone()], 100, 100);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 68));
    archive
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .append(&transfer_test_entries().into_iter().collect::<Vec<_>>())
        .await
        .unwrap();
    archive_storage.fail_next_delete();

    let mut lifecycle = service.lock_lifecycle(&owned_agent_id.agent_id).await;
    assert!(
        service
            .delete(
                &mut lifecycle,
                &owned_agent_id,
                AgentMode::Durable,
                archive_fingerprint(),
                None
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("injected indexed delete failure")
    );
    assert!(
        service
            .try_exists(&owned_agent_id, AgentMode::Durable, None)
            .await
            .unwrap(),
        "failed cleanup remains fenced and discoverable for explicit retry"
    );

    service
        .delete(
            &mut lifecycle,
            &owned_agent_id,
            AgentMode::Durable,
            archive_fingerprint(),
            None,
        )
        .await
        .unwrap();
    assert!(
        !service
            .try_exists(&owned_agent_id, AgentMode::Durable, None)
            .await
            .unwrap()
    );
}

/// The archive finds its chunks through the manifest in the indexed storage and never lists a
/// directory, so an object in the segment of the agent that the manifest does not name is never
/// read, on any backend.
async fn check_that_an_unlisted_blob_object_is_never_read<B: BlobStorageBackend + 'static>(
    inner: B,
) {
    let storage = Arc::new(ReadCountingBlobStorage::wrapping(inner));
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 69);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let namespace = BlobStorageNamespace::CompressedOplog {
        environment_id,
        type_tag: agent_id.type_tag(),
        agent_mode: AgentMode::Durable,
        level: 1,
    };
    let path = Path::new("chunks")
        .join(agent_path_segment(&agent_id))
        .join(archive_fingerprint().to_string())
        .join("2-unlisted");
    storage
        .put_raw(
            "blob_oplog",
            "test",
            namespace,
            &path,
            b"not-an-oplog-chunk",
        )
        .await
        .unwrap();

    let service = blob_archive(Arc::new(InMemoryIndexedStorage::new()), storage.clone(), 1);
    assert!(
        !service
            .exists(&owned_agent_id, AgentMode::Durable)
            .await
            .unwrap()
    );
    let archive = service
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    assert_eq!(archive.length().await.unwrap(), 0);
    assert!(
        archive
            .read_source(OplogIndex::INITIAL, 2)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(storage.reads(), 0);

    let entries = transfer_test_entries();
    archive
        .append(&entries.clone().into_iter().collect::<Vec<_>>())
        .await
        .unwrap();
    assert_eq!(
        service
            .open(
                &owned_agent_id,
                AgentMode::Durable,
                None,
                archive_fingerprint()
            )
            .await
            .unwrap()
            .read_source(OplogIndex::INITIAL, 2)
            .await
            .unwrap(),
        entries
    );
    // The chunk that the manifest names is read through the same storage, so the count of zero
    // above is a count of the reads of the archive.
    assert!(storage.reads() > 0);
}

#[test]
async fn an_unlisted_blob_object_is_never_read_on_the_in_memory_backend(_tracing: &Tracing) {
    check_that_an_unlisted_blob_object_is_never_read(InMemoryBlobStorage::new()).await;
}

#[test]
async fn an_unlisted_blob_object_is_never_read_on_the_filesystem_backend(_tracing: &Tracing) {
    let root = tempfile::TempDir::new().unwrap();
    check_that_an_unlisted_blob_object_is_never_read(
        FileSystemBlobStorage::new(root.path()).await.unwrap(),
    )
    .await;
}

#[test]
async fn an_unlisted_blob_object_is_never_read_on_the_sqlite_backend(_tracing: &Tracing) {
    let root = tempfile::TempDir::new().unwrap();
    let pool = SqlitePool::configured(&golem_common::config::DbSqliteConfig {
        database: root
            .path()
            .join("blob_storage.db")
            .to_string_lossy()
            .into_owned(),
        max_connections: 4,
        foreign_keys: false,
    })
    .await
    .unwrap();
    check_that_an_unlisted_blob_object_is_never_read(SqliteBlobStorage::new(pool).await.unwrap())
        .await;
}

#[test]
async fn failed_compressed_append_does_not_publish_unpersisted_cache_entries(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingIndexedStorage::new());
    storage.inject_append_failure(InjectedAppendFailure::PermanentBeforeWrite);
    let service = CompressedOplogArchiveService::new(storage, 1, immediate_archive_retry_config(1));
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 70));
    let archive = service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();
    let entries = transfer_test_entries().into_iter().collect::<Vec<_>>();

    assert!(archive.append(&entries).await.is_err());
    assert!(
        archive
            .read_source(OplogIndex::INITIAL, entries.len() as u64)
            .await
            .unwrap()
            .is_empty()
    );
}

#[test]
async fn required_archive_read_reports_storage_failure(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingIndexedStorage::new());
    let service =
        CompressedOplogArchiveService::new(storage.clone(), 1, immediate_archive_retry_config(1));
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 71));
    let entries = transfer_test_entries().into_iter().collect::<Vec<_>>();
    service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .append(&entries)
        .await
        .unwrap();
    storage
        .read_failures
        .lock()
        .unwrap()
        .push_back(IndexedStorageError::Other(
            "injected required read failure".to_string(),
        ));

    let archive = service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();

    let error = archive
        .read_source(OplogIndex::INITIAL, 1)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("injected required read failure"));
}

/// Stores, as the chunk ending at `last_idx` of the compressed archive `level` of the agent, a
/// truncated encoding of `entries`: the chunk decompresses, but its entries do not deserialize.
async fn store_truncated_compressed_chunk(
    storage: &Arc<dyn IndexedStorage + Send + Sync>,
    owned_agent_id: &OwnedAgentId,
    level: usize,
    last_idx: OplogIndex,
    entries: Vec<OplogEntry>,
) {
    let encoded = golem_common::serialization::serialize(&entries).unwrap();
    let truncated = &encoded[..encoded.len() / 2];
    let chunk = CompressedOplogChunk {
        count: entries.len() as u64,
        compressed_data: zstd::encode_all(truncated, 0).unwrap(),
    };
    crate::storage::indexed::IndexedStorageLabelledApi::with_entity(
        &**storage,
        "compressed_oplog",
        "append",
        "compressed_entry",
    )
    .append(
        IndexedStorageNamespace::CompressedOpLog {
            owned_agent_id: owned_agent_id.clone(),
            agent_mode: AgentMode::Durable,
            level,
        },
        &owned_agent_id.storage_key(),
        last_idx.into(),
        &chunk,
        WriteFence::Unfenced,
    )
    .await
    .unwrap();
}

#[test]
async fn corrupt_compressed_chunk_fails_the_read_without_a_panic(_tracing: &Tracing) {
    let storage: Arc<dyn IndexedStorage + Send + Sync> = Arc::new(InMemoryIndexedStorage::new());
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 72));
    store_truncated_compressed_chunk(
        &storage,
        &owned_agent_id,
        1,
        OplogIndex::from_u64(2),
        transfer_test_entries().into_values().collect(),
    )
    .await;
    let compressed: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        storage.clone(),
        1,
        RetryConfig::default(),
    ));

    let error = compressed
        .read_source(&owned_agent_id, AgentMode::Durable, OplogIndex::INITIAL, 2)
        .await
        .unwrap_err();
    let OplogReadError::Corruption { source, detail } = &error else {
        panic!("a chunk that does not decode is corruption, got {error:?}");
    };
    assert_eq!(*source, OplogReadSource::Archive(1));
    assert_eq!(
        detail,
        "failed to decode compressed oplog chunk ending at 2: failed to deserialize oplog chunk: invalid data for serialization version 3"
    );

    let primary = Arc::new(
        PrimaryOplogService::new(
            storage.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            16,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let multilayer = MultiLayerOplogService::new(primary, nev![compressed.clone()], 10, 10);
    let unreadable = multilayer
        .read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            OplogIndex::INITIAL,
            2,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(
        unreadable,
        UnreadableOplog {
            agent_id: owned_agent_id.agent_id(),
            error: error.clone(),
        }
    );
    assert_eq!(
        multilayer
            .read_source(
                &owned_agent_id,
                AgentMode::Durable,
                OplogIndex::INITIAL,
                2,
                None
            )
            .await
            .unwrap_err(),
        unreadable
    );
    let rendered = WorkerExecutorError::from(unreadable).to_string();
    assert!(
        rendered.contains(&owned_agent_id.agent_id().to_string())
            && rendered.contains("archive layer 1")
            && rendered.contains("chunk ending at 2")
            && rendered.contains("invalid data for serialization version 3"),
        "{rendered}"
    );

    // The failed read leaves the chunk as it is.
    assert_eq!(
        compressed
            .read_source(&owned_agent_id, AgentMode::Durable, OplogIndex::INITIAL, 2)
            .await
            .unwrap_err(),
        error
    );
}

/// Both indexed containers and the serialized entries inside a valid zstd frame must fail as
/// corruption, including when their serialization version is missing or unknown.
#[test]
async fn invalid_archive_serialization_versions_are_corruption(_tracing: &Tracing) {
    for bytes in [vec![], vec![255], vec![1], vec![2], vec![3]] {
        for inner in [false, true] {
            let storage: Arc<dyn IndexedStorage + Send + Sync> =
                Arc::new(InMemoryIndexedStorage::new());
            let owned_agent_id =
                OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 73));
            let raw = if inner {
                serialize(&CompressedOplogChunk {
                    count: 2,
                    compressed_data: zstd::encode_all(bytes.as_slice(), 0).unwrap(),
                })
                .unwrap()
            } else {
                bytes.clone()
            };
            storage
                .with_entity("test", "append", "compressed_entry")
                .append_raw(
                    IndexedStorageNamespace::CompressedOpLog {
                        owned_agent_id: owned_agent_id.clone(),
                        agent_mode: AgentMode::Durable,
                        level: 1,
                    },
                    &owned_agent_id.storage_key(),
                    2,
                    raw,
                    WriteFence::Unfenced,
                )
                .await
                .unwrap();
            let service = CompressedOplogArchiveService::new(storage, 1, RetryConfig::default());
            let error = service
                .read_source(&owned_agent_id, AgentMode::Durable, OplogIndex::INITIAL, 2)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    error,
                    OplogReadError::Corruption {
                        source: OplogReadSource::Archive(1),
                        ..
                    }
                ),
                "{error:?}"
            );
            assert!(matches!(
                WorkerExecutorError::from(UnreadableOplog::new(&owned_agent_id.agent_id, error)),
                WorkerExecutorError::OplogFailed { agent_id, .. } if agent_id == owned_agent_id.agent_id()
            ));
        }
    }
}

/// A damaged manifest is not an absent chunk, and a failed range decode must not trim it.
#[test]
async fn invalid_blob_manifest_versions_are_corruption(_tracing: &Tracing) {
    for bytes in [vec![], vec![255], vec![3]] {
        let storage: Arc<dyn IndexedStorage + Send + Sync> =
            Arc::new(InMemoryIndexedStorage::new());
        let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 74));
        let namespace = IndexedStorageNamespace::BlobOplogManifest {
            owned_agent_id: owned_agent_id.clone(),
            agent_mode: AgentMode::Durable,
            level: 1,
        };
        let key = owned_agent_id.storage_key();
        storage
            .with_entity("test", "append", "manifest_entry")
            .append_raw(
                namespace.clone(),
                &key,
                2,
                bytes.clone(),
                WriteFence::Unfenced,
            )
            .await
            .unwrap();
        let service = blob_archive(storage.clone(), Arc::new(InMemoryBlobStorage::new()), 1);
        let archive = service
            .open(
                &owned_agent_id,
                AgentMode::Durable,
                None,
                archive_fingerprint(),
            )
            .await
            .unwrap();
        let error = archive
            .read_source(OplogIndex::INITIAL, 2)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                OplogReadError::Corruption {
                    source: OplogReadSource::Archive(1),
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(archive.drop_prefix(OplogIndex::from_u64(2)).await.is_err());
        assert_eq!(
            storage
                .with_entity("test", "read", "manifest_entry")
                .read_raw(namespace, &key, 1, 2)
                .await
                .unwrap(),
            vec![(2, bytes)]
        );
    }
}

/// A layered service of the primary and one compressed archive level on `storage`.
async fn archive_open_service(storage: Arc<ReadCountingIndexedStorage>) -> MultiLayerOplogService {
    let primary = Arc::new(
        PrimaryOplogService::new(
            storage.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            16,
            32,
            immediate_archive_retry_config(1),
        )
        .await,
    );
    let archive: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        storage,
        1,
        immediate_archive_retry_config(1),
    ));
    MultiLayerOplogService::new(primary, nev![archive], 10, 10)
}

#[test]
async fn public_oplog_pages_report_a_gap_and_an_unavailable_archive_as_runtime_errors(
    _tracing: &Tracing,
) {
    use crate::model::public_oplog::{PublicOplogPageLimits, get_public_oplog_page};
    use crate::services::oplog::retention::OplogRetention;
    use crate::services::oplog::retention::test_oplog::RetainedOplog;
    use crate::services::worker::session_index_tests::UnusedComponentService;
    use golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError;
    use golem_common::model::caller::ClaimVisibility;

    let gapped = RetainedOplog::new().await;
    gapped.with_jumps(3).await;
    gapped
        .open()
        .await
        .try_drop_prefix(OplogIndex::INITIAL)
        .await
        .unwrap();
    let unavailable = archive_open_service(Arc::new(ReadCountingIndexedStorage {
        archive_last_id_error: Some(IndexedStorageError::Transient("archive outage".into())),
        ..ReadCountingIndexedStorage::default()
    }))
    .await;
    let cases: [(Arc<dyn OplogService>, &str); 2] = [
        (gapped.service.clone(), "missing oplog entries"),
        (Arc::new(unavailable), "archive outage"),
    ];
    let read = |service| {
        get_public_oplog_page(
            Arc::new(UnusedComponentService),
            service,
            &gapped.owned_agent_id,
            AgentMode::Durable,
            OplogRetention::FULL,
            gapped.component_id,
            OwnerKind::ComponentAgent,
            None,
            ComponentRevision::INITIAL,
            OplogIndex::INITIAL,
            PublicOplogPageLimits {
                count: 2,
                max_bytes: usize::MAX,
                max_entry_bytes: usize::MAX,
            },
            ClaimVisibility::Hidden,
        )
    };
    for (service, detail) in cases {
        let error = read(service).await.err().unwrap();
        let decoded = WorkerExecutorError::try_from(WorkerExecutionError::from(error)).unwrap();
        assert!(
            matches!(decoded, WorkerExecutorError::Runtime { details } if details.contains(detail))
        );
    }

    // The page still uses the old start, but the service reads the new one.
    gapped.advance(3).await;
    let error = read(gapped.service.clone()).await.err().unwrap();
    assert_eq!(
        WorkerExecutorError::try_from(WorkerExecutionError::from(error)).unwrap(),
        WorkerExecutorError::oplog_expired(gapped.owned_agent_id.agent_id, OplogIndex::from_u64(3)),
    );
}

/// Opens the oplog of `owned_agent_id` on `service` and returns the error of the open, which must
/// fail without a panic.
async fn failed_open(
    service: &MultiLayerOplogService,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    last_oplog_index: Option<OplogIndex>,
    metadata: AgentMetadata,
    shard_epoch: Option<ShardEpoch>,
) -> WorkerExecutorError {
    let open = AssertUnwindSafe(async {
        let mut lifecycle = service.lock_lifecycle(&owned_agent_id.agent_id).await;
        service
            .open(
                &mut lifecycle,
                &mut OpenContext::default(),
                owned_agent_id,
                agent_mode,
                last_oplog_index,
                metadata,
                default_last_known_status(),
                default_execution_status(agent_mode),
                shard_epoch,
            )
            .await
    })
    .catch_unwind()
    .await;
    match open {
        Ok(Err(error)) => error,
        Ok(Ok(_)) => panic!("the open must fail"),
        Err(_) => panic!("the open must fail without a panic"),
    }
}

/// Asserts that `error` is the oplog failure of `owned_agent_id` and that its details contain
/// every one of `needles`.
fn assert_oplog_failed(
    error: &WorkerExecutorError,
    owned_agent_id: &OwnedAgentId,
    needles: &[&str],
) {
    assert!(
        matches!(error, WorkerExecutorError::OplogFailed { agent_id, failure: OplogFailure::Failed { details } }
            if agent_id == &owned_agent_id.agent_id
                && needles.iter().all(|needle| details.contains(needle))),
        "{error:?}"
    );
}

fn archive_open_agent(name: &str) -> (AgentId, OwnedAgentId, AgentMetadata) {
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = crate::test_agent_id(name);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let metadata = make_agent_metadata(agent_id, account_id, environment_id);
    (agent_id, owned_agent_id, metadata)
}

/// An archive level whose storage does not answer at open, after the retries, does not fail the
/// agent for good: the open gives `RecoveryRequired`, which the start retries with backoff.
#[test]
async fn an_archive_last_index_that_is_unavailable_requires_a_recovery(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingIndexedStorage {
        archive_last_id_error: Some(IndexedStorageError::Transient(
            "injected archive index outage".to_string(),
        )),
        ..ReadCountingIndexedStorage::default()
    });
    let service = archive_open_service(storage).await;
    let (_, owned_agent_id, metadata) = archive_open_agent("archive-index-outage-at-open");

    let error = failed_open(
        &service,
        &owned_agent_id,
        AgentMode::Durable,
        None,
        metadata,
        None,
    )
    .await;
    assert!(
        matches!(&error, WorkerExecutorError::RecoveryRequired { details, .. }
            if details.contains(&owned_agent_id.agent_id.to_string())
                && details.contains("archive layer 0")
                && details.contains("injected archive index outage")),
        "{error:?}"
    );
}

/// Only a storage that did not answer is a transient archive failure. An error of the data or of
/// the request fails the same way on every call.
#[test]
fn an_archive_error_is_transient_only_when_the_storage_did_not_answer() {
    use golem_service_base::storage::blob::BlobMissingError;

    for (error, transient) in [
        (IndexedStorageError::Transient("outage".to_string()), true),
        (
            IndexedStorageError::Indeterminate("lost reply".to_string()),
            true,
        ),
        (IndexedStorageError::Other("bad value".to_string()), false),
        (IndexedStorageError::Conflict("held".to_string()), false),
    ] {
        assert_eq!(
            OplogArchiveError::of_indexed(&error, error.to_string()).is_transient(),
            transient,
            "{error:?}"
        );
        let mapped =
            WorkerExecutorError::from(OplogArchiveError::of_indexed(&error, error.to_string()));
        assert_eq!(
            matches!(mapped, WorkerExecutorError::OplogUnavailable { .. }),
            transient,
            "{mapped:?}"
        );
    }
    assert!(matches!(
        WorkerExecutorError::from(OplogArchiveError::Corruption("invalid manifest".into())),
        WorkerExecutorError::Runtime { .. }
    ));
    assert!(!OplogReadAttempt::is_invalidated_error(
        &WorkerExecutorError::recovery_required("oplog read attempt invalidated")
    ));
    assert!(OplogReadAttempt::is_invalidated_error(
        &OplogReadAttempt::invalidated()
    ));
    assert!(
        OplogArchiveError::of_blob(&anyhow::anyhow!("connection reset"), "read").is_transient()
    );
    assert!(
        !OplogArchiveError::of_blob(
            &anyhow::Error::from(BlobMissingError {
                path: std::path::PathBuf::from("chunk"),
            }),
            "read",
        )
        .is_transient()
    );
}

/// An ephemeral oplog whose archive layer does not record its owning epoch, because the storage
/// does not answer after the retries, fails the create with `RecoveryRequired`: nothing of the
/// agent ran, so the create is retried instead of failing the agent for good.
#[test]
async fn an_ephemeral_epoch_record_that_is_unavailable_requires_a_recovery(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingIndexedStorage {
        archive_epoch_record_error: Some(IndexedStorageError::Transient(
            "injected epoch record outage".to_string(),
        )),
        ..ReadCountingIndexedStorage::default()
    });
    let service = archive_open_service(storage).await;
    let (_, owned_agent_id, mut metadata) = archive_open_agent("ephemeral-epoch-outage");
    metadata.agent_mode = AgentMode::Ephemeral;

    let error = failed_open(
        &service,
        &owned_agent_id,
        AgentMode::Ephemeral,
        None,
        metadata,
        Some(ShardEpoch(1)),
    )
    .await;
    assert!(
        matches!(&error, WorkerExecutorError::RecoveryRequired { details, .. }
            if details.contains("archive layer 0")
                && details.contains("injected epoch record outage")),
        "{error:?}"
    );
}

/// The length of an ephemeral oplog over an archive layer whose storage does not answer is a
/// read that a later call can pass, not an oplog that failed for good.
#[test]
async fn an_ephemeral_length_over_an_unavailable_archive_is_transient(_tracing: &Tracing) {
    use crate::services::oplog::retention::test_oplog::{at, retained_handle};

    let storage = Arc::new(ReadCountingIndexedStorage {
        archive_length_error: Some(IndexedStorageError::Transient(
            "injected length outage".to_string(),
        )),
        ..ReadCountingIndexedStorage::default()
    });
    let service = archive_open_service(storage).await;
    let oplog = create_ephemeral_oplog(&service, "ephemeral-length-outage").await;
    let (agent_id, _, _) = archive_open_agent("ephemeral-length-outage");
    let maintenance_error = oplog.try_length().await.unwrap_err();
    assert!(maintenance_error.contains("injected length outage"));
    for retention in [at(1), at(3)] {
        let handle = retained_handle(oplog.clone(), agent_id, retention);
        let error = handle
            .length()
            .await
            .expect_err("the archive length must fail");
        assert!(error.is_transient(), "{error:?}");
        assert!(error.to_string().contains("archive layer 0"), "{error}");
        let error = handle
            .try_length()
            .await
            .expect_err("the archive length must fail");
        assert_eq!(error, maintenance_error);
    }
}

#[test]
async fn retained_length_keeps_an_unavailable_archive_tail_transient(_tracing: &Tracing) {
    use crate::services::oplog::retention::RetentionOplogService;
    use crate::services::oplog::retention::test_oplog::store_retention_fixture;
    use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;

    let storage = Arc::new(ReadCountingIndexedStorage {
        archive_last_id_error: Some(IndexedStorageError::Transient(
            "injected archive tail outage".to_string(),
        )),
        ..ReadCountingIndexedStorage::default()
    });
    let archives = Arc::new(archive_open_service(storage).await);
    let kv = Arc::new(InMemoryKeyValueStorage::new());
    let service = RetentionOplogService::new(archives, kv.clone());
    let (_, owner, mut metadata) = archive_open_agent("retained-archive-tail-outage");
    let mode = AgentMode::Ephemeral;
    metadata.agent_mode = mode;
    store_retention_fixture(kv.as_ref(), &owner, mode, OplogIndex::from_u64(2)).await;
    let mut lifecycle = service.lock_lifecycle(&owner.agent_id).await;
    let oplog = service
        .open(
            &mut lifecycle,
            &mut OpenContext::default(),
            &owner,
            mode,
            Some(OplogIndex::from_u64(3)),
            metadata,
            default_last_known_status(),
            default_execution_status(mode),
            None,
        )
        .await
        .expect("open with a known tail must succeed");

    let error = oplog
        .length()
        .await
        .expect_err("the stored tail is unavailable");
    let OplogReadError::SourceUnavailable {
        source: OplogReadSource::Archive(0),
        detail,
    } = error.error
    else {
        panic!("{error:?}");
    };
    assert!(detail.contains("injected archive tail outage"), "{detail}");
    assert_eq!(oplog.try_length().await, Err(detail));
}

#[test]
async fn an_archive_last_index_that_does_not_read_fails_the_open(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingIndexedStorage {
        archive_last_id_error: Some(IndexedStorageError::Other(
            "injected archive index failure".to_string(),
        )),
        ..ReadCountingIndexedStorage::default()
    });
    let service = archive_open_service(storage).await;
    let (_, owned_agent_id, metadata) = archive_open_agent("archive-index-at-open");

    let error = failed_open(
        &service,
        &owned_agent_id,
        AgentMode::Durable,
        None,
        metadata,
        None,
    )
    .await;
    assert_oplog_failed(
        &error,
        &owned_agent_id,
        &["archive layer 0", "injected archive index failure"],
    );
}

#[test]
fn an_epoch_record_is_labelled_with_the_store_it_records_on() {
    let agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 75));
    assert_eq!(
        epoch_record_service(&IndexedStorageNamespace::CompressedOpLog {
            owned_agent_id: agent_id.clone(),
            agent_mode: AgentMode::Durable,
            level: 1,
        }),
        "compressed_oplog"
    );
    assert_eq!(
        epoch_record_service(&IndexedStorageNamespace::BlobOplogManifest {
            owned_agent_id: agent_id.clone(),
            agent_mode: AgentMode::Durable,
            level: 1,
        }),
        "blob_oplog"
    );
    assert_eq!(
        epoch_record_service(&IndexedStorageNamespace::OpLog {
            owned_agent_id: agent_id,
            agent_mode: AgentMode::Durable,
        }),
        "oplog"
    );
}

#[test]
fn an_archive_write_failure_names_the_agent_and_the_layer() {
    let agent_id = AgentId::from_parts(7, 76);
    let error = OplogError::ArchiveWrite(crate::services::oplog::ArchiveWriteFailure {
        agent_id,
        level: 2,
        details: "boom".to_string(),
    });
    assert_eq!(
        error.to_string(),
        format!("failed to write oplog data of {agent_id} to archive layer 2: boom")
    );
}

#[test]
async fn an_ephemeral_archive_last_index_that_does_not_read_fails_the_open(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingIndexedStorage {
        archive_last_id_error: Some(IndexedStorageError::Other(
            "injected archive index failure".to_string(),
        )),
        ..ReadCountingIndexedStorage::default()
    });
    let service = archive_open_service(storage).await;
    let (_, owned_agent_id, mut metadata) = archive_open_agent("ephemeral-index-at-open");
    metadata.agent_mode = AgentMode::Ephemeral;

    let error = failed_open(
        &service,
        &owned_agent_id,
        AgentMode::Ephemeral,
        None,
        metadata,
        None,
    )
    .await;
    assert_oplog_failed(&error, &owned_agent_id, &["injected archive index failure"]);
}

#[test]
async fn a_blob_archive_epoch_record_that_fails_fails_the_open(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingIndexedStorage {
        archive_epoch_record_error: Some(IndexedStorageError::Other(
            "injected blob epoch record failure".to_string(),
        )),
        ..ReadCountingIndexedStorage::default()
    });
    let primary = Arc::new(
        PrimaryOplogService::new(
            storage.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            16,
            32,
            immediate_archive_retry_config(1),
        )
        .await,
    );
    let archive: Arc<dyn OplogArchiveService> =
        Arc::new(crate::services::oplog::blob::BlobOplogArchiveService::new(
            Arc::new(InMemoryBlobStorage::new()),
            storage,
            1,
            immediate_archive_retry_config(1),
        ));
    let service = MultiLayerOplogService::new(primary, nev![archive], 10, 10);
    let (_, owned_agent_id, metadata) = archive_open_agent("blob-epoch-at-open");

    let error = failed_open(
        &service,
        &owned_agent_id,
        AgentMode::Durable,
        Some(OplogIndex::NONE),
        metadata,
        Some(ShardEpoch(1)),
    )
    .await;
    assert_oplog_failed(
        &error,
        &owned_agent_id,
        &["injected blob epoch record failure"],
    );
}

#[test]
fn an_archive_epoch_record_is_counted_as_an_archive_record() {
    fn accepted(op: &str) -> f64 {
        prometheus::gather()
            .into_iter()
            .filter(|family| family.name() == "golem_oplog_epoch_fence_total")
            .flat_map(|family| family.get_metric().to_vec())
            .filter(|metric| {
                let labels = metric.get_label();
                labels
                    .iter()
                    .any(|label| label.name() == "op" && label.value() == op)
                    && labels
                        .iter()
                        .any(|label| label.name() == "outcome" && label.value() == "accepted")
            })
            .map(|metric| metric.get_counter().value())
            .sum()
    }
    let agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 77));
    let before = accepted("archive_record");
    for namespace in [
        IndexedStorageNamespace::CompressedOpLog {
            owned_agent_id: agent_id.clone(),
            agent_mode: AgentMode::Durable,
            level: 1,
        },
        IndexedStorageNamespace::BlobOplogManifest {
            owned_agent_id: agent_id.clone(),
            agent_mode: AgentMode::Durable,
            level: 1,
        },
    ] {
        assert!(matches!(
            epoch_record_verdict(&namespace, &agent_id.agent_id, Ok(())),
            Ok(None)
        ));
    }
    assert!(accepted("archive_record") >= before + 2.0);
}

#[test]
async fn an_archive_epoch_record_that_fails_fails_the_open(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingIndexedStorage {
        archive_epoch_record_error: Some(IndexedStorageError::Other(
            "injected archive epoch record failure".to_string(),
        )),
        ..ReadCountingIndexedStorage::default()
    });
    let service = archive_open_service(storage).await;
    let (_, owned_agent_id, metadata) = archive_open_agent("archive-epoch-at-open");

    let error = failed_open(
        &service,
        &owned_agent_id,
        AgentMode::Durable,
        Some(OplogIndex::NONE),
        metadata,
        Some(ShardEpoch(1)),
    )
    .await;
    assert_oplog_failed(
        &error,
        &owned_agent_id,
        &["archive layer 0", "injected archive epoch record failure"],
    );
}

#[test]
async fn an_initial_ephemeral_entry_that_does_not_persist_fails_the_create(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingIndexedStorage::new());
    storage.inject_append_failure(InjectedAppendFailure::PermanentBeforeWrite);
    let service = archive_open_service(storage).await;
    let (agent_id, owned_agent_id, mut metadata) = archive_open_agent("ephemeral-create");
    metadata.agent_mode = AgentMode::Ephemeral;
    let create_entry = create_test_entry(
        agent_id,
        AgentMode::Ephemeral,
        ComponentRevision::new(1).unwrap(),
        owned_agent_id.environment_id,
        metadata.created_by,
        Uuid::new_v4(),
    )
    .rounded();

    let create = AssertUnwindSafe(async {
        let mut lifecycle = service.lock_lifecycle(&owned_agent_id.agent_id).await;
        service
            .create(
                &mut lifecycle,
                &mut OpenContext::default(),
                &owned_agent_id,
                AgentMode::Ephemeral,
                create_entry,
                metadata,
                default_last_known_status(),
                default_execution_status(AgentMode::Ephemeral),
                None,
            )
            .await
    })
    .catch_unwind()
    .await;
    let Ok(Err(error)) = create else {
        panic!("the create must fail without a panic");
    };
    assert!(
        matches!(&error, WorkerExecutorError::Runtime { details }
            if details.contains("failed to persist the initial ephemeral oplog entry")),
        "{error:?}"
    );
}

/// Creates the ephemeral oplog of a new agent named `name` on `service`.
async fn create_ephemeral_oplog(service: &MultiLayerOplogService, name: &str) -> Arc<dyn Oplog> {
    let (agent_id, owned_agent_id, mut metadata) = archive_open_agent(name);
    metadata.agent_mode = AgentMode::Ephemeral;
    let create_entry = create_test_entry(
        agent_id,
        AgentMode::Ephemeral,
        ComponentRevision::new(1).unwrap(),
        owned_agent_id.environment_id,
        metadata.created_by,
        Uuid::new_v4(),
    )
    .rounded();
    let mut lifecycle = service.lock_lifecycle(&owned_agent_id.agent_id).await;
    service
        .create(
            &mut lifecycle,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Ephemeral,
            create_entry,
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            None,
        )
        .await
        .unwrap()
}

#[test]
async fn an_ephemeral_archive_write_that_fails_stops_only_its_agent(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = archive_open_service(storage.clone()).await;
    let failing = create_ephemeral_oplog(&service, "ephemeral-write-fails").await;
    let healthy = create_ephemeral_oplog(&service, "ephemeral-write-healthy").await;

    storage.inject_append_failure(InjectedAppendFailure::PermanentBeforeWrite);
    let committed = AssertUnwindSafe(async {
        failing
            .add(OplogEntry::recovery_succeeded().rounded())
            .await
            .unwrap();
        failing.commit(CommitLevel::Always).await
    })
    .catch_unwind()
    .await;
    let Ok(Err(error)) = committed else {
        panic!("the commit must fail without a panic");
    };
    let rendered = WorkerExecutorError::from(error.clone()).to_string();
    assert!(
        rendered.contains("archive layer 0")
            && rendered.contains(&crate::test_agent_id("ephemeral-write-fails").to_string()),
        "{rendered}"
    );
    assert_eq!(
        failing
            .add(OplogEntry::recovery_succeeded().rounded())
            .await,
        Err(error),
        "the failure stays latched"
    );

    let index = healthy
        .add(OplogEntry::recovery_succeeded().rounded())
        .await
        .unwrap();
    healthy.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(healthy.read_exact(index, 1).await.unwrap().len(), 1);
}

#[test]
async fn an_ephemeral_drop_prefix_that_fails_is_maintenance(_tracing: &Tracing) {
    let storage = Arc::new(ReadCountingIndexedStorage::new());
    let service = archive_open_service(storage.clone()).await;
    let oplog = create_ephemeral_oplog(&service, "ephemeral-drop-prefix").await;
    oplog
        .add(OplogEntry::recovery_succeeded().rounded())
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    storage.fail_next_drop_prefix();
    let dropped = AssertUnwindSafe(oplog.drop_prefix(OplogIndex::from_u64(2)))
        .catch_unwind()
        .await;
    assert_eq!(
        dropped.ok(),
        Some(0),
        "a failed drop drops nothing and does not panic"
    );
    assert_eq!(
        oplog
            .read_exact(OplogIndex::INITIAL, 2)
            .await
            .unwrap()
            .len(),
        2,
        "the entries stay where they were"
    );
}

#[test]
async fn compressed_transfer_verification_bypasses_append_cache(_tracing: &Tracing) {
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let expected = transfer_test_entries();
    let source = Arc::new(TransferTestArchive::new("source", expected.clone(), events));
    let indexed_storage = Arc::new(ReadCountingIndexedStorage::discarding_compressed_appends());
    let service =
        CompressedOplogArchiveService::new(indexed_storage.clone(), 1, RetryConfig::default());
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 78));
    let target = service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();

    assert!(
        transfer_between_lower_layers(
            0,
            OplogIndex::from_u64(2),
            nev![
                source.clone() as Arc<dyn OplogArchive + Send + Sync>,
                target.clone()
            ],
        )
        .await
        .is_err()
    );
    assert_eq!(*source.entries.lock().unwrap(), expected);
    assert_eq!(
        target.read_source(OplogIndex::INITIAL, 2).await.unwrap(),
        expected,
        "the append-populated cache would have hidden the missing persisted chunk"
    );
    assert!(indexed_storage.reads() > 0);
}

#[test]
async fn blob_transfer_verifies_the_persisted_entry_representation(_tracing: &Tracing) {
    let entry = OplogEntry::RecoverySucceeded {
        timestamp: "2026-08-27T13:09:36.123456Z".parse().unwrap(),
    };
    assert_ne!(entry, entry.clone().rounded());

    let expected = BTreeMap::from([(OplogIndex::INITIAL, entry.clone())]);
    let source = Arc::new(TransferTestArchive::new(
        "source",
        expected.clone(),
        Arc::new(std::sync::Mutex::new(Vec::new())),
    ));
    let target_service = BlobOplogArchiveService::new(
        Arc::new(InMemoryBlobStorage::new()),
        Arc::new(InMemoryIndexedStorage::new()),
        2,
        RetryConfig::default(),
    );
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 79));
    let target = target_service
        .open_fresh(
            &owned_agent_id,
            AgentMode::Ephemeral,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap();

    transfer_between_lower_layers(
        0,
        OplogIndex::INITIAL,
        nev![
            source.clone() as Arc<dyn OplogArchive + Send + Sync>,
            target.clone()
        ],
    )
    .await
    .unwrap();

    assert!(source.entries.lock().unwrap().is_empty());
    target
        .append(&[(OplogIndex::INITIAL, entry.clone())])
        .await
        .unwrap();
    assert_eq!(
        target.read_source(OplogIndex::INITIAL, 1).await.unwrap(),
        BTreeMap::from([(OplogIndex::INITIAL, entry.rounded())])
    );
}

#[test]
async fn deleting_worker_fences_in_flight_archive_transfers(_tracing: &Tracing) {
    deleting_worker_fences_in_flight_archive_transfers_impl(AgentMode::Durable).await;
}

#[test]
async fn deleting_ephemeral_worker_fences_in_flight_archive_transfers(_tracing: &Tracing) {
    deleting_worker_fences_in_flight_archive_transfers_impl(AgentMode::Ephemeral).await;
}

#[test]
async fn open_multilayer_oplog_retains_stale_index_after_service_deletion(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage,
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let archive = Arc::new(CompressedOplogArchiveService::new(
        indexed_storage,
        1,
        RetryConfig::default(),
    ));
    let service = MultiLayerOplogService::new(primary.clone(), nev![archive], 100, 1);
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 80);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let metadata = make_agent_metadata(agent_id, account_id, environment_id);
    let oplog = service
        .create(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogEntry::recovery_succeeded(),
            metadata.clone(),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    oplog
        .add_and_commit(OplogEntry::recovery_succeeded())
        .await
        .unwrap();
    let current = oplog.current_oplog_index().await;

    service
        .delete(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &owned_agent_id,
            AgentMode::Durable,
            metadata.fingerprint,
            None,
        )
        .await
        .unwrap();

    assert_eq!(oplog.current_oplog_index().await, current);
    assert!(
        !service
            .exists(&owned_agent_id, AgentMode::Durable)
            .await
            .unwrap()
    );
    let unreadable =
        assert_unreadable(oplog.read_exact(OplogIndex::INITIAL, current.as_u64())).await;
    assert_eq!(
        unreadable.error,
        OplogReadError::Gap {
            start: OplogIndex::INITIAL,
            end: current,
        }
    );

    oplog.stop_and_wait().await.unwrap();
    // Deletion must admit a fresh oplog generation, and dropping the
    // old generation afterwards must not evict either replacement cache entry.
    let metadata = make_agent_metadata(owned_agent_id.agent_id(), account_id, environment_id);
    let initial_entry = OplogEntry::RecoverySucceeded {
        timestamp: Timestamp::now_utc(),
    };
    let replacement = service
        .create(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            initial_entry.clone(),
            metadata.clone(),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(&oplog, &replacement));
    assert_eq!(replacement.current_oplog_index().await, OplogIndex::INITIAL);
    assert_eq!(
        replacement
            .read_exact(OplogIndex::INITIAL, 1)
            .await
            .unwrap(),
        BTreeMap::from([(OplogIndex::INITIAL, initial_entry.rounded())])
    );

    let replacement_primary = primary
        .open(
            &mut primary.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            Some(OplogIndex::INITIAL),
            metadata.clone(),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    drop(oplog);
    let reopened = service
        .open(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            Some(OplogIndex::INITIAL),
            metadata.clone(),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&replacement, &reopened));
    let reopened_primary = primary
        .open(
            &mut primary.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            Some(OplogIndex::INITIAL),
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&replacement_primary, &reopened_primary));
}

async fn deleting_worker_fences_in_flight_archive_transfers_impl(agent_mode: AgentMode) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let (append_started_tx, append_started_rx) = oneshot::channel();
    let release_append = Arc::new(Notify::new());
    let append_finished = Arc::new(Notify::new());
    let (secondary, tertiary, entry_count_limit) = match agent_mode {
        AgentMode::Durable => (
            Arc::new(BlockingArchiveService {
                inner: Arc::new(CompressedOplogArchiveService::new(
                    indexed_storage.clone(),
                    1,
                    RetryConfig::default(),
                )),
                pause_at: PausePoint::Append,
                paused: Arc::new(Mutex::new(Some(append_started_tx))),
                release: release_append.clone(),
                append_finished: append_finished.clone(),
            }) as Arc<dyn OplogArchiveService>,
            Arc::new(BlobOplogArchiveService::new(
                blob_storage.clone(),
                indexed_storage.clone(),
                2,
                RetryConfig::default(),
            )) as Arc<dyn OplogArchiveService>,
            1,
        ),
        AgentMode::Ephemeral => (
            Arc::new(CompressedOplogArchiveService::new(
                indexed_storage.clone(),
                1,
                RetryConfig::default(),
            )) as Arc<dyn OplogArchiveService>,
            Arc::new(BlockingArchiveService {
                inner: Arc::new(BlobOplogArchiveService::new(
                    blob_storage.clone(),
                    indexed_storage.clone(),
                    2,
                    RetryConfig::default(),
                )),
                pause_at: PausePoint::Append,
                paused: Arc::new(Mutex::new(Some(append_started_tx))),
                release: release_append.clone(),
                append_finished: append_finished.clone(),
            }) as Arc<dyn OplogArchiveService>,
            2,
        ),
    };
    let service = Arc::new(MultiLayerOplogService::new(
        primary,
        nev![secondary, tertiary],
        entry_count_limit,
        1,
    ));

    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 81);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let metadata = AgentMetadata {
        agent_mode,
        ..make_agent_metadata(agent_id, account_id, environment_id)
    };
    let oplog = service
        .open(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            agent_mode,
            None,
            metadata.clone(),
            default_last_known_status(),
            default_execution_status(agent_mode),
            None,
        )
        .await
        .unwrap();

    oplog.add(OplogEntry::recovery_succeeded()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    if agent_mode == AgentMode::Ephemeral {
        EphemeralOplog::try_archive(&oplog)
            .await
            .expect("ephemeral oplog must be archivable");
    }
    tokio::time::timeout(Duration::from_secs(1), append_started_rx)
        .await
        .expect("archive transfer did not start")
        .expect("archive transfer start signal dropped");

    service
        .delete(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &owned_agent_id,
            agent_mode,
            metadata.fingerprint,
            None,
        )
        .await
        .unwrap();

    let append_completed = append_finished.notified();
    release_append.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), append_completed)
            .await
            .is_err(),
        "delete did not stop the in-flight archive transfer"
    );

    assert!(
        !service.exists(&owned_agent_id, agent_mode).await.unwrap(),
        "an in-flight archive transfer recreated a deleted oplog"
    );
}

#[test]
async fn saved_executor_fence_stops_keep_alive_transfer_after_outer_handle_drops() {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let (append_started_tx, append_started_rx) = oneshot::channel();
    let release_append = Arc::new(Notify::new());
    let secondary: Arc<dyn OplogArchiveService> = Arc::new(BlockingArchiveService {
        inner: Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        )),
        pause_at: PausePoint::Append,
        paused: Arc::new(Mutex::new(Some(append_started_tx))),
        release: release_append,
        append_finished: Arc::new(Notify::new()),
    });
    let service = Arc::new(MultiLayerOplogService::new(
        primary,
        nev![secondary],
        1000,
        1,
    ));
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 82);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let inner = service
        .open(
            &mut service.lock_lifecycle(&agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    inner.add(OplogEntry::recovery_succeeded()).await.unwrap();
    inner.commit(CommitLevel::Always).await.unwrap();

    let outer: Arc<dyn Oplog> = Arc::new(RateLimitedOplog::new(
        inner.clone(),
        Arc::new(AtomicResourceEntry::new(
            u64::MAX,
            usize::MAX,
            usize::MAX,
            u64::MAX,
            u64::MAX,
        )),
        account_id,
        environment_id,
    ));
    let weak_outer = Arc::downgrade(&outer);
    let weak_inner = Arc::downgrade(&inner);
    let stale_shutdown = outer.executor_shutdown_handle();
    let shutdown = tokio_util::sync::CancellationToken::new();
    let loops = crate::services::active_agents::InvocationLoops::new(shutdown.clone());
    loops.register_owner_oplog(outer.clone());

    assert_eq!(MultiLayerOplog::try_archive(&inner).await, Ok(Some(true)));
    tokio::time::timeout(Duration::from_secs(1), append_started_rx)
        .await
        .expect("archive transfer did not start")
        .expect("archive transfer start signal dropped");
    drop(outer);
    drop(inner);
    assert!(weak_outer.upgrade().is_none());

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(1), loops.wait_for_exit())
        .await
        .expect("saved executor fence did not stop the keep-alive transfer")
        .unwrap();
    assert!(weak_inner.upgrade().is_none());

    let replacement = service
        .open(
            &mut service.lock_lifecycle(&agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    stale_shutdown.fence();
    stale_shutdown.fence();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), replacement.closed())
            .await
            .is_err(),
        "stale executor fence stopped the replacement transfer"
    );
    replacement.retire();
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Reopen {
    No,
    Yes,
    Full,
}

async fn write_after_archive_impl(use_blob: bool, reopen: Reopen) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let mut primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = if use_blob {
        Arc::new(BlobOplogArchiveService::new(
            blob_storage.clone(),
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        ))
    } else {
        Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        ))
    };
    let tertiary_layer: Arc<dyn OplogArchiveService> = if use_blob {
        Arc::new(BlobOplogArchiveService::new(
            blob_storage.clone(),
            indexed_storage.clone(),
            2,
            RetryConfig::default(),
        ))
    } else {
        Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            2,
            RetryConfig::default(),
        ))
    };
    let mut oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer.clone(), tertiary_layer.clone()],
        10,
        10,
    ));
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 83);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);

    info!("FIRST OPEN");
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    info!("FIRST OPEN DONE");

    let timestamp = Timestamp::now_utc();
    let entries: Vec<OplogEntry> = (0..100)
        .map(|i| {
            OplogEntry::Error {
                timestamp,
                entity_parent_start_index: None,
                kind: OplogErrorKind::Invocation,
                invocation_id: Some(test_invocation_id("invocation".to_string())),
                error: AgentError::Unknown(i.to_string()),
                retry_from: OplogIndex::NONE,
                retry_policy_state: None,
                retry_at: None,
                retrying_start_index: None,
            }
            .rounded()
        })
        .collect();

    let initial_oplog_idx = oplog.current_oplog_index().await;

    for entry in &entries {
        oplog.add(entry.clone()).await.unwrap();
    }
    oplog.commit(CommitLevel::Always).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;

    let primary_length = primary_oplog_service
        .open(
            &mut primary_oplog_service
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap()
        .length()
        .await
        .unwrap();
    let secondary_length = secondary_layer
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await;
    let tertiary_length = tertiary_layer
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await;

    info!("initial oplog index: {}", initial_oplog_idx);
    info!("primary_length: {}", primary_length);
    info!("secondary_length: {:?}", secondary_length);
    info!("tertiary_length: {:?}", tertiary_length);

    let oplog = if reopen == Reopen::Yes {
        drop(oplog);
        oplog_service
            .open(
                &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
                &mut OpenContext::default(),
                &owned_agent_id,
                AgentMode::Durable,
                None,
                make_agent_metadata(agent_id, account_id, environment_id),
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                None,
            )
            .await
            .unwrap()
    } else if reopen == Reopen::Full {
        drop(oplog);
        primary_oplog_service = Arc::new(
            PrimaryOplogService::new(
                indexed_storage.clone(),
                blob_storage.clone(),
                1,
                1,
                100,
                32,
                RetryConfig::default(),
            )
            .await,
        );
        oplog_service = Arc::new(MultiLayerOplogService::new(
            primary_oplog_service.clone(),
            nev![secondary_layer.clone(), tertiary_layer.clone()],
            10,
            10,
        ));
        oplog_service
            .open(
                &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
                &mut OpenContext::default(),
                &owned_agent_id,
                AgentMode::Durable,
                None,
                make_agent_metadata(agent_id, account_id, environment_id),
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                None,
            )
            .await
            .unwrap()
    } else {
        oplog
    };

    let entries: Vec<OplogEntry> = (100..1000)
        .map(|i| {
            OplogEntry::Error {
                timestamp,
                entity_parent_start_index: None,
                kind: OplogErrorKind::Invocation,
                invocation_id: Some(test_invocation_id("invocation".to_string())),
                error: AgentError::Unknown(i.to_string()),
                retry_from: OplogIndex::NONE,
                retry_policy_state: None,
                retry_at: None,
                retrying_start_index: None,
            }
            .rounded()
        })
        .collect();

    for (n, entry) in entries.iter().enumerate() {
        oplog.add(entry.clone()).await.unwrap();
        if n % 100 == 0 {
            oplog.commit(CommitLevel::Always).await.unwrap();
        }
    }
    oplog.commit(CommitLevel::Always).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;

    let primary_length = primary_oplog_service
        .open(
            &mut primary_oplog_service
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap()
        .length()
        .await
        .unwrap();
    let secondary_length = secondary_layer
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await;
    let tertiary_length = tertiary_layer
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await;

    info!("initial oplog index: {}", initial_oplog_idx);
    info!("primary_length: {}", primary_length);
    info!("secondary_length: {:?}", secondary_length);
    info!("tertiary_length: {:?}", tertiary_length);

    let oplog = if reopen == Reopen::Yes {
        drop(oplog);
        oplog_service
            .open(
                &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
                &mut OpenContext::default(),
                &owned_agent_id,
                AgentMode::Durable,
                None,
                make_agent_metadata(agent_id, account_id, environment_id),
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                None,
            )
            .await
            .unwrap()
    } else if reopen == Reopen::Full {
        drop(oplog);
        primary_oplog_service = Arc::new(
            PrimaryOplogService::new(
                indexed_storage.clone(),
                blob_storage.clone(),
                1,
                1,
                100,
                32,
                RetryConfig::default(),
            )
            .await,
        );
        oplog_service = Arc::new(MultiLayerOplogService::new(
            primary_oplog_service.clone(),
            nev![secondary_layer.clone(), tertiary_layer.clone()],
            10,
            10,
        ));
        oplog_service
            .open(
                &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
                &mut OpenContext::default(),
                &owned_agent_id,
                AgentMode::Durable,
                None,
                make_agent_metadata(agent_id, account_id, environment_id),
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                None,
            )
            .await
            .unwrap()
    } else {
        oplog
    };

    oplog
        .add(
            OplogEntry::Error {
                timestamp,
                entity_parent_start_index: None,
                kind: OplogErrorKind::Invocation,
                invocation_id: Some(test_invocation_id("invocation".to_string())),
                error: AgentError::Unknown("last".to_string()),
                retry_from: OplogIndex::NONE,
                retry_policy_state: None,
                retry_at: None,
                retrying_start_index: None,
            }
            .rounded(),
        )
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    drop(oplog);

    let entry1 = oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            OplogIndex::INITIAL,
            1,
            None,
        )
        .await
        .unwrap();
    let entry2 = oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            OplogIndex::from_u64(100),
            1,
            None,
        )
        .await
        .unwrap();
    let entry3 = oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            OplogIndex::from_u64(1000),
            1,
            None,
        )
        .await
        .unwrap();
    let entry4 = oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            OplogIndex::from_u64(1001),
            1,
            None,
        )
        .await
        .unwrap();

    assert_eq!(entry1.len(), 1);
    assert_eq!(entry2.len(), 1);
    assert_eq!(entry3.len(), 1);
    assert_eq!(entry4.len(), 1);

    assert_eq!(
        entry1.get(&OplogIndex::INITIAL).unwrap().clone(),
        OplogEntry::Error {
            timestamp,
            entity_parent_start_index: None,
            kind: OplogErrorKind::Invocation,
            invocation_id: Some(test_invocation_id("invocation".to_string())),
            error: AgentError::Unknown("0".to_string()),
            retry_from: OplogIndex::NONE,
            retry_policy_state: None,
            retry_at: None,
            retrying_start_index: None,
        }
        .rounded()
    );
    assert_eq!(
        entry2.get(&OplogIndex::from_u64(100)).unwrap().clone(),
        OplogEntry::Error {
            timestamp,
            entity_parent_start_index: None,
            kind: OplogErrorKind::Invocation,
            invocation_id: Some(test_invocation_id("invocation".to_string())),
            error: AgentError::Unknown("99".to_string()),
            retry_from: OplogIndex::NONE,
            retry_policy_state: None,
            retry_at: None,
            retrying_start_index: None,
        }
        .rounded()
    );
    assert_eq!(
        entry3.get(&OplogIndex::from_u64(1000)).unwrap().clone(),
        OplogEntry::Error {
            timestamp,
            entity_parent_start_index: None,
            kind: OplogErrorKind::Invocation,
            invocation_id: Some(test_invocation_id("invocation".to_string())),
            error: AgentError::Unknown("999".to_string()),
            retry_from: OplogIndex::NONE,
            retry_policy_state: None,
            retry_at: None,
            retrying_start_index: None,
        }
        .rounded()
    );
    assert_eq!(
        entry4.get(&OplogIndex::from_u64(1001)).unwrap().clone(),
        OplogEntry::Error {
            timestamp,
            entity_parent_start_index: None,
            kind: OplogErrorKind::Invocation,
            invocation_id: Some(test_invocation_id("invocation".to_string())),
            error: AgentError::Unknown("last".to_string()),
            retry_from: OplogIndex::NONE,
            retry_policy_state: None,
            retry_at: None,
            retrying_start_index: None,
        }
        .rounded()
    );
}

#[test]
async fn empty_layer_gets_deleted(_tracing: &Tracing) {
    empty_layer_gets_deleted_impl(false).await;
}

#[test]
async fn blob_empty_layer_gets_deleted(_tracing: &Tracing) {
    empty_layer_gets_deleted_impl(true).await;
}

async fn empty_layer_gets_deleted_impl(use_blob: bool) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = if use_blob {
        Arc::new(BlobOplogArchiveService::new(
            blob_storage.clone(),
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        ))
    } else {
        Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        ))
    };
    let tertiary_layer: Arc<dyn OplogArchiveService> = if use_blob {
        Arc::new(BlobOplogArchiveService::new(
            blob_storage.clone(),
            indexed_storage.clone(),
            2,
            RetryConfig::default(),
        ))
    } else {
        Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            2,
            RetryConfig::default(),
        ))
    };
    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer.clone(), tertiary_layer.clone()],
        10,
        10,
    ));
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 84);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);

    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    // As we add 100 entries at once, and that exceeds the limit, we expect that all entries have
    // been moved to the secondary layer. By doing this 10 more times, we end up having all entries
    // in the tertiary layer.

    for _ in 0..10 {
        let timestamp = Timestamp::now_utc();
        let entries: Vec<OplogEntry> = (0..100)
            .map(|i| {
                OplogEntry::Error {
                    timestamp,
                    entity_parent_start_index: None,
                    kind: OplogErrorKind::Invocation,
                    invocation_id: Some(test_invocation_id("invocation".to_string())),
                    error: AgentError::Unknown(i.to_string()),
                    retry_from: OplogIndex::NONE,
                    retry_policy_state: None,
                    retry_at: None,
                    retrying_start_index: None,
                }
                .rounded()
            })
            .collect();

        for entry in &entries {
            oplog.add(entry.clone()).await.unwrap();
        }
        oplog.commit(CommitLevel::Always).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    tokio::time::sleep(Duration::from_secs(1)).await;

    let primary_exists = primary_oplog_service
        .exists(&owned_agent_id, AgentMode::Durable)
        .await
        .unwrap();
    let secondary_exists = secondary_layer
        .exists(&owned_agent_id, AgentMode::Durable)
        .await
        .unwrap();
    let tertiary_exists = tertiary_layer
        .exists(&owned_agent_id, AgentMode::Durable)
        .await
        .unwrap();

    let primary_length = primary_oplog_service
        .open(
            &mut primary_oplog_service
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap()
        .length()
        .await
        .unwrap();
    let secondary_length = secondary_layer
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await;
    let tertiary_length = tertiary_layer
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await;

    info!("primary_length: {}", primary_length);
    info!("secondary_length: {:?}", secondary_length);
    info!("tertiary_length: {:?}", tertiary_length);

    assert_eq!(primary_length, 0);
    assert_eq!(secondary_length, Ok(0));
    assert_eq!(tertiary_length, Ok(1));

    // The primary key fences new creation even after all entries have been archived.
    assert!(primary_exists);
    assert!(!secondary_exists);
    assert!(tertiary_exists);
}

#[test]
async fn scheduled_archive(_tracing: &Tracing) {
    scheduled_archive_impl(false).await;
}

#[test]
async fn blob_scheduled_archive(_tracing: &Tracing) {
    scheduled_archive_impl(true).await;
}

async fn scheduled_archive_impl(use_blob: bool) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = if use_blob {
        Arc::new(BlobOplogArchiveService::new(
            blob_storage.clone(),
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        ))
    } else {
        Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            1,
            RetryConfig::default(),
        ))
    };
    let tertiary_layer: Arc<dyn OplogArchiveService> = if use_blob {
        Arc::new(BlobOplogArchiveService::new(
            blob_storage.clone(),
            indexed_storage.clone(),
            2,
            RetryConfig::default(),
        ))
    } else {
        Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            2,
            RetryConfig::default(),
        ))
    };
    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer.clone(), tertiary_layer.clone()],
        1000, // no transfer will occur by reaching limit in this test
        10,
    ));
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 85);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);

    let timestamp = Timestamp::now_utc();
    let entries: Vec<OplogEntry> = (0..100)
        .map(|i| {
            OplogEntry::Error {
                timestamp,
                entity_parent_start_index: None,
                kind: OplogErrorKind::Invocation,
                invocation_id: Some(test_invocation_id("invocation".to_string())),
                error: AgentError::Unknown(i.to_string()),
                retry_from: OplogIndex::NONE,
                retry_policy_state: None,
                retry_at: None,
                retrying_start_index: None,
            }
            .rounded()
        })
        .collect();

    // Adding 100 entries to the primary oplog, schedule archive and immediately drop the oplog
    let archive_result = {
        let oplog = oplog_service
            .open(
                &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
                &mut OpenContext::default(),
                &owned_agent_id,
                AgentMode::Durable,
                None,
                make_agent_metadata(agent_id, account_id, environment_id),
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                None,
            )
            .await
            .unwrap();
        for entry in &entries {
            oplog.add(entry.clone()).await.unwrap();
        }
        oplog.commit(CommitLevel::Always).await.unwrap();

        let result = MultiLayerOplog::try_archive(&oplog).await;
        drop(oplog);
        result
    };

    let last_oplog_index_1 = oplog_service
        .get_last_index(&owned_agent_id, AgentMode::Durable, None)
        .await;

    tokio::time::sleep(Duration::from_secs(2)).await;

    let primary_length = primary_oplog_service
        .open(
            &mut primary_oplog_service
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap()
        .length()
        .await
        .unwrap();
    let secondary_length = secondary_layer
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await;
    let tertiary_length = tertiary_layer
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await;

    info!("primary_length: {}", primary_length);
    info!("secondary_length: {:?}", secondary_length);
    info!("tertiary_length: {:?}", tertiary_length);

    assert_eq!(primary_length, 0);
    assert_eq!(secondary_length, Ok(1));
    assert_eq!(tertiary_length, Ok(0));
    assert_eq!(archive_result, Ok(Some(true)));

    let last_oplog_index_2 = oplog_service
        .get_last_index(&owned_agent_id, AgentMode::Durable, None)
        .await;

    assert_eq!(last_oplog_index_1, last_oplog_index_2);

    // Calling archive again
    let archive_result2 = {
        let oplog = oplog_service
            .open(
                &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
                &mut OpenContext::default(),
                &owned_agent_id,
                AgentMode::Durable,
                None,
                make_agent_metadata(agent_id, account_id, environment_id),
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                None,
            )
            .await
            .unwrap();
        let result = MultiLayerOplog::try_archive(&oplog).await;
        drop(oplog);
        result
    };

    tokio::time::sleep(Duration::from_secs(2)).await;

    let primary_length = primary_oplog_service
        .open(
            &mut primary_oplog_service
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap()
        .length()
        .await
        .unwrap();
    let secondary_length = secondary_layer
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await;
    let tertiary_length = tertiary_layer
        .open(
            &owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await;

    info!("primary_length 2: {}", primary_length);
    info!("secondary_length 2: {:?}", secondary_length);
    info!("tertiary_length 2: {:?}", tertiary_length);

    assert_eq!(primary_length, 0);
    assert_eq!(secondary_length, Ok(0));
    assert_eq!(tertiary_length, Ok(1));
    // Queued transfers request one follow-up because their asynchronous result is not yet known.
    assert_eq!(archive_result2, Ok(Some(true)));

    let last_oplog_index_3 = oplog_service
        .get_last_index(&owned_agent_id, AgentMode::Durable, None)
        .await;

    assert_eq!(last_oplog_index_2, last_oplog_index_3);
}

#[test]
async fn multilayer_scan_for_type(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = Arc::new(
        CompressedOplogArchiveService::new(indexed_storage.clone(), 1, RetryConfig::default()),
    );
    let tertiary_layer: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        indexed_storage.clone(),
        2,
        RetryConfig::default(),
    ));

    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer.clone(), tertiary_layer.clone()],
        1000, // no transfer will occur by reaching limit in this test
        10,
    ));
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();

    // Adding some workers
    let mut primary_workers = Vec::new();
    let mut secondary_workers = Vec::new();
    let mut tertiary_workers = Vec::new();
    for i in 0..100 {
        let agent_id = crate::test_agent_id(&format!("worker-{i}"));
        let create_entry = create_test_entry(
            agent_id,
            AgentMode::Durable,
            ComponentRevision::new(1).unwrap(),
            environment_id,
            account_id,
            Uuid::new_v4(),
        );

        let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
        let oplog = oplog_service
            .create(
                &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
                &mut OpenContext::default(),
                &owned_agent_id,
                AgentMode::Durable,
                create_entry,
                make_agent_metadata(agent_id, account_id, environment_id),
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                None,
            )
            .await
            .unwrap();

        debug!("Created {agent_id}");
        match i % 3 {
            0 => primary_workers.push(agent_id),
            1 => {
                secondary_workers.push(agent_id);
                debug!("Archiving {agent_id} to secondary layer");
                MultiLayerOplog::try_archive_blocking(&oplog).await.unwrap();

                if i % 2 == 1 {
                    debug!("Adding more oplog entries to primary");
                    oplog
                        .add_and_commit(OplogEntry::log(
                            None,
                            LogLevel::Debug,
                            "test".to_string(),
                            "test".to_string(),
                            None,
                        ))
                        .await
                        .unwrap();
                }
            }
            2 => {
                tertiary_workers.push(agent_id);
                debug!("Archiving {agent_id} to secondary layer");
                let r = MultiLayerOplog::try_archive_blocking(&oplog).await;

                if i % 2 == 1 {
                    debug!(
                        "Adding more oplog entries to primary going to be moved to the secondary layer"
                    );
                    oplog
                        .add_and_commit(OplogEntry::log(
                            None,
                            LogLevel::Debug,
                            "test".to_string(),
                            "test".to_string(),
                            None,
                        ))
                        .await
                        .unwrap();
                }

                debug!("[{r:?}] => archiving {agent_id} to tertiary layer");
                MultiLayerOplog::try_archive_blocking(&oplog).await.unwrap();

                if i % 2 == 1 {
                    debug!("Adding more oplog entries to primary");
                    oplog
                        .add_and_commit(OplogEntry::log(
                            None,
                            LogLevel::Debug,
                            "test".to_string(),
                            "test".to_string(),
                            None,
                        ))
                        .await
                        .unwrap();
                }
            }
            _ => unreachable!(),
        }
    }

    debug!(
        "Created {}/{}/{} workers, waiting for background processes",
        primary_workers.len(),
        secondary_workers.len(),
        tertiary_workers.len()
    );
    tokio::time::sleep(Duration::from_secs(2)).await;

    let mut cursor = ScanCursor::default();
    let mut result = Vec::new();
    let mut examined = 0;
    let page_size = 10;
    loop {
        let page = oplog_service
            .scan_for_type(&environment_id, test_type_id(), None, cursor, page_size)
            .await
            .unwrap();
        debug!(
            "Got {} elements, new cursor is {}",
            page.agent_ids.len(),
            page.cursor
        );
        assert!(page.examined_keys >= page.agent_ids.len() as u64);
        result.extend(page.agent_ids);
        examined += page.examined_keys;
        if page.cursor.is_finished() {
            break;
        } else {
            cursor = page.cursor;
        }
    }

    assert_eq!(result.len(), 100);
    // The archived agents with an odd index also have a primary tail. The primary scan examines
    // their keys and leaves them to the archive scan, and both scans count them.
    let with_primary_tail = (0..100).filter(|i| i % 3 != 0 && i % 2 == 1).count() as u64;
    assert!(
        examined >= 100 + with_primary_tail,
        "the scan examined {examined} keys for 100 agents, {with_primary_tail} of them in two layers"
    );
}

#[test]
async fn multilayer_scan_propagates_lower_layer_exists_failure(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed_storage,
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let lower_manifests = Arc::new(ReadCountingIndexedStorage::new());
    let lower: Arc<dyn OplogArchiveService> = Arc::new(blob_archive(
        lower_manifests.clone(),
        Arc::new(InMemoryBlobStorage::new()),
        1,
    ));
    let service = MultiLayerOplogService::new(primary, nev![lower], 100, 10);
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 86);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    service
        .create(
            &mut service.lock_lifecycle(&agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            create_test_entry(
                agent_id,
                AgentMode::Durable,
                ComponentRevision::new(1).unwrap(),
                environment_id,
                account_id,
                Uuid::new_v4(),
            ),
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap()
        .commit(CommitLevel::Always)
        .await
        .unwrap();
    lower_manifests.fail_next_exists();

    let error = service
        .scan_for_type(
            &environment_id,
            test_type_id(),
            Some(AgentMode::Durable),
            ScanCursor::default(),
            10,
        )
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("injected indexed exists failure")
    );
}

/// Ephemeral workers in a multi-layer oplog service live only in the lower
/// (archive) layers - the multi-layer service writes their create entry straight
/// to the first lower layer rather than to the primary. This test verifies that
/// `scan_for_type` discovers such ephemeral workers through the archive-only
/// lower-layer scan path and that mode filtering is honored across layers.
#[test]
async fn multilayer_scan_for_type_ephemeral(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(ReadCountingBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = Arc::new(
        CompressedOplogArchiveService::new(indexed_storage.clone(), 1, RetryConfig::default()),
    );
    let tertiary_layer: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        indexed_storage.clone(),
        2,
        RetryConfig::default(),
    ));

    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer.clone(), tertiary_layer.clone()],
        // High entry-count limit so no background transfer between lower layers
        // happens during the test - the ephemeral workers stay in the first
        // lower (archive) layer.
        1000,
        10,
    ));
    let _scheduler = sealed_scan::attach(
        oplog_service.as_ref(),
        indexed_storage,
        blob_storage.clone(),
    );

    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();

    let create_worker = async |mode: AgentMode, name: String| -> OwnedAgentId {
        let agent_id = crate::test_agent_id(&name);
        let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
        let create_entry = create_test_entry(
            agent_id,
            mode,
            ComponentRevision::new(1).unwrap(),
            environment_id,
            account_id,
            Uuid::now_v7(),
        );
        let oplog = oplog_service
            .create(
                &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
                &mut OpenContext::default(),
                &owned_agent_id,
                mode,
                create_entry,
                make_agent_metadata(agent_id, account_id, environment_id),
                default_last_known_status(),
                default_execution_status(mode),
                None,
            )
            .await
            .unwrap();
        oplog.commit(CommitLevel::Always).await.unwrap();
        owned_agent_id
    };

    let mut durable = Vec::new();
    for i in 0..20 {
        durable.push(create_worker(AgentMode::Durable, format!("dur-{i}")).await);
    }
    let mut ephemeral = Vec::new();
    for i in 0..20 {
        ephemeral.push(create_worker(AgentMode::Ephemeral, format!("eph-{i}")).await);
    }
    for (mode, ids) in [
        (AgentMode::Durable, &mut durable),
        (AgentMode::Ephemeral, &mut ephemeral),
    ] {
        let id = OwnedAgentId::new(
            environment_id,
            &crate::test_agent_id(&format!("sealed-{mode:?}")),
        );
        sealed_scan::seed(blob_storage.as_ref(), &id, mode).await;
        ids.push(id);
    }

    // Give any background processes a chance to settle.
    tokio::time::sleep(Duration::from_secs(2)).await;

    let drain = async |modes: Option<AgentMode>| {
        blob_storage.reset();
        let mut cursor = ScanCursor::default();
        let mut acc: Vec<OwnedAgentId> = Vec::new();
        // Use a small page size so pagination crosses layers and mode boundaries.
        let page_size = 7;
        loop {
            let ScanPage {
                cursor: next_cursor,
                agent_ids: ids,
                ..
            } = oplog_service
                .scan_for_type(&environment_id, test_type_id(), modes, cursor, page_size)
                .await
                .unwrap();
            acc.extend(ids);
            if next_cursor.is_finished() {
                break;
            }
            cursor = next_cursor;
        }
        sealed_scan::assert_listing_only(&blob_storage, modes);
        acc.sort_by_key(|a| a.agent_id);
        acc
    };

    let mut expected_durable = durable.clone();
    expected_durable.sort_by_key(|a| a.agent_id);
    let mut expected_ephemeral = ephemeral.clone();
    expected_ephemeral.sort_by_key(|a| a.agent_id);
    let mut expected_both: Vec<OwnedAgentId> = durable.into_iter().chain(ephemeral).collect();
    expected_both.sort_by_key(|a| a.agent_id);

    assert_eq!(drain(Some(AgentMode::Ephemeral)).await, expected_ephemeral);
    assert_eq!(drain(Some(AgentMode::Durable)).await, expected_durable);
    assert_eq!(drain(None).await, expected_both);
}

/// Reproducer for the oplog unique key violation panic during recovery.
///
/// The race is in `OpenOplogs::get_or_open`: when two tasks concurrently call
/// it for the same worker_id, both can observe `entry.initial == true` and both
/// execute `decrement_strong_count`. This can over-decrement the Arc refcount,
/// causing premature drop, the Weak becoming un-upgradeable, cache eviction,
/// and creation of a **second** oplog instance for the same worker. Two instances
/// means two independent `last_committed_idx` counters, leading to duplicate
/// INSERT attempts and a unique key violation in SQLite.
#[test]
async fn concurrent_get_or_open_does_not_cause_unique_key_violation(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().expect("Cannot create temp dir");
    let database = tempdir
        .path()
        .join("indexed.db")
        .to_string_lossy()
        .into_owned();
    let config = golem_common::config::DbSqliteConfig {
        database,
        max_connections: 10,
        foreign_keys: false,
    };
    let indexed_storage: Arc<dyn IndexedStorage + Send + Sync> = Arc::new(
        SqliteIndexedStorage::configured(&config, 3, 3)
            .await
            .unwrap(),
    );
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage,
            blob_storage,
            100,
            100,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );

    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let worker_id = AgentId::from_parts(7, 87);
    let owned_agent_id = OwnedAgentId::new(environment_id, &worker_id);

    // First, create the oplog with an initial entry so it exists in SQLite
    let initial_oplog = oplog_service
        .create(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            OplogEntry::grow_memory(1),
            make_agent_metadata(worker_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    initial_oplog.commit(CommitLevel::Always).await.unwrap();
    drop(initial_oplog);

    // Wait for the weak reference to become invalid so the cache entry is evicted
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Now simulate the race: many concurrent tasks open the same oplog and write to it.
    // This exercises the `initial` flag race in `get_or_open`.
    // If two tasks get different oplog instances due to the race, they'll have
    // independent `last_committed_idx` counters and produce duplicate ids on INSERT,
    // triggering SQLite's UNIQUE constraint violation.
    let num_tasks = 20;
    let num_iterations = 50;
    let barrier = Arc::new(tokio::sync::Barrier::new(num_tasks));
    let failure_count = Arc::new(std::sync::atomic::AtomicU32::new(0));

    let mut handles = Vec::new();
    for _task_id in 0..num_tasks {
        let oplog_service = oplog_service.clone();
        let owned_agent_id = owned_agent_id.clone();
        let barrier = barrier.clone();
        let _failure_count = failure_count.clone();

        handles.push(tokio::spawn(async move {
            for _iteration in 0..num_iterations {
                // Synchronize all tasks to maximize contention on get_or_open
                barrier.wait().await;

                let oplog = oplog_service
                    .open(
                        &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
                        &mut OpenContext::default(),
                        &owned_agent_id,
                        AgentMode::Durable,
                        None,
                        make_agent_metadata(worker_id, account_id, environment_id),
                        default_last_known_status(),
                        default_execution_status(AgentMode::Durable),
                        None,
                    )
                    .await
                    .unwrap();

                // Each task adds an entry and commits. If two tasks ended up with
                // different oplog instances (due to the get_or_open race), they'll
                // have independent last_committed_idx and produce duplicate ids,
                // causing a unique key violation on commit.
                oplog.add(OplogEntry::suspend()).await.unwrap();
                // `add` is fallible now: commit can panic on unique key violation;
                // we use the Oplog trait method directly and let it propagate.
                oplog.commit(CommitLevel::Always).await.unwrap();

                tokio::task::yield_now().await;
            }
        }));
    }

    for handle in handles {
        match handle.await {
            Ok(()) => {}
            Err(e) => {
                if e.is_panic() {
                    let panic_msg = if let Some(s) = e.into_panic().downcast_ref::<String>() {
                        s.clone()
                    } else {
                        "unknown panic".to_string()
                    };
                    if panic_msg.contains("unique key violation")
                        || panic_msg.contains("Key already exists")
                        || panic_msg.contains("UNIQUE constraint failed")
                    {
                        failure_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    } else {
                        panic!("Unexpected panic: {panic_msg}");
                    }
                }
            }
        }
    }

    let failures = failure_count.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        failures, 0,
        "Got {failures} unique key violations from concurrent oplog access — \
         the get_or_open initial flag race caused duplicate oplog instances"
    );
}

// ---------------------------------------------------------------------------
// Scan cursor encoding and phase transitions
// ---------------------------------------------------------------------------

#[test]
fn scan_cursor_initial_state_starts_in_durable_mode() {
    let state = decode_scan_cursor(&ScanCursor::default(), None).unwrap();
    assert_eq!(state.layer, 0);
    assert_eq!(state.mode, AgentMode::Durable);
    assert_eq!(state.resume, None);
}

#[test]
fn scan_cursor_round_trips_marker_resume() {
    let cursor = next_scan_cursor(
        OplogScanState {
            layer: 2,
            mode: AgentMode::Durable,
            resume: None,
        },
        None,
        Some(ScanResume::Marker("agent-key".to_string())),
    )
    .unwrap();

    assert!(cursor.as_str().starts_with(SCAN_CURSOR_PREFIX));
    assert_eq!(
        decode_scan_cursor(&cursor, None).unwrap(),
        OplogScanState {
            layer: 2,
            mode: AgentMode::Durable,
            resume: Some(ScanResume::Marker("agent-key".to_string())),
        }
    );
}

#[test]
fn scan_cursor_decodes_fixed_wire_format_fixtures() {
    let fixtures = [
        (
            "gsc1_eyJsYXllciI6MCwibW9kZSI6IkR1cmFibGUiLCJyZXN1bWUiOnsidHlwZSI6Im1hcmtlciIsInZhbHVlIjoiYWdlbnQta2V5In19",
            OplogScanState {
                layer: 0,
                mode: AgentMode::Durable,
                resume: Some(ScanResume::Marker("agent-key".to_string())),
            },
        ),
        (
            "gsc1_eyJsYXllciI6MiwibW9kZSI6IkVwaGVtZXJhbCIsInJlc3VtZSI6eyJ0eXBlIjoiY3Vyc29yIiwidmFsdWUiOjE3fX0",
            OplogScanState {
                layer: 2,
                mode: AgentMode::Ephemeral,
                resume: Some(ScanResume::Cursor(17)),
            },
        ),
        (
            "gsc1_eyJsYXllciI6MSwibW9kZSI6IkR1cmFibGUiLCJyZXN1bWUiOm51bGx9",
            OplogScanState {
                layer: 1,
                mode: AgentMode::Durable,
                resume: None,
            },
        ),
    ];

    for (token, expected) in fixtures {
        assert_eq!(
            encode_scan_cursor(expected.clone()).unwrap().as_str(),
            token
        );
        assert_eq!(
            decode_scan_cursor(&ScanCursor::new(token.to_string()), None).unwrap(),
            expected
        );
    }
}

#[test]
fn scan_cursor_durable_completion_advances_to_ephemeral() {
    let cursor = next_scan_cursor(
        OplogScanState {
            layer: 1,
            mode: AgentMode::Durable,
            resume: Some(ScanResume::Cursor(17)),
        },
        None,
        None,
    )
    .unwrap();

    assert_eq!(
        decode_scan_cursor(&cursor, None).unwrap(),
        OplogScanState {
            layer: 1,
            mode: AgentMode::Ephemeral,
            resume: None,
        }
    );
}

#[test]
fn scan_cursor_single_or_ephemeral_mode_completion_is_terminal() {
    for (mode, modes) in [
        (AgentMode::Durable, Some(AgentMode::Durable)),
        (AgentMode::Ephemeral, Some(AgentMode::Ephemeral)),
        (AgentMode::Ephemeral, None),
    ] {
        let cursor = next_scan_cursor(
            OplogScanState {
                layer: 0,
                mode,
                resume: None,
            },
            modes,
            None,
        )
        .unwrap();
        assert!(cursor.is_finished());
    }
}

#[test]
fn scan_cursor_rejects_malformed_and_mode_mismatched_tokens() {
    for cursor in [
        ScanCursor::new("0/123".to_string()),
        ScanCursor::new("gsc1_%%%".to_string()),
        ScanCursor::new("gsc1_e30".to_string()),
    ] {
        assert!(decode_scan_cursor(&cursor, None).is_err());
    }

    let cursor = first_scan_cursor(0, Some(AgentMode::Ephemeral)).unwrap();
    assert!(decode_scan_cursor(&cursor, Some(AgentMode::Durable)).is_err());
}

#[test]
async fn oplog_services_reject_invalid_cursor_layers(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let compressed: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        indexed_storage.clone(),
        1,
        RetryConfig::default(),
    ));
    let blob = Arc::new(BlobOplogArchiveService::new(
        blob_storage,
        indexed_storage,
        2,
        RetryConfig::default(),
    ));
    let multilayer = MultiLayerOplogService::new(
        primary.clone(),
        nev![compressed, blob as Arc<dyn OplogArchiveService>],
        1000,
        10,
    );
    let environment_id = EnvironmentId::new();

    let layer_one = first_scan_cursor(1, Some(AgentMode::Durable)).unwrap();
    assert!(matches!(
        primary
            .scan_for_type(
                &environment_id,
                test_type_id(),
                Some(AgentMode::Durable),
                layer_one,
                1,
            )
            .await,
        Err(WorkerExecutorError::InvalidRequest { .. })
    ));

    let last_valid_layer = first_scan_cursor(2, Some(AgentMode::Durable)).unwrap();
    multilayer
        .scan_for_type(
            &environment_id,
            test_type_id(),
            Some(AgentMode::Durable),
            last_valid_layer,
            1,
        )
        .await
        .unwrap();
    let invalid_layer = first_scan_cursor(3, Some(AgentMode::Durable)).unwrap();
    assert!(matches!(
        multilayer
            .scan_for_type(
                &environment_id,
                test_type_id(),
                Some(AgentMode::Durable),
                invalid_layer,
                1,
            )
            .await,
        Err(WorkerExecutorError::InvalidRequest { .. })
    ));
}

// ---------------------------------------------------------------------------
// Step 8: Durable / ephemeral oplog isolation
// ---------------------------------------------------------------------------

#[test]
async fn durable_and_ephemeral_oplogs_are_isolated_for_same_agent_id(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let oplog_service = PrimaryOplogService::new(
        indexed_storage,
        blob_storage,
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;

    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 88);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);

    let durable_create = create_test_entry(
        agent_id,
        AgentMode::Durable,
        ComponentRevision::new(1).unwrap(),
        environment_id,
        account_id,
        Uuid::now_v7(),
    )
    .rounded();
    let ephemeral_create = create_test_entry(
        agent_id,
        AgentMode::Ephemeral,
        ComponentRevision::new(2).unwrap(),
        environment_id,
        account_id,
        Uuid::now_v7(),
    )
    .rounded();

    let durable_oplog = oplog_service
        .create(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            durable_create.clone(),
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    let ephemeral_oplog = oplog_service
        .create(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Ephemeral,
            ephemeral_create.clone(),
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            None,
        )
        .await
        .unwrap();
    durable_oplog.commit(CommitLevel::Always).await.unwrap();
    ephemeral_oplog.commit(CommitLevel::Always).await.unwrap();

    // Both namespaces report the oplog exists, independently.
    assert!(
        oplog_service
            .exists(&owned_agent_id, AgentMode::Durable)
            .await
            .unwrap()
    );
    assert!(
        oplog_service
            .exists(&owned_agent_id, AgentMode::Ephemeral)
            .await
            .unwrap()
    );

    // Each namespace returns its own initial entry, not the other's.
    let durable_first = oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Durable,
            OplogIndex::INITIAL,
            1,
            None,
        )
        .await
        .unwrap()
        .into_values()
        .next()
        .expect("expected one durable entry");
    let ephemeral_first = oplog_service
        .read_exact(
            &owned_agent_id,
            AgentMode::Ephemeral,
            OplogIndex::INITIAL,
            1,
            None,
        )
        .await
        .unwrap()
        .into_values()
        .next()
        .expect("expected one ephemeral entry");
    assert_eq!(durable_first, durable_create);
    assert_eq!(ephemeral_first, ephemeral_create);
    assert_ne!(durable_first, ephemeral_first);

    // Deleting one namespace must not affect the other.
    oplog_service
        .delete(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &owned_agent_id,
            AgentMode::Durable,
            match &durable_create {
                OplogEntry::Create { parameters, .. } => AgentFingerprint(parameters.instance_id),
                _ => unreachable!(),
            },
            None,
        )
        .await
        .unwrap();
    assert!(
        !oplog_service
            .exists(&owned_agent_id, AgentMode::Durable)
            .await
            .unwrap()
    );
    assert!(
        oplog_service
            .exists(&owned_agent_id, AgentMode::Ephemeral)
            .await
            .unwrap()
    );
}

// ---------------------------------------------------------------------------
// Step 8: Multi-mode scan_for_type pagination
// ---------------------------------------------------------------------------

async fn make_workers(
    oplog_service: &PrimaryOplogService,
    environment_id: EnvironmentId,
    account_id: AccountId,
    mode: AgentMode,
    n: usize,
    name_prefix: &str,
) -> Vec<OwnedAgentId> {
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let agent_id = crate::test_agent_id(&format!("{name_prefix}-{i}"));
        let create_entry = create_test_entry(
            agent_id,
            mode,
            ComponentRevision::new(1).unwrap(),
            environment_id,
            account_id,
            Uuid::now_v7(),
        );
        let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
        let oplog = oplog_service
            .create(
                &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
                &mut OpenContext::default(),
                &owned_agent_id,
                mode,
                create_entry,
                make_agent_metadata(agent_id, account_id, environment_id),
                default_last_known_status(),
                default_execution_status(mode),
                None,
            )
            .await
            .unwrap();
        oplog.commit(CommitLevel::Always).await.unwrap();
        out.push(owned_agent_id);
    }
    out
}

#[test]
async fn scan_for_type_only_returns_matching_mode_when_specified(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(ReadCountingBlobStorage::new());
    let oplog_service = PrimaryOplogService::new(
        indexed_storage.clone(),
        blob_storage.clone(),
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;

    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();

    let mut durable = make_workers(
        &oplog_service,
        environment_id,
        account_id,
        AgentMode::Durable,
        3,
        "dur",
    )
    .await;
    let mut ephemeral = make_workers(
        &oplog_service,
        environment_id,
        account_id,
        AgentMode::Ephemeral,
        4,
        "eph",
    )
    .await;

    let lower: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        indexed_storage.clone(),
        0,
        RetryConfig::default(),
    ));
    let oplog_service = MultiLayerOplogService::new(Arc::new(oplog_service), nev![lower], 1000, 10);
    let _scheduler = sealed_scan::attach(&oplog_service, indexed_storage, blob_storage.clone());
    for (mode, ids) in [
        (AgentMode::Durable, &mut durable),
        (AgentMode::Ephemeral, &mut ephemeral),
    ] {
        let id = OwnedAgentId::new(
            environment_id,
            &crate::test_agent_id(&format!("sealed-{mode:?}")),
        );
        sealed_scan::seed(blob_storage.as_ref(), &id, mode).await;
        ids.push(id);
    }

    let drain = async |modes: Option<AgentMode>| {
        blob_storage.reset();
        let mut cursor = ScanCursor::default();
        let mut acc: Vec<OwnedAgentId> = Vec::new();
        loop {
            let ScanPage {
                cursor: next_cursor,
                agent_ids: ids,
                ..
            } = oplog_service
                .scan_for_type(&environment_id, test_type_id(), modes, cursor, 100)
                .await
                .unwrap();
            acc.extend(ids);
            if next_cursor.is_finished() {
                break;
            }
            cursor = next_cursor;
        }
        sealed_scan::assert_listing_only(&blob_storage, modes);
        acc.sort_by_key(|a| a.agent_id);
        acc
    };

    let mut expected_durable = durable.clone();
    expected_durable.sort_by_key(|a| a.agent_id);
    let mut expected_ephemeral = ephemeral.clone();
    expected_ephemeral.sort_by_key(|a| a.agent_id);
    let mut expected_both: Vec<OwnedAgentId> = durable.into_iter().chain(ephemeral).collect();
    expected_both.sort_by_key(|a| a.agent_id);

    assert_eq!(drain(Some(AgentMode::Durable)).await, expected_durable);
    assert_eq!(drain(Some(AgentMode::Ephemeral)).await, expected_ephemeral);
    assert_eq!(drain(None).await, expected_both);
}

#[test]
async fn scan_for_type_paginates_across_mode_boundary(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let oplog_service = PrimaryOplogService::new(
        indexed_storage,
        blob_storage,
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;

    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();

    let durable = make_workers(
        &oplog_service,
        environment_id,
        account_id,
        AgentMode::Durable,
        7,
        "dur",
    )
    .await;
    let ephemeral = make_workers(
        &oplog_service,
        environment_id,
        account_id,
        AgentMode::Ephemeral,
        5,
        "eph",
    )
    .await;
    let total = durable.len() + ephemeral.len();

    // Use a very small page size so pagination must cross the durable→ephemeral boundary.
    let page_size = 3u64;
    let mut cursor = ScanCursor::default();
    let mut all_ids: Vec<OwnedAgentId> = Vec::new();
    let mut iterations = 0;
    let mut saw_ephemeral_phase = false;
    let mut saw_durable_phase = false;
    loop {
        iterations += 1;
        // The cursor passed in must encode the active mode for the next page.
        match decode_scan_cursor(&cursor, None).unwrap().mode {
            AgentMode::Durable => saw_durable_phase = true,
            AgentMode::Ephemeral => saw_ephemeral_phase = true,
        }

        let ScanPage {
            cursor: next_cursor,
            agent_ids: ids,
            ..
        } = oplog_service
            .scan_for_type(&environment_id, test_type_id(), None, cursor, page_size)
            .await
            .unwrap();

        // Each page is bounded by the storage backend's contract; we never get
        // more than `page_size` items per page from PrimaryOplogService.
        assert!(
            ids.len() as u64 <= page_size,
            "page returned {} > {page_size} items",
            ids.len()
        );

        all_ids.extend(ids);

        if next_cursor.is_finished() {
            break;
        }
        cursor = next_cursor;

        // Defensive: prevent runaway loops if pagination is broken.
        assert!(
            iterations < (total as u64) + 4,
            "pagination did not terminate after {iterations} iterations"
        );
    }

    // Both phases must have been visited at least once during the scan.
    assert!(saw_durable_phase, "durable scanning phase never observed");
    assert!(
        saw_ephemeral_phase,
        "ephemeral scanning phase never observed"
    );

    // No duplicates across pages and no losses.
    let mut sorted = all_ids.clone();
    sorted.sort_by_key(|a| a.agent_id);
    sorted.dedup();
    assert_eq!(sorted.len(), all_ids.len(), "scan produced duplicate ids");
    assert_eq!(all_ids.len(), total);

    let mut expected: Vec<OwnedAgentId> = durable.into_iter().chain(ephemeral).collect();
    expected.sort_by_key(|a| a.agent_id);
    let mut got = all_ids;
    got.sort_by_key(|a| a.agent_id);
    assert_eq!(got, expected);
}

#[test]
async fn scan_for_type_with_no_workers_terminates_immediately(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let oplog_service = PrimaryOplogService::new(
        indexed_storage,
        blob_storage,
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;

    let environment_id = EnvironmentId::new();

    let mut cursor = ScanCursor::default();
    let mut iterations = 0;
    loop {
        iterations += 1;
        let ScanPage {
            cursor: next_cursor,
            agent_ids: ids,
            ..
        } = oplog_service
            .scan_for_type(&environment_id, test_type_id(), None, cursor, 10)
            .await
            .unwrap();
        assert!(ids.is_empty());
        if next_cursor.is_finished() {
            break;
        }
        cursor = next_cursor;
        // Even with both-modes scanning the empty case must finish quickly:
        // it should take at most one extra iteration to advance past the
        // empty durable phase into the ephemeral phase, and one more to
        // observe ephemeral is also empty.
        assert!(
            iterations < 4,
            "empty scan did not terminate within 3 iterations"
        );
    }
}

#[test]
async fn owned_payload_upload_preserves_allocation_at_inline_threshold_and_roundtrips(
    _tracing: &Tracing,
) {
    let inline = vec![1_u8; 64];
    let max_payload_size = serialize(&inline).unwrap().len();
    let external = vec![2_u8; 65];
    assert!(serialize(&external).unwrap().len() > max_payload_size);

    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let oplog_service = PrimaryOplogService::new(
        indexed_storage,
        blob_storage,
        1,
        1,
        max_payload_size,
        32,
        RetryConfig::default(),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 89);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let inline_ptr = inline.as_ptr();
    let inline_without_cache = match oplog.upload_payload_owned(inline).await.unwrap() {
        OplogPayload::SerializedInline {
            bytes,
            cached: Some(cached),
        } => {
            assert_eq!(cached.as_ptr(), inline_ptr);
            OplogPayload::SerializedInline {
                bytes,
                cached: None,
            }
        }
        other => panic!("expected an inline payload with a cache, got {other:?}"),
    };

    let external_ptr = external.as_ptr();
    let external_without_cache = match oplog.upload_payload_owned(external).await.unwrap() {
        OplogPayload::External {
            payload_id,
            md5_hash,
            cached: Some(cached),
        } => {
            assert_eq!(cached.as_ptr(), external_ptr);
            OplogPayload::External {
                payload_id,
                md5_hash,
                cached: None,
            }
        }
        other => panic!("expected an external payload with a cache, got {other:?}"),
    };

    let reopened = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        reopened
            .download_payload::<Vec<u8>>(inline_without_cache)
            .await
            .unwrap(),
        vec![1_u8; 64]
    );
    assert_eq!(
        reopened
            .download_payload::<Vec<u8>>(external_without_cache)
            .await
            .unwrap(),
        vec![2_u8; 65]
    );
}

#[test]
async fn owned_snapshot_payloads_persist_and_replay_across_inline_threshold(_tracing: &Tracing) {
    let inline = vec![3_u8; 64];
    let inline_ptr = inline.as_ptr();
    let max_payload_size = serialize(&inline).unwrap().len();
    let external = vec![4_u8; 65];
    let external_ptr = external.as_ptr();
    assert!(serialize(&external).unwrap().len() > max_payload_size);

    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let oplog_service = PrimaryOplogService::new(
        indexed_storage,
        blob_storage,
        1,
        1,
        max_payload_size,
        32,
        RetryConfig::default(),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 90);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let inline_description = oplog
        .create_snapshot_based_update_description(
            ComponentRevision::new(2).unwrap(),
            inline,
            "application/inline".to_string(),
            None,
        )
        .await
        .unwrap();
    let UpdateDescription::SnapshotBased {
        payload:
            OplogPayload::SerializedInline {
                cached: Some(cached),
                ..
            },
        ..
    } = &inline_description
    else {
        panic!("payload at the size threshold must be stored inline")
    };
    assert_eq!(cached.as_ptr(), inline_ptr);

    let external_description = oplog
        .create_snapshot_based_update_description(
            ComponentRevision::new(3).unwrap(),
            external,
            "application/external".to_string(),
            None,
        )
        .await
        .unwrap();
    let UpdateDescription::SnapshotBased {
        payload: OplogPayload::External {
            cached: Some(cached),
            ..
        },
        ..
    } = &external_description
    else {
        panic!("payload above the size threshold must be stored externally")
    };
    assert_eq!(cached.as_ptr(), external_ptr);

    let inline_index = oplog
        .add(OplogEntry::PendingUpdate {
            timestamp: Timestamp::now_utc(),
            description: inline_description,
            update_attempt_index: None,
            requester: Box::new(golem_common::model::caller::Caller::anonymous()),
        })
        .await
        .unwrap();
    let external_index = oplog
        .add(OplogEntry::PendingUpdate {
            timestamp: Timestamp::now_utc(),
            description: external_description,
            update_attempt_index: None,
            requester: Box::new(golem_common::model::caller::Caller::anonymous()),
        })
        .await
        .unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    let persisted = oplog_service
        .read_exact(&owned_agent_id, AgentMode::Durable, inline_index, 2, None)
        .await
        .unwrap();
    let inline_description = match persisted.get(&inline_index).unwrap() {
        OplogEntry::PendingUpdate {
            description:
                UpdateDescription::SnapshotBased {
                    payload: OplogPayload::SerializedInline { cached: None, .. },
                    ..
                },
            ..
        } => persisted.get(&inline_index).unwrap().clone(),
        other => panic!("expected an uncached inline snapshot after persistence, got {other:?}"),
    };
    let external_description = match persisted.get(&external_index).unwrap() {
        OplogEntry::PendingUpdate {
            description:
                UpdateDescription::SnapshotBased {
                    payload: OplogPayload::External { cached: None, .. },
                    ..
                },
            ..
        } => persisted.get(&external_index).unwrap().clone(),
        other => panic!("expected an uncached external snapshot after persistence, got {other:?}"),
    };

    for (entry, expected_payload, expected_mime) in [
        (inline_description, vec![3_u8; 64], "application/inline"),
        (external_description, vec![4_u8; 65], "application/external"),
    ] {
        let OplogEntry::PendingUpdate { description, .. } = entry else {
            unreachable!()
        };
        let (payload, mime_type) = oplog
            .get_upload_description_payload(description)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(payload, expected_payload);
        assert_eq!(mime_type, expected_mime);
    }
}

/// A large request reserved with [`OplogOps::add_start_with_reserved_payload`] is stored externally,
/// and its deferred blob upload is made durable by the leaf oplog's commit barrier even when the
/// caller never awaits the returned [`PendingUpload`].
#[test]
async fn reserved_large_request_is_durable_via_commit_barrier(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let oplog_service = PrimaryOplogService::new(
        indexed_storage,
        blob_storage,
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 91);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let large_payload = vec![7u8; 1024 * 1024];
    let request = HostRequest::Custom(large_payload.clone().into_typed_schema_value().unwrap());

    let last_oplog_idx = oplog.current_oplog_index().await;
    // Deliberately drop the returned `PendingUpload` without awaiting it: the commit barrier in
    // `append` must still make the deferred external blob durable before the referencing `Start` is
    // committed.
    let (start_idx, _pending) = oplog
        .add_start_with_reserved_payload(request, |request_payload| OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: None,
            function_name: HostFunctionName::Custom("f".to_string()),
            invocation_id: None,
            observational_owner: None,
            request: Some(request_payload),
            durable_function_type: DurableFunctionType::ReadRemote,
            span_started: None,
            denial: None,
        })
        .await
        .unwrap();
    assert_eq!(start_idx, last_oplog_idx.next());

    oplog.commit(CommitLevel::Always).await.unwrap();

    // Read back from the service (storage), so the payload reference carries no in-memory cache and
    // the download must hit blob storage.
    let entries = oplog_service
        .read_exact(&owned_agent_id, AgentMode::Durable, start_idx, 1, None)
        .await
        .unwrap();
    let entry = entries.into_values().next().expect("Start entry present");
    let payload = match entry {
        OplogEntry::Start {
            request: Some(payload),
            ..
        } => {
            assert!(
                matches!(payload, OplogPayload::External { .. }),
                "a large reserved request must be stored externally"
            );
            payload
        }
        other => panic!("unexpected entry: {other:?}"),
    };

    let downloaded: HostRequest = oplog_service
        .download_payload(&owned_agent_id, AgentMode::Durable, payload)
        .await
        .unwrap();
    match downloaded {
        HostRequest::Custom(vnt) => {
            assert_eq!(Vec::<u8>::from_value(vnt.value()).unwrap(), large_payload);
        }
        other => panic!("unexpected request: {other:?}"),
    }
}

/// A small request reserved with [`OplogOps::add_start_with_reserved_payload`] is stored inline, and
/// its [`PendingUpload`] is a no-op (nothing to upload).
#[test]
async fn reserved_small_request_stays_inline(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let oplog_service = PrimaryOplogService::new(
        indexed_storage,
        blob_storage,
        1,
        1,
        100,
        32,
        RetryConfig::default(),
    )
    .await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 92);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let request = HostRequest::Custom("request".into_typed_schema_value().unwrap());

    let last_oplog_idx = oplog.current_oplog_index().await;
    let (start_idx, pending) = oplog
        .add_start_with_reserved_payload(request, |request_payload| OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: None,
            function_name: HostFunctionName::Custom("f".to_string()),
            invocation_id: None,
            observational_owner: None,
            request: Some(request_payload),
            durable_function_type: DurableFunctionType::ReadRemote,
            span_started: None,
            denial: None,
        })
        .await
        .unwrap();
    assert_eq!(start_idx, last_oplog_idx.next());
    // Inline payloads are already durable: waiting is a no-op.
    pending.wait().await.unwrap();

    oplog.commit(CommitLevel::Always).await.unwrap();

    let entries = oplog_service
        .read_exact(&owned_agent_id, AgentMode::Durable, start_idx, 1, None)
        .await
        .unwrap();
    let entry = entries.into_values().next().expect("Start entry present");
    let payload = match entry {
        OplogEntry::Start {
            request: Some(payload),
            ..
        } => {
            assert!(
                matches!(payload, OplogPayload::SerializedInline { .. }),
                "a small reserved request must be stored inline"
            );
            payload
        }
        other => panic!("unexpected entry: {other:?}"),
    };

    let downloaded: HostRequest = oplog_service
        .download_payload(&owned_agent_id, AgentMode::Durable, payload)
        .await
        .unwrap();
    match downloaded {
        HostRequest::Custom(vnt) => {
            assert_eq!(String::from_value(vnt.value()).unwrap(), "request");
        }
        other => panic!("unexpected request: {other:?}"),
    }
}

fn reserved_start_entry_builder(
    function_name: &str,
) -> impl FnOnce(OplogPayload<HostRequest>) -> OplogEntry + Send + 'static {
    let function_name = HostFunctionName::Custom(function_name.to_string());
    move |request_payload| OplogEntry::Start {
        timestamp: Timestamp::now_utc(),
        parent_start_index: None,
        function_name,
        invocation_id: None,
        observational_owner: None,
        request: Some(request_payload),
        durable_function_type: DurableFunctionType::ReadRemote,
        span_started: None,
        denial: None,
    }
}

fn reserved_start_function_name(entry: &OplogEntry) -> String {
    match entry {
        OplogEntry::Start {
            function_name: HostFunctionName::Custom(name),
            ..
        } => name.clone(),
        other => panic!("unexpected entry: {other:?}"),
    }
}

/// Reserved-start on a multi-layer oplog delegates to the primary leaf (which owns the
/// `Start`-ordering critical section) and keeps the multi-layer's exposed last oplog index in
/// lockstep with the indices the primary assigned.
#[test]
async fn multilayer_reserved_start_delegates_to_primary_and_tracks_last_index(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = Arc::new(
        CompressedOplogArchiveService::new(indexed_storage.clone(), 1, RetryConfig::default()),
    );
    let tertiary_layer: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        indexed_storage.clone(),
        2,
        RetryConfig::default(),
    ));
    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer, tertiary_layer],
        10,
        10,
    ));

    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 93);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let base = oplog.current_oplog_index().await;

    let (first_idx, first_pending) = oplog
        .add_start_with_reserved_payload(
            HostRequest::Custom("first".into_typed_schema_value().unwrap()),
            reserved_start_entry_builder("first"),
        )
        .await
        .unwrap();
    let (second_idx, second_pending) = oplog
        .add_start_with_reserved_payload(
            HostRequest::Custom("second".into_typed_schema_value().unwrap()),
            reserved_start_entry_builder("second"),
        )
        .await
        .unwrap();

    // Delegated to the primary in initiation order...
    assert_eq!(first_idx, base.next());
    assert_eq!(second_idx, first_idx.next());
    // ...and the multi-layer's exposed last index followed the primary's assignments.
    assert_eq!(oplog.current_oplog_index().await, second_idx);

    first_pending.wait().await.unwrap();
    second_pending.wait().await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    let entries = oplog_service
        .read_exact(&owned_agent_id, AgentMode::Durable, first_idx, 2, None)
        .await
        .unwrap();
    assert_eq!(
        entries
            .values()
            .map(reserved_start_function_name)
            .collect::<Vec<_>>(),
        vec!["first".to_string(), "second".to_string()]
    );
}

/// Reserved-start on an ephemeral oplog uploads the request payload eagerly: the payload blob is
/// already durable in storage when the call returns, before any commit. Ephemeral oplogs are never
/// replayed, so — unlike replayable oplogs — reserved-start makes no cross-call initiation-order
/// promise here, and this test intentionally does not assert one.
#[test]
async fn ephemeral_reserved_start_uploads_payload_eagerly(_tracing: &Tracing) {
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = Arc::new(
        CompressedOplogArchiveService::new(indexed_storage.clone(), 1, RetryConfig::default()),
    );
    let oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service.clone(),
        nev![secondary_layer],
        10,
        10,
    ));

    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 94);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let create_entry = create_test_entry(
        agent_id,
        AgentMode::Ephemeral,
        ComponentRevision::new(1).unwrap(),
        environment_id,
        account_id,
        Uuid::new_v4(),
    )
    .rounded();
    let mut metadata = make_agent_metadata(agent_id, account_id, environment_id);
    metadata.agent_mode = AgentMode::Ephemeral;
    let oplog = oplog_service
        .create(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Ephemeral,
            create_entry,
            metadata,
            default_last_known_status(),
            default_execution_status(AgentMode::Ephemeral),
            None,
        )
        .await
        .unwrap();

    // The primary's max_payload_size is 100 bytes, so this request is stored externally.
    let large_payload = vec![7u8; 64 * 1024];
    let request = HostRequest::Custom(large_payload.into_typed_schema_value().unwrap());
    let serialized_request = golem_common::serialization::serialize(&request).unwrap();

    let (start_idx, pending) = oplog
        .add_start_with_reserved_payload(request, reserved_start_entry_builder("large"))
        .await
        .unwrap();
    // The upload already happened eagerly; waiting is a no-op.
    pending.wait().await.unwrap();

    // Without any commit, the entry is visible through the uncommitted buffer and the payload
    // blob is already durable: download the raw bytes directly from storage (bypassing the
    // in-memory cache embedded in the returned payload reference).
    let entry = oplog.read(start_idx).await.unwrap();
    let (payload_id, md5_hash) = match &entry {
        OplogEntry::Start {
            request:
                Some(OplogPayload::External {
                    payload_id,
                    md5_hash,
                    ..
                }),
            ..
        } => (payload_id.clone(), md5_hash.clone()),
        other => panic!("expected an externally stored request, got: {other:?}"),
    };
    let downloaded = oplog
        .download_raw_payload(payload_id, md5_hash)
        .await
        .unwrap();
    assert_eq!(downloaded, serialized_request);
}

/// Smoke test for reserved-start through the actual production oplog stack, in the exact wrapper
/// order composed in `lib.rs`: `RateLimited(Forwarding(MultiLayer(Primary)))`. Verifies initiation
/// ordering, large-payload external storage with durable download, and inline small payloads all
/// survive the full stack.
#[test]
async fn reserved_start_through_production_stack_smoke(_tracing: &Tracing) {
    use crate::services::component::ComponentService;
    use crate::services::oplog::plugin::{ForwardingOplogService, OplogProcessorPlugin};
    use crate::services::oplog::rate_limited::RateLimitedOplogService;
    use crate::services::resource_limits::{AtomicResourceEntry, ResourceLimits};
    use golem_common::model::InvocationStatus;
    use golem_common::model::application::ApplicationId;
    use golem_common::model::component::InstalledPlugin;
    use golem_service_base::model::component::Component;

    /// The worker has no active oplog processor plugins, so the forwarding layer never consults
    /// the plugin service; every method is unreachable.
    #[derive(Debug)]
    struct NoPluginsOplogProcessorPlugin;

    #[async_trait::async_trait]
    #[golem_async_trait::region_simple]
    impl OplogProcessorPlugin for NoPluginsOplogProcessorPlugin {
        async fn resolve_target(
            &self,
            _environment_id: EnvironmentId,
            _plugin: &InstalledPlugin,
        ) -> Result<AgentId, WorkerExecutorError> {
            unreachable!("no active plugins in this test")
        }

        async fn send(
            &self,
            _worker_metadata: AgentMetadata,
            _plugin: &InstalledPlugin,
            _target_agent_id: &AgentId,
            _initial_oplog_index: OplogIndex,
            _entries: Vec<OplogEntry>,
        ) -> Result<(), WorkerExecutorError> {
            unreachable!("no active plugins in this test")
        }

        async fn invalidate_target(
            &self,
            _environment_id: EnvironmentId,
            _plugin: &InstalledPlugin,
        ) {
            unreachable!("no active plugins in this test")
        }

        async fn on_shard_assignment_changed(&self) -> Result<(), WorkerExecutorError> {
            Ok(())
        }

        async fn is_local(&self, _agent_id: &AgentId) -> Result<bool, WorkerExecutorError> {
            unreachable!("no active plugins in this test")
        }

        async fn lookup_invocation_status(
            &self,
            _environment_id: EnvironmentId,
            _target_agent_id: &AgentId,
            _caller_account_id: AccountId,
            _idempotency_key: &InvocationId,
        ) -> Result<InvocationStatus, WorkerExecutorError> {
            unreachable!("no active plugins in this test")
        }
    }

    /// Component metadata is only fetched when a plugin flush happens; with no active plugins
    /// every method is unreachable.
    struct NoComponentsComponentService;

    #[async_trait::async_trait]
    #[golem_async_trait::region_simple]
    impl ComponentService for NoComponentsComponentService {
        async fn get(
            &self,
            _engine: &wasmtime::Engine,
            _component_id: ComponentId,
            _component_revision: ComponentRevision,
        ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError> {
            unreachable!("no active plugins in this test")
        }

        async fn get_metadata(
            &self,
            _component_id: ComponentId,
            _forced_revision: Option<ComponentRevision>,
        ) -> Result<Component, WorkerExecutorError> {
            unreachable!("no active plugins in this test")
        }

        async fn resolve_component(
            &self,
            _component_reference: String,
            _resolving_environment: EnvironmentId,
            _resolving_application: ApplicationId,
            _resolving_account: AccountId,
        ) -> Result<Option<ComponentId>, WorkerExecutorError> {
            unreachable!("no active plugins in this test")
        }

        async fn all_cached_metadata(&self) -> Vec<Component> {
            Vec::new()
        }

        async fn invalidate_all_metadata_for_environment(&self, _environment_id: EnvironmentId) {}
    }

    /// Unlimited limits ([`AtomicResourceEntry::new`] defaults to the unlimited oplog write
    /// rate), so the rate-limited wrapper admits every write immediately.
    struct UnlimitedResourceLimits;

    #[async_trait::async_trait]
    #[golem_async_trait::region_simple]
    impl ResourceLimits for UnlimitedResourceLimits {
        async fn initialize_account(
            &self,
            _account_id: AccountId,
        ) -> Result<Arc<AtomicResourceEntry>, WorkerExecutorError> {
            Ok(Arc::new(AtomicResourceEntry::new(
                u64::MAX,
                usize::MAX,
                usize::MAX,
                u64::MAX,
                AtomicResourceEntry::UNLIMITED_CONCURRENT_AGENTS,
            )))
        }
    }

    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let blob_storage = Arc::new(InMemoryBlobStorage::new());
    let primary_oplog_service = Arc::new(
        PrimaryOplogService::new(
            indexed_storage.clone(),
            blob_storage.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let secondary_layer: Arc<dyn OplogArchiveService> = Arc::new(
        CompressedOplogArchiveService::new(indexed_storage.clone(), 1, RetryConfig::default()),
    );
    let tertiary_layer: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
        blob_storage.clone(),
        indexed_storage.clone(),
        2,
        RetryConfig::default(),
    ));
    let multilayer_oplog_service = Arc::new(MultiLayerOplogService::new(
        primary_oplog_service,
        nev![secondary_layer, tertiary_layer],
        10,
        10,
    ));
    let forwarding_oplog_service = Arc::new(ForwardingOplogService::new(
        multilayer_oplog_service,
        Arc::new(NoPluginsOplogProcessorPlugin),
        Arc::new(NoComponentsComponentService),
        100,
        Duration::from_secs(3600),
    ));
    let oplog_service: Arc<dyn OplogService> = Arc::new(RateLimitedOplogService::new(
        forwarding_oplog_service,
        Arc::new(UnlimitedResourceLimits),
    ));

    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 95);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let oplog = oplog_service
        .open(
            &mut oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();

    let base = oplog.current_oplog_index().await;

    // The primary's max_payload_size is 100 bytes: the first request goes external (deferred
    // upload behind the commit barrier), the second stays inline. Deliberately drop the large
    // call's `PendingUpload` without awaiting it: the leaf commit barrier must still make the
    // external blob durable.
    let large_payload = vec![7u8; 64 * 1024];
    let (large_idx, _pending) = oplog
        .add_start_with_reserved_payload(
            HostRequest::Custom(large_payload.clone().into_typed_schema_value().unwrap()),
            reserved_start_entry_builder("large"),
        )
        .await
        .unwrap();
    let (small_idx, small_pending) = oplog
        .add_start_with_reserved_payload(
            HostRequest::Custom("small".into_typed_schema_value().unwrap()),
            reserved_start_entry_builder("small"),
        )
        .await
        .unwrap();

    // Initiation order is preserved through the full production wrapper stack.
    assert_eq!(large_idx, base.next());
    assert_eq!(small_idx, large_idx.next());
    small_pending.wait().await.unwrap();

    oplog.commit(CommitLevel::Always).await.unwrap();

    // Read back through the service stack (no in-memory cache).
    let entries = oplog_service
        .read_exact(&owned_agent_id, AgentMode::Durable, large_idx, 2, None)
        .await
        .unwrap();
    assert_eq!(
        entries
            .values()
            .map(reserved_start_function_name)
            .collect::<Vec<_>>(),
        vec!["large".to_string(), "small".to_string()]
    );

    let large_stored = match entries.get(&large_idx).unwrap() {
        OplogEntry::Start {
            request: Some(payload),
            ..
        } => {
            assert!(
                matches!(payload, OplogPayload::External { .. }),
                "a large reserved request must be stored externally"
            );
            payload.clone()
        }
        other => panic!("unexpected entry: {other:?}"),
    };
    let downloaded: HostRequest = oplog_service
        .download_payload(&owned_agent_id, AgentMode::Durable, large_stored)
        .await
        .unwrap();
    match downloaded {
        HostRequest::Custom(vnt) => {
            assert_eq!(Vec::<u8>::from_value(vnt.value()).unwrap(), large_payload);
        }
        other => panic!("unexpected request: {other:?}"),
    }

    let small_stored = match entries.get(&small_idx).unwrap() {
        OplogEntry::Start {
            request: Some(payload),
            ..
        } => {
            assert!(
                matches!(payload, OplogPayload::SerializedInline { .. }),
                "a small reserved request must be stored inline"
            );
            payload.clone()
        }
        other => panic!("unexpected entry: {other:?}"),
    };
    let downloaded: HostRequest = oplog_service
        .download_payload(&owned_agent_id, AgentMode::Durable, small_stored)
        .await
        .unwrap();
    match downloaded {
        HostRequest::Custom(vnt) => {
            assert_eq!(String::from_value(vnt.value()).unwrap(), "small");
        }
        other => panic!("unexpected request: {other:?}"),
    }
}

/// The fence, end to end through the real oplog service, on SQLite.
async fn fencing_oplog_service(tempdir: &tempfile::TempDir, name: &str) -> PrimaryOplogService {
    let config = golem_common::config::DbSqliteConfig {
        database: tempdir
            .path()
            .join(format!("{name}.db"))
            .to_string_lossy()
            .into_owned(),
        max_connections: 4,
        foreign_keys: false,
    };
    let indexed_storage: Arc<dyn IndexedStorage + Send + Sync> = Arc::new(
        SqliteIndexedStorage::configured(&config, 3, 3)
            .await
            .unwrap(),
    );
    PrimaryOplogService::new(
        indexed_storage,
        Arc::new(InMemoryBlobStorage::new()),
        100,
        1,
        128,
        32,
        RetryConfig::default(),
    )
    .await
}

#[test]
async fn an_oplog_opened_at_the_owning_epoch_can_be_written(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    let service = fencing_oplog_service(&tempdir, "owning").await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 96);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);

    let oplog = service
        .open(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(golem_common::model::ShardEpoch(7)),
        )
        .await
        .unwrap();

    // Opening records the epoch, so the writes that follow are accepted.
    oplog.add(OplogEntry::suspend().rounded()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(oplog.length().await.unwrap(), 1);
}

#[test]
async fn an_oplog_opened_at_a_stale_epoch_refuses_every_write(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 97);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);

    // Two services over one database, because that is what two executors are. A single service
    // would not do: `OpenOplogs` caches by agent id, so a second `open` on it hands back the
    // first oplog - epoch and all - instead of constructing a new one.
    let owning_executor = fencing_oplog_service(&tempdir, "shared").await;
    let losing_executor = fencing_oplog_service(&tempdir, "shared").await;

    // The shard's new owner takes it over at a higher epoch and writes.
    let owner = owning_executor
        .open(
            &mut owning_executor
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(golem_common::model::ShardEpoch(9)),
        )
        .await
        .unwrap();
    owner.add(OplogEntry::suspend().rounded()).await.unwrap();
    owner.commit(CommitLevel::Always).await.unwrap();

    // The executor that lost the shard still believes it holds epoch 8. It is refused at its
    // very first write, and told which epoch owns the oplog now.
    let loser = losing_executor
        .open(
            &mut losing_executor
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(golem_common::model::ShardEpoch(8)),
        )
        .await
        .unwrap();
    // `add` only buffers; the storage write happens at the commit, so the refusal is asserted
    // over the pair rather than over `add` alone.
    let write = async {
        loser.add(OplogEntry::exited().rounded()).await?;
        loser.commit(CommitLevel::Always).await?;
        Ok::<_, OplogError>(())
    }
    .await;
    match write {
        Err(OplogError::Fenced(fence)) => {
            assert_eq!(fence.agent_id, agent_id);
            assert_eq!(fence.expected_epoch, golem_common::model::ShardEpoch(8));
            assert_eq!(
                fence.actual_epoch,
                Some(golem_common::model::ShardEpoch(9)),
                "the fence must name the epoch that owns the oplog now"
            );
        }
        other => panic!("expected the write to be fenced, got {other:?}"),
    }

    // ... and stays refused: the oplog is poisoned, so it does not even ask the storage again.
    assert!(matches!(
        loser.commit(CommitLevel::Always).await,
        Err(OplogError::Fenced(_))
    ));
    assert_eq!(
        owner.length().await.unwrap(),
        1,
        "the losing executor must not have appended to the owner's oplog"
    );
}

#[test]
async fn an_oplog_opened_without_an_epoch_asserts_nothing(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    let service = fencing_oplog_service(&tempdir, "unfenced").await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 98);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);

    // `None` is what the debugging service and a fork of a remote target pass: no ownership
    // claim, so the record is neither written nor checked.
    let oplog = service
        .open(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    oplog.add(OplogEntry::suspend().rounded()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(oplog.length().await.unwrap(), 1);
}

#[test]
async fn deleting_an_oplog_fences_a_writer_that_still_holds_it(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    let service = fencing_oplog_service(&tempdir, "deleted").await;
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 99);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let metadata = make_agent_metadata(agent_id, account_id, environment_id);

    let oplog = service
        .open(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            metadata.clone(),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(golem_common::model::ShardEpoch(7)),
        )
        .await
        .unwrap();
    oplog.add(OplogEntry::suspend().rounded()).await.unwrap();
    oplog.commit(CommitLevel::Always).await.unwrap();

    service
        .delete(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &owned_agent_id,
            AgentMode::Durable,
            metadata.fingerprint,
            None,
        )
        .await
        .unwrap();

    // The handle outlives the delete, as a zombie executor's would. Its epoch is still the one
    // the record held, so only the record's absence can refuse it - an entry landing here would
    // bring back an oplog that was deleted.
    let write = async {
        oplog.add(OplogEntry::exited().rounded()).await?;
        oplog.commit(CommitLevel::Always).await?;
        Ok::<_, OplogError>(())
    }
    .await;
    match write {
        Err(OplogError::Fenced(fence)) => {
            assert_eq!(fence.agent_id, agent_id);
            assert_eq!(fence.expected_epoch, golem_common::model::ShardEpoch(7));
            assert_eq!(
                fence.actual_epoch, None,
                "the record must be gone, not moved to another epoch"
            );
        }
        other => panic!("expected the write to be fenced, got {other:?}"),
    }
    assert!(
        !service
            .exists(&owned_agent_id, AgentMode::Durable)
            .await
            .unwrap(),
        "the refused write must not have brought the deleted oplog back"
    );
}

#[test]
async fn a_fenced_oplog_is_not_handed_out_again_while_it_is_still_held(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 100);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let executor = fencing_oplog_service(&tempdir, "shared").await;
    let other_executor = fencing_oplog_service(&tempdir, "shared").await;
    let open = |service: &PrimaryOplogService, epoch: u64| {
        let service = service.clone();
        let owned_agent_id = owned_agent_id.clone();
        async move {
            service
                .open(
                    &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
                    &mut OpenContext::default(),
                    &owned_agent_id,
                    AgentMode::Durable,
                    None,
                    make_agent_metadata(agent_id, account_id, environment_id),
                    default_last_known_status(),
                    default_execution_status(AgentMode::Durable),
                    Some(golem_common::model::ShardEpoch(epoch)),
                )
                .await
                .unwrap()
        }
    };

    // This executor holds the shard at epoch 8, loses it to the other executor at 9, and is
    // refused - the handle is fenced and stays open, as a worker still stopping keeps it.
    let fenced = open(&executor, 8).await;
    let owner = open(&other_executor, 9).await;
    owner.add(OplogEntry::suspend().rounded()).await.unwrap();
    owner.commit(CommitLevel::Always).await.unwrap();
    fenced.add(OplogEntry::exited().rounded()).await.unwrap();
    assert!(matches!(
        fenced.commit(CommitLevel::Always).await,
        Err(OplogError::Fenced(_))
    ));
    drop(owner);

    // Re-granted the shard at 10 while the fenced handle is still alive, the executor opens the
    // agent again - recovering it - and must not be handed the finished handle: that one refuses
    // every write, and its view of the oplog stops where its refused entries began.
    let regained = open(&executor, 10).await;
    assert!(
        !Arc::ptr_eq(&regained, &fenced),
        "the fenced handle was handed out again"
    );
    regained.add(OplogEntry::exited().rounded()).await.unwrap();
    regained.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(regained.length().await.unwrap(), 2);

    // Dropping the fenced handle runs its remover; it must not evict the fresh handle, or the
    // next open would construct a third, and two live writers would share one oplog.
    drop(fenced);
    let again = open(&executor, 10).await;
    assert!(
        Arc::ptr_eq(&again, &regained),
        "the fresh handle was evicted by the fenced handle's removal"
    );
}

/// A below-threshold add on a moved shard only buffers, so nothing refuses it until the commit;
/// the refused commit latches the fence, and from then on the add itself is refused rather than
/// buffered under an index that could never reach the storage.
#[test]
async fn a_below_threshold_add_on_a_moved_shard_is_refused_once_the_commit_latches_the_fence(
    _tracing: &Tracing,
) {
    let tempdir = tempfile::TempDir::new().unwrap();
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 101);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let executor = fencing_oplog_service(&tempdir, "shared").await;
    let other_executor = fencing_oplog_service(&tempdir, "shared").await;
    let open = |service: &PrimaryOplogService, epoch: u64| {
        let service = service.clone();
        let owned_agent_id = owned_agent_id.clone();
        async move {
            service
                .open(
                    &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
                    &mut OpenContext::default(),
                    &owned_agent_id,
                    AgentMode::Durable,
                    None,
                    make_agent_metadata(agent_id, account_id, environment_id),
                    default_last_known_status(),
                    default_execution_status(AgentMode::Durable),
                    Some(ShardEpoch(epoch)),
                )
                .await
                .unwrap()
        }
    };

    let stale = open(&executor, 8).await;
    let owner = open(&other_executor, 9).await;
    owner.add(OplogEntry::suspend().rounded()).await.unwrap();
    owner.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(stale.fence(), None, "nothing has been refused yet");

    stale
        .add(OplogEntry::exited().rounded())
        .await
        .expect("a below-threshold add only buffers, so the moved shard does not refuse it");
    assert!(matches!(
        stale.commit(CommitLevel::Always).await,
        Err(OplogError::Fenced(_))
    ));
    let fence = stale
        .fence()
        .expect("the refused commit must latch the fence before it returns");
    assert_eq!(fence.expected_epoch, ShardEpoch(8));
    assert_eq!(fence.actual_epoch, Some(ShardEpoch(9)));

    assert!(
        matches!(
            stale.add(OplogEntry::exited().rounded()).await,
            Err(OplogError::Fenced(_))
        ),
        "a latched fence refuses a below-threshold add"
    );
    assert!(matches!(
        stale.commit(CommitLevel::Always).await,
        Err(OplogError::Fenced(_))
    ));
    assert_eq!(
        stale.fence(),
        Some(fence),
        "the latch keeps the first refusal"
    );
}

#[test]
async fn an_executor_that_loses_the_shard_mid_flight_is_refused_at_its_next_write(
    _tracing: &Tracing,
) {
    // The realistic sequence, and the one only the per-write assertion can catch: this executor
    // opened the oplog while it still owned the shard, so its epoch record went in cleanly and
    // nothing was poisoned at open. The shard moves underneath it afterwards.
    let tempdir = tempfile::TempDir::new().unwrap();
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 102);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);

    let losing_executor = fencing_oplog_service(&tempdir, "mid-flight").await;
    let gaining_executor = fencing_oplog_service(&tempdir, "mid-flight").await;

    let loser = losing_executor
        .open(
            &mut losing_executor
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(golem_common::model::ShardEpoch(4)),
        )
        .await
        .unwrap();
    loser.add(OplogEntry::suspend().rounded()).await.unwrap();
    loser.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(
        loser.length().await.unwrap(),
        1,
        "it owned the shard at this point"
    );

    // The shard is re-granted to another executor, which opens the oplog at the new epoch.
    let _gainer = gaining_executor
        .open(
            &mut gaining_executor
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(golem_common::model::ShardEpoch(5)),
        )
        .await
        .unwrap();

    // The loser's already-open oplog is not poisoned - it had no reason to be - so this is the
    // per-write epoch assertion doing the work, and nothing of its is written.
    let write = async {
        loser.add(OplogEntry::exited().rounded()).await?;
        loser.commit(CommitLevel::Always).await?;
        Ok::<_, OplogError>(())
    }
    .await;
    match write {
        Err(OplogError::Fenced(fence)) => {
            assert_eq!(fence.expected_epoch, golem_common::model::ShardEpoch(4));
            assert_eq!(fence.actual_epoch, Some(golem_common::model::ShardEpoch(5)));
        }
        other => panic!("expected the in-flight write to be fenced, got {other:?}"),
    }
    assert_eq!(
        loser.length().await.unwrap(),
        1,
        "the refused entry must not be there"
    );
}

#[test]
async fn wait_for_replicas_does_not_report_a_fenced_flush_as_durable(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 103);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let losing_executor = fencing_oplog_service(&tempdir, "flushed").await;
    let owning_executor = fencing_oplog_service(&tempdir, "flushed").await;

    let loser = losing_executor
        .open(
            &mut losing_executor
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(golem_common::model::ShardEpoch(8)),
        )
        .await
        .unwrap();
    let owner = owning_executor
        .open(
            &mut owning_executor
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(golem_common::model::ShardEpoch(9)),
        )
        .await
        .unwrap();
    owner.add(OplogEntry::suspend().rounded()).await.unwrap();
    owner.commit(CommitLevel::Always).await.unwrap();

    // The guest's `oplog-commit` path: the entry is only buffered, and the flush inside
    // `wait_for_replicas` is what the storage refuses. The fencing backends have no replicas to
    // wait for, so a count taken after the refusal would read as a successful commit.
    loser.add(OplogEntry::exited().rounded()).await.unwrap();
    assert!(
        matches!(
            loser.wait_for_replicas(1, Duration::from_secs(1)).await,
            Err(OplogError::Fenced(_))
        ),
        "a flush the storage refused must not be reported as durable"
    );
    match loser.fence() {
        Some(fence) => assert_eq!(
            fence.actual_epoch,
            Some(golem_common::model::ShardEpoch(9)),
            "the fence must name the epoch that owns the oplog now"
        ),
        None => panic!("the refused flush must latch the fence"),
    }
    assert_eq!(
        owner.length().await.unwrap(),
        1,
        "the losing executor must not have appended to the owner's oplog"
    );
}

// A stage writes to an independent synthetic key, without asserting the target's epoch.
#[test]
async fn a_staged_oplog_is_independent_of_the_target_shard_epoch(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 104);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let forking_executor = fencing_oplog_service(&tempdir, "staged-fence").await;
    let owning_executor = fencing_oplog_service(&tempdir, "staged-fence").await;

    let stage = forking_executor
        .create_staged(
            &owned_agent_id,
            AgentMode::Durable,
            Uuid::new_v4(),
            make_agent_metadata(agent_id, account_id, environment_id),
        )
        .await
        .unwrap();
    let owner = owning_executor
        .open(
            &mut owning_executor
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(golem_common::model::ShardEpoch(9)),
        )
        .await
        .unwrap();
    assert_eq!(stage.shard_epoch(), None, "a stage must assert no epoch");
    stage.add(OplogEntry::suspend().rounded()).await.unwrap();
    stage
        .commit(CommitLevel::Always)
        .await
        .expect("a stage's commit must never be fenced");
    assert!(stage.fence().is_none(), "a stage must never latch a fence");
    drop(owner);
}

#[test]
async fn a_fenced_oplog_refuses_new_adds_and_keeps_the_indices_it_handed_out_readable(
    _tracing: &Tracing,
) {
    let tempdir = tempfile::TempDir::new().unwrap();
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 105);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let losing_executor = fencing_oplog_service(&tempdir, "half-alive").await;
    let owning_executor = fencing_oplog_service(&tempdir, "half-alive").await;

    let loser = losing_executor
        .open(
            &mut losing_executor
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(golem_common::model::ShardEpoch(8)),
        )
        .await
        .unwrap();
    let owner = owning_executor
        .open(
            &mut owning_executor
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(golem_common::model::ShardEpoch(9)),
        )
        .await
        .unwrap();
    owner.add(OplogEntry::suspend().rounded()).await.unwrap();
    owner.commit(CommitLevel::Always).await.unwrap();

    // Below the commit threshold both adds only buffer, and each is answered with an index.
    let first = loser.add(OplogEntry::suspend().rounded()).await.unwrap();
    loser.add(OplogEntry::exited().rounded()).await.unwrap();
    // A reader takes the horizon before the storage refuses the batch and reads after it, as a
    // durable session or a fork running beside the invocation loop does.
    let horizon = loser.current_oplog_index().await;
    assert!(matches!(
        loser.commit(CommitLevel::Always).await,
        Err(OplogError::Fenced(_))
    ));
    let entries = loser
        .read_exact(first, horizon.as_u64() - first.as_u64() + 1)
        .await
        .unwrap();
    assert_eq!(
        entries.len(),
        2,
        "an index handed out before the refusal must still be readable after it"
    );

    // Once latched, an add below the threshold is refused instead of buffered under an index
    // that could never reach the storage.
    assert!(matches!(
        loser.add(OplogEntry::suspend().rounded()).await,
        Err(OplogError::Fenced(_))
    ));
    assert!(matches!(
        loser
            .add_pair(
                OplogEntry::suspend().rounded(),
                Box::new(|_| OplogEntry::exited().rounded())
            )
            .await,
        Err(OplogError::Fenced(_))
    ));
    assert_eq!(
        loser.current_oplog_index().await,
        horizon,
        "a refused add must not take an index"
    );
    assert!(matches!(
        loser.commit(CommitLevel::Always).await,
        Err(OplogError::Fenced(_))
    ));
    assert_eq!(
        owner.length().await.unwrap(),
        1,
        "the losing executor must not have appended to the owner's oplog"
    );
}

#[test]
async fn an_opener_at_a_newer_epoch_is_not_handed_the_older_generations_handle(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 106);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let executor = fencing_oplog_service(&tempdir, "came-back").await;
    let open = |epoch: u64| {
        let service = executor.clone();
        let owned_agent_id = owned_agent_id.clone();
        async move {
            service
                .open(
                    &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
                    &mut OpenContext::default(),
                    &owned_agent_id,
                    AgentMode::Durable,
                    None,
                    make_agent_metadata(agent_id, account_id, environment_id),
                    default_last_known_status(),
                    default_execution_status(AgentMode::Durable),
                    Some(ShardEpoch(epoch)),
                )
                .await
                .unwrap()
        }
    };

    // The shard left this executor at epoch 5 and came back at 7 while the epoch-5 handle is still
    // held. Nothing has fenced that handle - nobody has written since - so only the epoch it was
    // opened with tells the cache it belongs to the older generation.
    let old = open(5).await;
    let new = open(7).await;
    assert!(
        !Arc::ptr_eq(&new, &old),
        "the opener at epoch 7 was handed the handle opened at 5"
    );
    assert_eq!(new.shard_epoch(), Some(ShardEpoch(7)));
    new.add(OplogEntry::suspend().rounded()).await.unwrap();
    new.commit(CommitLevel::Always).await.unwrap();

    let write = async {
        old.add(OplogEntry::exited().rounded()).await?;
        old.commit(CommitLevel::Always).await?;
        Ok::<_, OplogError>(())
    }
    .await;
    match write {
        Err(OplogError::Fenced(fence)) => {
            assert_eq!(fence.expected_epoch, ShardEpoch(5));
            assert_eq!(fence.actual_epoch, Some(ShardEpoch(7)));
        }
        other => panic!("expected the older generation's write to be fenced, got {other:?}"),
    }

    // An equal or older request is handed the current handle. Building another would put two
    // live writers on epoch 7, and they would collide on the oplog's keys.
    let again = open(7).await;
    assert!(
        Arc::ptr_eq(&again, &new),
        "an opener at the same epoch must share the handle"
    );
    let stale = open(5).await;
    assert!(
        Arc::ptr_eq(&stale, &new),
        "an opener at an older epoch must not evict the newer handle"
    );
}

#[test]
async fn an_ephemeral_handle_is_replaced_for_a_newer_epoch_and_its_writes_are_fenced(
    _tracing: &Tracing,
) {
    let tempdir = tempfile::TempDir::new().unwrap();
    let primary = Arc::new(fencing_oplog_service(&tempdir, "ephemeral").await);
    let archive: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        Arc::new(InMemoryIndexedStorage::new()),
        1,
        RetryConfig::default(),
    ));
    let service = MultiLayerOplogService::new(primary, nev![archive], 10, 10);
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 107);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let mut metadata = make_agent_metadata(agent_id, account_id, environment_id);
    metadata.agent_mode = AgentMode::Ephemeral;
    let open = |epoch: u64| {
        let service = service.clone();
        let owned_agent_id = owned_agent_id.clone();
        let metadata = metadata.clone();
        async move {
            service
                .open(
                    &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
                    &mut OpenContext::default(),
                    &owned_agent_id,
                    AgentMode::Ephemeral,
                    None,
                    metadata,
                    default_last_known_status(),
                    default_execution_status(AgentMode::Ephemeral),
                    Some(ShardEpoch(epoch)),
                )
                .await
                .unwrap()
        }
    };

    // An ephemeral handle records the epoch it was opened with on the archive levels it writes,
    // so it belongs to that ownership generation: a newer opener gets a handle of its own, which
    // records the newer epoch.
    let first = open(5).await;
    let second = open(7).await;
    assert!(
        !Arc::ptr_eq(&second, &first),
        "the opener at epoch 7 was handed the ephemeral handle opened at 5"
    );
    second.add(OplogEntry::suspend().rounded()).await.unwrap();
    second.commit(CommitLevel::Always).await.unwrap();

    let write = async {
        first.add(OplogEntry::exited().rounded()).await?;
        first.commit(CommitLevel::Always).await?;
        Ok::<_, OplogError>(())
    }
    .await;
    match write {
        Err(OplogError::Fenced(fence)) => {
            assert_eq!(fence.expected_epoch, ShardEpoch(5));
            assert_eq!(fence.actual_epoch, Some(ShardEpoch(7)));
        }
        other => panic!("expected the older generation's write to be fenced, got {other:?}"),
    }
    // The refusal latches, so the older handle is not written again.
    assert!(first.fence().is_some());
    assert!(matches!(
        first.add(OplogEntry::exited().rounded()).await,
        Err(OplogError::Fenced(_))
    ));
    assert_eq!(second.length().await.unwrap(), 1);
    second.add(OplogEntry::exited().rounded()).await.unwrap();
    second.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(second.length().await.unwrap(), 2);

    // An equal or older request is handed the current handle.
    let again = open(7).await;
    assert!(
        Arc::ptr_eq(&again, &second),
        "an opener at the same epoch must share the handle"
    );
    let stale = open(5).await;
    assert!(
        Arc::ptr_eq(&stale, &second),
        "an opener at an older epoch must not evict the newer handle"
    );
}

#[test]
async fn a_fork_target_handle_is_not_reused_by_the_owners_first_open(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    let primary = Arc::new(fencing_oplog_service(&tempdir, "fork-target").await);
    let archive: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        Arc::new(InMemoryIndexedStorage::new()),
        1,
        RetryConfig::default(),
    ));
    // Through the layered service, as production opens it: each layer caches its own handle, and
    // every one of them has to decline the fork's.
    let service = MultiLayerOplogService::new(primary, nev![archive], 10, 10);
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 108);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let create_entry = OplogEntry::create(Box::new(golem_common::model::oplog::CreateParameters {
        standalone_tool: None,
        agent_id,
        component_id: ComponentId(Uuid::from_u128(1)),
        agent_type_name: None,
        canonical_key: None,
        owner_kind: golem_common::model::agent::OwnerKind::ComponentAgent,
        agent_mode: AgentMode::Durable,
        component_revision: ComponentRevision::new(1).unwrap(),
        env: Vec::new(),
        environment_id,
        created_by: account_id,
        parent: None,
        component_size: 100,
        initial_total_linear_memory_size: 100,
        initial_active_plugins: HashSet::new(),
        local_agent_config: Vec::new(),
        constructor_parameters: None,
        instance_id: Uuid::new_v4(),
        create_request: golem_common::model::oplog::CreateRequest::new(
            golem_common::model::oplog::CreateRequestKind::GetOrCreate,
            None,
            golem_common::model::caller::Caller::anonymous(),
            &golem_common::model::invocation_context::InvocationContextStack::fresh_rounded(),
        ),
        never_live: false,
    }))
    .rounded();

    // The fork copies into the target through a handle that asserts no epoch, since the target's
    // shard may belong to another executor. Here that handle is still held when the owner opens
    // the target.
    let forked = service
        .create(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            create_entry,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            None,
        )
        .await
        .unwrap();
    forked.add(OplogEntry::suspend().rounded()).await.unwrap();
    forked.commit(CommitLevel::Always).await.unwrap();

    let owner = service
        .open(
            &mut service.lock_lifecycle(&owned_agent_id.agent_id).await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(ShardEpoch(4)),
        )
        .await
        .unwrap();
    assert!(
        !Arc::ptr_eq(&owner, &forked),
        "the owner's first open was handed the fork's unfenced handle"
    );
    assert_eq!(owner.shard_epoch(), Some(ShardEpoch(4)));
    owner.add(OplogEntry::suspend().rounded()).await.unwrap();
    owner.commit(CommitLevel::Always).await.unwrap();

    // Another executor takes the shard at epoch 5. The owner's next write is refused only if its
    // open recorded epoch 4; through the fork's handle it would have recorded nothing and been
    // accepted.
    let other_executor = fencing_oplog_service(&tempdir, "fork-target").await;
    let other = other_executor
        .open(
            &mut other_executor
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(ShardEpoch(5)),
        )
        .await
        .unwrap();
    other.add(OplogEntry::suspend().rounded()).await.unwrap();
    other.commit(CommitLevel::Always).await.unwrap();

    let write = async {
        owner.add(OplogEntry::exited().rounded()).await?;
        owner.commit(CommitLevel::Always).await?;
        Ok::<_, OplogError>(())
    }
    .await;
    match write {
        Err(OplogError::Fenced(fence)) => {
            assert_eq!(fence.expected_epoch, ShardEpoch(4));
            assert_eq!(fence.actual_epoch, Some(ShardEpoch(5)));
        }
        other => panic!("expected the owner's write to be fenced, got {other:?}"),
    }
}

#[test]
async fn an_owner_opening_on_a_stale_last_index_starts_after_the_losers_last_write(
    _tracing: &Tracing,
) {
    let tempdir = tempfile::TempDir::new().unwrap();
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 109);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let owning_executor = fencing_oplog_service(&tempdir, "shared").await;
    let losing_executor = fencing_oplog_service(&tempdir, "shared").await;

    let loser = losing_executor
        .open(
            &mut losing_executor
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            None,
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(ShardEpoch(5)),
        )
        .await
        .unwrap();
    loser.add(OplogEntry::suspend().rounded()).await.unwrap();
    loser.commit(CommitLevel::Always).await.unwrap();

    // A layer above the primary reads the last index before the primary claims the epoch, as the
    // layered service does, and the losing executor commits again in that window: the record
    // still says 5, so the write is accepted.
    let stale_last_index = owning_executor
        .get_last_index(&owned_agent_id, AgentMode::Durable, None)
        .await
        .unwrap();
    assert_eq!(stale_last_index, OplogIndex::from_u64(1));
    loser.add(OplogEntry::suspend().rounded()).await.unwrap();
    loser.commit(CommitLevel::Always).await.unwrap();

    let owner = owning_executor
        .open(
            &mut owning_executor
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            Some(stale_last_index),
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(ShardEpoch(6)),
        )
        .await
        .unwrap();
    // Starting from the stale index, this append would reuse the loser's id and fail-stop the
    // executor that owns the shard.
    owner.add(OplogEntry::exited().rounded()).await.unwrap();
    owner.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(owner.length().await.unwrap(), 3);
    assert_eq!(owner.current_oplog_index().await, OplogIndex::from_u64(3));

    let write = async {
        loser.add(OplogEntry::exited().rounded()).await?;
        loser.commit(CommitLevel::Always).await?;
        Ok::<_, OplogError>(())
    }
    .await;
    match write {
        Err(OplogError::Fenced(fence)) => {
            assert_eq!(fence.expected_epoch, ShardEpoch(5));
            assert_eq!(fence.actual_epoch, Some(ShardEpoch(6)));
        }
        other => panic!("expected the losing executor's write to be fenced, got {other:?}"),
    }
}

#[test]
async fn a_stale_create_of_an_oplog_the_owner_already_created_is_fenced_not_fatal(
    _tracing: &Tracing,
) {
    let tempdir = tempfile::TempDir::new().unwrap();
    let account_id = AccountId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::from_parts(7, 110);
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let owning_executor = fencing_oplog_service(&tempdir, "shared").await;
    let losing_executor = fencing_oplog_service(&tempdir, "shared").await;
    let create_entry = || {
        OplogEntry::create(Box::new(golem_common::model::oplog::CreateParameters {
            standalone_tool: None,
            agent_id,
            component_id: ComponentId(Uuid::from_u128(1)),
            agent_type_name: None,
            canonical_key: None,
            owner_kind: golem_common::model::agent::OwnerKind::ComponentAgent,
            agent_mode: AgentMode::Durable,
            component_revision: ComponentRevision::new(1).unwrap(),
            env: Vec::new(),
            environment_id,
            created_by: account_id,
            parent: None,
            component_size: 100,
            initial_total_linear_memory_size: 100,
            initial_active_plugins: HashSet::new(),
            local_agent_config: Vec::new(),
            constructor_parameters: None,
            instance_id: Uuid::new_v4(),
            create_request: golem_common::model::oplog::CreateRequest::new(
                golem_common::model::oplog::CreateRequestKind::GetOrCreate,
                None,
                golem_common::model::caller::Caller::anonymous(),
                &golem_common::model::invocation_context::InvocationContextStack::fresh_rounded(),
            ),
            never_live: false,
        }))
        .rounded()
    };

    let owner = owning_executor
        .create(
            &mut owning_executor
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            create_entry(),
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(ShardEpoch(6)),
        )
        .await
        .unwrap();
    owner.add(OplogEntry::suspend().rounded()).await.unwrap();
    owner.commit(CommitLevel::Always).await.unwrap();

    // An executor that lost the shard creates the same agent. Its claim is refused, so it writes
    // nothing and must not fail-stop over an oplog that belongs to the owner.
    let stale = losing_executor
        .create(
            &mut losing_executor
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            &owned_agent_id,
            AgentMode::Durable,
            create_entry(),
            make_agent_metadata(agent_id, account_id, environment_id),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(ShardEpoch(5)),
        )
        .await
        .unwrap();
    match stale.fence() {
        Some(fence) => {
            assert_eq!(fence.expected_epoch, ShardEpoch(5));
            assert_eq!(fence.actual_epoch, Some(ShardEpoch(6)));
        }
        None => panic!("the refused create must hand back a fenced oplog"),
    }
    let write = async {
        stale.add(OplogEntry::exited().rounded()).await?;
        stale.commit(CommitLevel::Always).await?;
        Ok::<_, OplogError>(())
    }
    .await;
    assert!(
        matches!(write, Err(OplogError::Fenced(_))),
        "expected the stale create's write to be fenced, got {write:?}"
    );
    assert_eq!(
        owner.length().await.unwrap(),
        2,
        "the stale create must not have appended to the owner's oplog"
    );
}

/// The storages the cross-executor archive scenarios run on: in-memory, and SQLite as a
/// transactional backend. The executors of a scenario share one storage, as executors share a
/// store.
async fn archive_storages(
    tempdir: &tempfile::TempDir,
) -> Vec<(&'static str, Arc<dyn IndexedStorage + Send + Sync>)> {
    let config = golem_common::config::DbSqliteConfig {
        database: tempdir
            .path()
            .join("archive.db")
            .to_string_lossy()
            .into_owned(),
        max_connections: 4,
        foreign_keys: false,
    };
    vec![
        ("in-memory", Arc::new(InMemoryIndexedStorage::new())),
        (
            "sqlite",
            Arc::new(
                SqliteIndexedStorage::configured(&config, 3, 3)
                    .await
                    .unwrap(),
            ),
        ),
    ]
}

/// One executor's view of storage that every executor shares: a primary oplog over `levels`
/// compressed archive levels, and a blob layer below them over `blob` when it is given. Nothing is
/// archived automatically; each test drives the transfer it examines. With a [`PausePoint`], the
/// bottom layer is a [`BlockingArchive`] holding the transfer there until `release` is notified.
/// `calls` counts what reaches the bottom layer.
struct ArchivingExecutor {
    primary: Arc<dyn OplogService>,
    service: MultiLayerOplogService,
    calls: Arc<ArchiveCallCounts>,
    paused: StdMutex<Option<oneshot::Receiver<()>>>,
    release: Arc<Notify>,
}

async fn archiving_executor(
    storage: &Arc<dyn IndexedStorage + Send + Sync>,
    levels: usize,
    blob: Option<&Arc<dyn BlobStorage + Send + Sync>>,
    pause_at: Option<PausePoint>,
) -> ArchivingExecutor {
    let primary: Arc<dyn OplogService> = Arc::new(
        PrimaryOplogService::new(
            storage.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let mut layers: Vec<Arc<dyn OplogArchiveService>> = (1..=levels)
        .map(|level| {
            Arc::new(CompressedOplogArchiveService::new(
                storage.clone(),
                level,
                RetryConfig::default(),
            )) as _
        })
        .collect();
    if let Some(blob_storage) = blob {
        layers.push(Arc::new(blob_level(storage, blob_storage, levels + 1)));
    }
    let (paused_tx, paused) = oneshot::channel();
    let release = Arc::new(Notify::new());
    let mut bottom = layers.pop().unwrap();
    if let Some(pause_at) = pause_at {
        bottom = Arc::new(BlockingArchiveService {
            inner: bottom,
            pause_at,
            paused: Arc::new(Mutex::new(Some(paused_tx))),
            release: release.clone(),
            append_finished: Arc::new(Notify::new()),
        });
    }
    let calls = Arc::new(ArchiveCallCounts::default());
    layers.push(Arc::new(RecordingArchiveService {
        inner: bottom,
        calls: calls.clone(),
    }));
    ArchivingExecutor {
        primary: primary.clone(),
        service: MultiLayerOplogService::new(
            primary,
            nonempty_collections::NEVec::try_from_vec(layers).unwrap(),
            100,
            1,
        ),
        calls,
        paused: StdMutex::new(Some(paused)),
        release,
    }
}

impl ArchivingExecutor {
    async fn open(&self, owned_agent_id: &OwnedAgentId, epoch: u64) -> Arc<dyn Oplog> {
        self.open_as(owned_agent_id, AgentMode::Durable, epoch)
            .await
    }

    async fn open_ephemeral(&self, owned_agent_id: &OwnedAgentId, epoch: u64) -> Arc<dyn Oplog> {
        self.open_as(owned_agent_id, AgentMode::Ephemeral, epoch)
            .await
    }

    async fn open_as(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        epoch: u64,
    ) -> Arc<dyn Oplog> {
        let metadata = AgentMetadata {
            agent_mode,
            fingerprint: archive_fingerprint(),
            ..make_agent_metadata(
                owned_agent_id.agent_id(),
                AccountId::new(),
                owned_agent_id.environment_id(),
            )
        };
        self.service
            .open(
                &mut self.service.lock_lifecycle(&owned_agent_id.agent_id).await,
                &mut OpenContext::default(),
                owned_agent_id,
                agent_mode,
                None,
                metadata,
                default_last_known_status(),
                default_execution_status(agent_mode),
                Some(ShardEpoch(epoch)),
            )
            .await
            .unwrap()
    }

    /// What the primary oplog holds, read from the storage rather than through a handle.
    async fn primary_entries(&self, owned_agent_id: &OwnedAgentId) -> Vec<OplogIndex> {
        self.primary
            .read_source(
                owned_agent_id,
                AgentMode::Durable,
                OplogIndex::INITIAL,
                100,
                None,
            )
            .await
            .unwrap()
            .into_keys()
            .collect()
    }
}

/// A compressed level's length in chunks, read from the storage rather than through a handle.
async fn archive_level_length(
    storage: &Arc<dyn IndexedStorage + Send + Sync>,
    owned_agent_id: &OwnedAgentId,
    level: usize,
) -> u64 {
    CompressedOplogArchiveService::new(storage.clone(), level, RetryConfig::default())
        .open(
            owned_agent_id,
            AgentMode::Durable,
            None,
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .length()
        .await
        .unwrap()
}

/// A shared blob store, standing for the one bucket every executor writes.
fn blob_store() -> Arc<dyn BlobStorage + Send + Sync> {
    Arc::new(InMemoryBlobStorage::new())
}

fn blob_level(
    storage: &Arc<dyn IndexedStorage + Send + Sync>,
    blob_storage: &Arc<dyn BlobStorage + Send + Sync>,
    level: usize,
) -> BlobOplogArchiveService {
    BlobOplogArchiveService::new(
        blob_storage.clone(),
        storage.clone(),
        level,
        RetryConfig::default(),
    )
}

/// The objects a blob level holds for an agent, whether or not its manifest lists them.
async fn blob_objects(
    blob_storage: &Arc<dyn BlobStorage + Send + Sync>,
    owned_agent_id: &OwnedAgentId,
    level: usize,
) -> usize {
    blob_storage
        .list_blobs_below(
            "test",
            "blob_objects",
            BlobStorageNamespace::CompressedOplog {
                environment_id: owned_agent_id.environment_id(),
                type_tag: owned_agent_id.agent_id.type_tag(),
                agent_mode: AgentMode::Durable,
                level,
            },
            &Path::new("chunks").join(agent_path_segment(&owned_agent_id.agent_id)),
        )
        .await
        .unwrap()
        .len()
}

/// Whether a compressed level holds a generation above `epoch`: an open at `epoch` is refused
/// exactly then, and otherwise records `epoch` itself.
async fn level_refuses(
    storage: &Arc<dyn IndexedStorage + Send + Sync>,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    level: usize,
    epoch: u64,
) -> bool {
    CompressedOplogArchiveService::new(storage.clone(), level, RetryConfig::default())
        .open(
            owned_agent_id,
            agent_mode,
            Some(ShardEpoch(epoch)),
            archive_fingerprint(),
        )
        .await
        .unwrap()
        .fence()
        .is_some()
}

fn archiving_agent(name: &str) -> OwnedAgentId {
    OwnedAgentId::new(EnvironmentId::new(), &crate::test_agent_id(name))
}

/// Creates the agent on `executor` at `epoch`, its oplog starting with a `Create` entry that
/// names `instance_id`.
async fn create_archiving_agent(
    executor: &ArchivingExecutor,
    owned_agent_id: &OwnedAgentId,
    instance_id: Uuid,
    epoch: u64,
) -> Arc<dyn Oplog> {
    let account_id = AccountId::new();
    executor
        .service
        .create(
            &mut executor
                .service
                .lock_lifecycle(&owned_agent_id.agent_id)
                .await,
            &mut OpenContext::default(),
            owned_agent_id,
            AgentMode::Durable,
            create_test_entry(
                owned_agent_id.agent_id(),
                AgentMode::Durable,
                ComponentRevision::new(1).unwrap(),
                owned_agent_id.environment_id(),
                account_id,
                instance_id,
            ),
            AgentMetadata {
                fingerprint: AgentFingerprint(instance_id),
                ..make_agent_metadata(
                    owned_agent_id.agent_id(),
                    account_id,
                    owned_agent_id.environment_id(),
                )
            },
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(ShardEpoch(epoch)),
        )
        .await
        .unwrap()
}

/// The instance named by the `Create` entry an agent's oplog starts with, read the way an
/// executor resolves an agent's identity: index 1 alone, through every layer. `None` when the
/// agent does not exist.
async fn created_instance(
    executor: &ArchivingExecutor,
    owned_agent_id: &OwnedAgentId,
) -> Option<Uuid> {
    match executor
        .service
        .read_source(
            owned_agent_id,
            AgentMode::Durable,
            OplogIndex::INITIAL,
            1,
            None,
        )
        .await
        .unwrap()
        .remove(&OplogIndex::INITIAL)
    {
        Some(OplogEntry::Create { parameters, .. }) => Some(parameters.instance_id),
        Some(other) => panic!("the oplog does not start with a Create entry: {other:?}"),
        None => None,
    }
}

/// Starts archiving `oplog` on `executor` and returns once the transfer is held at the
/// executor's pause point. The task completes when the transfer does; a transfer that panics
/// fails it.
async fn start_paused_transfer(
    executor: &ArchivingExecutor,
    oplog: &Arc<dyn Oplog>,
) -> tokio::task::JoinHandle<Result<Option<bool>, String>> {
    let paused = executor
        .paused
        .lock()
        .unwrap()
        .take()
        .expect("the executor holds one transfer");
    let transfer = tokio::spawn({
        let oplog = oplog.clone();
        async move { MultiLayerOplog::try_archive_blocking(&oplog).await }
    });
    tokio::time::timeout(Duration::from_secs(5), paused)
        .await
        .expect("the archive transfer did not reach its pause point")
        .expect("the archive transfer pause signal was dropped");
    transfer
}

fn assert_fenced_by(backend: &str, fence: Option<OplogFence>, expected: u64, actual: Option<u64>) {
    match fence {
        Some(fence) => {
            assert_eq!(fence.expected_epoch, ShardEpoch(expected), "{backend}");
            assert_eq!(fence.actual_epoch, actual.map(ShardEpoch), "{backend}");
        }
        None => panic!("{backend}: expected the superseded owner's oplog to be fenced"),
    }
}

async fn archive_ownership_service(
    storage: &Arc<dyn IndexedStorage + Send + Sync>,
    blob_first: bool,
) -> MultiLayerOplogService {
    let blob = blob_store();
    let primary = Arc::new(
        PrimaryOplogService::new(
            storage.clone(),
            blob.clone(),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await,
    );
    let compressed: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
        storage.clone(),
        if blob_first { 2 } else { 1 },
        RetryConfig::default(),
    ));
    let blob: Arc<dyn OplogArchiveService> =
        Arc::new(blob_level(storage, &blob, if blob_first { 1 } else { 2 }));
    let lower = if blob_first {
        nev![blob, compressed]
    } else {
        nev![compressed, blob]
    };
    MultiLayerOplogService::new(primary, lower, 100, 1)
}

#[test]
async fn ephemeral_archive_ownership_needs_no_primary_epoch_or_seal_service(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    for (backend, storage) in archive_storages(&tempdir).await {
        for blob_first in [false, true] {
            let service = archive_ownership_service(&storage, blob_first).await;
            let id = archiving_agent("ephemeral-lower-ownership");
            let mode = AgentMode::Ephemeral;
            assert!(service.seal_service().is_none());
            for layer in &service.lower {
                layer
                    .open(&id, mode, Some(ShardEpoch(5)), archive_fingerprint())
                    .await
                    .unwrap()
                    .append(&[(OplogIndex::INITIAL, OplogEntry::suspend().rounded())])
                    .await
                    .unwrap();
            }
            service
                .assert_owning_epoch(&id, mode, ShardEpoch(5))
                .await
                .unwrap();

            // Neither opening the lower layers nor asserting ownership may claim the primary.
            let mut lifecycle = service.lock_lifecycle(&id.agent_id).await;
            match storage
                .append(
                    "test",
                    "primary_epoch_absent",
                    "oplog",
                    IndexedStorageNamespace::OpLog {
                        owned_agent_id: id.clone(),
                        agent_mode: mode,
                    },
                    &id.storage_key(),
                    1,
                    vec![1],
                    WriteFence::Epoch(ShardEpoch(5)),
                )
                .await
            {
                Err(IndexedStorageError::Fenced {
                    expected: ShardEpoch(5),
                    actual: None,
                    ..
                }) => {}
                other => panic!("{backend}: expected no primary epoch, got {other:?}"),
            }
            service
                .delete(
                    &mut lifecycle,
                    &id,
                    mode,
                    archive_fingerprint(),
                    Some(ShardEpoch(5)),
                )
                .await
                .unwrap();
            for layer in &service.lower {
                assert!(!layer.exists(&id, mode).await.unwrap(), "{backend}");
            }
            // Deleting a completely absent key remains idempotent.
            service
                .delete(
                    &mut lifecycle,
                    &id,
                    mode,
                    archive_fingerprint(),
                    Some(ShardEpoch(5)),
                )
                .await
                .unwrap();
        }
    }
}

#[test]
async fn ephemeral_delete_rechecks_the_first_lower_epoch_before_any_cleanup(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    for (backend, storage) in archive_storages(&tempdir).await {
        for blob_first in [false, true] {
            let service = archive_ownership_service(&storage, blob_first).await;
            let id = archiving_agent("ephemeral-lower-superseded");
            let mode = AgentMode::Ephemeral;
            let entries = vec![(OplogIndex::INITIAL, OplogEntry::suspend().rounded())];
            for layer in &service.lower {
                layer
                    .open(&id, mode, Some(ShardEpoch(5)), archive_fingerprint())
                    .await
                    .unwrap()
                    .append(&entries)
                    .await
                    .unwrap();
            }
            service
                .assert_owning_epoch(&id, mode, ShardEpoch(5))
                .await
                .unwrap();
            // Only the actual owning layer moves on after the deletion's initial check.
            service
                .lower
                .first()
                .assert_owning_epoch(&id, mode, ShardEpoch(6))
                .await
                .unwrap();
            match service.assert_owning_epoch(&id, mode, ShardEpoch(5)).await {
                Err(OplogError::Fenced(fence)) => {
                    assert_fenced_by(backend, Some(fence), 5, Some(6))
                }
                other => panic!("{backend}: expected a lower-layer fence, got {other:?}"),
            }
            match service
                .delete(
                    &mut service.lock_lifecycle(&id.agent_id).await,
                    &id,
                    mode,
                    archive_fingerprint(),
                    Some(ShardEpoch(5)),
                )
                .await
            {
                Err(OplogError::Fenced(fence)) => {
                    assert_fenced_by(backend, Some(fence), 5, Some(6))
                }
                other => panic!("{backend}: expected an atomic deletion fence, got {other:?}"),
            }
            for layer in &service.lower {
                // Read through a fresh handle: a surviving manifest must still have its objects.
                assert_eq!(
                    layer
                        .read_source(&id, mode, OplogIndex::INITIAL, 1)
                        .await
                        .unwrap(),
                    entries.clone().into_iter().collect(),
                    "{backend}: a fenced delete changed archive data (blob_first={blob_first})"
                );
            }
        }
    }
}

#[test]
async fn ephemeral_delete_without_a_handle_claims_the_current_lower_epoch(_tracing: &Tracing) {
    use crate::services::golem_config::OplogConfig;
    use crate::services::scheduler::SchedulerService;
    use crate::services::shard::{ShardService, ShardServiceDefault};
    use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;
    use golem_common::model::{
        ScheduleId, ScheduledAction, ShardId, ShardLeaseClock, ShardLeaseRevision,
    };
    use std::collections::HashMap;

    struct Scheduler;
    #[async_trait]
    impl SchedulerService for Scheduler {
        async fn schedule(&self, _time: jiff::Timestamp, _action: ScheduledAction) -> ScheduleId {
            ScheduleId::fresh()
        }

        async fn schedule_with_id(
            &self,
            id: ScheduleId,
            _time: jiff::Timestamp,
            _action: ScheduledAction,
        ) -> ScheduleId {
            id
        }

        async fn cancel(&self, _id: ScheduleId) {}
    }

    let tempdir = tempfile::TempDir::new().unwrap();
    for (backend, storage) in archive_storages(&tempdir).await {
        for blob_first in [false, true] {
            for recorded_epoch in [None, Some(4), Some(5), Some(6)] {
                let blobs = blob_store();
                let primary = Arc::new(
                    PrimaryOplogService::new(
                        storage.clone(),
                        blobs.clone(),
                        1,
                        1,
                        100,
                        32,
                        RetryConfig::default(),
                    )
                    .await,
                );
                let mut lower: Vec<Arc<dyn OplogArchiveService>> = Vec::new();
                if !blob_first {
                    lower.push(Arc::new(CompressedOplogArchiveService::new(
                        storage.clone(),
                        1,
                        RetryConfig::default(),
                    )));
                }
                lower.push(Arc::new(blob_level(&storage, &blobs, 0)));
                let service = MultiLayerOplogService::new(
                    primary,
                    nonempty_collections::NEVec::try_from_vec(lower).unwrap(),
                    100,
                    1,
                );
                let id = archiving_agent(&format!(
                    "ephemeral-lower-claim-{blob_first}-{recorded_epoch:?}"
                ));
                let shard = Arc::new(ShardServiceDefault::new());
                shard.register(
                    1,
                    &HashMap::from([(ShardId::new(0), ShardEpoch(5))]),
                    Some(ShardLeaseClock {
                        sent_at: Instant::now(),
                        wall_anchor: std::time::SystemTime::now(),
                        ttl: Duration::from_secs(60),
                    }),
                    ShardLeaseRevision {
                        incarnation: Uuid::new_v4(),
                        number: 1,
                    },
                    std::num::NonZeroUsize::MIN,
                );
                let scheduler: Arc<dyn SchedulerService> = Arc::new(Scheduler);
                service.set_seal_service(Arc::new(super::seal::SealService::new(
                    storage.clone(),
                    blobs,
                    Arc::new(InMemoryKeyValueStorage::new()),
                    shard,
                    Arc::downgrade(&scheduler),
                    OplogConfig {
                        indexed_storage_layers: if blob_first { 1 } else { 2 },
                        blob_storage_layers: 1,
                        ..Default::default()
                    },
                    RetryConfig::default(),
                )));
                let mode = AgentMode::Ephemeral;
                let entries = vec![(OplogIndex::INITIAL, OplogEntry::suspend().rounded())];
                for layer in &service.lower {
                    layer
                        .open(
                            &id,
                            mode,
                            recorded_epoch.map(ShardEpoch),
                            archive_fingerprint(),
                        )
                        .await
                        .unwrap()
                        .append(&entries)
                        .await
                        .unwrap();
                }
                let mut lifecycle = service.lock_lifecycle(&id.agent_id).await;
                let result = service
                    .delete(&mut lifecycle, &id, mode, archive_fingerprint(), None)
                    .await;
                if recorded_epoch == Some(6) {
                    match result {
                        Err(OplogError::Fenced(fence)) => {
                            assert_fenced_by(backend, Some(fence), 5, Some(6))
                        }
                        other => panic!("{backend}: expected a higher-epoch fence, got {other:?}"),
                    }
                    for layer in &service.lower {
                        assert_eq!(
                            layer
                                .read_source(&id, mode, OplogIndex::INITIAL, 1)
                                .await
                                .unwrap(),
                            entries.clone().into_iter().collect(),
                            "{backend}: a refused delete removed archive data"
                        );
                    }
                } else {
                    result.unwrap();
                    for layer in &service.lower {
                        assert!(!layer.exists(&id, mode).await.unwrap(), "{backend}");
                    }
                }
            }
        }
    }
}

#[test]
async fn durable_archive_ownership_stays_with_primary_when_a_lower_epoch_is_higher(
    _tracing: &Tracing,
) {
    let tempdir = tempfile::TempDir::new().unwrap();
    for (backend, storage) in archive_storages(&tempdir).await {
        let service = archive_ownership_service(&storage, false).await;
        let id = archiving_agent("durable-primary-ownership");
        let mode = AgentMode::Durable;
        for layer in &service.lower {
            layer
                .open(&id, mode, Some(ShardEpoch(6)), archive_fingerprint())
                .await
                .unwrap()
                .append(&[(OplogIndex::INITIAL, OplogEntry::suspend().rounded())])
                .await
                .unwrap();
        }
        service
            .primary
            .assert_owning_epoch(&id, mode, ShardEpoch(5))
            .await
            .unwrap();
        service
            .assert_owning_epoch(&id, mode, ShardEpoch(5))
            .await
            .unwrap();
        service
            .delete(
                &mut service.lock_lifecycle(&id.agent_id).await,
                &id,
                mode,
                archive_fingerprint(),
                Some(ShardEpoch(5)),
            )
            .await
            .unwrap();
        for layer in &service.lower {
            assert!(!layer.exists(&id, mode).await.unwrap(), "{backend}");
        }
    }
}

#[test]
async fn a_superseded_owners_in_flight_transfer_cannot_write_the_new_owners_archive(
    _tracing: &Tracing,
) {
    let tempdir = tempfile::TempDir::new().unwrap();
    for (backend, storage) in archive_storages(&tempdir).await {
        let losing_executor = archiving_executor(&storage, 1, None, Some(PausePoint::Append)).await;
        let owning_executor = archiving_executor(&storage, 1, None, None).await;
        let owned_agent_id = archiving_agent("archive-append-after-takeover");

        let loser = losing_executor.open(&owned_agent_id, 5).await;
        loser.add(OplogEntry::suspend().rounded()).await.unwrap();
        loser.commit(CommitLevel::Always).await.unwrap();
        let transfer = start_paused_transfer(&losing_executor, &loser).await;

        // The shard moves while the transfer is in flight. The new owner's open records its epoch
        // on the primary oplog and on the archive level, and it writes.
        let owner = owning_executor.open(&owned_agent_id, 6).await;
        owner.add(OplogEntry::exited().rounded()).await.unwrap();
        owner.commit(CommitLevel::Always).await.unwrap();

        losing_executor.release.notify_one();
        assert_eq!(
            transfer
                .await
                .expect("a refused transfer must stop, not fail its verification"),
            Ok(Some(false)),
            "{backend}: a refused transfer is terminal, not a maintenance failure to retry"
        );

        assert_fenced_by(backend, loser.fence(), 5, Some(6));
        assert_eq!(
            archive_level_length(&storage, &owned_agent_id, 1).await,
            0,
            "{backend}: the superseded owner wrote the new owner's archive level"
        );
        assert_eq!(
            owning_executor.primary_entries(&owned_agent_id).await,
            vec![OplogIndex::INITIAL, OplogIndex::from_u64(2)],
            "{backend}: the superseded owner trimmed the new owner's primary oplog"
        );
    }
}

#[test]
async fn a_superseded_owners_transfer_cannot_trim_the_new_owners_primary_oplog(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    for (backend, storage) in archive_storages(&tempdir).await {
        let losing_executor = archiving_executor(&storage, 1, None, Some(PausePoint::Verify)).await;
        let owning_executor = archiving_executor(&storage, 1, None, None).await;
        let owned_agent_id = archiving_agent("primary-trim-after-takeover");

        let loser = losing_executor.open(&owned_agent_id, 5).await;
        loser.add(OplogEntry::suspend().rounded()).await.unwrap();
        loser.commit(CommitLevel::Always).await.unwrap();
        // The archive append lands before the takeover; the trim of the primary comes after it.
        let transfer = start_paused_transfer(&losing_executor, &loser).await;

        let owner = owning_executor.open(&owned_agent_id, 6).await;
        owner.add(OplogEntry::exited().rounded()).await.unwrap();
        owner.commit(CommitLevel::Always).await.unwrap();

        losing_executor.release.notify_one();
        assert!(
            transfer.await.unwrap().is_ok(),
            "{backend}: a refused trim is terminal, not a maintenance failure to retry"
        );

        assert_eq!(
            owning_executor.primary_entries(&owned_agent_id).await,
            vec![OplogIndex::INITIAL, OplogIndex::from_u64(2)],
            "{backend}: the superseded owner trimmed the new owner's primary oplog"
        );
        // The refused trim latches, so the superseded owner does not write again.
        assert_fenced_by(backend, loser.fence(), 5, Some(6));
        assert!(
            matches!(
                loser.add(OplogEntry::exited().rounded()).await,
                Err(OplogError::Fenced(_))
            ),
            "{backend}"
        );
    }
}

#[test]
async fn an_agent_deleted_by_its_new_owner_gets_no_archive_chunks_back(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    for (backend, storage) in archive_storages(&tempdir).await {
        let losing_executor = archiving_executor(&storage, 1, None, Some(PausePoint::Append)).await;
        let owning_executor = archiving_executor(&storage, 1, None, None).await;
        let owned_agent_id = archiving_agent("archive-append-after-delete");

        let loser = losing_executor.open(&owned_agent_id, 5).await;
        loser.add(OplogEntry::suspend().rounded()).await.unwrap();
        loser.commit(CommitLevel::Always).await.unwrap();
        let transfer = start_paused_transfer(&losing_executor, &loser).await;

        // The new owner takes the agent over and deletes it, taking every recorded generation
        // with it.
        let _owner = owning_executor.open(&owned_agent_id, 6).await;
        owning_executor
            .service
            .delete(
                &mut owning_executor
                    .service
                    .lock_lifecycle(&owned_agent_id.agent_id)
                    .await,
                &owned_agent_id,
                AgentMode::Durable,
                archive_fingerprint(),
                Some(ShardEpoch(6)),
            )
            .await
            .unwrap();

        losing_executor.release.notify_one();
        assert_eq!(
            transfer.await.unwrap(),
            Ok(Some(false)),
            "{backend}: a refused transfer is terminal, not a maintenance failure to retry"
        );

        assert_fenced_by(backend, loser.fence(), 5, None);
        assert!(
            !owning_executor
                .service
                .exists(&owned_agent_id, AgentMode::Durable)
                .await
                .unwrap(),
            "{backend}: the superseded owner's transfer brought the deleted agent's archive back"
        );
    }
}

#[test]
async fn a_superseded_owners_level_transfer_cannot_write_the_next_level(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    for (backend, storage) in archive_storages(&tempdir).await {
        let losing_executor = archiving_executor(&storage, 2, None, Some(PausePoint::Append)).await;
        let owning_executor = archiving_executor(&storage, 2, None, None).await;
        let owned_agent_id = archiving_agent("level-transfer-after-takeover");

        // The entry moves from the primary oplog to level 1, and its transfer on to level 2 is in
        // flight when the shard moves.
        let loser = losing_executor.open(&owned_agent_id, 5).await;
        loser.add(OplogEntry::suspend().rounded()).await.unwrap();
        loser.commit(CommitLevel::Always).await.unwrap();
        MultiLayerOplog::try_archive_blocking(&loser).await.unwrap();
        assert_eq!(
            archive_level_length(&storage, &owned_agent_id, 1).await,
            1,
            "{backend}"
        );
        let transfer = start_paused_transfer(&losing_executor, &loser).await;

        let _owner = owning_executor.open(&owned_agent_id, 6).await;
        losing_executor.release.notify_one();
        assert_eq!(
            transfer
                .await
                .expect("a refused transfer must stop, not fail its verification"),
            Ok(Some(false)),
            "{backend}: a refused transfer is terminal, not a maintenance failure to retry"
        );

        assert_fenced_by(backend, loser.fence(), 5, Some(6));
        assert_eq!(
            archive_level_length(&storage, &owned_agent_id, 2).await,
            0,
            "{backend}: the superseded owner wrote the new owner's level 2"
        );
        assert_eq!(
            archive_level_length(&storage, &owned_agent_id, 1).await,
            1,
            "{backend}: the superseded owner trimmed the new owner's level 1"
        );
    }
}

#[test]
async fn a_superseded_owners_transfer_cannot_list_a_chunk_in_the_blob_layer(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    for (backend, storage) in archive_storages(&tempdir).await {
        let blob_storage = blob_store();
        let losing_executor =
            archiving_executor(&storage, 1, Some(&blob_storage), Some(PausePoint::Append)).await;
        let owning_executor = archiving_executor(&storage, 1, Some(&blob_storage), None).await;
        let owned_agent_id = archiving_agent("blob-transfer-after-takeover");

        // The entry moves from the primary oplog to level 1, and its transfer on to the blob layer
        // is in flight when the shard moves.
        let loser = losing_executor.open(&owned_agent_id, 5).await;
        loser.add(OplogEntry::suspend().rounded()).await.unwrap();
        loser.commit(CommitLevel::Always).await.unwrap();
        MultiLayerOplog::try_archive_blocking(&loser).await.unwrap();
        let transfer = start_paused_transfer(&losing_executor, &loser).await;

        let _owner = owning_executor.open(&owned_agent_id, 6).await;
        losing_executor.release.notify_one();
        assert_eq!(
            transfer
                .await
                .expect("a refused transfer must stop, not fail its verification"),
            Ok(Some(false)),
            "{backend}: a refused transfer is terminal, not a maintenance failure to retry"
        );

        assert_fenced_by(backend, loser.fence(), 5, Some(6));
        let blob = blob_level(&storage, &blob_storage, 2);
        assert_eq!(
            blob.open(
                &owned_agent_id,
                AgentMode::Durable,
                None,
                archive_fingerprint()
            )
            .await
            .unwrap()
            .length()
            .await,
            Ok(0),
            "{backend}: the superseded owner listed a chunk in the new owner's blob layer"
        );
        assert_eq!(
            blob_objects(&blob_storage, &owned_agent_id, 2).await,
            0,
            "{backend}: the refused chunk's object was left behind"
        );
        assert_eq!(
            archive_level_length(&storage, &owned_agent_id, 1).await,
            1,
            "{backend}: the superseded owner trimmed the new owner's level 1"
        );
    }
}

#[test]
async fn an_agent_deleted_by_its_new_owner_gets_no_blob_chunks_back(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    for (backend, storage) in archive_storages(&tempdir).await {
        let blob_storage = blob_store();
        let losing_executor =
            archiving_executor(&storage, 1, Some(&blob_storage), Some(PausePoint::Append)).await;
        let owning_executor = archiving_executor(&storage, 1, Some(&blob_storage), None).await;
        let owned_agent_id = archiving_agent("blob-transfer-after-delete");

        let loser = losing_executor.open(&owned_agent_id, 5).await;
        loser.add(OplogEntry::suspend().rounded()).await.unwrap();
        loser.commit(CommitLevel::Always).await.unwrap();
        MultiLayerOplog::try_archive_blocking(&loser).await.unwrap();
        let transfer = start_paused_transfer(&losing_executor, &loser).await;

        // The new owner takes the agent over and deletes it, blob manifest included.
        let _owner = owning_executor.open(&owned_agent_id, 6).await;
        owning_executor
            .service
            .delete(
                &mut owning_executor
                    .service
                    .lock_lifecycle(&owned_agent_id.agent_id)
                    .await,
                &owned_agent_id,
                AgentMode::Durable,
                archive_fingerprint(),
                Some(ShardEpoch(6)),
            )
            .await
            .unwrap();

        losing_executor.release.notify_one();
        assert_eq!(
            transfer.await.unwrap(),
            Ok(Some(false)),
            "{backend}: a refused transfer is terminal, not a maintenance failure to retry"
        );

        assert_fenced_by(backend, loser.fence(), 5, None);
        assert!(
            !owning_executor
                .service
                .exists(&owned_agent_id, AgentMode::Durable)
                .await
                .unwrap(),
            "{backend}: the superseded owner's transfer brought the deleted agent's blob chunk back"
        );
        assert_eq!(
            blob_objects(&blob_storage, &owned_agent_id, 2).await,
            0,
            "{backend}: the refused chunk's object was left behind"
        );

        // An agent created again under the same id finds nothing of the deleted one below it.
        let _recreated = owning_executor.open(&owned_agent_id, 7).await;
        assert!(
            blob_level(&storage, &blob_storage, 2)
                .read_source(
                    &owned_agent_id,
                    AgentMode::Durable,
                    OplogIndex::INITIAL,
                    100
                )
                .await
                .unwrap()
                .is_empty(),
            "{backend}"
        );
    }
}

#[test]
async fn an_agent_created_again_reads_nothing_of_the_one_deleted_under_a_late_blob_write(
    _tracing: &Tracing,
) {
    let tempdir = tempfile::TempDir::new().unwrap();
    for (backend, storage) in archive_storages(&tempdir).await {
        let blob_storage = blob_store();
        let losing_executor =
            archiving_executor(&storage, 1, Some(&blob_storage), Some(PausePoint::Append)).await;
        let owning_executor = archiving_executor(&storage, 1, Some(&blob_storage), None).await;
        let owned_agent_id = archiving_agent("blob-transfer-after-delete-and-recreate");

        // The old owner creates the agent and archives it to level 1. Its transfer on to the blob
        // layer has read level 1 and is in flight when the shard moves.
        let instance_id = Uuid::new_v4();
        let loser = create_archiving_agent(&losing_executor, &owned_agent_id, instance_id, 5).await;
        loser.add(OplogEntry::suspend().rounded()).await.unwrap();
        loser.commit(CommitLevel::Always).await.unwrap();
        MultiLayerOplog::try_archive_blocking(&loser).await.unwrap();
        let transfer = start_paused_transfer(&losing_executor, &loser).await;

        // The new owner takes the agent over and deletes it, and only then does the old owner's
        // transfer reach the blob layer.
        let _owner = owning_executor.open(&owned_agent_id, 6).await;
        owning_executor
            .service
            .delete(
                &mut owning_executor
                    .service
                    .lock_lifecycle(&owned_agent_id.agent_id)
                    .await,
                &owned_agent_id,
                AgentMode::Durable,
                AgentFingerprint(instance_id),
                Some(ShardEpoch(6)),
            )
            .await
            .unwrap();
        losing_executor.release.notify_one();
        assert_eq!(transfer.await.unwrap(), Ok(Some(false)), "{backend}");

        assert_eq!(
            created_instance(&owning_executor, &owned_agent_id).await,
            None,
            "{backend}: the late blob write brought the deleted agent back"
        );

        // An agent created again under the same id runs and is archived down to the blob layer.
        let recreating_executor = archiving_executor(&storage, 1, Some(&blob_storage), None).await;
        let new_instance = Uuid::new_v4();
        let recreated =
            create_archiving_agent(&recreating_executor, &owned_agent_id, new_instance, 7).await;
        for _ in 0..3 {
            recreated
                .add(OplogEntry::recovery_succeeded().rounded())
                .await
                .unwrap();
        }
        recreated.commit(CommitLevel::Always).await.unwrap();
        while MultiLayerOplog::try_archive_blocking(&recreated).await == Ok(Some(true)) {}

        // An executor that starts afterwards reads only the new agent's history, whatever range
        // it asks for.
        let restarted_executor = archiving_executor(&storage, 1, Some(&blob_storage), None).await;
        assert_eq!(
            created_instance(&restarted_executor, &owned_agent_id).await,
            Some(new_instance),
            "{backend}: the agent created again resolves to the deleted one"
        );
        for n in 2..=4 {
            let history = restarted_executor
                .service
                .read_source(
                    &owned_agent_id,
                    AgentMode::Durable,
                    OplogIndex::INITIAL,
                    n,
                    None,
                )
                .await
                .unwrap();
            assert_eq!(history.len() as u64, n, "{backend}: reading 1..={n}");
            assert!(
                history
                    .values()
                    .skip(1)
                    .all(|entry| matches!(entry, OplogEntry::RecoverySucceeded { .. })),
                "{backend}: reading 1..={n} returned the deleted agent's entries: {history:?}"
            );
        }
    }
}

#[test]
async fn a_stale_blob_level_handle_can_neither_list_nor_drop_chunks(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    for (backend, storage) in archive_storages(&tempdir).await {
        let blob_storage = blob_store();
        let level = blob_level(&storage, &blob_storage, 2);
        let owned_agent_id = archiving_agent("blob-level-stale-writes");
        let entries = |range: std::ops::RangeInclusive<u64>| {
            range
                .map(|idx| (OplogIndex::from_u64(idx), OplogEntry::suspend().rounded()))
                .collect::<Vec<_>>()
        };
        let stored = |from: u64, n: u64| {
            let level = &level;
            let owned_agent_id = &owned_agent_id;
            async move {
                level
                    .read_source(
                        owned_agent_id,
                        AgentMode::Durable,
                        OplogIndex::from_u64(from),
                        n,
                    )
                    .await
                    .unwrap()
                    .into_keys()
                    .map(|idx| idx.as_u64())
                    .collect::<Vec<_>>()
            }
        };

        let stale = level
            .open(
                &owned_agent_id,
                AgentMode::Durable,
                Some(ShardEpoch(5)),
                archive_fingerprint(),
            )
            .await
            .unwrap();
        stale.append(&entries(1..=3)).await.unwrap();
        let stale_writer = level
            .open(
                &owned_agent_id,
                AgentMode::Durable,
                Some(ShardEpoch(5)),
                archive_fingerprint(),
            )
            .await
            .unwrap();
        let owner = level
            .open(
                &owned_agent_id,
                AgentMode::Durable,
                Some(ShardEpoch(6)),
                archive_fingerprint(),
            )
            .await
            .unwrap();

        // The older generation's object is stored, its manifest entry refused, and the object
        // deleted again.
        match stale_writer.append(&entries(4..=6)).await {
            Err(OplogError::Fenced(fence)) => {
                assert_eq!(fence.expected_epoch, ShardEpoch(5), "{backend}");
                assert_eq!(fence.actual_epoch, Some(ShardEpoch(6)), "{backend}");
            }
            other => panic!("{backend}: expected the stale append to be fenced, got {other:?}"),
        }
        assert_eq!(
            level
                .get_last_index(&owned_agent_id, AgentMode::Durable)
                .await
                .unwrap(),
            OplogIndex::from_u64(3),
            "{backend}"
        );
        assert_eq!(stored(1, 3).await, vec![1, 2, 3], "{backend}");
        assert_eq!(
            blob_objects(&blob_storage, &owned_agent_id, 2).await,
            1,
            "{backend}"
        );

        // A trim by the older generation is refused and deletes nothing.
        match stale.drop_prefix(OplogIndex::from_u64(3)).await {
            Err(OplogError::Fenced(fence)) => {
                assert_eq!(fence.expected_epoch, ShardEpoch(5), "{backend}");
                assert_eq!(fence.actual_epoch, Some(ShardEpoch(6)), "{backend}");
            }
            other => panic!("{backend}: expected the stale trim to be fenced, got {other:?}"),
        }
        assert_eq!(stored(1, 3).await, vec![1, 2, 3], "{backend}");
        assert_eq!(
            blob_objects(&blob_storage, &owned_agent_id, 2).await,
            1,
            "{backend}"
        );

        // The owner's trim takes the chunk out of the manifest, then deletes its object.
        assert_eq!(
            owner.drop_prefix(OplogIndex::from_u64(3)).await.unwrap(),
            1,
            "{backend}"
        );
        assert!(stored(1, 3).await.is_empty(), "{backend}");
        assert_eq!(
            blob_objects(&blob_storage, &owned_agent_id, 2).await,
            0,
            "{backend}"
        );
    }
}

#[test]
async fn blob_level_handles_see_each_others_chunks(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    for (backend, storage) in archive_storages(&tempdir).await {
        let blob_storage = blob_store();
        let level = blob_level(&storage, &blob_storage, 2);
        let owned_agent_id = archiving_agent("blob-level-two-handles");
        let entries = |range: std::ops::RangeInclusive<u64>| {
            range
                .map(|idx| (OplogIndex::from_u64(idx), OplogEntry::suspend().rounded()))
                .collect::<Vec<_>>()
        };
        let keys = |read: BTreeMap<OplogIndex, OplogEntry>| {
            read.into_keys().map(|idx| idx.as_u64()).collect::<Vec<_>>()
        };

        let first = level
            .open(
                &owned_agent_id,
                AgentMode::Durable,
                Some(ShardEpoch(5)),
                archive_fingerprint(),
            )
            .await
            .unwrap();
        let second = level
            .open(
                &owned_agent_id,
                AgentMode::Durable,
                Some(ShardEpoch(5)),
                archive_fingerprint(),
            )
            .await
            .unwrap();
        first.append(&entries(1..=3)).await.unwrap();
        assert_eq!(
            keys(
                second
                    .read_source(OplogIndex::from_u64(1), 3)
                    .await
                    .unwrap()
            ),
            vec![1, 2, 3],
            "{backend}"
        );
        second.append(&entries(4..=6)).await.unwrap();
        assert_eq!(
            keys(first.read_source(OplogIndex::from_u64(1), 6).await.unwrap()),
            vec![1, 2, 3, 4, 5, 6],
            "{backend}"
        );
        assert_eq!(first.length().await, Ok(2), "{backend}");
        assert_eq!(
            first.current_oplog_index().await,
            Ok(OplogIndex::from_u64(6)),
            "{backend}"
        );
    }
}

#[test]
async fn a_fenced_oplog_starts_no_archive_transfer(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    for (backend, storage) in archive_storages(&tempdir).await {
        // Durable: the entry the superseded owner committed is still in its primary oplog, and an
        // archive run would transfer it.
        let losing_executor = archiving_executor(&storage, 1, None, None).await;
        let owning_executor = archiving_executor(&storage, 1, None, None).await;
        let owned_agent_id = archiving_agent("durable-archive-after-fence");
        let loser = losing_executor.open(&owned_agent_id, 5).await;
        loser.add(OplogEntry::suspend().rounded()).await.unwrap();
        loser.commit(CommitLevel::Always).await.unwrap();
        let _owner = owning_executor.open(&owned_agent_id, 6).await;
        let refused = async {
            loser.add(OplogEntry::exited().rounded()).await?;
            loser.commit(CommitLevel::Always).await
        }
        .await;
        assert!(matches!(refused, Err(OplogError::Fenced(_))), "{backend}");

        assert_eq!(
            MultiLayerOplog::try_archive_blocking(&loser).await,
            Ok(Some(false)),
            "{backend}"
        );
        assert_eq!(
            losing_executor.calls.append.load(Ordering::Relaxed),
            0,
            "{backend}: a fenced durable oplog started a transfer"
        );

        // Ephemeral: the newer handle's entry sits in level 1, and an archive run through the
        // older one would move it to the blob layer.
        let executor = archiving_executor(&storage, 1, Some(&blob_store()), None).await;
        let owned_agent_id = archiving_agent("ephemeral-archive-after-fence");
        let older = executor.open_ephemeral(&owned_agent_id, 5).await;
        let newer = executor.open_ephemeral(&owned_agent_id, 7).await;
        newer.add(OplogEntry::suspend().rounded()).await.unwrap();
        newer.commit(CommitLevel::Always).await.unwrap();
        let refused = async {
            older.add(OplogEntry::exited().rounded()).await?;
            older.commit(CommitLevel::Always).await
        }
        .await;
        assert!(matches!(refused, Err(OplogError::Fenced(_))), "{backend}");

        assert_eq!(
            EphemeralOplog::try_archive_blocking(&older).await,
            Ok(Some(false)),
            "{backend}"
        );
        assert_eq!(
            executor.calls.append.load(Ordering::Relaxed),
            0,
            "{backend}: a fenced ephemeral oplog started a transfer"
        );
    }
}

#[test]
async fn a_stale_open_records_nothing_on_the_archive_levels(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    for (backend, storage) in archive_storages(&tempdir).await {
        // Durable: the owner has claimed the primary oplog but not yet opened its archive level.
        // An open at an older epoch is refused at the primary and claims nothing on the level.
        let owning_executor = archiving_executor(&storage, 1, None, None).await;
        let stale_executor = archiving_executor(&storage, 1, None, None).await;
        let owned_agent_id = archiving_agent("stale-durable-open");
        let metadata = make_agent_metadata(
            owned_agent_id.agent_id(),
            AccountId::new(),
            owned_agent_id.environment_id(),
        );
        let _owner = owning_executor
            .primary
            .open(
                &mut owning_executor
                    .primary
                    .lock_lifecycle(&owned_agent_id.agent_id)
                    .await,
                &mut OpenContext::default(),
                &owned_agent_id,
                AgentMode::Durable,
                None,
                metadata,
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                Some(ShardEpoch(6)),
            )
            .await
            .unwrap();
        let stale = stale_executor.open(&owned_agent_id, 5).await;
        assert_fenced_by(backend, stale.fence(), 5, Some(6));
        assert!(
            !level_refuses(&storage, &owned_agent_id, AgentMode::Durable, 1, 1).await,
            "{backend}: a stale durable open claimed the archive level"
        );

        // Ephemeral: the owner has recorded level 1 but not level 2. An open at an older epoch is
        // refused at level 1 and claims nothing on level 2.
        let executor = archiving_executor(&storage, 2, None, None).await;
        let owned_agent_id = archiving_agent("stale-ephemeral-open");
        assert!(!level_refuses(&storage, &owned_agent_id, AgentMode::Ephemeral, 1, 7).await);
        let stale = executor.open_ephemeral(&owned_agent_id, 5).await;
        assert_fenced_by(backend, stale.fence(), 5, Some(7));
        assert!(
            !level_refuses(&storage, &owned_agent_id, AgentMode::Ephemeral, 2, 1).await,
            "{backend}: a stale ephemeral open claimed the lower archive level"
        );
    }
}

#[test]
async fn a_stale_archive_level_handle_cannot_trim_the_owners_level(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    for (backend, storage) in archive_storages(&tempdir).await {
        let level = CompressedOplogArchiveService::new(storage.clone(), 1, RetryConfig::default());
        let owned_agent_id = archiving_agent("archive-level-trim");
        let entries = |range: std::ops::RangeInclusive<u64>| {
            range
                .map(|idx| (OplogIndex::from_u64(idx), OplogEntry::suspend().rounded()))
                .collect::<Vec<_>>()
        };

        // Read through a handle of its own, so what the level holds comes from the storage rather
        // than from a writer's cache.
        let stored = |from: u64, n: u64| {
            let level = &level;
            let owned_agent_id = &owned_agent_id;
            async move {
                level
                    .read_source(
                        owned_agent_id,
                        AgentMode::Durable,
                        OplogIndex::from_u64(from),
                        n,
                    )
                    .await
                    .unwrap()
                    .into_keys()
                    .map(|idx| idx.as_u64())
                    .collect::<Vec<_>>()
            }
        };

        let stale = level
            .open(
                &owned_agent_id,
                AgentMode::Durable,
                Some(ShardEpoch(5)),
                archive_fingerprint(),
            )
            .await
            .unwrap();
        stale.append(&entries(1..=3)).await.unwrap();
        let owner = level
            .open(
                &owned_agent_id,
                AgentMode::Durable,
                Some(ShardEpoch(6)),
                archive_fingerprint(),
            )
            .await
            .unwrap();

        // A trim by the older generation is refused, removes nothing, and latches.
        match stale.drop_prefix(OplogIndex::from_u64(3)).await {
            Err(OplogError::Fenced(fence)) => {
                assert_eq!(fence.expected_epoch, ShardEpoch(5), "{backend}");
                assert_eq!(fence.actual_epoch, Some(ShardEpoch(6)), "{backend}");
            }
            other => panic!("{backend}: expected the stale trim to be fenced, got {other:?}"),
        }
        assert_eq!(stored(1, 3).await, vec![1, 2, 3], "{backend}");
        assert!(stale.fence().is_some(), "{backend}");
        assert!(
            matches!(
                stale.append(&entries(4..=4)).await,
                Err(OplogError::Fenced(_))
            ),
            "{backend}"
        );

        // The owner empties the level. The level is deleted but its generation stays: an older
        // one is still refused at open, and the owner keeps writing the level.
        owner.drop_prefix(OplogIndex::from_u64(3)).await.unwrap();
        assert!(
            !level
                .exists(&owned_agent_id, AgentMode::Durable)
                .await
                .unwrap(),
            "{backend}"
        );
        assert!(
            level_refuses(&storage, &owned_agent_id, AgentMode::Durable, 1, 5).await,
            "{backend}"
        );
        owner.append(&entries(4..=4)).await.unwrap();
        assert_eq!(stored(1, 4).await, vec![4], "{backend}");
    }
}

#[test]
async fn an_older_ephemeral_handle_stays_fenced_after_a_newer_owner_archives(_tracing: &Tracing) {
    let tempdir = tempfile::TempDir::new().unwrap();
    for (backend, storage) in archive_storages(&tempdir).await {
        let executor = archiving_executor(&storage, 1, Some(&blob_store()), None).await;
        let owned_agent_id = archiving_agent("archived-ephemeral");

        // Each generation writes and is archived as at the end of its instance: every entry moves
        // to the blob layer, and the emptied level is deleted.
        let older = executor.open_ephemeral(&owned_agent_id, 5).await;
        older.add(OplogEntry::suspend().rounded()).await.unwrap();
        older.commit(CommitLevel::Always).await.unwrap();
        while EphemeralOplog::try_archive_blocking(&older).await == Ok(Some(true)) {}

        let newer = executor.open_ephemeral(&owned_agent_id, 6).await;
        newer.add(OplogEntry::exited().rounded()).await.unwrap();
        newer.commit(CommitLevel::Always).await.unwrap();
        while EphemeralOplog::try_archive_blocking(&newer).await == Ok(Some(true)) {}

        // The emptied level keeps the newer generation, so the older handle's next write is
        // refused.
        assert!(
            !CompressedOplogArchiveService::new(storage.clone(), 1, RetryConfig::default())
                .exists(&owned_agent_id, AgentMode::Ephemeral)
                .await
                .unwrap(),
            "{backend}"
        );
        assert!(
            level_refuses(&storage, &owned_agent_id, AgentMode::Ephemeral, 1, 5).await,
            "{backend}: the emptied level forgot the newer generation"
        );
        let refused = async {
            older.add(OplogEntry::exited().rounded()).await?;
            older.commit(CommitLevel::Always).await
        }
        .await;
        assert!(matches!(refused, Err(OplogError::Fenced(_))), "{backend}");
        assert_fenced_by(backend, older.fence(), 5, Some(6));
    }
}

/// A read whose deserialization is handed to the blocking pool after the runtime began shutting it
/// down is cancelled by that shutdown, not by a storage failure. It parks until the runtime drops
/// it instead of panicking, while corrupt stored entries still fail the read.
#[test]
fn a_read_that_outlives_the_blocking_pool_parks_instead_of_failing() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let indexed_storage = Arc::new(InMemoryIndexedStorage::new());
    let agent_id = AgentId::from_parts(7, 111);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &agent_id);
    let namespace = IndexedStorageNamespace::OpLog {
        owned_agent_id: owned_agent_id.clone(),
        agent_mode: AgentMode::Durable,
    };
    let key = owned_agent_id.storage_key();
    let entry = OplogEntry::exited().rounded();

    let service = runtime.block_on(async {
        for (idx, value) in [(1, serialize(&entry).unwrap()), (2, vec![0xff, 0xff, 0xff])] {
            indexed_storage
                .append(
                    "oplog",
                    "append",
                    "entry",
                    namespace.clone(),
                    &key,
                    idx,
                    value,
                    WriteFence::Unfenced,
                )
                .await
                .unwrap();
        }
        PrimaryOplogService::new(
            indexed_storage.clone(),
            Arc::new(InMemoryBlobStorage::new()),
            1,
            1,
            100,
            32,
            RetryConfig::default(),
        )
        .await
    });

    let read = |idx: u64| {
        service.read_source(
            &owned_agent_id,
            AgentMode::Durable,
            OplogIndex::from_u64(idx),
            1,
            None,
        )
    };

    let live = runtime.block_on(read(1)).unwrap();
    assert_eq!(live.get(&OplogIndex::from_u64(1)), Some(&entry));
    let corrupt = runtime
        .block_on(read(2))
        .expect_err("a corrupt stored entry must fail the read without panicking");
    assert_eq!(corrupt.agent_id, agent_id);
    assert!(
        corrupt.to_string().contains("oplog entry 2")
            && corrupt
                .to_string()
                .contains("unknown serialization version: 255"),
        "{corrupt}"
    );

    let handle = runtime.handle().clone();
    drop(runtime);
    let _entered = handle.enter();
    let refused = tokio::task::spawn_blocking(|| ()).now_or_never();
    assert!(
        matches!(&refused, Some(Err(error)) if error.is_cancelled()),
        "the blocking pool of a shut down runtime cancels new work"
    );

    let after_shutdown = std::panic::catch_unwind(AssertUnwindSafe(|| read(1).now_or_never()));
    assert!(
        matches!(after_shutdown, Ok(None)),
        "a read cancelled by the runtime shutdown must park, not panic"
    );
}

fn test_invocation_id(value: String) -> InvocationId {
    InvocationId(Uuid::new_v5(&Uuid::NAMESPACE_OID, value.as_bytes()))
}

#[test]
#[test_r::timeout("30s")]
async fn indeterminate_stage_commit_is_independent_of_another_stage() {
    {
        let indexed = Arc::new(ReadCountingIndexedStorage::new());
        let service = append_reconciliation_service(indexed.clone()).await;
        let metadata = make_agent_metadata(
            AgentId::from_parts(7, 2255),
            AccountId::new(),
            EnvironmentId::new(),
        );
        let id = metadata.owned_agent_id();
        let stage_id = Uuid::new_v4();
        let old = service
            .create_staged(&id, AgentMode::Durable, stage_id, metadata.clone())
            .await
            .unwrap();
        // Empty commits do not need to validate ownership of a synthetic stage key.
        old.commit(CommitLevel::Always).await.unwrap();
        let namespace = IndexedStorageNamespace::StagedOpLog {
            owned_agent_id: id.clone(),
            agent_mode: AgentMode::Durable,
        };
        let (waiting, resume) = indexed.pause_next_read(namespace, false);
        indexed.inject_append_many_failure(InjectedAppendFailure::IndeterminateBeforeWrite);
        old.add(OplogEntry::suspend()).await.unwrap();
        let committing = tokio::spawn(async move { old.commit(CommitLevel::Always).await });
        waiting.await.unwrap();
        let replacement = service
            .create_staged(&id, AgentMode::Durable, Uuid::new_v4(), metadata)
            .await
            .unwrap();
        replacement.add(OplogEntry::exited()).await.unwrap();
        replacement.commit(CommitLevel::Always).await.unwrap();
        resume.send(()).unwrap();
        committing.await.unwrap().unwrap();
        assert_eq!(replacement.length().await.unwrap(), 1);
    }
}

#[test]
#[test_r::timeout("30s")]
async fn discarding_one_stage_does_not_remove_another_stage() {
    let indexed = Arc::new(ReadCountingIndexedStorage::new());
    let service = PrimaryOplogService::new(
        indexed.clone(),
        Arc::new(InMemoryBlobStorage::new()),
        1,
        1,
        100,
        0,
        append_reconciliation_retry_config(),
    )
    .await;
    let metadata = make_agent_metadata(
        AgentId::from_parts(7, 2256),
        AccountId::new(),
        EnvironmentId::new(),
    );
    let id = metadata.owned_agent_id();
    let stage_id = Uuid::new_v4();
    let stage = service
        .create_staged(&id, AgentMode::Durable, stage_id, metadata.clone())
        .await
        .unwrap();
    let other_id = Uuid::new_v4();
    let other = service
        .create_staged(&id, AgentMode::Durable, other_id, metadata)
        .await
        .unwrap();
    stage.add(OplogEntry::suspend()).await.unwrap();
    stage.add(OplogEntry::exited()).await.unwrap();
    stage.commit(CommitLevel::Always).await.unwrap();
    stage.stop_and_wait().await.unwrap();
    other.add(OplogEntry::suspend()).await.unwrap();
    other.commit(CommitLevel::Always).await.unwrap();
    service
        .discard_staged(&id, AgentMode::Durable, stage_id)
        .await
        .unwrap();
    assert!(
        !service
            .staged_exists(&id, AgentMode::Durable, stage_id)
            .await
            .unwrap()
    );
    assert!(
        service
            .staged_exists(&id, AgentMode::Durable, other_id)
            .await
            .unwrap()
    );
    other.add(OplogEntry::exited()).await.unwrap();
    other.commit(CommitLevel::Always).await.unwrap();
    assert_eq!(other.length().await.unwrap(), 2);
}

struct ReusableAcquisitionFixture {
    indexed: Arc<ReadCountingIndexedStorage>,
    blobs: Arc<ReadCountingBlobStorage>,
    seal: Arc<SealService>,
    shard: Arc<crate::services::shard::ShardServiceDefault>,
    _scheduler: Arc<dyn crate::services::scheduler::SchedulerService>,
    metadata: AgentMetadata,
    service: MultiLayerOplogService,
    writer: Arc<dyn Oplog>,
}

impl ReusableAcquisitionFixture {
    async fn new() -> Self {
        use crate::services::golem_config::OplogConfig;
        use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;

        let indexed = Arc::new(ReadCountingIndexedStorage::new());
        let blobs = Arc::new(ReadCountingBlobStorage::new());
        let shard = Arc::new(crate::services::shard::ShardServiceDefault::new());
        Self::register(&shard, 6);
        let scheduler: Arc<dyn crate::services::scheduler::SchedulerService> =
            Arc::new(TestSealScheduler);
        let seal = Arc::new(SealService::new(
            indexed.clone(),
            blobs.clone(),
            Arc::new(InMemoryKeyValueStorage::new()),
            shard.clone(),
            Arc::downgrade(&scheduler),
            OplogConfig {
                indexed_storage_layers: 2,
                blob_storage_layers: 1,
                ..Default::default()
            },
            RetryConfig::default(),
        ));
        let service = Self::service(indexed.clone(), blobs.clone(), seal.clone()).await;
        let mut metadata = make_agent_metadata(
            AgentId::from_parts(7, 21250),
            AccountId::new(),
            EnvironmentId::new(),
        );
        metadata.last_known_status.oplog_idx = OplogIndex::INITIAL;
        let target = metadata.owned_agent_id();
        let writer = service
            .create_fresh(
                &mut service.lock_lifecycle(&target.agent_id).await,
                &mut OpenContext::default(),
                &target,
                AgentMode::Durable,
                create_test_entry(
                    target.agent_id,
                    AgentMode::Durable,
                    ComponentRevision::INITIAL,
                    target.environment_id,
                    metadata.created_by,
                    metadata.fingerprint.0,
                ),
                metadata.clone(),
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                Some(ShardEpoch(6)),
            )
            .await
            .unwrap();
        Self {
            indexed,
            blobs,
            seal,
            shard,
            _scheduler: scheduler,
            metadata,
            service,
            writer,
        }
    }

    fn register(shard: &crate::services::shard::ShardServiceDefault, epoch: u64) {
        use crate::services::shard::ShardService;
        use golem_common::model::{ShardId, ShardLeaseClock, ShardLeaseRevision};
        shard.register(
            1,
            &std::collections::HashMap::from([(ShardId::new(0), ShardEpoch(epoch))]),
            Some(ShardLeaseClock {
                sent_at: Instant::now(),
                wall_anchor: std::time::SystemTime::now(),
                ttl: Duration::from_secs(60),
            }),
            ShardLeaseRevision {
                incarnation: Uuid::from_u128(21250),
                number: epoch,
            },
            std::num::NonZeroUsize::MIN,
        );
    }

    async fn service(
        indexed: Arc<ReadCountingIndexedStorage>,
        blobs: Arc<ReadCountingBlobStorage>,
        seal: Arc<SealService>,
    ) -> MultiLayerOplogService {
        let primary = Arc::new(
            PrimaryOplogService::new(
                indexed.clone(),
                blobs.clone(),
                100,
                100,
                1024,
                32,
                RetryConfig::default(),
            )
            .await,
        );
        let service = MultiLayerOplogService::new(
            primary,
            nev![
                Arc::new(CompressedOplogArchiveService::new(
                    indexed.clone(),
                    1,
                    RetryConfig::default()
                )) as Arc<dyn OplogArchiveService>,
                Arc::new(BlobOplogArchiveService::new(
                    blobs,
                    indexed,
                    0,
                    RetryConfig::default()
                )) as Arc<dyn OplogArchiveService>,
            ],
            100,
            100,
        );
        service.set_seal_service(seal);
        service
    }

    async fn pin_attempt(&self, lifecycle: &OplogLifecycleGuard) -> Arc<OplogReadAttempt> {
        let target = self.metadata.owned_agent_id();
        let pin = self
            .service
            .pin_reusable(lifecycle, &target.agent_id, ShardEpoch(6))
            .await
            .unwrap();
        Arc::new(
            self.seal
                .begin_creation_read_attempt(
                    &target,
                    AgentMode::Durable,
                    AcquisitionReadOwnership::Reusable(pin),
                )
                .await
                .unwrap(),
        )
    }

    async fn open(
        &self,
        lifecycle: &mut OplogLifecycleGuard,
        context: &mut OpenContext,
    ) -> Result<Arc<dyn Oplog>, WorkerExecutorError> {
        self.service
            .open(
                lifecycle,
                context,
                &self.metadata.owned_agent_id(),
                AgentMode::Durable,
                None,
                self.metadata.clone(),
                default_last_known_status(),
                default_execution_status(AgentMode::Durable),
                Some(ShardEpoch(6)),
            )
            .await
    }
}

#[test]
#[test_r::timeout("30s")]
async fn reusable_acquisition_pins_outer_cache_handle_without_a_claim() {
    let f = ReusableAcquisitionFixture::new().await;
    let target = f.metadata.owned_agent_id();
    let mut lifecycle = f.service.lock_lifecycle(&target.agent_id).await;
    f.indexed.lifecycle_calls.lock().unwrap().clear();
    f.blobs.reset();
    let attempt = f.pin_attempt(&lifecycle).await;
    assert!(attempt.validate_reusable(&lifecycle).await);
    assert_eq!(
        attempt
            .get_last_index(&f.service, &target, AgentMode::Durable)
            .await
            .unwrap(),
        OplogIndex::INITIAL
    );
    let mut context = OpenContext {
        attempt: Some(attempt.clone()),
        ..Default::default()
    };
    let reused = f.open(&mut lifecycle, &mut context).await.unwrap();
    assert!(
        Arc::ptr_eq(&reused, &f.writer),
        "activation must retain the cached outer wrapper"
    );
    assert!(f.indexed.lifecycle_calls.lock().unwrap().is_empty());
    assert!(f.blobs.seal_lists().is_empty());
    assert!(
        f.service
            .pin_reusable(&lifecycle, &target.agent_id, ShardEpoch(5))
            .await
            .is_none()
    );
    assert!(
        f.service
            .pin_reusable(&lifecycle, &target.agent_id, ShardEpoch(7))
            .await
            .is_none()
    );
    drop(lifecycle);
    let lifecycle = f.service.lock_lifecycle(&target.agent_id).await;
    assert!(
        !attempt.validate_reusable(&lifecycle).await,
        "relocking cannot extend a pin"
    );
    drop(lifecycle);
    f.writer.stop_and_wait().await.unwrap();
}

#[test]
#[test_r::timeout("30s")]
async fn reusable_acquisition_retirement_invalidates_and_claimed_retry_reads_seal() {
    let f = ReusableAcquisitionFixture::new().await;
    let target = f.metadata.owned_agent_id();
    let mut lifecycle = f.service.lock_lifecycle(&target.agent_id).await;
    let attempt = f.pin_attempt(&lifecycle).await;
    let namespace = IndexedStorageNamespace::OpLog {
        owned_agent_id: target.clone(),
        agent_mode: AgentMode::Durable,
    };
    let (started, resume) = f.indexed.pause_next_read(namespace, true);
    let (read, ()) = tokio::join!(
        attempt.get_last_index(&f.service, &target, AgentMode::Durable),
        async {
            started.await.unwrap();
            f.writer.retire();
            resume.send(()).unwrap();
        },
    );
    read.unwrap();
    assert!(!attempt.validate_reusable(&lifecycle).await);
    let mut context = OpenContext {
        attempt: Some(attempt),
        ..Default::default()
    };
    let error = f
        .open(&mut lifecycle, &mut context)
        .await
        .expect_err("retirement must not construct from an unclaimed read");
    assert!(OplogReadAttempt::is_invalidated_error(&error));
    context = OpenContext::new(context.purpose);

    // A fresh local owner archives the entries and publishes a seal before the retry.
    let replacement = f.open(&mut lifecycle, &mut context).await.unwrap();
    MultiLayerOplog::try_archive_blocking(&replacement)
        .await
        .unwrap();
    MultiLayerOplog::try_archive_blocking(&replacement)
        .await
        .unwrap();
    let pending = f
        .seal
        .prepare(f.metadata.clone(), ShardEpoch(6))
        .await
        .unwrap()
        .unwrap();
    replacement.retire();
    f.seal.remove_moved_copies(&pending).await.unwrap();
    assert!(f.seal.release(&pending).await.unwrap());
    f.indexed.lifecycle_calls.lock().unwrap().clear();
    f.indexed.reset();
    f.blobs.reset();
    let claim = f
        .seal
        .claim_for_acquisition(&target, AgentMode::Durable, ShardEpoch(6))
        .await
        .unwrap();
    assert_eq!(f.indexed.reads(), 0, "claim precedes the bound read");
    let retry = f
        .seal
        .begin_creation_read_attempt(
            &target,
            AgentMode::Durable,
            AcquisitionReadOwnership::Claimed(claim),
        )
        .await
        .unwrap();
    assert_eq!(
        retry
            .get_last_index(&f.service, &target, AgentMode::Durable)
            .await
            .unwrap(),
        OplogIndex::INITIAL
    );
    assert_eq!(
        retry.record().unwrap().writer_nonce,
        pending.record.writer_nonce
    );
    assert_eq!(
        f.indexed.lifecycle_calls.lock().unwrap().first(),
        Some(&"claim_key_epoch")
    );
    assert!(!f.blobs.seal_lists().is_empty());
    f.seal
        .remove_inserted_claim(&target, retry.take_claim().await.unwrap())
        .await
        .unwrap();
}

#[test]
#[test_r::timeout("30s")]
async fn reusable_acquisition_stale_local_handle_cannot_modify_a_newer_seal() {
    let f = ReusableAcquisitionFixture::new().await;
    let target = f.metadata.owned_agent_id();
    let mut lifecycle = f.service.lock_lifecycle(&target.agent_id).await;
    let attempt = f.pin_attempt(&lifecycle).await;
    ReusableAcquisitionFixture::register(&f.shard, 7);
    let higher =
        ReusableAcquisitionFixture::service(f.indexed.clone(), f.blobs.clone(), f.seal.clone())
            .await;
    let current = higher
        .open(
            &mut higher.lock_lifecycle(&target.agent_id).await,
            &mut OpenContext::default(),
            &target,
            AgentMode::Durable,
            None,
            f.metadata.clone(),
            default_last_known_status(),
            default_execution_status(AgentMode::Durable),
            Some(ShardEpoch(7)),
        )
        .await
        .unwrap();
    MultiLayerOplog::try_archive_blocking(&current)
        .await
        .unwrap();
    MultiLayerOplog::try_archive_blocking(&current)
        .await
        .unwrap();
    let pending = f
        .seal
        .prepare(f.metadata.clone(), ShardEpoch(7))
        .await
        .unwrap()
        .unwrap();
    current.retire();
    f.seal.remove_moved_copies(&pending).await.unwrap();
    assert!(f.seal.release(&pending).await.unwrap());
    f.blobs.reset();
    assert!(
        attempt
            .get_last_index(&f.service, &target, AgentMode::Durable)
            .await
            .is_err()
    );
    assert!(!attempt.validate_reusable(&lifecycle).await);
    assert!(
        f.blobs.seal_lists().is_empty(),
        "an unclaimed pin must retry before selecting a seal"
    );
    // The local E handle has not observed E'. Its next append must discover the missing fence.
    f.writer.add(OplogEntry::suspend()).await.unwrap();
    assert!(matches!(
        f.writer.commit(CommitLevel::Always).await,
        Err(OplogError::Fenced(_))
    ));
    assert!(!attempt.validate_reusable(&lifecycle).await);
    let mut context = OpenContext {
        attempt: Some(attempt),
        ..Default::default()
    };
    assert!(OplogReadAttempt::is_invalidated_error(
        &f.open(&mut lifecycle, &mut context).await.unwrap_err()
    ));
    assert_eq!(
        f.seal
            .record_in_mode(&target, AgentMode::Durable)
            .await
            .unwrap()
            .unwrap()
            .writer_nonce,
        pending.record.writer_nonce
    );
    f.writer.stop_and_wait().await.unwrap();
}

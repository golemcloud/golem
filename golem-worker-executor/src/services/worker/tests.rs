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

use crate::services::oplog::retention::OplogRetention;
use golem_common::model::InvocationId;

use super::*;
use crate::model::ExecutionStatus;
use crate::services::golem_config::ScanBudget;
use crate::services::oplog::OpenContext;
use crate::services::oplog::Oplog;
use crate::services::oplog::OplogArchiveService;
use crate::services::oplog::ScanPage;
use crate::services::oplog::UnreadableOplog;
use crate::services::shard::ShardServiceDefault;
use crate::storage::indexed::AgentObservationSink;
use crate::storage::keyvalue::KeyValueStorageError;
use crate::storage::keyvalue::fault_injecting::{
    FaultInjectingKeyValueStorage, KeyValueStorageFaults,
};
use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;
use async_trait::async_trait;
use bytes::Bytes;
use golem_common::model::InvocationRequestOperation;
use golem_common::model::StoredAgentInvocationPayload;
use golem_common::model::Timestamp;
use golem_common::model::account::AccountId;
use golem_common::model::application::ApplicationId;
use golem_common::model::card::{
    Card, CardId, InvocationWalletPin, StoredCard, WalletVersionToken,
};
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::TraceId;
use golem_common::model::oplog::{OplogPayload, PayloadId, RawOplogPayload};
use golem_common::model::regions::{DeletedRegions, OplogRegion};
use golem_common::model::{
    AgentInvocationResult, AgentMetadata, PendingInvocationRef, PendingUpdateKind,
    PendingUpdateRef, ScanCursor, ShardEpoch,
};
use golem_common::read_only_lock;
use golem_service_base::model::component::Component;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use test_r::test;
use tokio::sync::Notify;
use uuid::Uuid;

#[derive(Debug)]
struct IndexTestOplogService {
    entries: BTreeMap<OplogIndex, OplogEntry>,
    stream_index: std::sync::OnceLock<Arc<StreamSessionIndexService>>,
    seal: std::sync::OnceLock<Arc<crate::services::oplog::SealService>>,
    archive: std::sync::OnceLock<Arc<dyn OplogArchiveService>>,
    churn_authority:
        std::sync::OnceLock<Arc<crate::storage::indexed::memory::InMemoryIndexedStorage>>,
    reads: StdMutex<Vec<(OplogIndex, u64)>>,
    retention_reads: AtomicUsize,
    delete_attempts: AtomicUsize,
    pause_next_read: AtomicBool,
    released_read_behavior: AtomicUsize,
    read_started: Notify,
    resume_read: Notify,
}

impl IndexTestOplogService {
    fn new(entries: BTreeMap<OplogIndex, OplogEntry>) -> Self {
        Self {
            entries,
            stream_index: std::sync::OnceLock::new(),
            seal: std::sync::OnceLock::new(),
            archive: std::sync::OnceLock::new(),
            churn_authority: std::sync::OnceLock::new(),
            reads: StdMutex::new(Vec::new()),
            retention_reads: AtomicUsize::new(0),
            delete_attempts: AtomicUsize::new(0),
            pause_next_read: AtomicBool::new(false),
            released_read_behavior: AtomicUsize::new(0),
            read_started: Notify::new(),
            resume_read: Notify::new(),
        }
    }

    fn pause_next_read(&self) {
        self.pause_next_read.store(true, Ordering::Release);
    }

    fn read_starts(&self) -> Vec<OplogIndex> {
        self.reads
            .lock()
            .unwrap()
            .iter()
            .map(|(start, _)| *start)
            .collect()
    }

    fn clear_reads(&self) {
        self.reads.lock().unwrap().clear();
    }
}

#[async_trait]
impl OplogService for IndexTestOplogService {
    async fn pin_reusable(
        &self,
        _lifecycle: &OplogLifecycleGuard,
        _agent_id: &AgentId,
        _epoch: ShardEpoch,
    ) -> Option<crate::services::oplog::PinnedReusableOplog> {
        None
    }

    fn seal_service(&self) -> Option<Arc<crate::services::oplog::SealService>> {
        self.seal.get().cloned()
    }

    async fn try_get_last_index(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        observation: Option<&AgentObservationSink>,
    ) -> Result<OplogIndex, UnreadableOplog> {
        self.get_last_index(id, mode, observation).await
    }

    async fn read_source(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        idx: OplogIndex,
        n: u64,
        observation: Option<crate::services::oplog::OplogReadObservation<'_>>,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        let Some((archive, crate::services::oplog::OplogReadObservation::Indexed(observation))) =
            self.archive.get().zip(observation)
        else {
            return self.read_exact(id, mode, idx, n, None).await;
        };
        // Both sides of the fault gate read the actual manifest and chunks. In particular,
        // an empty manifest still contributes its atomic authority observation.
        archive
            .read_source_observed(id, mode, idx, n, observation)
            .await
            .map_err(|error| UnreadableOplog::new(&id.agent_id, error))?;
        let injected = self.read_exact(id, mode, idx, n, None).await;
        let actual = archive
            .read_source_observed(id, mode, idx, n, observation)
            .await
            .map_err(|error| UnreadableOplog::new(&id.agent_id, error));
        let injected = injected?;
        let actual = actual?;
        if injected.is_empty() {
            return Ok(BTreeMap::new());
        }
        Ok(actual)
    }

    async fn try_exists(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        observation: Option<&AgentObservationSink>,
    ) -> Result<bool, String> {
        if let Some((archive, observation)) = self.archive.get().zip(observation) {
            return archive
                .exists_observed(id, mode, observation)
                .await
                .map_err(|error| error.to_string());
        }
        self.exists(id, mode)
            .await
            .map_err(|error| error.to_string())
    }

    async fn staged_exists(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _stage_id: uuid::Uuid,
    ) -> Result<bool, String> {
        unimplemented!()
    }

    async fn lock_lifecycle(&self, _: &AgentId) -> OplogLifecycleGuard {
        unreachable!()
    }

    fn set_stream_session_index(&self, index: Arc<StreamSessionIndexService>) {
        self.stream_index.set(index).unwrap();
    }

    fn stream_session_index(&self) -> Option<Arc<StreamSessionIndexService>> {
        self.stream_index.get().cloned()
    }

    async fn create(
        &self,
        _lifecycle: &mut OplogLifecycleGuard,
        _context: &mut OpenContext,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _initial_entry: OplogEntry,
        _initial_worker_metadata: AgentMetadata,
        _last_known_status: read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord>,
        _execution_status: read_only_lock::std::ReadOnlyLock<ExecutionStatus>,
        _shard_epoch: Option<ShardEpoch>,
    ) -> Result<Arc<dyn crate::services::oplog::Oplog>, WorkerExecutorError> {
        unreachable!()
    }

    async fn create_fresh(
        &self,
        _lifecycle: &mut OplogLifecycleGuard,
        _context: &mut OpenContext,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _initial_entry: OplogEntry,
        _initial_worker_metadata: AgentMetadata,
        _last_known_status: read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord>,
        _execution_status: read_only_lock::std::ReadOnlyLock<ExecutionStatus>,
        _shard_epoch: Option<ShardEpoch>,
    ) -> Result<Arc<dyn crate::services::oplog::Oplog>, WorkerExecutorError> {
        unreachable!()
    }

    async fn open(
        &self,
        _lifecycle: &mut OplogLifecycleGuard,
        _context: &mut OpenContext,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _last_oplog_index: Option<OplogIndex>,
        _initial_worker_metadata: AgentMetadata,
        _last_known_status: read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord>,
        _execution_status: read_only_lock::std::ReadOnlyLock<ExecutionStatus>,
        _shard_epoch: Option<ShardEpoch>,
    ) -> Result<Arc<dyn crate::services::oplog::Oplog>, WorkerExecutorError> {
        unreachable!()
    }

    async fn get_last_index(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        observation: Option<&AgentObservationSink>,
    ) -> Result<OplogIndex, UnreadableOplog> {
        if let Some((archive, observation)) = self.archive.get().zip(observation) {
            return archive
                .get_last_index_observed(owned_agent_id, agent_mode, observation)
                .await
                .map_err(|error| {
                    UnreadableOplog::new(
                        &owned_agent_id.agent_id,
                        crate::services::oplog::OplogReadError::of_archive(
                            crate::services::oplog::OplogReadSource::Archive(0),
                            error,
                        ),
                    )
                });
        }
        Ok(self
            .entries
            .keys()
            .next_back()
            .copied()
            .unwrap_or(OplogIndex::NONE))
    }

    async fn assert_owning_epoch(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _expected_epoch: golem_common::model::ShardEpoch,
    ) -> Result<(), crate::services::oplog::OplogError> {
        Ok(())
    }

    async fn retention(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _context: Option<crate::services::oplog::OplogReadContext<'_>>,
    ) -> Result<OplogRetention, UnreadableOplog> {
        self.retention_reads.fetch_add(1, Ordering::Relaxed);
        Ok(OplogRetention::FULL)
    }

    async fn delete(
        &self,
        _lifecycle: &mut OplogLifecycleGuard,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _fingerprint: AgentFingerprint,
        _expected_epoch: Option<golem_common::model::ShardEpoch>,
    ) -> Result<(), crate::services::oplog::OplogError> {
        self.delete_attempts.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn read_exact(
        &self,
        _owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        idx: OplogIndex,
        n: u64,
        observation: Option<crate::services::oplog::OplogReadObservation<'_>>,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        if let Some(observation) = observation
            && self.archive.get().is_some()
        {
            let entries = self
                .read_source(_owned_agent_id, agent_mode, idx, n, Some(observation))
                .await?;
            return crate::services::oplog::exact_from_source(
                crate::services::oplog::OplogReadSource::Archive(0),
                idx,
                n,
                entries,
            )
            .map_err(|error| UnreadableOplog::new(&_owned_agent_id.agent_id, error));
        }
        if matches!(
            self.entries.get(&OplogIndex::INITIAL),
            Some(OplogEntry::Create { parameters, .. }) if parameters.agent_mode != agent_mode
        ) {
            return Ok(BTreeMap::new());
        }
        self.reads.lock().unwrap().push((idx, n));
        if self.pause_next_read.swap(false, Ordering::AcqRel) {
            self.read_started.notify_one();
            self.resume_read.notified().await;
        }
        match self.released_read_behavior.swap(0, Ordering::AcqRel) {
            1 => return Ok(BTreeMap::new()),
            2 => {
                return Err(UnreadableOplog::new(
                    &_owned_agent_id.agent_id,
                    crate::services::oplog::OplogReadError::source_unavailable(
                        crate::services::oplog::OplogReadSource::Primary,
                        "released during read",
                    ),
                ));
            }
            3 => {
                return Err(UnreadableOplog::new(
                    &_owned_agent_id.agent_id,
                    crate::services::oplog::OplogReadError::Expired {
                        retained_start: OplogIndex::from_u64(4),
                    },
                ));
            }
            _ => {}
        }
        if let Some(indexed) = self.churn_authority.get() {
            use crate::storage::indexed::{IndexedStorage, IndexedStorageNamespace};
            let OplogEntry::Create { parameters, .. } = &self.entries[&OplogIndex::INITIAL] else {
                unreachable!()
            };
            let marker = IndexedStorageNamespace::SealedPresent {
                owned_agent_id: _owned_agent_id.clone(),
                agent_mode,
            };
            let key = _owned_agent_id.storage_key();
            indexed
                .delete("test", "churn_remove", marker.clone(), &key)
                .await
                .unwrap();
            indexed
                .append(
                    "test",
                    "churn_restore",
                    "agent",
                    marker,
                    &key,
                    0,
                    serialize(&crate::storage::indexed::SealMarker {
                        generation: Uuid::new_v4(),
                        fingerprint: AgentFingerprint(parameters.instance_id),
                    })
                    .unwrap(),
                    crate::storage::indexed::WriteFence::Unfenced,
                )
                .await
                .unwrap();
        }
        let end = idx.as_u64().saturating_add(n.saturating_sub(1));
        Ok(self
            .entries
            .range(idx..=OplogIndex::from_u64(end))
            .map(|(index, entry)| (*index, entry.clone()))
            .collect())
    }

    async fn exists(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
    ) -> Result<bool, UnreadableOplog> {
        Ok(true)
    }

    async fn scan_for_type(
        &self,
        _environment_id: &EnvironmentId,
        _type_id: golem_common::model::type_id::TypeId,
        _modes: Option<AgentMode>,
        _cursor: ScanCursor,
        _count: u64,
    ) -> Result<ScanPage, WorkerExecutorError> {
        unreachable!()
    }

    async fn upload_raw_payload(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _data: Vec<u8>,
    ) -> Result<RawOplogPayload, String> {
        unreachable!()
    }

    async fn download_raw_payload(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _payload_id: PayloadId,
        _md5_hash: Vec<u8>,
    ) -> Result<Vec<u8>, String> {
        unreachable!()
    }
}

pub(super) struct IndexTestComponentService;

fn non_agent_component(component_id: ComponentId, environment_id: EnvironmentId) -> Component {
    Component {
        id: component_id,
        revision: ComponentRevision::INITIAL,
        environment_id,
        component_name: golem_common::model::component::ComponentName("test-component".to_string()),
        hash: golem_common::model::diff::Hash::empty(),
        application_id: ApplicationId::new(),
        account_id: AccountId::new(),
        account_email: golem_common::model::account::AccountEmail::new("test@golem"),
        application_name: golem_common::model::application::ApplicationName::try_from(
            "test-app".to_string(),
        )
        .unwrap(),
        environment_name: golem_common::model::environment::EnvironmentName::try_from("test-env")
            .unwrap(),
        component_size: 1,
        metadata: golem_common::model::component_metadata::ComponentMetadata::default(),
        created_at: jiff::Timestamp::now(),
        wasm_hash: golem_common::model::diff::Hash::empty(),
        package_metadata: None,
        object_store_key: "test-object".to_string(),
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl ComponentService for IndexTestComponentService {
    async fn get(
        &self,
        _engine: &wasmtime::Engine,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError> {
        unreachable!()
    }

    async fn get_metadata(
        &self,
        component_id: ComponentId,
        _forced_revision: Option<ComponentRevision>,
    ) -> Result<Component, WorkerExecutorError> {
        Ok(non_agent_component(component_id, EnvironmentId::new()))
    }

    async fn resolve_component(
        &self,
        _component_reference: String,
        _resolving_environment: EnvironmentId,
        _resolving_application: ApplicationId,
        _resolving_account: AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        unreachable!()
    }

    async fn all_cached_metadata(&self) -> Vec<Component> {
        Vec::new()
    }

    async fn invalidate_all_metadata_for_environment(&self, _environment_id: EnvironmentId) {}
}

fn invocation_pair(
    entries: &mut BTreeMap<OplogIndex, OplogEntry>,
    started_at: u64,
    key: &InvocationId,
) {
    entries.insert(
        OplogIndex::from_u64(started_at),
        OplogEntry::AgentInvocationStarted {
            timestamp: Timestamp::now_utc(),
            invocation_id: *key,
            operation: Box::new(InvocationRequestOperation::ManualUpdate {
                target_revision: ComponentRevision::INITIAL,
            }),
            payload: OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::ManualUpdate {
                requester: golem_common::model::caller::Caller::anonymous(),
            })),
            trace_id: TraceId::generate(),
            trace_states: Vec::new(),
            invocation_context: Vec::new(),
            wallet_pin: Box::new(InvocationWalletPin {
                wallet_token: WalletVersionToken {
                    wallet_id_hash: [0; 32],
                    generation: 0,
                },
                pinned_card_ids: Vec::new(),
                scope_card_id: None,
            }),
        },
    );
    entries.insert(
        OplogIndex::from_u64(started_at + 1),
        OplogEntry::AgentInvocationFinished {
            timestamp: Timestamp::now_utc(),
            invocation_id: *key,
            result: golem_common::model::oplog::FinishedResult::Payload(OplogPayload::Inline(
                Box::new(AgentInvocationResult::AgentInitialization),
            )),
            method_name: None,
            consumed_fuel: 0,
            component_revision: ComponentRevision::INITIAL,
            awaits_settlement: false,
        },
    );
}

fn invocation_entries(keys: &[InvocationId]) -> BTreeMap<OplogIndex, OplogEntry> {
    let mut entries = BTreeMap::from([(OplogIndex::INITIAL, OplogEntry::recovery_succeeded())]);
    for (offset, key) in keys.iter().enumerate() {
        invocation_pair(&mut entries, 2 + offset as u64 * 2, key);
    }
    entries
}

fn result_at(terminal: u64) -> InvocationResultPosition {
    InvocationResultPosition {
        terminal: OplogIndex::from_u64(terminal),
        request: Some(OplogIndex::from_u64(terminal - 1)),
        end: golem_common::model::InvocationEnd::Completed,
        operation: None,
        accepted_at: None,
        changed_at: golem_common::model::Timestamp::from(0),
    }
}

/// The lookup without the operation and timestamps, which `result_at` does not know.
fn positions_only(lookup: InvocationResultIndexLookup) -> InvocationResultIndexLookup {
    match lookup {
        InvocationResultIndexLookup::Found(position) => {
            InvocationResultIndexLookup::Found(InvocationResultPosition {
                operation: None,
                accepted_at: None,
                changed_at: golem_common::model::Timestamp::from(0),
                ..position
            })
        }
        other => other,
    }
}

fn invocation_status(
    oplog_idx: u64,
    capacity: usize,
    results: &[(&InvocationId, u64)],
    revert_generation: u64,
    deleted_regions: DeletedRegions,
) -> AgentStatusRecord {
    let mut invocation_results = InvocationResultMembership::new(capacity, 128, 3);
    for (key, index) in results {
        invocation_results.insert(*(*key), result_at(*index));
    }
    invocation_results.set_revert_generation(revert_generation);
    AgentStatusRecord {
        oplog_idx: OplogIndex::from_u64(oplog_idx),
        invocation_results,
        deleted_regions,
        ..AgentStatusRecord::default()
    }
}

fn index_test_service(
    entries: BTreeMap<OplogIndex, OplogEntry>,
) -> (
    Arc<DefaultWorkerService>,
    Arc<IndexTestOplogService>,
    OwnedAgentId,
) {
    let oplog = Arc::new(IndexTestOplogService::new(entries));
    let service = index_test_service_with(Arc::new(InMemoryKeyValueStorage::new()), oplog.clone());
    let agent_id = AgentId::from_parts(7, 1);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &agent_id);
    (service, oplog, owned_agent_id)
}

fn index_test_service_with(
    storage: Arc<dyn KeyValueStorage + Send + Sync>,
    oplog: Arc<IndexTestOplogService>,
) -> Arc<DefaultWorkerService> {
    let mut config = GolemConfig::default();
    config.invocation_results.physical_index_catch_up_chunk_size = 2;
    Arc::new(DefaultWorkerService::new(
        storage,
        Arc::new(ShardServiceDefault::new()),
        oplog,
        Arc::new(IndexTestComponentService),
        Arc::new(config),
    ))
}

struct UnusedSealScheduler;

#[async_trait]
impl crate::services::scheduler::SchedulerService for UnusedSealScheduler {
    async fn schedule(
        &self,
        _: jiff::Timestamp,
        _: golem_common::model::ScheduledAction,
    ) -> golem_common::model::ScheduleId {
        unreachable!()
    }

    async fn schedule_with_id(
        &self,
        _: golem_common::model::ScheduleId,
        _: jiff::Timestamp,
        _: golem_common::model::ScheduledAction,
    ) -> golem_common::model::ScheduleId {
        unreachable!()
    }

    async fn cancel(&self, _: golem_common::model::ScheduleId) {
        unreachable!()
    }
}

struct ColdSealFixture {
    service: Arc<DefaultWorkerService>,
    oplog: Arc<IndexTestOplogService>,
    faults: KeyValueStorageFaults,
    indexed: Arc<crate::storage::indexed::memory::InMemoryIndexedStorage>,
    blobs: Arc<golem_service_base::storage::blob::memory::InMemoryBlobStorage>,
    record: crate::services::oplog::seal::SealRecord,
    _scheduler: Arc<UnusedSealScheduler>,
}

impl crate::services::HasWorkerService for ColdSealFixture {
    fn worker_service(&self) -> Arc<dyn WorkerService> {
        self.service.clone()
    }
}

impl crate::services::HasOplogService for ColdSealFixture {
    fn oplog_service(&self) -> Arc<dyn OplogService> {
        self.oplog.clone()
    }
}

impl crate::services::HasConfig for ColdSealFixture {
    fn config(&self) -> Arc<GolemConfig> {
        self.service.config.clone()
    }
}

impl crate::services::HasComponentService for ColdSealFixture {
    fn component_service(&self) -> Arc<dyn ComponentService> {
        self.service.component_service.clone()
    }
}

impl ColdSealFixture {
    async fn new() -> Self {
        Self::with_seal_storage(1, None, None).await
    }

    async fn with_live_shard_lease() -> Self {
        use golem_common::model::{ShardLeaseClock, ShardLeaseRevision};
        use std::time::{Duration, Instant, SystemTime};

        let shard = Arc::new(ShardServiceDefault::new());
        shard.register(
            1,
            &HashMap::from([(ShardId::new(0), ShardEpoch(1))]),
            Some(ShardLeaseClock {
                sent_at: Instant::now(),
                wall_anchor: SystemTime::now(),
                ttl: Duration::from_secs(60),
            }),
            ShardLeaseRevision {
                incarnation: Uuid::new_v4(),
                number: 1,
            },
            std::num::NonZeroUsize::MIN,
        );
        let fixture = Self::with_seal_storage_and_shard(1, None, None, shard).await;
        assert!(
            fixture
                .oplog
                .seal
                .get()
                .unwrap()
                .deadline(&fixture.id(), fixture.record.writer_epoch)
                .is_some()
        );
        fixture
    }

    async fn with_seal_storage(
        blob_layers: usize,
        seal_indexed: Option<Arc<dyn crate::storage::indexed::IndexedStorage + Send + Sync>>,
        seal_blobs: Option<Arc<dyn golem_service_base::storage::blob::BlobStorage>>,
    ) -> Self {
        Self::with_seal_storage_and_shard(
            blob_layers,
            seal_indexed,
            seal_blobs,
            Arc::new(ShardServiceDefault::new()),
        )
        .await
    }

    async fn with_seal_storage_and_shard(
        blob_layers: usize,
        seal_indexed: Option<Arc<dyn crate::storage::indexed::IndexedStorage + Send + Sync>>,
        seal_blobs: Option<Arc<dyn golem_service_base::storage::blob::BlobStorage>>,
        shard: Arc<ShardServiceDefault>,
    ) -> Self {
        use crate::services::oplog::{BlobOplogArchiveService, OplogArchiveService, SealService};
        let id = test_owned_agent_id("cold-seal-reader");
        let entries = BTreeMap::from([
            (
                OplogIndex::INITIAL,
                test_create_entry(&id, AgentMode::Durable, AgentFingerprint::new()),
            ),
            (OplogIndex::from_u64(2), OplogEntry::suspend()),
        ]);
        let oplog = Arc::new(IndexTestOplogService::new(entries.clone()));
        let faults = KeyValueStorageFaults::default();
        let storage = Arc::new(FaultInjectingKeyValueStorage::new(
            Arc::new(InMemoryKeyValueStorage::new()),
            faults.clone(),
        ));
        let mut config = GolemConfig::default();
        config.invocation_results.physical_index_catch_up_chunk_size = 2;
        let service = Arc::new(DefaultWorkerService::new(
            storage,
            shard.clone(),
            oplog.clone(),
            Arc::new(IndexTestComponentService),
            Arc::new(config),
        ));
        let result = service.get(&id).await.unwrap().unwrap();
        let mut metadata = result.initial_worker_metadata;
        metadata.last_known_status = result.last_known_status.unwrap();
        // The frozen value must be distinguishable from a resident fold of the same Create.
        metadata.last_known_status.total_linear_memory_size = 9876;
        let indexed = Arc::new(crate::storage::indexed::memory::InMemoryIndexedStorage::new());
        let blobs = Arc::new(golem_service_base::storage::blob::memory::InMemoryBlobStorage::new());
        let archive = Arc::new(BlobOplogArchiveService::new(
            blobs.clone(),
            indexed.clone(),
            0,
            Default::default(),
        ));
        archive
            .open(&id, AgentMode::Durable, None, metadata.fingerprint)
            .await
            .unwrap()
            .append(&entries.into_iter().collect::<Vec<_>>())
            .await
            .unwrap();
        let record = crate::services::oplog::seal::SealRecord {
            writer_nonce: Uuid::new_v4(),
            writer_epoch: ShardEpoch(1),
            manifest: BTreeMap::from([(
                0,
                archive
                    .manifest_snapshot(&id, AgentMode::Durable)
                    .await
                    .unwrap(),
            )]),
            metadata,
            completed_promises: Default::default(),
            pending_promises: Default::default(),
            rejected_periodic_snapshots: Default::default(),
            durable_retention: None,
            ephemeral_retention: None,
        };
        let config = crate::services::golem_config::OplogConfig {
            blob_storage_layers: blob_layers,
            ..Default::default()
        };
        let scheduler = Arc::new(UnusedSealScheduler);
        let scheduler_ref: Arc<dyn crate::services::scheduler::SchedulerService> =
            scheduler.clone();
        oplog.archive.set(archive).unwrap();
        oplog
            .seal
            .set(Arc::new(SealService::new(
                seal_indexed.unwrap_or_else(|| indexed.clone()),
                seal_blobs.unwrap_or_else(|| blobs.clone()),
                service.key_value_storage.clone(),
                shard,
                Arc::downgrade(&scheduler_ref),
                config,
                Default::default(),
            )))
            .unwrap();
        service
            .remove_cached_status(&id, record.metadata.fingerprint)
            .await
            .unwrap();
        Self {
            service,
            oplog,
            faults,
            indexed,
            blobs,
            record,
            _scheduler: scheduler,
        }
    }

    fn id(&self) -> OwnedAgentId {
        self.record.metadata.owned_agent_id()
    }

    async fn add_running_member(&self, fingerprint: AgentFingerprint) {
        let assignment = self.service.shard_service.current_assignment().unwrap();
        let shard_id = ShardId::from_agent_id(&self.id().agent_id, assignment.number_of_shards);
        self.service
            .key_value_storage
            .with_entity("test", "add_running_member", "agent_id")
            .add_to_set(
                KeyValueStorageNamespace::RunningWorkers,
                &DefaultWorkerService::running_in_shard_key(&shard_id),
                &RunningWorker {
                    owned_agent_id: self.id(),
                    fingerprint,
                },
            )
            .await
            .unwrap();
    }

    fn cold_cache_mutations(&self) -> [usize; 4] {
        [
            "write_cached_agent_mode",
            "remove_cached_agent_mode",
            "update_status",
            "remove",
        ]
        .map(|label| self.faults.calls(label))
    }

    async fn publish_record(&self) {
        use crate::services::oplog::seal::{SealRecordKey, SealRecordKind, seal_namespace};
        use golem_service_base::storage::blob::BlobStorageLabelledApi;
        let key = SealRecordKey {
            agent_id: self.id().agent_id,
            epoch: self.record.writer_epoch,
            seq: 0,
            kind: SealRecordKind::Sealed {
                valid_until_ms: u64::MAX,
            },
            fingerprint: self.record.metadata.fingerprint,
        };
        self.blobs
            .with("test", "publish_seal")
            .put_raw(
                seal_namespace(&self.id(), self.record.metadata.agent_mode),
                &key.path(),
                &serialize(&self.record).unwrap(),
            )
            .await
            .unwrap();
        assert!(
            self.oplog
                .seal
                .get()
                .unwrap()
                .record(&self.id())
                .await
                .unwrap()
                .is_some()
        );
    }

    async fn release(&self) {
        use crate::storage::indexed::{IndexedStorage, IndexedStorageNamespace};
        self.indexed
            .delete(
                "test",
                "release_marker",
                IndexedStorageNamespace::SealedPresent {
                    owned_agent_id: self.id(),
                    agent_mode: AgentMode::Durable,
                },
                &self.id().storage_key(),
            )
            .await
            .unwrap();
        self.indexed
            .delete(
                "test",
                "release",
                IndexedStorageNamespace::BlobOplogManifest {
                    owned_agent_id: self.id(),
                    agent_mode: AgentMode::Durable,
                    level: 0,
                },
                &self.id().storage_key(),
            )
            .await
            .unwrap();
        assert!(matches!(
            self.oplog
                .seal
                .get()
                .unwrap()
                .state(&self.id())
                .await
                .unwrap(),
            crate::services::oplog::seal::AgentSealState::Sealed(_)
        ));
    }

    async fn install_generation(&self) {
        use crate::storage::indexed::{IndexedStorage, IndexedStorageNamespace};
        self.indexed
            .append(
                "test",
                "generation",
                "agent",
                IndexedStorageNamespace::SealedPresent {
                    owned_agent_id: self.id(),
                    agent_mode: AgentMode::Durable,
                },
                &self.id().storage_key(),
                0,
                serialize(&crate::storage::indexed::SealMarker {
                    generation: Uuid::new_v4(),
                    fingerprint: self.record.metadata.fingerprint,
                })
                .unwrap(),
                crate::storage::indexed::WriteFence::Unfenced,
            )
            .await
            .unwrap();
    }

    async fn restore_presence(&self) {
        use crate::storage::indexed::{IndexedStorage, IndexedStorageNamespace};
        for (index, chunk) in &self.record.manifest[&0] {
            self.indexed
                .append(
                    "test",
                    "restore",
                    "agent",
                    IndexedStorageNamespace::BlobOplogManifest {
                        owned_agent_id: self.id(),
                        agent_mode: AgentMode::Durable,
                        level: 0,
                    },
                    &self.id().storage_key(),
                    index.as_u64(),
                    serialize(chunk).unwrap(),
                    crate::storage::indexed::WriteFence::Unfenced,
                )
                .await
                .unwrap();
        }
        self.install_generation().await;
    }

    async fn assert_no_cold_caches(&self) {
        let id = self.id();
        assert!(
            self.service
                .read_cached_agent_mode(&id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            self.service
                .read_cached_status(&id, self.record.metadata.fingerprint)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            self.service
                .key_value_storage
                .with("test", "index_keys")
                .keys(DefaultWorkerService::invocation_result_index_namespace(
                    &id,
                    self.record.metadata.fingerprint
                ),)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
#[test_r::timeout("10s")]
async fn seal_generation_matching_running_member_prevents_retirement() {
    let fixture = ColdSealFixture::with_live_shard_lease().await;
    fixture
        .add_running_member(fixture.record.metadata.fingerprint)
        .await;
    let retired = AtomicBool::new(false);

    let result = fixture
        .service
        .seal_generation(
            fixture.record.metadata.clone(),
            fixture.record.writer_epoch,
            Box::pin(async {
                retired.store(true, Ordering::SeqCst);
                Ok(SealAdmission::NotEligible)
            }),
        )
        .await
        .unwrap();

    assert_eq!(result, SealOutcome::WaitForIdle);
    assert!(!retired.load(Ordering::SeqCst));
    assert_eq!(fixture.faults.calls("seal_running_workers"), 1);
}

#[test]
#[test_r::timeout("10s")]
async fn seal_generation_matching_running_member_inserted_during_retirement_refuses_seal() {
    let fixture = ColdSealFixture::with_live_shard_lease().await;
    let metadata = fixture.record.metadata.clone();
    assert!(seal_status_is_eligible(&metadata.last_known_status));
    let retired = AtomicBool::new(false);

    let result = fixture
        .service
        .seal_generation(
            metadata.clone(),
            fixture.record.writer_epoch,
            Box::pin(async {
                retired.store(true, Ordering::SeqCst);
                fixture.add_running_member(metadata.fingerprint).await;
                Ok(SealAdmission::Admitted(Box::new(metadata.clone())))
            }),
        )
        .await
        .unwrap();

    assert_eq!(result, SealOutcome::WaitForIdle);
    assert!(retired.load(Ordering::SeqCst));
    assert_eq!(fixture.faults.calls("seal_running_workers"), 2);
}

#[test]
#[test_r::timeout("10s")]
async fn seal_generation_stale_running_member_does_not_prevent_retirement() {
    let fixture = ColdSealFixture::with_live_shard_lease().await;
    let stale_fingerprint = AgentFingerprint::new();
    assert_ne!(stale_fingerprint, fixture.record.metadata.fingerprint);
    fixture.add_running_member(stale_fingerprint).await;
    let retired = AtomicBool::new(false);

    let result = fixture
        .service
        .seal_generation(
            fixture.record.metadata.clone(),
            fixture.record.writer_epoch,
            Box::pin(async {
                retired.store(true, Ordering::SeqCst);
                Ok(SealAdmission::NotEligible)
            }),
        )
        .await
        .unwrap();

    assert_eq!(result, SealOutcome::WaitForIdle);
    assert!(retired.load(Ordering::SeqCst));
    assert_eq!(fixture.faults.calls("seal_running_workers"), 1);
}

#[test]
#[test_r::timeout("10s")]
async fn seal_generation_running_member_probe_errors_are_propagated() {
    for successful_probes in [0, 1] {
        let fixture = ColdSealFixture::with_live_shard_lease().await;
        let metadata = fixture.record.metadata.clone();
        assert!(seal_status_is_eligible(&metadata.last_known_status));
        let storage_error =
            KeyValueStorageError::Other(format!("running member probe {successful_probes} failed"));
        fixture.faults.fail_after(
            "seal_running_workers",
            successful_probes,
            1,
            storage_error.clone(),
        );
        let retired = AtomicBool::new(false);

        let error = fixture
            .service
            .seal_generation(
                metadata.clone(),
                fixture.record.writer_epoch,
                Box::pin(async {
                    retired.store(true, Ordering::SeqCst);
                    Ok(SealAdmission::Admitted(Box::new(metadata.clone())))
                }),
            )
            .await
            .expect_err("a failed membership probe must not become a seal refusal");

        assert_eq!(error, WorkerExecutorError::runtime(storage_error));
        assert_eq!(retired.load(Ordering::SeqCst), successful_probes == 1);
        assert_eq!(
            fixture.faults.calls("seal_running_workers"),
            successful_probes + 1
        );
    }
}

#[test]
#[test_r::timeout("10s")]
async fn cold_reads_keep_presence_authoritative_without_publishing_caches() {
    for has_record in [false, true] {
        let fixture = ColdSealFixture::new().await;
        if has_record {
            fixture.publish_record().await;
        }
        let mutations = fixture.cold_cache_mutations();
        let identity = fixture
            .service
            .resolve_agent_identity(&fixture.id())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(identity.fingerprint, fixture.record.metadata.fingerprint);
        let result = fixture.service.get(&fixture.id()).await.unwrap().unwrap();
        assert_ne!(
            result
                .last_known_status
                .as_ref()
                .unwrap()
                .total_linear_memory_size,
            9876
        );
        assert_eq!(fixture.cold_cache_mutations(), mutations);
        fixture.assert_no_cold_caches().await;
        // The shared status writer remains available to the live actor, even with a seal record.
        fixture
            .service
            .write_cached_status(
                &fixture.id(),
                fixture.record.metadata.fingerprint,
                None,
                result.last_known_status.unwrap(),
            )
            .await
            .unwrap();
        assert!(fixture.faults.calls("update_status") > mutations[2]);
        assert!(
            fixture
                .service
                .read_cached_status(&fixture.id(), fixture.record.metadata.fingerprint)
                .await
                .unwrap()
                .is_some()
        );
    }
}

#[test]
#[test_r::timeout("10s")]
async fn an_owners_cold_metadata_read_publishes_a_reusable_status_cache() {
    for marked in [false, true] {
        let fixture = ColdSealFixture::with_live_shard_lease().await;
        if marked {
            fixture.publish_record().await;
            fixture.install_generation().await;
        }
        let first = fixture.service.get(&fixture.id()).await.unwrap().unwrap();
        let cached = fixture
            .service
            .read_cached_status(&fixture.id(), fixture.record.metadata.fingerprint)
            .await
            .unwrap();
        assert_eq!(cached, first.last_known_status);
        assert!(cached.is_some());
        let writes = fixture.faults.calls("update_status");
        let second = fixture.service.get(&fixture.id()).await.unwrap().unwrap();
        assert_eq!(second.last_known_status, first.last_known_status);
        assert_eq!(fixture.faults.calls("update_status"), writes);
    }
}

#[test]
#[test_r::timeout("10s")]
async fn marked_present_metadata_folds_the_suffix_after_the_moved_status_boundary() {
    let mut fixture = ColdSealFixture::new().await;
    fixture.record.metadata.last_known_status.oplog_idx = OplogIndex::INITIAL;
    fixture.record.metadata.last_known_status.status = AgentStatus::Idle;
    fixture.publish_record().await;
    fixture.install_generation().await;
    let status = fixture
        .service
        .get(&fixture.id())
        .await
        .unwrap()
        .unwrap()
        .last_known_status
        .unwrap();
    assert_eq!(status.oplog_idx, OplogIndex::from_u64(2));
    assert_eq!(status.status, AgentStatus::Suspended);
    assert_eq!(status.total_linear_memory_size, 9876);
    fixture.assert_no_cold_caches().await;
}

#[test]
#[test_r::timeout("10s")]
async fn cold_reads_do_not_list_seal_records_for_stable_presence_or_disabled_sealing() {
    use crate::storage::indexed::IndexedStorage;
    use crate::storage::indexed::multi_sqlite::MultiSqliteIndexedStorage;
    use golem_service_base::db::sqlite::SqlitePool;
    use golem_service_base::storage::blob::sqlite::SqliteBlobStorage;

    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let blobs = Arc::new(
        SqliteBlobStorage::new(SqlitePool::new(pool.clone(), pool.clone()))
            .await
            .unwrap(),
    );
    pool.close().await;
    let directory = tempfile::tempdir().unwrap();
    let multi_sqlite: Arc<dyn IndexedStorage + Send + Sync> =
        Arc::new(MultiSqliteIndexedStorage::new(directory.path(), 1, false, 2, 1).unwrap());
    let cases = [
        (0, None, true),
        (1, Some(multi_sqlite), false),
        (1, None, true),
    ];
    for (blob_layers, indexed, enabled) in cases {
        let shard = Arc::new(ShardServiceDefault::new());
        shard.install_unexpiring(1, &HashMap::from([(ShardId::new(0), ShardEpoch(1))]));
        let fixture = ColdSealFixture::with_seal_storage_and_shard(
            blob_layers,
            indexed,
            Some(blobs.clone()),
            shard,
        )
        .await;
        assert_eq!(fixture.oplog.seal.get().unwrap().enabled(), enabled);
        assert_eq!(
            fixture
                .oplog
                .seal
                .get()
                .unwrap()
                .can_seal_mode(AgentMode::Durable),
            enabled && blob_layers > 0
        );
        assert!(
            crate::services::oplog::seal::list_records(
                blobs.as_ref(),
                &fixture.id(),
                AgentMode::Durable,
                "test"
            )
            .await
            .is_err(),
            "the closed blob backend must refuse seal LIST"
        );
        let mutations = fixture.cold_cache_mutations();
        assert_eq!(
            fixture
                .service
                .resolve_agent_identity(&fixture.id())
                .await
                .unwrap()
                .unwrap()
                .fingerprint,
            fixture.record.metadata.fingerprint
        );
        let result = fixture.service.get(&fixture.id()).await.unwrap().unwrap();
        assert_eq!(
            result.initial_worker_metadata.fingerprint,
            fixture.record.metadata.fingerprint
        );
        if !enabled {
            assert!(fixture.faults.calls("write_cached_agent_mode") > mutations[0]);
            assert!(fixture.faults.calls("update_status") > mutations[2]);
            assert!(
                fixture
                    .service
                    .read_cached_agent_mode(&fixture.id())
                    .await
                    .unwrap()
                    .is_some()
            );
            assert!(
                fixture
                    .service
                    .read_cached_status(&fixture.id(), fixture.record.metadata.fingerprint)
                    .await
                    .unwrap()
                    .is_some()
            );
        } else {
            assert_eq!(
                fixture.faults.calls("write_cached_agent_mode"),
                mutations[0]
            );
            assert!(fixture.faults.calls("update_status") > mutations[2]);
        }
    }
}

#[test]
#[test_r::timeout("10s")]
async fn cold_reads_retry_frozen_authority_after_release_during_identity_read() {
    for metadata_read in [false, true] {
        for behavior in [1, 2] {
            let fixture = ColdSealFixture::new().await;
            fixture.oplog.pause_next_read();
            let service = fixture.service.clone();
            let id = fixture.id();
            let reader = tokio::spawn(async move {
                if metadata_read {
                    let result = service.get(&id).await?.unwrap();
                    assert_eq!(
                        result.last_known_status.unwrap().total_linear_memory_size,
                        9876
                    );
                    Ok(result.initial_worker_metadata.fingerprint)
                } else {
                    service
                        .resolve_agent_identity(&id)
                        .await
                        .map(|identity| identity.unwrap().fingerprint)
                }
            });
            fixture.oplog.read_started.notified().await;
            fixture.publish_record().await;
            fixture.release().await;
            fixture
                .oplog
                .released_read_behavior
                .store(behavior, Ordering::Release);
            fixture.oplog.resume_read.notify_one();
            assert_eq!(
                reader.await.unwrap().unwrap(),
                fixture.record.metadata.fingerprint
            );
            fixture.assert_no_cold_caches().await;
        }
    }
}

#[test]
#[test_r::timeout("10s")]
async fn cold_status_cache_read_preserves_errors_and_retries_observed_release() {
    for fail_read in [false, true] {
        let fixture = ColdSealFixture::new().await;
        let gate = if fail_read {
            fixture.faults.gate_next(
                "read_cached_status",
                KeyValueStorageError::Other("released".into()),
            )
        } else {
            fixture.faults.gate_next_pass("read_cached_status")
        };
        let service = fixture.service.clone();
        let id = fixture.id();
        let reader = tokio::spawn(async move { service.get(&id).await });
        gate.entered().await;
        fixture.publish_record().await;
        fixture
            .service
            .remove_cached_status(&fixture.id(), fixture.record.metadata.fingerprint)
            .await
            .unwrap();
        fixture.release().await;
        gate.release();
        let result = reader.await.unwrap();
        if fail_read {
            assert_eq!(
                result.unwrap_err(),
                WorkerExecutorError::runtime(format!(
                    "failed to get agent status for {} from KV storage: released",
                    fixture.id()
                ))
            );
        } else {
            assert_eq!(
                result.unwrap().unwrap().last_known_status,
                Some(fixture.record.metadata.last_known_status.clone())
            );
        }
        fixture.assert_no_cold_caches().await;
    }
}

#[test]
#[test_r::timeout("10s")]
async fn cold_reads_retry_the_whole_read_after_release_and_same_epoch_restoration() {
    use crate::storage::indexed::IndexedStorage;
    for metadata_read in [false, true] {
        for behavior in [1, 2] {
            let mut fixture = ColdSealFixture::new().await;
            // A Present retry folds the archived Suspend after the moved baseline.
            fixture.record.metadata.last_known_status.oplog_idx = OplogIndex::INITIAL;
            fixture.record.metadata.last_known_status.status = AgentStatus::Idle;
            fixture.install_generation().await;
            let before = fixture
                .indexed
                .observe_agent("test", "before", &fixture.id())
                .await
                .unwrap();
            fixture.oplog.pause_next_read();
            let service = fixture.service.clone();
            let id = fixture.id();
            let reader = tokio::spawn(async move {
                if metadata_read {
                    let result = service.get(&id).await?.unwrap();
                    let status = result.last_known_status.unwrap();
                    assert_eq!(status.total_linear_memory_size, 9876);
                    assert_eq!(status.oplog_idx, OplogIndex::from_u64(2));
                    assert_eq!(status.status, AgentStatus::Suspended);
                    Ok(result.initial_worker_metadata.fingerprint)
                } else {
                    service
                        .resolve_agent_identity(&id)
                        .await
                        .map(|identity| identity.unwrap().fingerprint)
                }
            });
            fixture.oplog.read_started.notified().await;
            fixture.publish_record().await;
            fixture.release().await;
            fixture.restore_presence().await;
            let after = fixture
                .indexed
                .observe_agent("test", "after", &fixture.id())
                .await
                .unwrap();
            assert!(before.has_data && after.has_data);
            assert!(before.durable_marker.is_some() && after.durable_marker.is_some());
            assert_ne!(before.durable_marker, after.durable_marker);
            fixture
                .oplog
                .released_read_behavior
                .store(behavior, Ordering::Release);
            fixture.oplog.resume_read.notify_one();
            assert_eq!(
                reader.await.unwrap().unwrap(),
                fixture.record.metadata.fingerprint
            );
            fixture.assert_no_cold_caches().await;
        }
    }
}

#[test]
#[test_r::timeout("10s")]
async fn cold_reads_keep_resident_fingerprint_without_publishing_caches() {
    for marked in [false, true] {
        let mut fixture = ColdSealFixture::new().await;
        let actual = fixture.record.metadata.fingerprint;
        if marked {
            fixture.install_generation().await;
        }
        fixture.record.metadata.fingerprint = AgentFingerprint::new();
        fixture.publish_record().await;
        let mutations = fixture.cold_cache_mutations();
        assert_eq!(
            fixture
                .service
                .resolve_agent_identity(&fixture.id())
                .await
                .unwrap()
                .unwrap()
                .fingerprint,
            actual
        );
        let result = fixture.service.get(&fixture.id()).await.unwrap().unwrap();
        assert_eq!(result.initial_worker_metadata.fingerprint, actual);
        assert_ne!(
            result.last_known_status.unwrap().total_linear_memory_size,
            9876
        );
        assert_eq!(fixture.cold_cache_mutations(), mutations);
        assert!(
            fixture
                .service
                .read_cached_status(&fixture.id(), actual)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            fixture
                .service
                .read_cached_agent_mode(&fixture.id())
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[test]
#[test_r::timeout("10s")]
async fn cold_metadata_and_identity_authority_churn_remains_retryable() {
    for metadata_read in [false, true] {
        let fixture = ColdSealFixture::new().await;
        fixture.install_generation().await;
        fixture
            .oplog
            .churn_authority
            .set(fixture.indexed.clone())
            .unwrap();
        let error = if metadata_read {
            fixture
                .service
                .get(&fixture.id())
                .await
                .expect_err("authority churn must refuse metadata")
        } else {
            fixture
                .service
                .resolve_agent_identity(&fixture.id())
                .await
                .expect_err("authority churn must refuse identity")
        };
        assert!(matches!(
            error,
            WorkerExecutorError::RecoveryRequired { .. }
        ));
    }
}

#[test]
#[test_r::timeout("10s")]
async fn cold_acquisition_authority_exhaustion_is_unavailable() {
    let fixture = ColdSealFixture::new().await;
    fixture.install_generation().await;
    fixture
        .oplog
        .churn_authority
        .set(fixture.indexed.clone())
        .unwrap();
    fixture.oplog.clear_reads();
    let id = fixture.id();
    let oplogs = crate::services::oplog::OpenOplogs::new("cold-acquisition");
    let mut lifecycle = oplogs.lock_lifecycle(&id.agent_id).await;
    let mut context = OpenContext::default();
    let result =
        crate::worker::Worker::<crate::workerctx::default::Context>::get_existing_worker_metadata(
            &fixture,
            &mut lifecycle,
            &mut context,
            &id,
            None,
            Some(ShardEpoch(1)),
        )
        .await;
    assert!(matches!(
        result,
        Err(WorkerExecutorError::OplogUnavailable { .. })
    ));
    assert!(
        fixture.oplog.read_starts().len() > 1,
        "acquisition must exhaust its retry budget"
    );
}

#[test]
fn cold_seal_read_errors_preserve_the_archive_failure_class() {
    use crate::services::oplog::OplogArchiveError;
    let id = test_owned_agent_id("seal-read-errors");
    for (error, retryable) in [
        (OplogArchiveError::Unavailable("not answered".into()), true),
        (
            OplogArchiveError::Corruption("invalid record".into()),
            false,
        ),
        (OplogArchiveError::Failed("read failed".into()), false),
    ] {
        assert_eq!(
            matches!(
                DefaultWorkerService::seal_read_error(&id, error),
                WorkerExecutorError::RecoveryRequired { .. }
            ),
            retryable
        );
    }
}

#[test]
fn rejections_to_store_are_in_index_order_keep_only_candidates_and_nothing_when_unchanged() {
    let index = OplogIndex::from_u64;
    let status = with_candidates(7, Some(3));
    assert_eq!(
        [
            rejections_to_store(vec![index(7)], &status, &HashSet::from([index(3)])),
            rejections_to_store(
                vec![index(3), index(7)],
                &status,
                &HashSet::from([index(7), index(3)])
            ),
            rejections_to_store(Vec::new(), &status, &HashSet::new()),
            rejections_to_store(Vec::new(), &status, &HashSet::from([index(5)])),
            rejections_to_store(vec![index(3), index(5)], &status, &HashSet::new()),
        ],
        [
            Some(vec![index(3), index(7)]),
            None,
            None,
            None,
            Some(vec![index(3)]),
        ]
    );
}

#[test]
async fn get_recovers_non_agent_external_tool_owner() {
    let component_id = ComponentId::new();
    let environment_id = EnvironmentId::new();
    let agent_id = AgentId::external_tool_owner(
        environment_id,
        component_id,
        &golem_common::model::IdempotencyKey::new("external-tool-storage-recovery".to_string()),
    );
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let create = OplogEntry::Create {
        timestamp: Timestamp::now_utc(),
        parameters: Box::new(golem_common::model::oplog::CreateParameters {
            standalone_tool: None,
            agent_id,
            component_id,
            agent_type_name: None,
            canonical_key: None,
            owner_kind: golem_common::model::agent::OwnerKind::EphemeralExternalTool,
            agent_mode: AgentMode::Ephemeral,
            component_revision: ComponentRevision::INITIAL,
            env: Vec::new(),
            environment_id,
            created_by: AccountId::new(),
            parent: None,
            component_size: 1,
            initial_total_linear_memory_size: 0,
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
        }),
    };
    let shard_service = Arc::new(ShardServiceDefault::new());
    shard_service.install_unexpiring(4, &HashMap::new());
    let service = DefaultWorkerService::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        shard_service,
        Arc::new(IndexTestOplogService::new(BTreeMap::from([(
            OplogIndex::INITIAL,
            create,
        )]))),
        Arc::new(IndexTestComponentService),
        Arc::new(GolemConfig::default()),
    );

    let result = service.get(&owned_agent_id).await.unwrap().unwrap();

    assert_eq!(result.initial_worker_metadata.agent_id, agent_id);
    assert!(result.last_known_status.is_some());
}

/// A status whose two candidates for a start are the automatic snapshot entries `last` and
/// `previous`.
fn with_candidates(last: u64, previous: Option<u64>) -> AgentStatusRecord {
    AgentStatusRecord {
        last_automatic_snapshot: Some(golem_common::model::AutomaticSnapshot {
            index: OplogIndex::from_u64(last),
            timestamp: Timestamp::from(1_000),
            component_revision: ComponentRevision::INITIAL,
            files: golem_common::model::SnapshotFiles::Unnamed,
            bootstrap: None,
        }),
        previous_usable_automatic_snapshot: previous.map(|previous| {
            golem_common::model::UsableAutomaticSnapshot {
                index: OplogIndex::from_u64(previous),
                component_revision: ComponentRevision::INITIAL,
                filesystem_snapshot: None,
                bootstrap: None,
            }
        }),
        ..AgentStatusRecord::default()
    }
}

#[test]
async fn the_stored_rejections_keep_only_the_candidates_of_the_status_of_the_write() {
    let (service, _, owned_agent_id) = index_test_service(BTreeMap::new());
    let fingerprint = AgentFingerprint::new();
    let stored = || service.get_rejected_periodic_snapshots(&owned_agent_id, fingerprint);

    service
        .reject_periodic_snapshots(
            &owned_agent_id,
            fingerprint,
            &with_candidates(12, Some(7)),
            &HashSet::from([OplogIndex::from_u64(7), OplogIndex::from_u64(3)]),
        )
        .await
        .unwrap();
    let before = stored().await.unwrap();
    service
        .reject_periodic_snapshots(
            &owned_agent_id,
            fingerprint,
            &with_candidates(20, Some(12)),
            &HashSet::from([OplogIndex::from_u64(20)]),
        )
        .await
        .unwrap();
    let after = stored().await.unwrap();

    assert_eq!(before, HashSet::from([OplogIndex::from_u64(7)]));
    assert_eq!(after, HashSet::from([OplogIndex::from_u64(20)]));
}

#[test]
async fn rejected_periodic_snapshots_are_exact_indexes_and_incarnation_scoped() {
    let (service, _, owned_agent_id) = index_test_service(BTreeMap::new());
    let first = AgentFingerprint::new();
    let second = AgentFingerprint::new();
    let expected = HashSet::from([OplogIndex::from_u64(7), OplogIndex::from_u64(12)]);
    let status = with_candidates(12, Some(7));

    service
        .reject_periodic_snapshots(
            &owned_agent_id,
            first,
            &status,
            &HashSet::from([OplogIndex::from_u64(12)]),
        )
        .await
        .unwrap();
    service
        .reject_periodic_snapshots(
            &owned_agent_id,
            first,
            &status,
            &HashSet::from([OplogIndex::from_u64(7)]),
        )
        .await
        .unwrap();

    assert_eq!(
        service
            .get_rejected_periodic_snapshots(&owned_agent_id, first)
            .await
            .unwrap(),
        expected
    );
    assert_eq!(
        service
            .get_rejected_periodic_snapshots(&owned_agent_id, second)
            .await
            .unwrap(),
        HashSet::new()
    );

    service
        .remove_cached_status(&owned_agent_id, invocation_index_fingerprint())
        .await
        .unwrap();
    assert_eq!(
        service
            .get_rejected_periodic_snapshots(&owned_agent_id, first)
            .await
            .unwrap(),
        expected
    );

    cache::remove_split_status(
        service.key_value_storage.as_ref(),
        &owned_agent_id,
        DefaultWorkerService::rejected_periodic_snapshots_namespace(&owned_agent_id),
    )
    .await
    .unwrap();
    assert_eq!(
        service
            .get_rejected_periodic_snapshots(&owned_agent_id, first)
            .await
            .unwrap(),
        HashSet::new()
    );
}

/// The stored rejections are a hint that a start can lose: a set that does not decode is a miss,
/// not a failed start, and the next rejection replaces it.
#[test]
async fn undecodable_stored_rejections_are_a_miss_that_the_next_rejection_replaces() {
    let (service, _, owned_agent_id) = index_test_service(BTreeMap::new());
    let fingerprint = AgentFingerprint::new();
    service
        .key_value_storage
        .with_entity("test", "corrupt_rejections", "oplog_indexes")
        .set_raw(
            DefaultWorkerService::rejected_periodic_snapshots_namespace(&owned_agent_id),
            &DefaultWorkerService::rejected_periodic_snapshots_field(fingerprint),
            &[0xff, 0x13, 0x37],
        )
        .await
        .unwrap();

    assert_eq!(
        service
            .get_rejected_periodic_snapshots(&owned_agent_id, fingerprint)
            .await
            .unwrap(),
        HashSet::new()
    );
    service
        .reject_periodic_snapshots(
            &owned_agent_id,
            fingerprint,
            &with_candidates(12, Some(7)),
            &HashSet::from([OplogIndex::from_u64(12)]),
        )
        .await
        .unwrap();
    assert_eq!(
        service
            .get_rejected_periodic_snapshots(&owned_agent_id, fingerprint)
            .await
            .unwrap(),
        HashSet::from([OplogIndex::from_u64(12)])
    );
}

#[test]
async fn unreadable_status_cache_is_refolded_and_replaced() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let owned_agent_id = test_owned_agent_id("unreadable-status-cache");
    let fingerprint = AgentFingerprint::new();
    let shard = Arc::new(ShardServiceDefault::new());
    shard.install_unexpiring(1, &HashMap::from([(ShardId::new(0), ShardEpoch(1))]));
    let service = DefaultWorkerService::new(
        storage.clone(),
        shard,
        Arc::new(IndexTestOplogService::new(BTreeMap::from([
            (
                OplogIndex::INITIAL,
                test_create_entry(&owned_agent_id, AgentMode::Durable, fingerprint),
            ),
            (OplogIndex::from_u64(2), OplogEntry::exited().rounded()),
        ]))),
        Arc::new(IndexTestComponentService),
        Arc::new(GolemConfig::default()),
    );
    let namespace = DefaultWorkerService::status_namespace(&owned_agent_id, fingerprint);
    storage
        .with_entity("test", "corrupt", "status")
        .set_raw(
            namespace.clone(),
            status::STATUS_CORE_FIELD,
            b"\xffprivate payload",
        )
        .await
        .unwrap();

    let metadata = service.get(&owned_agent_id).await.unwrap().unwrap();
    let status = metadata.last_known_status.unwrap();
    assert_eq!(status.status, AgentStatus::Exited);
    assert_eq!(status.oplog_idx, OplogIndex::from_u64(2));
    assert_eq!(
        service
            .read_split_status(&owned_agent_id, namespace)
            .await
            .unwrap(),
        Some(status)
    );
}

#[test]
async fn remembered_status_baseline_recovers_complete_hash_after_cache_loss() {
    use golem_common::base_model::oplog::secret::{SecretStandInIdentity, SecretStandInMapping};

    let mapping = SecretStandInMapping {
        holder_environment_id: EnvironmentId::new(),
        holder: AgentId::from_parts(7, 2),
        identity: SecretStandInIdentity {
            environment_id: EnvironmentId::new(),
            owner: golem_common::schema::schema_value::SecretOwner::Environment,
            secret_id: Uuid::new_v4(),
        },
        path: vec!["service".into(), "token".into()],
        stand_in: format!("golem_secret_{}", "a3".repeat(32)),
    };
    let mut suffix = mapping.clone();
    suffix.identity.secret_id = Uuid::new_v4();
    suffix.stand_in = format!("golem_secret_{}", "b4".repeat(32));
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let service = DefaultWorkerService::new(
        storage.clone(),
        Arc::new(ShardServiceDefault::new()),
        Arc::new(IndexTestOplogService::new(BTreeMap::from([(
            OplogIndex::from_u64(11),
            OplogEntry::secret_stand_in_created(Box::new(suffix.clone())),
        )]))),
        Arc::new(IndexTestComponentService),
        Arc::new(GolemConfig::default()),
    );
    let agent_id = AgentId::from_parts(7, 2);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &agent_id);
    let fingerprint = AgentFingerprint::new();
    let namespace = DefaultWorkerService::status_namespace(&owned_agent_id, fingerprint);
    let status = AgentStatusRecord {
        oplog_idx: OplogIndex::from_u64(10),
        secret_stand_ins: vec![mapping.clone()],
        skipped_regions: DeletedRegions::from_regions([OplogRegion {
            start: OplogIndex::from_u64(3),
            end: OplogIndex::from_u64(5),
        }]),
        ..AgentStatusRecord::default()
    };

    service
        .write_split_status(&owned_agent_id, namespace.clone(), None, status.clone())
        .await
        .unwrap();
    let fields = storage
        .keys("test", "test", namespace.clone())
        .await
        .unwrap();
    storage
        .del_many("test", "test", namespace.clone(), fields.into())
        .await
        .unwrap();

    service
        .write_split_status(
            &owned_agent_id,
            namespace.clone(),
            Some(&status),
            status.clone(),
        )
        .await
        .unwrap();

    let restored = service
        .read_split_status(&owned_agent_id, namespace)
        .await
        .unwrap();
    assert_eq!(restored, Some(status));
    let reconstructed = crate::worker::status::try_fold_status_from(
        &service,
        &owned_agent_id,
        AgentMode::Durable,
        restored.unwrap(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(reconstructed.oplog_idx, OplogIndex::from_u64(11));
    assert_eq!(reconstructed.secret_stand_ins, vec![mapping, suffix]);
}

#[test]
async fn stale_status_baseline_reconciles_without_mixed_auxiliary_fields() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let service = DefaultWorkerService::new(
        storage,
        Arc::new(ShardServiceDefault::new()),
        Arc::new(IndexTestOplogService::new(BTreeMap::new())),
        Arc::new(IndexTestComponentService),
        Arc::new(GolemConfig::default()),
    );
    let agent_id = AgentId::from_parts(7, 3);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &agent_id);
    let namespace =
        DefaultWorkerService::status_namespace(&owned_agent_id, AgentFingerprint::new());
    let persisted = AgentStatusRecord {
        oplog_idx: OplogIndex::from_u64(20),
        skipped_regions: DeletedRegions::from_regions([OplogRegion {
            start: OplogIndex::from_u64(3),
            end: OplogIndex::from_u64(5),
        }]),
        ..AgentStatusRecord::default()
    };
    let remembered = AgentStatusRecord {
        oplog_idx: OplogIndex::from_u64(10),
        ..AgentStatusRecord::default()
    };
    let replacement = AgentStatusRecord {
        oplog_idx: OplogIndex::from_u64(30),
        ..AgentStatusRecord::default()
    };

    service
        .write_split_status(&owned_agent_id, namespace.clone(), None, persisted)
        .await
        .unwrap();
    service
        .write_split_status(
            &owned_agent_id,
            namespace.clone(),
            Some(&remembered),
            replacement.clone(),
        )
        .await
        .unwrap();

    assert_eq!(
        service
            .read_split_status(&owned_agent_id, namespace)
            .await
            .unwrap(),
        Some(replacement)
    );
}

#[test]
async fn cold_status_publication_removes_orphan_transfers_without_a_core() {
    let (service, storage, owned_agent_id, _, _) = assignment_tracking_test_service();
    let fingerprint = invocation_index_fingerprint();
    let mut source = sample_status();
    let (transfer_id, transfer) = source.received_card_transfers.iter().next().unwrap();
    let orphan_field = status_received_card_transfer_field(transfer_id);
    let orphan_value = serialize(transfer).unwrap();
    source.received_card_transfers = ReceivedCardTransferIndex::default();

    for namespace in [
        DefaultWorkerService::status_namespace(&owned_agent_id, fingerprint),
        DefaultWorkerService::checkpoint_namespace(&owned_agent_id, fingerprint),
    ] {
        storage
            .with_entity("test", "seed_orphan_transfer", "transfer")
            .set_raw(namespace.clone(), &orphan_field, &orphan_value)
            .await
            .unwrap();

        service
            .write_split_status(&owned_agent_id, namespace.clone(), None, source.clone())
            .await
            .unwrap();

        assert_eq!(
            service
                .read_split_status(&owned_agent_id, namespace)
                .await
                .unwrap(),
            Some(source.clone())
        );
    }
}

fn assignment_tracking_test_service() -> (
    DefaultWorkerService,
    Arc<InMemoryKeyValueStorage>,
    OwnedAgentId,
    usize,
    Arc<IndexTestOplogService>,
) {
    let key_value_storage = Arc::new(InMemoryKeyValueStorage::new());
    let shard_service = Arc::new(ShardServiceDefault::new());
    let number_of_shards = 4;
    shard_service.install_unexpiring(number_of_shards, &HashMap::new());
    let oplog_service = Arc::new(IndexTestOplogService::new(BTreeMap::new()));
    let service = DefaultWorkerService::new(
        key_value_storage.clone(),
        shard_service,
        oplog_service.clone(),
        Arc::new(IndexTestComponentService),
        Arc::new(GolemConfig::default()),
    );
    let agent_id = AgentId::from_parts(7, 4);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &agent_id);
    (
        service,
        key_value_storage,
        owned_agent_id,
        number_of_shards,
        oplog_service,
    )
}

async fn assignment_tracking_members(
    key_value_storage: &InMemoryKeyValueStorage,
    owned_agent_id: &OwnedAgentId,
    number_of_shards: usize,
) -> Vec<RunningWorker> {
    let shard_id = ShardId::from_agent_id(&owned_agent_id.agent_id, number_of_shards);
    key_value_storage
        .with_entity("test", "get_assignment_tracking", "agent_id")
        .members_of_set(
            KeyValueStorageNamespace::RunningWorkers,
            &DefaultWorkerService::running_in_shard_key(&shard_id),
        )
        .await
        .unwrap()
}

async fn invocation_index_metadata(
    service: &DefaultWorkerService,
    owned_agent_id: &OwnedAgentId,
) -> InvocationResultIndexMetadata {
    let value: Option<
        Result<InvocationResultIndexMetadata, golem_common::serialization::DecodeError>,
    > = service
        .key_value_storage
        .with_entity("test", "read_invocation_result_index", "metadata")
        .get_attempt_deserialize(
            DefaultWorkerService::invocation_result_index_namespace(
                owned_agent_id,
                invocation_index_fingerprint(),
            ),
            INVOCATION_RESULT_INDEX_METADATA_FIELD,
        )
        .await
        .unwrap();
    value.unwrap().unwrap()
}

fn idempotency_key(value: &str) -> InvocationId {
    test_invocation_id(value.to_string())
}

fn invocation_index_fingerprint() -> AgentFingerprint {
    AgentFingerprint(uuid::Uuid::from_u128(1))
}

fn transfer_id(value: u128) -> uuid::Uuid {
    uuid::Uuid::from_u128(value)
}

fn stored_card(card_id: CardId) -> StoredCard {
    StoredCard::Concrete(Card {
        card_id,
        parent_ids: Vec::new(),
        lower_positive: Vec::new(),
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::new(1_700_000_000, 0).unwrap(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    })
}

fn source_transfer_state() -> SourceCardTransferState {
    let card = stored_card(CardId::new());
    SourceCardTransferState::Recorded(golem_common::model::card::SourceCardTransferRecords {
        derived_card: Some(card.clone()),
        queued: Some(golem_common::base_model::oplog::QueuedCardEventTransfer {
            transfer_id: transfer_id(1),
            card_id: CardId::new(),
            card: Some(card),
            target_holder: golem_common::model::card::CardHolder::Account(
                golem_common::model::card::AccountCardHolder {
                    account_id: uuid::Uuid::from_u128(7),
                },
            ),
        }),
        started: None,
        confirmed: None,
    })
}

fn sample_status() -> AgentStatusRecord {
    let mut status = AgentStatusRecord {
        status: AgentStatus::Running,
        oplog_idx: OplogIndex::from_u64(42),
        component_revision: ComponentRevision::new(3).unwrap(),
        never_live: true,
        ..AgentStatusRecord::default()
    };
    status
        .invocation_results
        .insert(idempotency_key("k1"), result_at(10));
    status
        .invocation_results
        .insert(idempotency_key("k2"), result_at(20));
    status.received_card_transfers.insert(
        transfer_id(1),
        ReceivedCardTransferState::Received {
            source_card_id: CardId::new(),
            card: stored_card(CardId::new()),
        },
    );
    status
        .source_card_transfers
        .insert(transfer_id(1), source_transfer_state());
    status.durable_stream_sessions.insert(
        idempotency_key("stream-1"),
        DurableStreamSessionStatus {
            first_prepared: Some(OplogIndex::from_u64(30)),
            prepared: Some(OplogIndex::from_u64(35)),
            invocation_result: Some(OplogIndex::from_u64(40)),
            finished: None,
            ..Default::default()
        },
    );
    status.skipped_regions = DeletedRegions::from_regions([OplogRegion::from_index_range(
        OplogIndex::from_u64(2)..=OplogIndex::from_u64(5),
    )]);
    status.deleted_regions = DeletedRegions::from_regions([OplogRegion::from_index_range(
        OplogIndex::from_u64(7)..=OplogIndex::from_u64(8),
    )]);
    // Use millisecond-precise timestamps so they round-trip exactly through the codec (which
    // serializes `Timestamp` at millisecond resolution).
    status.failed_updates.push(FailedUpdateRecord {
        timestamp: Timestamp::from(1_700_000_000_000u64),
        target_revision: ComponentRevision::new(2).unwrap(),
        details: Some("boom".to_string()),
        pending_update: None,
        snapshot_assisted_details: None,
        snapshot_fault: Some(golem_common::model::oplog::SnapshotFault::Unavailable),
        failure_class: golem_common::model::oplog::UpdateFailureClass::Divergence,
        divergence: Some(Box::new(golem_common::model::oplog::ReplayDivergence {
            oplog_index: OplogIndex::from_u64(4),
            expected: golem_common::model::oplog::ReplayStep::HostCall(
                golem_common::model::oplog::ReplayHostCall {
                    function_name: "golem_random::get_random_bytes".to_string(),
                    durable_function_type:
                        golem_common::model::oplog::PublicDurableFunctionType::ReadLocal(
                            golem_schema::Empty {},
                        ),
                    parent_start_index: None,
                    invocation_id: None,
                    observational_owner: None,
                    carries_request: true,
                    request: None,
                },
            ),
            actual: golem_common::model::oplog::ReplayStep::HostCall(
                golem_common::model::oplog::ReplayHostCall {
                    function_name: "golem_random::get_random_u64".to_string(),
                    durable_function_type:
                        golem_common::model::oplog::PublicDurableFunctionType::ReadLocal(
                            golem_schema::Empty {},
                        ),
                    parent_start_index: None,
                    invocation_id: None,
                    observational_owner: None,
                    carries_request: false,
                    request: None,
                },
            ),
            mismatched: vec![
                golem_common::model::oplog::StartIdentityField::FunctionName,
                golem_common::model::oplog::StartIdentityField::RequestPresence,
            ],
            replay_start: None,
        })),
    });
    status.successful_updates.push(SuccessfulUpdateRecord {
        timestamp: Timestamp::from(1_700_000_001_000u64),
        target_revision: ComponentRevision::new(3).unwrap(),
        oplog_index: OplogIndex::from_u64(6),
        filesystem_snapshot: Some(golem_common::model::oplog::FilesystemSnapshotName::update()),
        pending_update: None,
        snapshot_assisted_details: None,
    });
    status.component_revision_switches = vec![
        (OplogIndex::INITIAL, ComponentRevision::new(1).unwrap()),
        (OplogIndex::from_u64(6), ComponentRevision::new(3).unwrap()),
    ];
    let assisted_name = golem_common::model::oplog::FilesystemSnapshotName::periodic();
    status
        .pending_updates
        .push_back(golem_common::model::PendingUpdateRef {
            timestamp: Timestamp::from(1_700_000_002_000u64),
            oplog_index: OplogIndex::from_u64(9),
            admission_index: OplogIndex::from_u64(8),
            target_revision: ComponentRevision::new(4).unwrap(),
            kind: golem_common::model::PendingUpdateKind::SnapshotAssistedAutomatic(Box::new(
                golem_common::model::AssistedSelection {
                    source_revision_start_index: OplogIndex::from_u64(6),
                    snapshot: golem_common::model::UsableAutomaticSnapshot {
                        index: OplogIndex::from_u64(7),
                        component_revision: ComponentRevision::new(3).unwrap(),
                        filesystem_snapshot: Some(assisted_name.clone()),
                        bootstrap: None,
                    },
                },
            )),
        });
    status.authoritative_snapshot = Some(golem_common::model::AuthoritativeSnapshot {
        index: OplogIndex::from_u64(5),
        kind: golem_common::model::AuthoritativeSnapshotKind::SnapshotAssistedAutomatic {
            filesystem_snapshot: Some(assisted_name),
        },
        bootstrap: None,
    });
    status
}

/// Applies a computed `(sets, dels)` to a field map simulating the per-worker hash, then
/// reassembles the cached status from it.
fn apply_and_reassemble(
    store: &mut HashMap<String, Vec<u8>>,
    sets: Vec<(String, Vec<u8>)>,
    dels: Vec<String>,
) -> Option<AgentStatusRecord> {
    for (field, bytes) in sets {
        store.insert(field, bytes);
    }
    for field in dels {
        store.remove(&field);
    }
    reassemble_cached_status(
        store
            .iter()
            .map(|(name, bytes)| (name.clone(), Bytes::from(bytes.clone()))),
    )
}

#[test]
fn split_status_round_trips_through_fields() {
    let mut full = sample_status();
    full.status = AgentStatus::Failed;
    full.terminal_failure_at = Some(Timestamp::from(1_700_000_000_000u64));
    full.terminal_failure_index = Some(OplogIndex::from_u64(41));

    let mut core = full.clone();
    let parts = split_status(&mut core);
    let (sets, dels) = compute_status_field_writes(None, &[], &core, &parts).unwrap();
    assert!(dels.is_empty());

    let mut store = HashMap::new();
    let reassembled = apply_and_reassemble(&mut store, sets, dels).unwrap();

    // `agent_mode` is transient and defaults to `Durable`; `full` uses the default.
    assert_eq!(reassembled, full);
}

#[test]
fn borrowed_status_core_matches_split_status_encoding() {
    let mut status = sample_status();
    status.status = AgentStatus::Failed;
    status.terminal_failure_at = Some(Timestamp::from(1_700_000_000_000u64));
    status.terminal_failure_index = Some(OplogIndex::from_u64(41));
    let mut split = status.clone();
    split_status(&mut split);

    assert_eq!(serialize(&status_core(&status)), serialize(&split));
}

#[test]
fn missing_core_field_is_a_cache_miss() {
    let full = sample_status();
    let mut core = full.clone();
    let parts = split_status(&mut core);
    let (sets, _) = compute_status_field_writes(None, &[], &core, &parts).unwrap();

    // Drop the core field; what remains must not reassemble.
    let without_core = sets
        .into_iter()
        .filter(|(name, _)| name != STATUS_CORE_FIELD)
        .map(|(name, bytes)| (name, Bytes::from(bytes)));
    assert!(reassemble_cached_status(without_core).is_none());
}

#[test]
fn missing_membership_field_is_a_cache_miss() {
    let full = sample_status();
    let mut core = full.clone();
    let parts = split_status(&mut core);
    let (sets, _) = compute_status_field_writes(None, &[], &core, &parts).unwrap();

    let without_membership = sets
        .into_iter()
        .filter(|(name, _)| name != STATUS_MEMBERSHIP_FIELD)
        .map(|(name, bytes)| (name, Bytes::from(bytes)));
    assert!(reassemble_cached_status(without_membership).is_none());
}

#[test]
fn hot_delta_only_writes_changed_fields() {
    let previous = sample_status();

    // Seed the store with the full previous state.
    let mut store = HashMap::new();
    {
        let mut core = previous.clone();
        let parts = split_status(&mut core);
        let (sets, _) = compute_status_field_writes(None, &[], &core, &parts).unwrap();
        for (field, bytes) in sets {
            store.insert(field, bytes);
        }
    }

    // New status: a new bounded invocation result + advanced marker, but identical split
    // regions/updates.
    let mut new = previous.clone();
    new.oplog_idx = OplogIndex::from_u64(50);
    new.invocation_results
        .insert(idempotency_key("k3"), result_at(48));

    let mut core = new.clone();
    let parts = split_status(&mut core);
    let (sets, dels) = compute_status_field_writes(Some(&previous), &[], &core, &parts).unwrap();

    let written: HashSet<&str> = sets.iter().map(|(f, _)| f.as_str()).collect();
    assert!(written.contains(STATUS_CORE_FIELD));
    assert!(written.contains(STATUS_MEMBERSHIP_FIELD));
    // Unchanged parts are NOT re-sent.
    assert!(!written.contains(STATUS_REGIONS_FIELD));
    assert!(!written.contains(STATUS_UPDATES_FIELD));
    assert!(!written.contains(status_received_card_transfer_field(&transfer_id(1)).as_str()));
    assert!(!written.contains(status_source_card_transfer_field(&transfer_id(1)).as_str()));
    assert_eq!(written.len(), 2);
    assert!(dels.is_empty());

    let reassembled = apply_and_reassemble(&mut store, sets, dels).unwrap();
    assert_eq!(reassembled, new);
}

/// The revision switches grow with every update and revert, also in deleted history, so the
/// small `core` that each status publication writes leaves them out. A new switch rewrites only the
/// updates field.
#[test]
fn a_new_revision_switch_writes_the_updates_field_and_not_the_core() {
    let previous = sample_status();
    let mut store = HashMap::new();
    {
        let mut core = previous.clone();
        let parts = split_status(&mut core);
        let (sets, _) = compute_status_field_writes(None, &[], &core, &parts).unwrap();
        for (field, bytes) in sets {
            store.insert(field, bytes);
        }
    }

    let mut new = previous.clone();
    new.component_revision_switches
        .push((OplogIndex::from_u64(12), ComponentRevision::new(1).unwrap()));

    let mut core = new.clone();
    let parts = split_status(&mut core);
    assert!(core.component_revision_switches.is_empty());
    assert!(status_core(&new).component_revision_switches.is_empty());
    let (sets, dels) = compute_status_field_writes(Some(&previous), &[], &core, &parts).unwrap();
    let written: HashSet<&str> = sets.iter().map(|(f, _)| f.as_str()).collect();
    assert_eq!(
        written,
        HashSet::from([STATUS_CORE_FIELD, STATUS_UPDATES_FIELD])
    );

    let reassembled = apply_and_reassemble(&mut store, sets, dels).unwrap();
    assert_eq!(reassembled, new);
}

#[test]
fn hot_delta_only_writes_changed_transfer_fields() {
    let previous = sample_status();
    let mut new = previous.clone();
    new.oplog_idx = OplogIndex::from_u64(50);
    new.received_card_transfers.insert(
        transfer_id(2),
        ReceivedCardTransferState::Received {
            source_card_id: CardId::new(),
            card: stored_card(CardId::new()),
        },
    );
    new.source_card_transfers
        .insert(transfer_id(1), SourceCardTransferState::Conflict);
    new.source_card_transfers
        .insert(transfer_id(3), source_transfer_state());

    let mut store = HashMap::new();
    {
        let mut core = previous.clone();
        let parts = split_status(&mut core);
        let (sets, _) = compute_status_field_writes(None, &[], &core, &parts).unwrap();
        store.extend(sets);
    }
    let mut core = new.clone();
    let parts = split_status(&mut core);
    let (sets, dels) = compute_status_field_writes(Some(&previous), &[], &core, &parts).unwrap();

    let written: HashSet<&str> = sets.iter().map(|(field, _)| field.as_str()).collect();
    assert_eq!(
        written,
        HashSet::from([
            STATUS_CORE_FIELD,
            status_received_card_transfer_field(&transfer_id(2)).as_str(),
            status_source_card_transfer_field(&transfer_id(1)).as_str(),
            status_source_card_transfer_field(&transfer_id(3)).as_str(),
        ])
    );
    assert!(dels.is_empty());

    let reassembled = apply_and_reassemble(&mut store, sets, dels).unwrap();
    assert_eq!(reassembled, new);
}

#[test]
fn bounded_invocation_result_changes_are_stored_in_membership() {
    let previous = sample_status();

    let mut store = HashMap::new();
    {
        let mut core = previous.clone();
        let parts = split_status(&mut core);
        let (sets, _) = compute_status_field_writes(None, &[], &core, &parts).unwrap();
        for (field, bytes) in sets {
            store.insert(field, bytes);
        }
    }

    // New status with k2 removed (as a revert would do).
    let mut new = previous.clone();
    new.invocation_results.remove(&idempotency_key("k2"));

    let mut core = new.clone();
    let parts = split_status(&mut core);
    let (sets, dels) = compute_status_field_writes(Some(&previous), &[], &core, &parts).unwrap();

    assert!(dels.is_empty());
    let written: HashSet<&str> = sets.iter().map(|(field, _)| field.as_str()).collect();
    assert_eq!(
        written,
        HashSet::from([STATUS_CORE_FIELD, STATUS_MEMBERSHIP_FIELD])
    );

    let reassembled = apply_and_reassemble(&mut store, sets, dels).unwrap();
    assert_eq!(reassembled, new);
}

#[test]
fn cold_reconcile_deletes_stale_transfer_fields() {
    let stale_transfer_id = transfer_id(2);
    let existing_fields = vec![
        STATUS_CORE_FIELD.to_string(),
        status_received_card_transfer_field(&transfer_id(1)),
        status_received_card_transfer_field(&stale_transfer_id),
        status_source_card_transfer_field(&transfer_id(1)),
        status_source_card_transfer_field(&stale_transfer_id),
    ];
    let new = sample_status();

    let mut core = new;
    let parts = split_status(&mut core);
    let (_, dels) = compute_status_field_writes(None, &existing_fields, &core, &parts).unwrap();

    assert_eq!(
        dels,
        vec![
            status_received_card_transfer_field(&stale_transfer_id),
            status_source_card_transfer_field(&stale_transfer_id),
        ]
    );
}

#[test]
async fn invocation_result_index_resumes_across_calls_and_chunks() {
    let first = idempotency_key("first");
    let second = idempotency_key("second");
    let (service, oplog, owned_agent_id) = index_test_service(invocation_entries(&[first, second]));
    let partial = invocation_status(2, 2, &[], 0, DeletedRegions::new());
    let complete = invocation_status(5, 2, &[(&first, 3), (&second, 5)], 0, DeletedRegions::new());

    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &partial,
        )
        .await
        .unwrap();
    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &complete,
        )
        .await
        .unwrap();

    assert_eq!(
        oplog.read_starts(),
        vec![
            OplogIndex::INITIAL,
            OplogIndex::from_u64(3),
            OplogIndex::from_u64(5)
        ]
    );
    assert_eq!(
        service
            .lookup_invocation_result_index(
                &owned_agent_id,
                invocation_index_fingerprint(),
                &complete,
                &first,
            )
            .await
            .map(positions_only)
            .unwrap(),
        InvocationResultIndexLookup::Found(result_at(3))
    );
    assert_eq!(
        service
            .lookup_invocation_result_index(
                &owned_agent_id,
                invocation_index_fingerprint(),
                &complete,
                &second,
            )
            .await
            .map(positions_only)
            .unwrap(),
        InvocationResultIndexLookup::Found(result_at(5))
    );
}

/// The catch-up carries the settling invocation in its metadata, so a give-up in a later chunk
/// than the result still makes the indexed result a background failure.
#[test]
async fn invocation_result_index_finds_a_background_failure_in_a_later_chunk() {
    let key = idempotency_key("settling");
    let mut entries = invocation_entries(&[key]);
    if let Some(OplogEntry::AgentInvocationFinished {
        awaits_settlement, ..
    }) = entries.get_mut(&OplogIndex::from_u64(3))
    {
        *awaits_settlement = true;
    }
    entries.insert(
        OplogIndex::from_u64(4),
        OplogEntry::error(
            None,
            golem_common::model::oplog::OplogErrorKind::Invocation,
            None,
            golem_common::model::oplog::AgentError::Unknown("background work trapped".to_string()),
            OplogIndex::from_u64(2),
            Some(golem_common::model::RetryPolicyState::Terminal),
            None,
            None,
        ),
    );
    let oplog = Arc::new(IndexTestOplogService::new(entries));
    let mut config = GolemConfig::default();
    config.invocation_results.physical_index_catch_up_chunk_size = 1;
    let service = DefaultWorkerService::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        Arc::new(ShardServiceDefault::new()),
        oplog,
        Arc::new(IndexTestComponentService),
        Arc::new(config),
    );
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 1));
    let status = invocation_status(4, 0, &[(&key, 3)], 0, DeletedRegions::new());

    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &status,
        )
        .await
        .unwrap();

    assert_eq!(
        service
            .lookup_invocation_result_index(
                &owned_agent_id,
                invocation_index_fingerprint(),
                &status,
                &key,
            )
            .await
            .map(positions_only)
            .unwrap(),
        InvocationResultIndexLookup::Found(InvocationResultPosition {
            end: golem_common::model::InvocationEnd::BackgroundFailed {
                failure: OplogIndex::from_u64(4),
            },
            ..result_at(3)
        })
    );
}

#[test]
async fn invocation_result_index_restarts_from_beginning_after_hash_loss() {
    let first = idempotency_key("first");
    let second = idempotency_key("second");
    let (service, oplog, owned_agent_id) = index_test_service(invocation_entries(&[first, second]));
    let partial = invocation_status(3, 2, &[(&first, 3)], 0, DeletedRegions::new());
    let complete = invocation_status(5, 2, &[(&first, 3), (&second, 5)], 0, DeletedRegions::new());

    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &partial,
        )
        .await
        .unwrap();
    oplog.pause_next_read();
    let catch_up = tokio::spawn({
        let service = service.clone();
        let owned_agent_id = owned_agent_id.clone();
        async move {
            service
                .catch_up_invocation_result_index(
                    &owned_agent_id,
                    AgentMode::Durable,
                    invocation_index_fingerprint(),
                    &complete,
                )
                .await
        }
    });
    oplog.read_started.notified().await;

    let namespace = DefaultWorkerService::invocation_result_index_namespace(
        &owned_agent_id,
        invocation_index_fingerprint(),
    );
    let fields = service
        .key_value_storage
        .with("test", "simulate_hash_loss")
        .keys(namespace.clone())
        .await
        .unwrap();
    service
        .key_value_storage
        .with("test", "simulate_hash_loss")
        .del_many(namespace, fields.into())
        .await
        .unwrap();
    oplog.resume_read.notify_one();
    catch_up.await.unwrap().unwrap();

    assert!(oplog.read_starts().contains(&OplogIndex::INITIAL));
    assert_eq!(
        service
            .lookup_invocation_result_index(
                &owned_agent_id,
                invocation_index_fingerprint(),
                &invocation_status(5, 2, &[(&first, 3), (&second, 5)], 0, DeletedRegions::new()),
                &first,
            )
            .await
            .map(positions_only)
            .unwrap(),
        InvocationResultIndexLookup::Found(result_at(3))
    );
}

#[test]
async fn invocation_result_index_ahead_of_status_is_not_reset() {
    let key = idempotency_key("completed");
    let (service, oplog, owned_agent_id) =
        index_test_service(invocation_entries(std::slice::from_ref(&key)));
    let complete = invocation_status(3, 2, &[(&key, 3)], 0, DeletedRegions::new());
    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &complete,
        )
        .await
        .unwrap();
    oplog.clear_reads();
    let retention_reads = oplog.retention_reads.load(Ordering::Relaxed);

    let stale = invocation_status(2, 2, &[], 0, DeletedRegions::new());
    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &stale,
        )
        .await
        .unwrap();

    assert!(oplog.read_starts().is_empty());
    assert_eq!(
        oplog.retention_reads.load(Ordering::Relaxed),
        retention_reads
    );
    assert_eq!(
        invocation_index_metadata(&service, &owned_agent_id)
            .await
            .covered_through,
        OplogIndex::from_u64(3)
    );
}

#[test]
async fn invocation_result_index_and_exact_membership_are_jointly_complete() {
    let first = idempotency_key("first");
    let second = idempotency_key("second");
    let third = idempotency_key("third");
    let fourth = idempotency_key("fourth");
    let fifth = idempotency_key("fifth");
    let missing = idempotency_key("missing");
    let (service, _oplog, owned_agent_id) =
        index_test_service(invocation_entries(&[first, second, third, fourth, fifth]));
    let indexed = invocation_status(
        9,
        2,
        &[(&first, 3), (&second, 5), (&third, 7), (&fourth, 9)],
        0,
        DeletedRegions::new(),
    );
    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &indexed,
        )
        .await
        .unwrap();

    let current = invocation_status(
        11,
        2,
        &[
            (&first, 3),
            (&second, 5),
            (&third, 7),
            (&fourth, 9),
            (&fifth, 11),
        ],
        0,
        DeletedRegions::new(),
    );
    assert_eq!(
        current.invocation_results.oldest_retained_index(),
        Some(OplogIndex::from_u64(9))
    );
    assert_eq!(
        service
            .lookup_invocation_result_index(
                &owned_agent_id,
                invocation_index_fingerprint(),
                &current,
                &missing,
            )
            .await
            .unwrap(),
        InvocationResultIndexLookup::DefinitiveMiss
    );

    // The results that left the recent results are listed from the index, each with its request.
    let mut listed: Vec<(InvocationId, InvocationResultPosition)> = service
        .list_invocation_result_index(&owned_agent_id, invocation_index_fingerprint(), &current)
        .await
        .unwrap()
        .expect("the index is complete")
        .into_iter()
        .map(
            |(key, position)| match positions_only(InvocationResultIndexLookup::Found(position)) {
                InvocationResultIndexLookup::Found(position) => (key, position),
                _ => unreachable!(),
            },
        )
        .collect();
    listed.sort_by_key(|(_, position)| position.terminal);
    assert_eq!(
        listed,
        vec![
            (first, result_at(3)),
            (second, result_at(5)),
            (third, result_at(7)),
            (fourth, result_at(9)),
        ]
    );
}

#[test]
async fn incomplete_invocation_result_index_does_not_return_an_obsolete_result() {
    let repeated = idempotency_key("repeated");
    let (service, _oplog, owned_agent_id) =
        index_test_service(invocation_entries(&[repeated, repeated]));
    let partial = invocation_status(3, 0, &[(&repeated, 3)], 0, DeletedRegions::new());
    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &partial,
        )
        .await
        .unwrap();

    let current = invocation_status(
        5,
        0,
        &[(&repeated, 3), (&repeated, 5)],
        0,
        DeletedRegions::new(),
    );
    assert_eq!(
        service
            .lookup_invocation_result_index(
                &owned_agent_id,
                invocation_index_fingerprint(),
                &current,
                &repeated,
            )
            .await
            .unwrap(),
        InvocationResultIndexLookup::Incomplete
    );

    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &current,
        )
        .await
        .unwrap();
    assert_eq!(
        service
            .lookup_invocation_result_index(
                &owned_agent_id,
                invocation_index_fingerprint(),
                &current,
                &repeated,
            )
            .await
            .map(positions_only)
            .unwrap(),
        InvocationResultIndexLookup::Found(result_at(5))
    );
}

#[test]
async fn independent_catch_up_cannot_publish_over_newer_generation() {
    let reverted = idempotency_key("independent-reverted");
    let current = idempotency_key("independent-current");
    let mut entries = invocation_entries(std::slice::from_ref(&reverted));
    entries.insert(
        OplogIndex::from_u64(4),
        OplogEntry::revert(
            OplogRegion::from_index_range(OplogIndex::from_u64(2)..=OplogIndex::from_u64(3)),
            ComponentRevision::INITIAL,
        ),
    );
    invocation_pair(&mut entries, 5, &current);
    let oplog = Arc::new(IndexTestOplogService::new(entries));
    let faults = KeyValueStorageFaults::default();
    let storage: Arc<dyn KeyValueStorage + Send + Sync> =
        Arc::new(FaultInjectingKeyValueStorage::new(
            Arc::new(InMemoryKeyValueStorage::new()),
            faults.clone(),
        ));
    let old_service = index_test_service_with(storage.clone(), oplog.clone());
    let new_service = index_test_service_with(storage, oplog);
    let agent_id = AgentId::from_parts(7, 5);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &agent_id);
    let old_status = invocation_status(3, 2, &[(&reverted, 3)], 0, DeletedRegions::new());
    let deleted_regions = DeletedRegions::from_regions([OplogRegion::from_index_range(
        OplogIndex::from_u64(2)..=OplogIndex::from_u64(3),
    )]);
    let new_status = invocation_status(6, 2, &[(&current, 6)], 1, deleted_regions);

    let gate = faults.gate_next_pass("advance_invocation_result_index");
    let old_task = tokio::spawn({
        let service = old_service.clone();
        let owned_agent_id = owned_agent_id.clone();
        async move {
            service
                .catch_up_invocation_result_index(
                    &owned_agent_id,
                    AgentMode::Durable,
                    invocation_index_fingerprint(),
                    &old_status,
                )
                .await
        }
    });
    gate.entered().await;
    new_service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &new_status,
        )
        .await
        .unwrap();
    gate.release();
    old_task.await.unwrap().unwrap();

    let metadata = invocation_index_metadata(&new_service, &owned_agent_id).await;
    assert_eq!(metadata.revert_generation, 1);
    assert_eq!(metadata.covered_through, OplogIndex::from_u64(6));
    assert_eq!(
        new_service
            .lookup_invocation_result_index(
                &owned_agent_id,
                invocation_index_fingerprint(),
                &new_status,
                &current,
            )
            .await
            .map(positions_only)
            .unwrap(),
        InvocationResultIndexLookup::Found(result_at(6))
    );
    assert_eq!(
        new_service
            .lookup_invocation_result_index(
                &owned_agent_id,
                invocation_index_fingerprint(),
                &new_status,
                &reverted,
            )
            .await
            .unwrap(),
        InvocationResultIndexLookup::DefinitiveMiss
    );
}

#[test]
async fn stale_reset_cannot_delete_independent_newer_progress() {
    let current = idempotency_key("reset-current");
    let oplog = Arc::new(IndexTestOplogService::new(invocation_entries(
        std::slice::from_ref(&current),
    )));
    let inner = Arc::new(InMemoryKeyValueStorage::new());
    let faults = KeyValueStorageFaults::default();
    let storage: Arc<dyn KeyValueStorage + Send + Sync> = Arc::new(
        FaultInjectingKeyValueStorage::new(inner.clone(), faults.clone()),
    );
    let stale_service = index_test_service_with(storage.clone(), oplog.clone());
    let current_service = index_test_service_with(storage, oplog);
    let agent_id = AgentId::from_parts(7, 6);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &agent_id);
    let namespace = DefaultWorkerService::invocation_result_index_namespace(
        &owned_agent_id,
        invocation_index_fingerprint(),
    );
    let mut malformed_metadata = serialize(&InvocationResultIndexMetadata {
        covered_through: OplogIndex::from_u64(2),
        revert_generation: 0,
        requests: InvocationRequests::default(),
    })
    .unwrap();
    malformed_metadata.pop();
    assert!(decode::<InvocationResultIndexMetadata>(&malformed_metadata).is_err());
    inner
        .set_many(
            "test",
            "seed_malformed_index",
            "invocation_result",
            namespace.clone(),
            &[
                (
                    INVOCATION_RESULT_INDEX_METADATA_FIELD,
                    malformed_metadata.as_slice(),
                ),
                ("orphaned-mapping", b"stale"),
            ],
        )
        .await
        .unwrap();
    let stale_status = invocation_status(3, 1, &[(&current, 3)], 0, DeletedRegions::new());
    let current_status = invocation_status(3, 1, &[(&current, 3)], 1, DeletedRegions::new());

    let gate = faults.gate_next_pass("reset_invocation_result_index");
    let stale_task = tokio::spawn({
        let service = stale_service.clone();
        let owned_agent_id = owned_agent_id.clone();
        async move {
            service
                .catch_up_invocation_result_index(
                    &owned_agent_id,
                    AgentMode::Durable,
                    invocation_index_fingerprint(),
                    &stale_status,
                )
                .await
        }
    });
    gate.entered().await;
    current_service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &current_status,
        )
        .await
        .unwrap();
    gate.release();
    stale_task.await.unwrap().unwrap();

    let metadata = invocation_index_metadata(&current_service, &owned_agent_id).await;
    assert_eq!(metadata.revert_generation, 1);
    assert_eq!(metadata.covered_through, OplogIndex::from_u64(3));
    assert_eq!(
        inner
            .get(
                "test",
                "verify_reset",
                "invocation_result",
                namespace,
                "orphaned-mapping",
            )
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        current_service
            .lookup_invocation_result_index(
                &owned_agent_id,
                invocation_index_fingerprint(),
                &current_status,
                &current,
            )
            .await
            .map(positions_only)
            .unwrap(),
        InvocationResultIndexLookup::Found(result_at(3))
    );
}

#[test]
async fn concurrent_generation_catch_up_clears_reverted_results() {
    let reverted = idempotency_key("reverted");
    let current = idempotency_key("current");
    let mut entries = invocation_entries(std::slice::from_ref(&reverted));
    entries.insert(
        OplogIndex::from_u64(4),
        OplogEntry::revert(
            OplogRegion::from_index_range(OplogIndex::from_u64(2)..=OplogIndex::from_u64(3)),
            ComponentRevision::INITIAL,
        ),
    );
    invocation_pair(&mut entries, 5, &current);
    let (service, oplog, owned_agent_id) = index_test_service(entries);
    let old_status = invocation_status(3, 2, &[(&reverted, 3)], 0, DeletedRegions::new());
    let deleted_regions = DeletedRegions::from_regions([OplogRegion::from_index_range(
        OplogIndex::from_u64(2)..=OplogIndex::from_u64(3),
    )]);
    let new_status = invocation_status(6, 2, &[(&current, 6)], 1, deleted_regions);

    oplog.pause_next_read();
    let old_task = tokio::spawn({
        let service = service.clone();
        let owned_agent_id = owned_agent_id.clone();
        async move {
            service
                .catch_up_invocation_result_index(
                    &owned_agent_id,
                    AgentMode::Durable,
                    invocation_index_fingerprint(),
                    &old_status,
                )
                .await
        }
    });
    oplog.read_started.notified().await;
    let new_task = tokio::spawn({
        let service = service.clone();
        let owned_agent_id = owned_agent_id.clone();
        let new_status = new_status.clone();
        async move {
            service
                .catch_up_invocation_result_index(
                    &owned_agent_id,
                    AgentMode::Durable,
                    invocation_index_fingerprint(),
                    &new_status,
                )
                .await
        }
    });
    tokio::task::yield_now().await;
    assert!(!new_task.is_finished());
    oplog.resume_read.notify_one();
    old_task.await.unwrap().unwrap();
    new_task.await.unwrap().unwrap();

    let metadata = invocation_index_metadata(&service, &owned_agent_id).await;
    assert_eq!(metadata.revert_generation, 1);
    assert_eq!(metadata.covered_through, OplogIndex::from_u64(6));
    assert_eq!(
        service
            .lookup_invocation_result_index(
                &owned_agent_id,
                invocation_index_fingerprint(),
                &new_status,
                &reverted,
            )
            .await
            .unwrap(),
        InvocationResultIndexLookup::DefinitiveMiss
    );
    assert_eq!(
        service
            .lookup_invocation_result_index(
                &owned_agent_id,
                invocation_index_fingerprint(),
                &new_status,
                &current,
            )
            .await
            .map(positions_only)
            .unwrap(),
        InvocationResultIndexLookup::Found(result_at(6))
    );
    let fields = service
        .key_value_storage
        .with("test", "list_invocation_result_index")
        .keys(DefaultWorkerService::invocation_result_index_namespace(
            &owned_agent_id,
            invocation_index_fingerprint(),
        ))
        .await
        .unwrap();
    assert!(!fields.contains(&invocation_result_index_field(&reverted)));
}

#[test]
async fn cancelled_catch_up_releases_invocation_result_index_lock_registration() {
    let key = idempotency_key("completed");
    let (service, oplog, owned_agent_id) =
        index_test_service(invocation_entries(std::slice::from_ref(&key)));
    let status = invocation_status(3, 1, &[(&key, 3)], 0, DeletedRegions::new());

    oplog.pause_next_read();
    let catch_up = tokio::spawn({
        let service = service.clone();
        let owned_agent_id = owned_agent_id.clone();
        async move {
            service
                .catch_up_invocation_result_index(
                    &owned_agent_id,
                    AgentMode::Durable,
                    invocation_index_fingerprint(),
                    &status,
                )
                .await
        }
    });
    oplog.read_started.notified().await;

    catch_up.abort();
    assert!(catch_up.await.unwrap_err().is_cancelled());

    assert!(
        !service
            .invocation_result_index_locks
            .lock()
            .unwrap()
            .contains_key(&owned_agent_id),
        "a cancelled catch-up must not retain one dead lock registration per agent"
    );
}

#[test]
async fn set_assignment_tracking_writes_durable_worker_to_recovery_index() {
    let (service, key_value_storage, owned_agent_id, number_of_shards, _) =
        assignment_tracking_test_service();
    let status = AgentStatusRecord {
        status: AgentStatus::Running,
        agent_mode: AgentMode::Durable,
        ..AgentStatusRecord::default()
    };

    service
        .set_assignment_tracking(&owned_agent_id, invocation_index_fingerprint(), &status)
        .await
        .unwrap();

    assert_eq!(
        assignment_tracking_members(&key_value_storage, &owned_agent_id, number_of_shards).await,
        vec![RunningWorker {
            owned_agent_id,
            fingerprint: invocation_index_fingerprint(),
        }]
    );
}

#[test]
async fn set_assignment_tracking_does_not_write_ephemeral_worker_to_recovery_index() {
    let (service, key_value_storage, owned_agent_id, number_of_shards, _) =
        assignment_tracking_test_service();
    let status = AgentStatusRecord {
        status: AgentStatus::Running,
        agent_mode: AgentMode::Ephemeral,
        ..AgentStatusRecord::default()
    };

    service
        .set_assignment_tracking(&owned_agent_id, invocation_index_fingerprint(), &status)
        .await
        .unwrap();

    assert!(
        assignment_tracking_members(&key_value_storage, &owned_agent_id, number_of_shards)
            .await
            .is_empty()
    );
}

#[test]
async fn deletion_without_current_oplog_cleans_only_the_requested_incarnation() {
    let (service, storage, owned_agent_id, number_of_shards, oplog_service) =
        assignment_tracking_test_service();
    let first = AgentFingerprint(Uuid::from_u128(1));
    let second = AgentFingerprint(Uuid::from_u128(2));
    let first_status = AgentStatusRecord {
        status: AgentStatus::Running,
        agent_mode: AgentMode::Durable,
        oplog_idx: OplogIndex::INITIAL,
        ..AgentStatusRecord::default()
    };
    let second_status = AgentStatusRecord {
        component_size: 7,
        ..first_status.clone()
    };
    for (fingerprint, status) in [(first, &first_status), (second, &second_status)] {
        service
            .write_split_status(
                &owned_agent_id,
                DefaultWorkerService::status_namespace(&owned_agent_id, fingerprint),
                None,
                status.clone(),
            )
            .await
            .unwrap();
        service
            .set_assignment_tracking(&owned_agent_id, fingerprint, status)
            .await
            .unwrap();
        service
            .reject_periodic_snapshots(
                &owned_agent_id,
                fingerprint,
                &with_candidates(status.oplog_idx.into(), None),
                &HashSet::from([status.oplog_idx]),
            )
            .await
            .unwrap();
        storage
            .with_entity("test", "seed_invocation_index", "entry")
            .set_raw(
                DefaultWorkerService::invocation_result_index_namespace(
                    &owned_agent_id,
                    fingerprint,
                ),
                "entry",
                b"value",
            )
            .await
            .unwrap();
        storage
            .with_entity("test", "seed_promise", "entry")
            .set_raw(
                crate::services::promise::promise_namespace_of(&owned_agent_id, fingerprint),
                "promise",
                b"value",
            )
            .await
            .unwrap();
    }
    service
        .write_cached_agent_mode(
            &owned_agent_id,
            &CachedAgentMode {
                agent_mode: AgentMode::Durable,
                fingerprint: second,
            },
        )
        .await
        .unwrap();

    // The second call is an in-process retry of the delete: it requests the delete of all
    // snapshots of the deleted incarnation again.
    let requested = std::sync::Mutex::new(Vec::new());
    let request = |fingerprint| requested.lock().unwrap().push(fingerprint);
    futures::StreamExt::for_each(futures::stream::iter(0..2), |_| async {
        service
            .remove(
                &mut crate::services::oplog::OpenOplogs::new("delete-test")
                    .lock_lifecycle(&owned_agent_id.agent_id)
                    .await,
                &owned_agent_id,
                AgentMode::Durable,
                first,
                None,
                &request,
            )
            .await
            .unwrap();
    })
    .await;
    assert_eq!(*requested.lock().unwrap(), vec![first, first]);

    // The retry finds no identity and deletes the oplog again: the first attempt may have
    // left archive storage behind.
    assert_eq!(oplog_service.delete_attempts.load(Ordering::Relaxed), 2);

    assert_eq!(
        service
            .read_cached_status(&owned_agent_id, first)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        service
            .read_cached_status(&owned_agent_id, second)
            .await
            .unwrap(),
        Some(second_status.clone())
    );
    assert!(
        storage
            .with_entity("test", "read_invocation_index", "entry")
            .get_raw(
                DefaultWorkerService::invocation_result_index_namespace(&owned_agent_id, first,),
                "entry",
            )
            .await
            .unwrap()
            .is_none()
    );
    for (fingerprint, expected) in [
        (first, Vec::<String>::new()),
        (second, vec!["promise".into()]),
    ] {
        assert_eq!(
            storage
                .with("test", "read_promises")
                .keys(crate::services::promise::promise_namespace_of(
                    &owned_agent_id,
                    fingerprint,
                ))
                .await
                .unwrap(),
            expected
        );
    }
    assert_eq!(
        service
            .get_rejected_periodic_snapshots(&owned_agent_id, first)
            .await
            .unwrap(),
        HashSet::new()
    );
    assert_eq!(
        service
            .get_rejected_periodic_snapshots(&owned_agent_id, second)
            .await
            .unwrap(),
        HashSet::from([second_status.oplog_idx])
    );
    assert_eq!(
        service
            .read_cached_agent_mode(&owned_agent_id)
            .await
            .unwrap(),
        Some(CachedAgentMode {
            agent_mode: AgentMode::Durable,
            fingerprint: second,
        })
    );
    assert_eq!(
        assignment_tracking_members(&storage, &owned_agent_id, number_of_shards).await,
        vec![RunningWorker {
            owned_agent_id: owned_agent_id.clone(),
            fingerprint: second,
        }]
    );
    cache::remove_cached_agent_mode_if_fingerprint(
        service.key_value_storage.as_ref(),
        &owned_agent_id,
        second,
    )
    .await
    .unwrap();
    assert_eq!(
        service
            .read_cached_agent_mode(&owned_agent_id)
            .await
            .unwrap(),
        None
    );
}

#[test]
fn tracks_workers_with_pending_invocations_for_assignment_recovery() {
    let mut status = AgentStatusRecord {
        status: AgentStatus::Idle,
        ..AgentStatusRecord::default()
    };
    status.pending_invocations.push(PendingInvocationRef {
        timestamp: Timestamp::now_utc(),
        not_before: None,
        oplog_index: OplogIndex::INITIAL,
        idempotency_key: None,
        manual_update_target_revision: Some(
            golem_common::model::component::ComponentRevision::INITIAL,
        ),
        operation: None,
    });

    assert!(DefaultWorkerService::should_track_for_assignment_recovery(
        &status
    ));

    status.pending_invocations[0].not_before = Some(Timestamp::from(
        Timestamp::now_utc().to_millis() + 3_600_000,
    ));
    assert!(!DefaultWorkerService::should_track_for_assignment_recovery(
        &status
    ));
    status.pending_invocations[0].not_before = Some(Timestamp::from(0));
    assert!(DefaultWorkerService::should_track_for_assignment_recovery(
        &status
    ));
}

#[test]
fn seal_eligibility_excludes_active_work_but_keeps_future_invocations() {
    let mut status = AgentStatusRecord::default();
    for value in [
        AgentStatus::Idle,
        AgentStatus::Suspended,
        AgentStatus::Failed,
        AgentStatus::Exited,
    ] {
        status.status = value;
        assert!(seal_status_is_eligible(&status));
    }
    for value in [
        AgentStatus::Running,
        AgentStatus::Retrying,
        AgentStatus::Interrupted,
    ] {
        status.status = value;
        assert!(!seal_status_is_eligible(&status));
    }
    status.status = AgentStatus::Suspended;
    status.pending_invocations.push(PendingInvocationRef {
        timestamp: Timestamp::now_utc(),
        not_before: Some(Timestamp::from(
            Timestamp::now_utc().to_millis() + 3_600_000,
        )),
        oplog_index: OplogIndex::INITIAL,
        idempotency_key: Some(InvocationId(Uuid::new_v4())),
        manual_update_target_revision: None,
        operation: None,
    });
    assert!(seal_status_is_eligible(&status));
    status.pending_invocations[0].not_before = Some(Timestamp::from(0));
    assert!(!seal_status_is_eligible(&status));
    status.pending_invocations.clear();
    status.pending_updates.push_back(PendingUpdateRef {
        timestamp: Timestamp::now_utc(),
        oplog_index: OplogIndex::INITIAL,
        admission_index: OplogIndex::INITIAL,
        target_revision: ComponentRevision::INITIAL,
        kind: PendingUpdateKind::Automatic,
    });
    assert!(!seal_status_is_eligible(&status));
}

#[test]
fn tracks_workers_with_pending_updates_for_assignment_recovery() {
    let status = AgentStatusRecord {
        status: AgentStatus::Idle,
        pending_updates: VecDeque::from([PendingUpdateRef {
            timestamp: Timestamp::now_utc(),
            oplog_index: OplogIndex::INITIAL,
            admission_index: OplogIndex::INITIAL,
            target_revision: golem_common::model::component::ComponentRevision::INITIAL,
            kind: PendingUpdateKind::Automatic,
        }]),
        ..AgentStatusRecord::default()
    };

    assert!(DefaultWorkerService::should_track_for_assignment_recovery(
        &status
    ));
}

#[test]
fn tracks_idle_worker_with_pending_caller_side_stream_cancellation() {
    use golem_common::model::durable_stream::{
        LocalStreamId, SessionStreamRole, StreamCancellationRequest,
        StreamConsumerCancelIntentRecord, StreamEndpointSide, StreamError, StreamInvocationId,
        StreamRecordReference, StreamTerminal, StreamTerminalAuthor,
    };

    let mut status = AgentStatusRecord::default();
    let intent = StreamConsumerCancelIntentRecord {
        format_version: 1,
        session_key: golem_common::model::durable_stream::StreamRegistrationInvocation::Remote(
            StreamInvocationId {
                callee_environment_id: EnvironmentId::new(),
                callee: AgentId::from_parts(7, 7),
                callee_fingerprint: AgentFingerprint(uuid::Uuid::new_v4()),
                idempotency_key: test_invocation_id("caller-side".into()),
            },
        ),
        consumer_invocation: test_invocation_id("consumer".into()),
        source: StreamRecordReference::Local(LocalStreamId(OplogIndex::from_u64(2))),
        epoch: 1,
        cancellation: StreamCancellationRequest {
            direction: SessionStreamRole::Output,
            side: StreamEndpointSide::Consumer,
            authored_by: StreamTerminalAuthor::Host,
            terminal: StreamTerminal::Failed(StreamError::Interrupted("stream cancelled".into())),
        },
    };
    status
        .pending_durable_stream_cancellations
        .insert((intent.source.clone(), intent.epoch), vec![intent]);

    assert!(status.durable_stream_sessions.iter().next().is_none());
    assert!(DefaultWorkerService::should_track_for_assignment_recovery(
        &status
    ));
    status.pending_durable_stream_cancellations.clear();
    assert!(!DefaultWorkerService::should_track_for_assignment_recovery(
        &status
    ));
}

#[test]
fn does_not_track_idle_workers_without_pending_work() {
    let status = AgentStatusRecord {
        status: AgentStatus::Idle,
        ..AgentStatusRecord::default()
    };

    assert!(!DefaultWorkerService::should_track_for_assignment_recovery(
        &status
    ));
}

/// Minimal oplog service for recovery and identity tests.
#[derive(Debug, Default)]
struct FakeOplogService {
    existing: Vec<OwnedAgentId>,
    /// Agents whose oplog does not read.
    unreadable: Vec<OwnedAgentId>,
    /// Agents whose oplog reads once, and then does not read.
    unreadable_after_first_read: Vec<OwnedAgentId>,
    /// Agents whose `Create` entry reads, and whose later entries are corrupt.
    corrupt_after_create: Vec<OwnedAgentId>,
    reads: AtomicUsize,
    initial_entries: HashMap<(OwnedAgentId, AgentMode), OplogEntry>,
    fail_delete_once: AtomicBool,
    hide_identity_after_delete_attempt: bool,
    delete_attempts: AtomicUsize,
    /// The storage batches that `scan_for_component` answers with, in order.
    scan_batches: std::sync::Mutex<VecDeque<ScanPage>>,
    /// The key counts that `scan_for_component` was asked for, in order.
    scan_requests: std::sync::Mutex<Vec<u64>>,
    /// How long each storage batch takes, on the Tokio clock.
    scan_batch_delay: std::time::Duration,
}

#[async_trait]
impl OplogService for FakeOplogService {
    async fn pin_reusable(
        &self,
        _lifecycle: &OplogLifecycleGuard,
        _agent_id: &AgentId,
        _epoch: ShardEpoch,
    ) -> Option<crate::services::oplog::PinnedReusableOplog> {
        None
    }

    async fn try_exists(
        &self,
        id: &OwnedAgentId,
        mode: AgentMode,
        _observation: Option<&AgentObservationSink>,
    ) -> Result<bool, String> {
        self.exists(id, mode)
            .await
            .map_err(|error| error.to_string())
    }

    async fn staged_exists(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _stage_id: uuid::Uuid,
    ) -> Result<bool, String> {
        unimplemented!()
    }

    async fn lock_lifecycle(&self, _: &AgentId) -> OplogLifecycleGuard {
        unreachable!()
    }

    fn set_stream_session_index(&self, _index: Arc<StreamSessionIndexService>) {}

    fn stream_session_index(&self) -> Option<Arc<StreamSessionIndexService>> {
        None
    }

    async fn create_fresh(
        &self,
        _lifecycle: &mut OplogLifecycleGuard,
        _context: &mut OpenContext,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _initial_entry: OplogEntry,
        _initial_worker_metadata: AgentMetadata,
        _last_known_status: read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord>,
        _execution_status: read_only_lock::std::ReadOnlyLock<ExecutionStatus>,
        _shard_epoch: Option<ShardEpoch>,
    ) -> Result<Arc<dyn Oplog + 'static>, WorkerExecutorError> {
        unreachable!()
    }

    async fn create(
        &self,
        _lifecycle: &mut OplogLifecycleGuard,
        _context: &mut OpenContext,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _initial_entry: OplogEntry,
        _initial_worker_metadata: AgentMetadata,
        _last_known_status: read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord>,
        _execution_status: read_only_lock::std::ReadOnlyLock<ExecutionStatus>,
        _shard_epoch: Option<ShardEpoch>,
    ) -> Result<Arc<dyn Oplog + 'static>, WorkerExecutorError> {
        unreachable!()
    }

    async fn open(
        &self,
        _lifecycle: &mut OplogLifecycleGuard,
        _context: &mut OpenContext,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _last_oplog_index: Option<OplogIndex>,
        _initial_worker_metadata: AgentMetadata,
        _last_known_status: read_only_lock::arc_swap::ReadOnlyView<AgentStatusRecord>,
        _execution_status: read_only_lock::std::ReadOnlyLock<ExecutionStatus>,
        _shard_epoch: Option<ShardEpoch>,
    ) -> Result<Arc<dyn Oplog + 'static>, WorkerExecutorError> {
        unreachable!()
    }

    async fn get_last_index(
        &self,
        owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _observation: Option<&AgentObservationSink>,
    ) -> Result<OplogIndex, UnreadableOplog> {
        assert!(self.corrupt_after_create.contains(owned_agent_id));
        Ok(OplogIndex::from_u64(2))
    }

    async fn assert_owning_epoch(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _expected_epoch: golem_common::model::ShardEpoch,
    ) -> Result<(), crate::services::oplog::OplogError> {
        Ok(())
    }

    async fn retention(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _context: Option<crate::services::oplog::OplogReadContext<'_>>,
    ) -> Result<OplogRetention, UnreadableOplog> {
        Ok(OplogRetention::FULL)
    }

    async fn delete(
        &self,
        _lifecycle: &mut OplogLifecycleGuard,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _fingerprint: AgentFingerprint,
        _expected_epoch: Option<golem_common::model::ShardEpoch>,
    ) -> Result<(), crate::services::oplog::OplogError> {
        self.delete_attempts.fetch_add(1, Ordering::Relaxed);
        if self.fail_delete_once.swap(false, Ordering::Relaxed) {
            Err(crate::services::oplog::OplogError::Maintenance(
                "injected oplog delete failure".to_string(),
            ))
        } else {
            Ok(())
        }
    }

    async fn read_exact(
        &self,
        owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _idx: OplogIndex,
        _n: u64,
        _observation: Option<crate::services::oplog::OplogReadObservation<'_>>,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        if self.corrupt_after_create.contains(owned_agent_id) {
            return Err(UnreadableOplog {
                agent_id: owned_agent_id.agent_id(),
                error: crate::services::oplog::OplogReadError::corruption(
                    crate::services::oplog::OplogReadSource::Archive(1),
                    "failed to decode the payload at 2",
                ),
            });
        }
        Ok(BTreeMap::new())
    }

    async fn read_source(
        &self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        _idx: OplogIndex,
        _n: u64,
        _observation: Option<crate::services::oplog::OplogReadObservation<'_>>,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        if self.unreadable_after_first_read.contains(owned_agent_id)
            && self.reads.fetch_add(1, Ordering::Relaxed) > 0
        {
            return Err(UnreadableOplog {
                agent_id: owned_agent_id.agent_id(),
                error: crate::services::oplog::OplogReadError::corruption(
                    crate::services::oplog::OplogReadSource::Archive(1),
                    "failed to decode compressed oplog chunk ending at 2",
                ),
            });
        }
        if self.unreadable.contains(owned_agent_id) {
            return Err(UnreadableOplog {
                agent_id: owned_agent_id.agent_id(),
                error: crate::services::oplog::OplogReadError::corruption(
                    crate::services::oplog::OplogReadSource::Archive(1),
                    "failed to decode compressed oplog chunk ending at 2",
                ),
            });
        }
        if self.hide_identity_after_delete_attempt
            && self.delete_attempts.load(Ordering::Relaxed) > 0
        {
            return Ok(BTreeMap::new());
        }
        Ok(self
            .initial_entries
            .get(&(owned_agent_id.clone(), agent_mode))
            .cloned()
            .map(|entry| BTreeMap::from([(OplogIndex::INITIAL, entry)]))
            .unwrap_or_default())
    }

    async fn exists(
        &self,
        owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
    ) -> Result<bool, UnreadableOplog> {
        Ok(self.existing.contains(owned_agent_id))
    }

    async fn scan_for_type(
        &self,
        _environment_id: &EnvironmentId,
        _type_id: golem_common::model::type_id::TypeId,
        _modes: Option<AgentMode>,
        _cursor: ScanCursor,
        count: u64,
    ) -> Result<ScanPage, WorkerExecutorError> {
        self.scan_requests.lock().unwrap().push(count);
        tokio::time::sleep(self.scan_batch_delay).await;
        Ok(self
            .scan_batches
            .lock()
            .unwrap()
            .pop_front()
            .expect("the scan asked for more batches than the storage has"))
    }

    async fn upload_raw_payload(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _data: Vec<u8>,
    ) -> Result<RawOplogPayload, String> {
        unreachable!()
    }

    async fn download_raw_payload(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _payload_id: PayloadId,
        _md5_hash: Vec<u8>,
    ) -> Result<Vec<u8>, String> {
        unreachable!()
    }
}

#[derive(Debug)]
struct UnusedComponentService;

#[async_trait]
#[golem_async_trait::region_simple]
impl ComponentService for UnusedComponentService {
    async fn get(
        &self,
        _engine: &wasmtime::Engine,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError> {
        unreachable!()
    }

    async fn get_metadata(
        &self,
        _component_id: ComponentId,
        _forced_revision: Option<ComponentRevision>,
    ) -> Result<Component, WorkerExecutorError> {
        unreachable!()
    }

    async fn resolve_component(
        &self,
        _component_reference: String,
        _resolving_environment: EnvironmentId,
        _resolving_application: ApplicationId,
        _resolving_account: AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        unreachable!()
    }

    async fn all_cached_metadata(&self) -> Vec<Component> {
        unreachable!()
    }

    async fn invalidate_all_metadata_for_environment(&self, _environment_id: EnvironmentId) {
        unreachable!()
    }
}

/// The error an unreachable cluster answers every operation with.
fn unreachable() -> KeyValueStorageError {
    KeyValueStorageError::NotAttempted("pool acquire timed out".to_string())
}

/// Key-value storage whose every operation fails, standing in for an unreachable cluster.
fn unreachable_storage() -> Arc<FaultInjectingKeyValueStorage> {
    let faults = KeyValueStorageFaults::default();
    faults.fail_all(usize::MAX, unreachable());
    Arc::new(FaultInjectingKeyValueStorage::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        faults,
    ))
}

/// The snapshot deletes that a scan requests through `on_stale`.
#[derive(Default)]
struct StaleRequests(std::sync::Mutex<Vec<(OwnedAgentId, AgentFingerprint)>>);

impl StaleRequests {
    fn on_stale(&self) -> impl Fn(&OwnedAgentId, AgentFingerprint) + Send + Sync + '_ {
        |agent, fingerprint| {
            self.0.lock().unwrap().push((agent.clone(), fingerprint));
        }
    }

    fn take(&self) -> Vec<(OwnedAgentId, AgentFingerprint)> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

async fn running_members(storage: &InMemoryKeyValueStorage, shard_key: &str) -> Vec<RunningWorker> {
    storage
        .with_entity("worker", "enum", "agent_id")
        .members_of_set(KeyValueStorageNamespace::RunningWorkers, shard_key)
        .await
        .unwrap()
}

#[test]
fn a_member_is_stale_when_its_agent_has_no_oplog_or_another_incarnation() {
    let agent = test_owned_agent_id("classified");
    let (own, other) = (
        AgentFingerprint(Uuid::from_u128(1)),
        AgentFingerprint(Uuid::from_u128(2)),
    );
    let identity = |fingerprint| ResolvedAgentIdentity {
        agent_mode: AgentMode::Durable,
        fingerprint,
        create_entry: test_create_entry(&agent, AgentMode::Durable, fingerprint),
    };

    assert_eq!(
        [
            stale_reason(None, own),
            stale_reason(Some(&identity(own)), own),
            stale_reason(Some(&identity(other)), own),
        ],
        [
            Some(StaleReason::Absent),
            None,
            Some(StaleReason::FingerprintMismatch),
        ]
    );
}

/// A scan that fails after it removed a stale member has requested the delete of that
/// member's snapshots: no later scan can find the member again.
#[test]
async fn a_recovery_scan_that_fails_after_a_removal_has_requested_the_delete_of_the_removed_member()
{
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let shard_key = DefaultWorkerService::running_in_shard_key(&ShardId::new(0));
    let members = ["first-stale", "second-stale"].map(|name| RunningWorker {
        owned_agent_id: test_owned_agent_id(name),
        fingerprint: AgentFingerprint(Uuid::new_v4()),
    });
    futures::future::try_join_all(members.iter().map(|member| async {
        storage
            .with_entity("worker", "add", "agent_id")
            .add_to_set(KeyValueStorageNamespace::RunningWorkers, &shard_key, member)
            .await
    }))
    .await
    .unwrap();
    let faults = KeyValueStorageFaults::default();
    faults.fail_after("remove_stale", 1, 1, unreachable());
    let service = test_worker_service(
        Arc::new(FaultInjectingKeyValueStorage::new(storage.clone(), faults)),
        Arc::new(FakeOplogService::default()),
    );
    let requested = StaleRequests::default();

    let result = service
        .enum_workers_at_key(&shard_key, &requested.on_stale())
        .await;
    let remaining = running_members(&storage, &shard_key).await;
    let stored = members
        .iter()
        .map(|member| (member.owned_agent_id.clone(), member.fingerprint))
        .collect::<Vec<_>>();
    let removed = members
        .iter()
        .filter(|member| !remaining.contains(member))
        .map(|member| (member.owned_agent_id.clone(), member.fingerprint))
        .collect::<Vec<_>>();
    let requested = requested.take();

    assert!(
        result.is_err(),
        "the second removal fails the scan: {result:?}"
    );
    assert_eq!(removed.len(), 1);
    assert!(
        removed.iter().all(|member| requested.contains(member)),
        "a removed member was not requested: removed {removed:?}, requested {requested:?}"
    );
    assert!(
        requested.iter().all(|member| stored.contains(member)),
        "the scan requested an incarnation that no member names: {requested:?}"
    );
}

/// The restart path removes a stale member only after it requested the delete of its
/// snapshots, so a removal that fails leaves the member, already requested.
#[test]
async fn a_stale_member_whose_removal_fails_has_requested_its_snapshot_delete() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let shard_service = Arc::new(ShardServiceDefault::new());
    shard_service.install_unexpiring(1, &HashMap::new());
    let shard_key = DefaultWorkerService::running_in_shard_key(&ShardId::new(0));
    let member = RunningWorker {
        owned_agent_id: test_owned_agent_id("gone-before-the-restart"),
        fingerprint: AgentFingerprint(Uuid::new_v4()),
    };
    storage
        .with_entity("worker", "add", "agent_id")
        .add_to_set(
            KeyValueStorageNamespace::RunningWorkers,
            &shard_key,
            &member,
        )
        .await
        .unwrap();
    let faults = KeyValueStorageFaults::default();
    faults.fail("remove_stale", 1, unreachable());
    let service = DefaultWorkerService::new(
        Arc::new(FaultInjectingKeyValueStorage::new(storage.clone(), faults)),
        shard_service,
        Arc::new(FakeOplogService::default()),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    let requested = StaleRequests::default();

    let removed = service
        .remove_if_stale(
            &member.owned_agent_id,
            member.fingerprint,
            &requested.on_stale(),
        )
        .await;

    assert!(removed.is_err(), "the removal fails: {removed:?}");
    assert_eq!(
        (
            requested.take(),
            running_members(&storage, &shard_key).await
        ),
        (
            vec![(member.owned_agent_id.clone(), member.fingerprint)],
            vec![member]
        )
    );
}

#[test]
async fn a_member_of_the_stored_incarnation_is_not_stale() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let shard_service = Arc::new(ShardServiceDefault::new());
    shard_service.install_unexpiring(1, &HashMap::new());
    let shard_key = DefaultWorkerService::running_in_shard_key(&ShardId::new(0));
    let agent = test_owned_agent_id("still-here");
    let fingerprint = AgentFingerprint(Uuid::new_v4());
    let member = RunningWorker {
        owned_agent_id: agent.clone(),
        fingerprint,
    };
    storage
        .with_entity("worker", "add", "agent_id")
        .add_to_set(
            KeyValueStorageNamespace::RunningWorkers,
            &shard_key,
            &member,
        )
        .await
        .unwrap();
    let oplog = FakeOplogService {
        initial_entries: HashMap::from([(
            (agent.clone(), AgentMode::Durable),
            test_create_entry(&agent, AgentMode::Durable, fingerprint),
        )]),
        ..FakeOplogService::default()
    };
    let service = DefaultWorkerService::new(
        storage.clone(),
        shard_service,
        Arc::new(oplog),
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    );
    let requested = StaleRequests::default();

    let removed = service
        .remove_if_stale(&agent, fingerprint, &requested.on_stale())
        .await
        .unwrap();

    assert_eq!(
        (
            removed,
            requested.take(),
            running_members(&storage, &shard_key).await
        ),
        (false, Vec::new(), vec![member])
    );
}

fn test_owned_agent_id(name: &str) -> OwnedAgentId {
    OwnedAgentId::new(EnvironmentId::new(), &crate::test_agent_id(name))
}

fn test_create_entry(
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    fingerprint: AgentFingerprint,
) -> OplogEntry {
    OplogEntry::create(Box::new(golem_common::model::oplog::CreateParameters {
        standalone_tool: None,
        agent_id: owned_agent_id.agent_id,
        component_id: golem_common::model::component::ComponentId(uuid::Uuid::nil()),
        agent_type_name: None,
        canonical_key: None,
        owner_kind: golem_common::model::agent::OwnerKind::ComponentAgent,
        agent_mode,
        component_revision: ComponentRevision::INITIAL,
        env: Vec::new(),
        environment_id: owned_agent_id.environment_id,
        created_by: AccountId::new(),
        parent: None,
        component_size: 0,
        initial_total_linear_memory_size: 0,
        initial_active_plugins: HashSet::new(),
        local_agent_config: Vec::new(),
        constructor_parameters: None,
        instance_id: fingerprint.0,
        create_request: golem_common::model::oplog::CreateRequest::new(
            golem_common::model::oplog::CreateRequestKind::GetOrCreate,
            None,
            golem_common::model::caller::Caller::anonymous(),
            &golem_common::model::invocation_context::InvocationContextStack::fresh_rounded(),
        ),
        never_live: false,
    }))
}

fn test_worker_service(
    key_value_storage: Arc<dyn KeyValueStorage + Send + Sync>,
    oplog_service: Arc<dyn OplogService>,
) -> DefaultWorkerService {
    let shard_service = Arc::new(ShardServiceDefault::new());
    shard_service.install_unexpiring(1, &HashMap::from([(ShardId::new(0), ShardEpoch(0))]));
    DefaultWorkerService::new(
        key_value_storage,
        shard_service,
        oplog_service,
        Arc::new(UnusedComponentService),
        Arc::new(GolemConfig::default()),
    )
}

/// A never-live agent whose `Create` reads but whose later entries are corrupt has no rebuilt
/// status. Both listings start from the metadata built from `Create`, so the agent keeps its mark:
/// it is listed as `Sandboxed`, `status = sandboxed` finds it, and `status != sandboxed` does not.
/// Precise listing still marks the folded status underneath as `Failed`.
#[test]
async fn enumeration_keeps_the_mark_of_an_agent_whose_status_cannot_be_rebuilt() {
    use crate::services::worker_enumeration::{
        DefaultWorkerEnumerationService, WorkerEnumerationService,
    };
    use golem_common::base_model::worker_filter::FilterComparator;
    use golem_common::model::AgentFilter;

    let agent = test_owned_agent_id("sandbox-with-corrupt-tail");
    let mut create =
        test_create_entry(&agent, AgentMode::Durable, AgentFingerprint(Uuid::new_v4()));
    let OplogEntry::Create { parameters, .. } = &mut create else {
        unreachable!()
    };
    parameters.never_live = true;
    let oplog: Arc<dyn OplogService> = Arc::new(FakeOplogService {
        initial_entries: HashMap::from([((agent.clone(), AgentMode::Durable), create)]),
        corrupt_after_create: vec![agent.clone()],
        scan_batches: std::sync::Mutex::new(
            vec![
                ScanPage {
                    cursor: ScanCursor::default(),
                    agent_ids: vec![agent.clone()],
                    examined_keys: 1,
                };
                6
            ]
            .into(),
        ),
        ..FakeOplogService::default()
    });
    let shard_service = Arc::new(ShardServiceDefault::new());
    shard_service.install_unexpiring(1, &HashMap::from([(ShardId::new(0), ShardEpoch(0))]));
    let config = Arc::new(GolemConfig::default());
    let worker_service = Arc::new(DefaultWorkerService::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        shard_service,
        oplog.clone(),
        Arc::new(IndexTestComponentService),
        config.clone(),
    ));
    let enumeration = DefaultWorkerEnumerationService::new(
        worker_service,
        oplog,
        Arc::new(IndexTestComponentService),
        config,
    );
    let list = |filter: Option<AgentFilter>, precise: bool| {
        let enumeration = &enumeration;
        let agent = &agent;
        async move {
            enumeration
                .get(
                    &agent.environment_id,
                    agent.agent_id.type_id().unwrap(),
                    filter,
                    ScanCursor::default(),
                    10,
                    precise,
                    None,
                )
                .await
                .unwrap()
                .agents
        }
    };

    for (precise, underlying) in [
        (false, AgentStatusRecord::default().status),
        (true, AgentStatus::Failed),
    ] {
        let listed = list(None, precise).await;
        assert_eq!(listed.len(), 1, "precise: {precise}");
        let status = &listed[0].last_known_status;
        assert!(status.never_live, "precise: {precise}");
        assert_eq!(status.reported_status(), AgentStatus::Sandboxed);
        assert_eq!(status.underlying_status(), Some(underlying));

        let sandboxed = AgentFilter::new_status(FilterComparator::Equal, AgentStatus::Sandboxed);
        assert_eq!(list(Some(sandboxed), precise).await.len(), 1);
        let not_sandboxed =
            AgentFilter::new_status(FilterComparator::NotEqual, AgentStatus::Sandboxed);
        assert!(list(Some(not_sandboxed), precise).await.is_empty());
    }
}

#[test]
async fn recovery_scan_skips_workers_whose_oplog_is_gone_and_names_them_as_stale() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let shard_key = DefaultWorkerService::running_in_shard_key(&ShardId::new(0));
    let deleted = test_owned_agent_id("deleted-by-a-racing-delete");
    let deleted_fingerprint = AgentFingerprint(Uuid::new_v4());
    let deleted_member = RunningWorker {
        owned_agent_id: deleted.clone(),
        fingerprint: deleted_fingerprint,
    };
    storage
        .with_entity("worker", "add", "agent_id")
        .add_to_set(
            KeyValueStorageNamespace::RunningWorkers,
            &shard_key,
            &deleted_member,
        )
        .await
        .unwrap();

    let service = test_worker_service(storage.clone(), Arc::new(FakeOplogService::default()));

    // The index entry outlived the worker; recovery isolates that instead of aborting.
    let requested = StaleRequests::default();
    let workers = service
        .enum_workers_at_key(&shard_key, &requested.on_stale())
        .await
        .unwrap();
    assert!(workers.is_empty());
    assert_eq!(requested.take(), vec![(deleted, deleted_fingerprint)]);
    let remaining: Vec<RunningWorker> = storage
        .with_entity("worker", "enum", "agent_id")
        .members_of_set(KeyValueStorageNamespace::RunningWorkers, &shard_key)
        .await
        .unwrap();
    assert!(remaining.is_empty());
}

#[test]
async fn deletion_identity_classification_does_not_mutate_an_unrelated_hint() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let owned_agent_id = test_owned_agent_id("ephemeral-replacement");
    let current = AgentFingerprint(Uuid::from_u128(2));
    let unrelated_hint = AgentFingerprint(Uuid::from_u128(3));
    let oplog = FakeOplogService {
        initial_entries: HashMap::from([(
            (owned_agent_id.clone(), AgentMode::Ephemeral),
            test_create_entry(&owned_agent_id, AgentMode::Ephemeral, current),
        )]),
        ..FakeOplogService::default()
    };
    let service = test_worker_service(storage, Arc::new(oplog));
    let hint = CachedAgentMode {
        agent_mode: AgentMode::Durable,
        fingerprint: unrelated_hint,
    };
    service
        .write_cached_agent_mode(&owned_agent_id, &hint)
        .await
        .unwrap();

    let identity = service
        .read_agent_identity_for_deletion(&owned_agent_id, AgentMode::Durable)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(identity.agent_mode, AgentMode::Ephemeral);
    assert_eq!(identity.fingerprint, current);
    assert_eq!(
        service
            .read_cached_agent_mode(&owned_agent_id)
            .await
            .unwrap(),
        Some(hint)
    );
}

#[test]
async fn stale_recovery_cleanup_removes_only_the_observed_incarnation() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let shard_key = DefaultWorkerService::running_in_shard_key(&ShardId::new(0));
    let owned_agent_id = test_owned_agent_id("recreated");
    let stale = RunningWorker {
        owned_agent_id: owned_agent_id.clone(),
        fingerprint: AgentFingerprint(Uuid::from_u128(1)),
    };
    let current = RunningWorker {
        owned_agent_id,
        fingerprint: AgentFingerprint(Uuid::from_u128(2)),
    };
    for member in [&stale, &current] {
        storage
            .with_entity("worker", "add", "agent_id")
            .add_to_set(KeyValueStorageNamespace::RunningWorkers, &shard_key, member)
            .await
            .unwrap();
    }
    let service = test_worker_service(storage.clone(), Arc::new(FakeOplogService::default()));

    service
        .remove_running_worker_member(&shard_key, &stale)
        .await
        .unwrap();

    let remaining: Vec<RunningWorker> = storage
        .with_entity("worker", "enum", "agent_id")
        .members_of_set(KeyValueStorageNamespace::RunningWorkers, &shard_key)
        .await
        .unwrap();
    assert_eq!(remaining, vec![current]);
}

/// An agent whose oplog does not read is left as it is, in the index and in storage, and the
/// scan goes on to the other members: no retry of the scan would read that oplog.
#[test]
async fn recovery_scan_leaves_an_agent_whose_oplog_does_not_read_and_goes_on() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let shard_key = DefaultWorkerService::running_in_shard_key(&ShardId::new(0));
    let unreadable = RunningWorker {
        owned_agent_id: test_owned_agent_id("unreadable-archive"),
        fingerprint: AgentFingerprint(Uuid::new_v4()),
    };
    let deleted = RunningWorker {
        owned_agent_id: test_owned_agent_id("deleted-by-a-racing-delete"),
        fingerprint: AgentFingerprint(Uuid::new_v4()),
    };
    for member in [&unreadable, &deleted] {
        storage
            .with_entity("worker", "add", "agent_id")
            .add_to_set(KeyValueStorageNamespace::RunningWorkers, &shard_key, member)
            .await
            .unwrap();
    }
    let service = test_worker_service(
        storage.clone(),
        Arc::new(FakeOplogService {
            unreadable: vec![unreadable.owned_agent_id.clone()],
            ..FakeOplogService::default()
        }),
    );

    let requested = StaleRequests::default();
    let workers = service
        .enum_workers_at_key(&shard_key, &requested.on_stale())
        .await
        .unwrap();
    assert!(workers.is_empty());
    assert_eq!(
        requested.take(),
        vec![(deleted.owned_agent_id, deleted.fingerprint)]
    );
    let remaining: Vec<RunningWorker> = storage
        .with_entity("worker", "enum", "agent_id")
        .members_of_set(KeyValueStorageNamespace::RunningWorkers, &shard_key)
        .await
        .unwrap();
    assert_eq!(remaining, vec![unreadable]);
}

#[test]
async fn recovery_scan_leaves_an_agent_whose_metadata_read_finds_the_oplog_failed() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let shard_key = DefaultWorkerService::running_in_shard_key(&ShardId::new(0));
    let agent = test_owned_agent_id("unreadable-after-identity");
    let fingerprint = AgentFingerprint(Uuid::new_v4());
    let member = RunningWorker {
        owned_agent_id: agent.clone(),
        fingerprint,
    };
    storage
        .with_entity("worker", "add", "agent_id")
        .add_to_set(
            KeyValueStorageNamespace::RunningWorkers,
            &shard_key,
            &member,
        )
        .await
        .unwrap();
    let service = test_worker_service(
        storage.clone(),
        Arc::new(FakeOplogService {
            initial_entries: HashMap::from([(
                (agent.clone(), AgentMode::Durable),
                test_create_entry(&agent, AgentMode::Durable, fingerprint),
            )]),
            unreadable_after_first_read: vec![agent.clone()],
            ..FakeOplogService::default()
        }),
    );

    let requested = StaleRequests::default();
    let workers = service
        .enum_workers_at_key(&shard_key, &requested.on_stale())
        .await
        .unwrap();

    assert!(workers.is_empty());
    assert_eq!(requested.take(), Vec::new());
    assert_eq!(running_members(&storage, &shard_key).await, vec![member]);
}

/// The distinction that matters more than the skip: an entry we could not *read* is not an
/// entry that is gone. Skipping it would leave a running agent suspended for as long as this
/// executor owns the shard, and would do it silently.
#[test]
async fn recovery_scan_fails_rather_than_stranding_a_worker_it_cannot_read() {
    let shard_key = DefaultWorkerService::running_in_shard_key(&ShardId::new(0));
    let stranded = test_owned_agent_id("running-but-unreadable");
    let stranded_member = RunningWorker {
        owned_agent_id: stranded,
        fingerprint: AgentFingerprint(Uuid::new_v4()),
    };
    // The index itself still answers; every read of the worker behind it does not.
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    storage
        .with_entity("worker", "add", "agent_id")
        .add_to_set(
            KeyValueStorageNamespace::RunningWorkers,
            &shard_key,
            &stranded_member,
        )
        .await
        .unwrap();
    let faults = KeyValueStorageFaults::default();
    faults.fail_all_except(&["enum"], unreachable());

    let service = test_worker_service(
        Arc::new(FaultInjectingKeyValueStorage::new(storage, faults)),
        Arc::new(FakeOplogService::default()),
    );

    let requested = StaleRequests::default();
    let result = service
        .enum_workers_at_key(&shard_key, &requested.on_stale())
        .await;

    assert!(
        result.is_err(),
        "an unreadable worker must fail the scan, not be skipped: {result:?}"
    );
    assert_eq!(requested.take(), Vec::new());
}

#[test]
async fn delete_reports_an_unreachable_storage() {
    let service = test_worker_service(unreachable_storage(), Arc::new(FakeOplogService::default()));
    let owned_agent_id = test_owned_agent_id("doomed");

    assert!(
        service
            .remove_cached_status(&owned_agent_id, AgentFingerprint(Uuid::new_v4()))
            .await
            .is_err(),
        "expected the cached status delete failure to surface"
    );
    let requested = std::sync::atomic::AtomicBool::new(false);
    assert!(
        service
            .remove(
                &mut crate::services::oplog::OpenOplogs::new("delete-test")
                    .lock_lifecycle(&owned_agent_id.agent_id)
                    .await,
                &owned_agent_id,
                AgentMode::Durable,
                AgentFingerprint(Uuid::new_v4()),
                None,
                &|_| requested.store(true, std::sync::atomic::Ordering::SeqCst),
            )
            .await
            .is_err(),
        "expected the delete failure to surface"
    );
    // A delete that fails before the oplog delete requests no delete of snapshots.
    assert!(!requested.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
async fn oplog_delete_failure_is_returned_and_explicit_remove_retry_completes() {
    let owned_agent_id = test_owned_agent_id("retry-oplog-delete");
    let fingerprint = AgentFingerprint(Uuid::new_v4());
    let oplog_service = Arc::new(FakeOplogService {
        initial_entries: HashMap::from([(
            (owned_agent_id.clone(), AgentMode::Durable),
            test_create_entry(&owned_agent_id, AgentMode::Durable, fingerprint),
        )]),
        fail_delete_once: AtomicBool::new(true),
        hide_identity_after_delete_attempt: true,
        ..FakeOplogService::default()
    });
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let service = test_worker_service(storage.clone(), oplog_service.clone());
    let promises = crate::services::promise::promise_namespace_of(&owned_agent_id, fingerprint);
    storage
        .with_entity("test", "seed_promise", "entry")
        .set_raw(promises.clone(), "promise", b"value")
        .await
        .unwrap();
    let promise_keys = || async {
        storage
            .with("test", "read_promises")
            .keys(promises.clone())
            .await
            .unwrap()
    };
    let lifecycle_locks = crate::services::oplog::OpenOplogs::new("delete-test");
    let mut lifecycle = lifecycle_locks
        .lock_lifecycle(&owned_agent_id.agent_id)
        .await;

    let error = service
        .remove(
            &mut lifecycle,
            &owned_agent_id,
            AgentMode::Durable,
            fingerprint,
            None,
            &|_| {},
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("injected oplog delete failure"));
    // The agent keeps its oplog, so it keeps its promises too: nothing could rebuild them.
    assert_eq!(promise_keys().await, vec!["promise".to_string()]);

    service
        .remove(
            &mut lifecycle,
            &owned_agent_id,
            AgentMode::Durable,
            fingerprint,
            None,
            &|_| {},
        )
        .await
        .unwrap();
    assert_eq!(oplog_service.delete_attempts.load(Ordering::Relaxed), 2);
    assert!(promise_keys().await.is_empty());
}

#[test]
async fn recovery_scan_reports_an_unreadable_index() {
    let service = test_worker_service(unreachable_storage(), Arc::new(FakeOplogService::default()));

    let result = service
        .enum_workers_at_key(
            &DefaultWorkerService::running_in_shard_key(&ShardId::new(0)),
            &|_, _| {},
        )
        .await;

    assert!(
        result.is_err(),
        "expected the index read failure to surface"
    );
}

fn test_invocation_id(value: String) -> InvocationId {
    InvocationId(Uuid::new_v5(&Uuid::NAMESPACE_OID, value.as_bytes()))
}

/// Lists the agents of a component over scripted storage batches with `budget` and an agent scan
/// batch size of `batch_size`. Returns the cursor of the listing and the key counts it asked the
/// storage for.
async fn list_agents_over_batches(
    budget: ScanBudget,
    batch_size: u64,
    batches: Vec<ScanPage>,
) -> (Option<ScanCursor>, Vec<u64>) {
    let (cursor, requests, _) = list_page_over_batches(
        budget,
        10,
        batch_size,
        batches,
        None,
        std::time::Duration::ZERO,
    )
    .await;
    (cursor, requests)
}

/// Lists the agents of a component as [`list_agents_over_batches`] does, with `agent_page_calls`
/// page calls configured, as a call of a listing page when `page_scan` is set, and with each
/// storage batch taking `batch_delay`. Also returns the grant of the call.
async fn list_page_over_batches(
    budget: ScanBudget,
    agent_page_calls: u64,
    batch_size: u64,
    batches: Vec<ScanPage>,
    page_scan: Option<golem_common::model::PageScanRequest>,
    batch_delay: std::time::Duration,
) -> (
    Option<ScanCursor>,
    Vec<u64>,
    Option<golem_common::model::PageScanGrant>,
) {
    use crate::services::worker_enumeration::{
        DefaultWorkerEnumerationService, WorkerEnumerationService,
    };

    let oplog_service = Arc::new(FakeOplogService {
        scan_batches: std::sync::Mutex::new(batches.into()),
        scan_batch_delay: batch_delay,
        ..Default::default()
    });
    let mut config = GolemConfig::default();
    config.limits.scan_budget = budget;
    config.limits.agent_scan_batch_size = std::num::NonZeroU64::new(batch_size).unwrap();
    config.limits.agent_page_calls = std::num::NonZeroU64::new(agent_page_calls).unwrap();
    let enumeration = DefaultWorkerEnumerationService::new(
        Arc::new(test_worker_service(
            Arc::new(InMemoryKeyValueStorage::new()),
            oplog_service.clone(),
        )),
        oplog_service.clone(),
        Arc::new(UnusedComponentService),
        Arc::new(config),
    );
    let listing = enumeration
        .get(
            &EnvironmentId::new(),
            golem_common::model::type_id::TypeId::try_from(7u32).unwrap(),
            None,
            ScanCursor::default(),
            i64::MAX as u64,
            false,
            page_scan,
        )
        .await
        .unwrap();
    assert!(listing.agents.is_empty());
    let requests = oplog_service.scan_requests.lock().unwrap().clone();
    (listing.cursor, requests, listing.page_scan)
}

/// The batches list no agent: the multi-layer oplog service drops the keys of agents that a lower
/// layer also has, as it does for an archived agent with a primary tail, and still counts them as
/// examined. The listing charges the examined keys, not the listed agents.
#[test]
async fn agent_listing_charges_examined_keys_and_stops_after_the_batch_that_spends_the_budget() {
    let budget = keys_budget(3, std::time::Duration::from_secs(600));

    // Two examined keys leave one key of the budget, so the listing asks for one more key and
    // stops after it. A listing that charged the listed agents would ask for three keys again.
    let (cursor, requests) = list_agents_over_batches(
        budget,
        100,
        vec![batch("1", 2), batch("2", 1), batch("3", 1)],
    )
    .await;
    assert_eq!(requests, vec![3, 1]);
    assert_eq!(cursor, Some(ScanCursor::new("2".to_string())));

    // The storage answers the request for three keys with five, as Redis `SCAN COUNT` can. The
    // listing keeps the whole batch and stops after it, and leaves the next batch to the next call.
    let (cursor, requests) =
        list_agents_over_batches(budget, 100, vec![batch("1", 5), batch("2", 1)]).await;
    assert_eq!(requests, vec![3]);
    assert_eq!(cursor, Some(ScanCursor::new("1".to_string())));
}

/// A listing asks the storage for at most the configured agent scan batch size at a time, and for
/// the rest of the key budget once less than that remains. It also stops after the first batch when
/// its time budget is spent, although its key budget is not.
#[test]
async fn agent_listing_asks_for_batches_of_at_most_the_batch_size_and_stops_at_its_time_budget() {
    let (cursor, requests) = list_agents_over_batches(
        keys_budget(100, std::time::Duration::from_secs(600)),
        40,
        vec![
            batch("1", 40),
            batch("2", 40),
            batch("3", 20),
            batch("4", 1),
        ],
    )
    .await;
    assert_eq!(requests, vec![40, 40, 20]);
    assert_eq!(cursor, Some(ScanCursor::new("3".to_string())));

    let (cursor, requests) = list_agents_over_batches(
        keys_budget(250, std::time::Duration::ZERO),
        40,
        vec![batch("1", 1), batch("2", 1), batch("3", 1)],
    )
    .await;
    assert_eq!(requests, vec![40]);
    assert_eq!(cursor, Some(ScanCursor::new("1".to_string())));
}

#[test]
fn a_page_call_is_granted_a_fixed_share_of_the_scan_budget_and_at_most_the_configured_time() {
    use crate::services::worker_enumeration::page_scan_grant;
    use golem_common::model::{PageScanGrant, PageScanRequest};

    let limits = |entries: u64, calls: u64| {
        let mut config = GolemConfig::default();
        config.limits.scan_budget = keys_budget(entries, std::time::Duration::from_secs(5));
        config.limits.agent_page_calls = std::num::NonZeroU64::new(calls).unwrap();
        config.limits
    };
    let grant = |entries, calls, request| page_scan_grant(&limits(entries, calls), request).1;
    let request = |keys, millis| PageScanRequest { keys, millis };

    assert_eq!(
        grant(100_000, 10, PageScanRequest::FIRST),
        PageScanGrant {
            calls: 10,
            keys: 10_000,
            millis: 5_000
        }
    );
    // The share is rounded up, so a small budget never gives a share of 0.
    assert_eq!(grant(7, 2, PageScanRequest::FIRST).keys, 4);
    assert_eq!(grant(1, 10, PageScanRequest::FIRST).keys, 1);
    // The request is clamped to the share and the time, never raised.
    assert_eq!(
        grant(100_000, 1, request(4_000, 50)),
        PageScanGrant {
            calls: 1,
            keys: 4_000,
            millis: 50
        }
    );
    let (budget, _) = page_scan_grant(&limits(100_000, 10), request(4_000, 50));
    assert_eq!(budget.entries.get(), 4_000);
    assert_eq!(budget.time, std::time::Duration::from_millis(50));
}

/// A storage batch that lists no agent, examined 40 keys, and has more keys after it.
fn full_batches(count: usize) -> Vec<ScanPage> {
    (1..=count).map(|n| batch(&n.to_string(), 40)).collect()
}

fn paused_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
}

/// A page call stops at its share of the key budget, which is below the configured budget, and
/// at the time that it asked for. Each storage batch takes 1 ms on the paused Tokio clock.
#[test]
fn a_page_call_stops_at_its_key_share_and_at_its_requested_time() {
    use golem_common::model::{PageScanGrant, PageScanRequest};

    paused_runtime().block_on(async {
        let budget = keys_budget(1_000, std::time::Duration::from_secs(1));
        let millis = std::time::Duration::from_millis(1);

        // The configured budget allows 1,000 keys; a share of a tenth of it allows 100.
        let (cursor, requests, grant) = list_page_over_batches(
            budget,
            10,
            40,
            full_batches(30),
            Some(PageScanRequest::FIRST),
            millis,
        )
        .await;
        assert_eq!(requests, vec![40, 40, 20]);
        assert_eq!(cursor, Some(ScanCursor::new("3".to_string())));
        assert_eq!(
            grant,
            Some(PageScanGrant {
                calls: 10,
                keys: 100,
                millis: 1_000
            })
        );

        // With 2 ms, the call stops after two batches, before its key share.
        let (cursor, requests, _) = list_page_over_batches(
            budget,
            10,
            40,
            full_batches(30),
            Some(PageScanRequest {
                keys: u64::MAX,
                millis: 2,
            }),
            millis,
        )
        .await;
        assert_eq!(requests, vec![40, 40]);
        assert_eq!(cursor, Some(ScanCursor::new("2".to_string())));

        // A call that is not a page call keeps the whole configured budget and gets no grant.
        let (_, requests, grant) =
            list_page_over_batches(budget, 10, 40, full_batches(30), None, millis).await;
        assert_eq!(requests.iter().sum::<u64>(), 1_000);
        assert_eq!(grant, None);
    });
}

/// The grant of a page call depends only on the request and the configuration, not on the keys
/// that the scan examined, and a storage batch larger than the share (Redis `SCAN COUNT` is a
/// hint) is kept whole.
#[test]
async fn a_page_call_grant_does_not_depend_on_what_the_scan_examined() {
    use golem_common::model::PageScanRequest;

    let budget = keys_budget(30, std::time::Duration::from_secs(600));
    let request = Some(PageScanRequest {
        keys: 1_000,
        millis: 60_000,
    });

    let (few_cursor, _, few) = list_page_over_batches(
        budget,
        10,
        100,
        vec![ScanPage {
            cursor: ScanCursor::default(),
            agent_ids: vec![],
            examined_keys: 1,
        }],
        request,
        std::time::Duration::ZERO,
    )
    .await;
    assert_eq!(few_cursor, None);

    // The storage answers the request for 3 keys with 5. The call keeps the batch, stops after
    // it, and leaves the next batch to the next call.
    let (many_cursor, requests, many) = list_page_over_batches(
        budget,
        10,
        100,
        vec![batch("1", 5), batch("2", 1)],
        request,
        std::time::Duration::ZERO,
    )
    .await;
    assert_eq!(requests, vec![3]);
    assert_eq!(many_cursor, Some(ScanCursor::new("1".to_string())));

    assert_eq!(few, many);
    assert_eq!(few.map(|grant| grant.keys), Some(3));
}

fn keys_budget(entries: u64, time: std::time::Duration) -> ScanBudget {
    ScanBudget {
        entries: std::num::NonZeroU64::new(entries).unwrap(),
        time,
    }
}

/// A storage batch that lists no agent, examined `examined_keys` keys and ends at `cursor`.
fn batch(cursor: &str, examined_keys: u64) -> ScanPage {
    ScanPage {
        cursor: ScanCursor::new(cursor.to_string()),
        agent_ids: vec![],
        examined_keys,
    }
}

#[test]
async fn invocation_result_index_catches_up_from_the_stored_retained_start() {
    use crate::services::oplog::retention::test_oplog::{RetainedOplog, dated_entry};
    use golem_common::model::ShardEpoch;

    let indexed = Arc::new(crate::storage::indexed::memory::InMemoryIndexedStorage::new());
    let oplog =
        RetainedOplog::with_storage(indexed.clone(), Arc::new(InMemoryKeyValueStorage::new()))
            .await;
    let _handle = oplog.create(oplog.create_entry(), ShardEpoch(1)).await;
    let key = idempotency_key("retained");
    let mut entries = BTreeMap::new();
    invocation_pair(&mut entries, 4, &key);
    oplog
        .add(
            [dated_entry(2), dated_entry(3)]
                .into_iter()
                .chain(entries.into_values()),
        )
        .await;
    oplog.advance(4).await;

    let service = DefaultWorkerService::new(
        oplog.key_value_storage(),
        Arc::new(ShardServiceDefault::new()),
        oplog.service.clone(),
        Arc::new(IndexTestComponentService),
        Arc::new({
            let mut config = GolemConfig::default();
            config.invocation_results.physical_index_catch_up_chunk_size = 1;
            config
        }),
    );
    let status = invocation_status(5, 0, &[], 0, DeletedRegions::new());
    let fingerprint = invocation_index_fingerprint();
    let below_retained_start = invocation_status(3, 0, &[], 0, DeletedRegions::new());
    service
        .catch_up_invocation_result_index(
            &oplog.owned_agent_id,
            AgentMode::Durable,
            fingerprint,
            &below_retained_start,
        )
        .await
        .unwrap();
    assert_eq!(
        invocation_index_metadata(&service, &oplog.owned_agent_id)
            .await
            .covered_through,
        OplogIndex::INITIAL,
        "Create is readable, but the expired gap must not fabricate coverage through the horizon"
    );
    let rows = service
        .key_value_storage
        .with_entity("test", "snapshot", "index")
        .get_all_raw(DefaultWorkerService::invocation_result_index_namespace(
            &oplog.owned_agent_id,
            fingerprint,
        ))
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "only coverage of Create may be published");
    service
        .catch_up_invocation_result_index(
            &oplog.owned_agent_id,
            AgentMode::Durable,
            fingerprint,
            &status,
        )
        .await
        .unwrap();
    assert_eq!(
        service
            .lookup_invocation_result_index(&oplog.owned_agent_id, fingerprint, &status, &key)
            .await
            .map(positions_only)
            .unwrap(),
        InvocationResultIndexLookup::Found(result_at(5))
    );
    assert_eq!(
        invocation_index_metadata(&service, &oplog.owned_agent_id)
            .await
            .covered_through,
        OplogIndex::from_u64(5)
    );
    let indexed_reads = indexed.read_count();
    service
        .catch_up_invocation_result_index(
            &oplog.owned_agent_id,
            AgentMode::Durable,
            fingerprint,
            &status,
        )
        .await
        .unwrap();
    assert_eq!(indexed.read_count(), indexed_reads);
}

#[test]
#[test_r::timeout("30s")]
async fn invocation_result_index_read_failures_do_not_publish_results_or_coverage() {
    for behavior in [2, 3] {
        let key = idempotency_key("unreadable");
        let (service, oplog, owned_agent_id) = index_test_service(invocation_entries(&[key]));
        // The expired source reports a boundary, but its retention lookup returns FULL.
        // Retrying that same range would succeed on this fake and fabricate coverage.
        oplog
            .released_read_behavior
            .store(behavior, Ordering::Release);
        let status = invocation_status(3, 0, &[], 0, DeletedRegions::new());
        let error = service
            .catch_up_invocation_result_index(
                &owned_agent_id,
                AgentMode::Durable,
                invocation_index_fingerprint(),
                &status,
            )
            .await
            .expect_err("an unreadable range must not become indexed coverage");
        if behavior == 3 {
            assert!(
                error.to_string().to_lowercase().contains("expired"),
                "{error}"
            );
        }
        assert_eq!(oplog.read_starts(), vec![OplogIndex::INITIAL]);
        assert_eq!(
            invocation_index_metadata(&service, &owned_agent_id)
                .await
                .covered_through,
            OplogIndex::NONE
        );
        let rows = service
            .key_value_storage
            .with_entity("test", "snapshot", "index")
            .get_all_raw(DefaultWorkerService::invocation_result_index_namespace(
                &owned_agent_id,
                invocation_index_fingerprint(),
            ))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "only initialized metadata may remain");
    }
}

#[test]
async fn invocation_result_index_keeps_a_result_when_a_later_chunk_withdraws_its_duplicate() {
    let key = idempotency_key("duplicate");
    let mut entries = invocation_entries(&[key]);
    entries.insert(
        OplogIndex::from_u64(4),
        OplogEntry::pending_agent_invocation(
            None,
            key,
            Box::new(InvocationRequestOperation::ManualUpdate {
                target_revision: ComponentRevision::INITIAL,
            }),
            OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::ManualUpdate {
                requester: golem_common::model::caller::Caller::anonymous(),
            })),
            TraceId::generate(),
            Vec::new(),
            Vec::new(),
        ),
    );
    entries.insert(
        OplogIndex::from_u64(5),
        OplogEntry::cancel_pending_invocation(key),
    );
    // Chunks of two entries: the result is indexed before the chunk that withdraws the duplicate.
    let (service, _oplog, owned_agent_id) = index_test_service(entries);
    let status = invocation_status(5, 0, &[], 0, DeletedRegions::new());

    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &status,
        )
        .await
        .unwrap();

    assert_eq!(
        service
            .lookup_invocation_result_index(
                &owned_agent_id,
                invocation_index_fingerprint(),
                &status,
                &key,
            )
            .await
            .map(positions_only)
            .unwrap(),
        InvocationResultIndexLookup::Found(result_at(3))
    );
}

#[test]
async fn invocation_result_index_keeps_the_operation_of_a_request_with_an_external_payload() {
    let key = idempotency_key("external");
    let mut entries = invocation_entries(&[key]);
    let Some(OplogEntry::AgentInvocationStarted {
        operation, payload, ..
    }) = entries.get_mut(&OplogIndex::from_u64(2))
    else {
        unreachable!("invocation_entries starts the invocation at index 2")
    };
    **operation = InvocationRequestOperation::AgentMethod {
        method_name: "removed-method".to_string(),
    };
    *payload = OplogPayload::External {
        payload_id: PayloadId::new(),
        md5_hash: vec![0; 16],
        cached: None,
    };
    let (service, _oplog, owned_agent_id) = index_test_service(entries);
    let status = invocation_status(3, 0, &[], 0, DeletedRegions::new());

    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &status,
        )
        .await
        .unwrap();

    let InvocationResultIndexLookup::Found(position) = service
        .lookup_invocation_result_index(
            &owned_agent_id,
            invocation_index_fingerprint(),
            &status,
            &key,
        )
        .await
        .unwrap()
    else {
        panic!("the caught-up index holds the result");
    };
    assert_eq!(
        position.operation,
        Some(golem_common::model::InvocationOperation::Method(
            "removed-method".to_string()
        ))
    );
}

#[test]
async fn a_user_cancellation_of_a_bloom_positive_key_is_not_a_definitive_index_miss() {
    let first = idempotency_key("bf-first");
    let second = idempotency_key("bf-second");
    let third = idempotency_key("bf-third");
    let cancelled = idempotency_key("bf-cancelled");
    let mut entries = invocation_entries(&[first, second, third]);
    entries.insert(
        OplogIndex::from_u64(8),
        OplogEntry::pending_agent_invocation(
            None,
            cancelled,
            Box::new(InvocationRequestOperation::ManualUpdate {
                target_revision: ComponentRevision::INITIAL,
            }),
            OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::ManualUpdate {
                requester: golem_common::model::caller::Caller::anonymous(),
            })),
            TraceId::generate(),
            Vec::new(),
            Vec::new(),
        ),
    );
    entries.insert(
        OplogIndex::from_u64(9),
        OplogEntry::cancel_pending_invocation(cancelled),
    );
    let (service, _oplog, owned_agent_id) = index_test_service(entries.clone());

    // One Bloom bit: every key is a positive. One recent entry: only the last result is exact.
    let mut invocation_results = InvocationResultMembership::new(1, 1, 1);
    invocation_results.insert(first, result_at(3));
    invocation_results.insert(second, result_at(5));
    invocation_results.insert(third, result_at(7));
    assert!(!invocation_results.is_exact_complete());
    let before_cancel = AgentStatusRecord {
        oplog_idx: OplogIndex::from_u64(8),
        invocation_results,
        pending_invocations: vec![PendingInvocationRef {
            timestamp: Timestamp::now_utc(),
            not_before: None,
            oplog_index: OplogIndex::from_u64(8),
            idempotency_key: Some(cancelled),
            manual_update_target_revision: None,
            operation: None,
        }],
        ..AgentStatusRecord::default()
    };
    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &before_cancel,
        )
        .await
        .unwrap();

    // The user cancellation is folded into the status as the executor does it.
    let after_cancel = crate::worker::status::update_status_with_new_entries(
        AgentMode::Durable,
        before_cancel,
        BTreeMap::from([(
            OplogIndex::from_u64(9),
            entries[&OplogIndex::from_u64(9)].clone(),
        )]),
        &golem_common::model::RetryConfig::default(),
    )
    .unwrap()
    .unwrap();
    assert!(after_cancel.pending_invocations.is_empty());
    assert!(after_cancel.invocation_results.might_contain(&cancelled));

    let lookup = service
        .lookup_invocation_result_index(
            &owned_agent_id,
            invocation_index_fingerprint(),
            &after_cancel,
            &cancelled,
        )
        .await
        .unwrap();
    assert_ne!(
        lookup,
        InvocationResultIndexLookup::DefinitiveMiss,
        "the committed cancellation at 9 must not be reported as a definitive miss"
    );
}

#[test]
async fn evicting_the_cached_status_removes_the_result_index_and_catch_up_rebuilds_it() {
    let first = idempotency_key("evicted-first");
    let second = idempotency_key("evicted-second");
    let (service, _oplog, owned_agent_id) =
        index_test_service(invocation_entries(&[first, second]));
    // Nothing is in the recent results, so only the persisted index can answer.
    let status = invocation_status(5, 0, &[], 0, DeletedRegions::new());
    let lookup = |key| {
        let service = service.clone();
        let owned_agent_id = owned_agent_id.clone();
        let status = status.clone();
        async move {
            service
                .lookup_invocation_result_index(
                    &owned_agent_id,
                    invocation_index_fingerprint(),
                    &status,
                    &key,
                )
                .await
                .unwrap()
        }
    };
    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &status,
        )
        .await
        .unwrap();
    let before = lookup(second).await;
    assert!(matches!(before, InvocationResultIndexLookup::Found(_)));

    service
        .remove_cached_status(&owned_agent_id, invocation_index_fingerprint())
        .await
        .unwrap();
    // Missing metadata is never a definitive miss, so no key with a result reads as new.
    assert_eq!(
        lookup(second).await,
        InvocationResultIndexLookup::Incomplete
    );

    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &status,
        )
        .await
        .unwrap();
    assert_eq!(lookup(second).await, before);
    assert_eq!(
        positions_only(lookup(first).await),
        InvocationResultIndexLookup::Found(result_at(3))
    );
}

#[test]
async fn a_result_index_field_that_does_not_decode_resets_the_index() {
    let first = idempotency_key("undecodable-first");
    let second = idempotency_key("undecodable-second");
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let oplog = Arc::new(IndexTestOplogService::new(invocation_entries(&[
        first, second,
    ])));
    let service = index_test_service_with(storage.clone(), oplog);
    let agent_id = AgentId::from_parts(7, 5);
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &agent_id);
    let status = invocation_status(5, 0, &[], 0, DeletedRegions::new());
    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &status,
        )
        .await
        .unwrap();

    // A field in a format that no longer decodes, such as one written before a format change.
    let namespace = DefaultWorkerService::invocation_result_index_namespace(
        &owned_agent_id,
        invocation_index_fingerprint(),
    );
    storage
        .with_entity(
            "test",
            "corrupt_invocation_result_index",
            "invocation_result",
        )
        .set_raw(
            namespace.clone(),
            &invocation_result_index_field(&first),
            &[0xff, 0x00],
        )
        .await
        .unwrap();

    let lookup = |key| {
        let service = service.clone();
        let owned_agent_id = owned_agent_id.clone();
        let status = status.clone();
        async move {
            service
                .lookup_invocation_result_index(
                    &owned_agent_id,
                    invocation_index_fingerprint(),
                    &status,
                    &key,
                )
                .await
                .unwrap()
        }
    };
    assert_eq!(lookup(first).await, InvocationResultIndexLookup::Incomplete);
    // The whole index is suspect now, not only the field that failed.
    assert_eq!(
        lookup(second).await,
        InvocationResultIndexLookup::Incomplete
    );

    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &status,
        )
        .await
        .unwrap();
    assert_eq!(
        positions_only(lookup(first).await),
        InvocationResultIndexLookup::Found(result_at(3))
    );
    assert_eq!(
        positions_only(lookup(second).await),
        InvocationResultIndexLookup::Found(result_at(5))
    );

    storage
        .with_entity("test", "corrupt_result_listing", "invocation_result")
        .set_raw(namespace, &invocation_result_index_field(&first), &[3])
        .await
        .unwrap();
    assert!(
        service
            .list_invocation_result_index(&owned_agent_id, invocation_index_fingerprint(), &status,)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        lookup(second).await,
        InvocationResultIndexLookup::Incomplete
    );
    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &status,
        )
        .await
        .unwrap();
    assert_eq!(
        positions_only(lookup(first).await),
        InvocationResultIndexLookup::Found(result_at(3))
    );
    assert_eq!(
        positions_only(lookup(second).await),
        InvocationResultIndexLookup::Found(result_at(5))
    );
}

/// A background failure changes a result at its give-up entry, after newer results. The recent
/// results keep it as the newest change, so the persisted index from before the give-up is
/// incomplete instead of answering with the plain result.
#[test]
async fn a_background_failure_after_newer_results_is_not_answered_from_an_older_index() {
    let settling = idempotency_key("settling");
    let first_cancelled = idempotency_key("cancelled-1");
    let second_cancelled = idempotency_key("cancelled-2");

    let pending = |key: &InvocationId| {
        OplogEntry::pending_agent_invocation(
            None,
            *key,
            Box::new(InvocationRequestOperation::ManualUpdate {
                target_revision: ComponentRevision::INITIAL,
            }),
            OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::ManualUpdate {
                requester: golem_common::model::caller::Caller::anonymous(),
            })),
            TraceId::generate(),
            Vec::new(),
            Vec::new(),
        )
    };

    // The settling invocation records its result at the return (3). Two invocations queued during
    // its drain are cancelled (6, 7). Then the background work gives up (8).
    let mut entries = invocation_entries(std::slice::from_ref(&settling));
    if let Some(OplogEntry::AgentInvocationFinished {
        awaits_settlement, ..
    }) = entries.get_mut(&OplogIndex::from_u64(3))
    {
        *awaits_settlement = true;
    }
    entries.insert(OplogIndex::from_u64(4), pending(&first_cancelled));
    entries.insert(OplogIndex::from_u64(5), pending(&second_cancelled));
    entries.insert(
        OplogIndex::from_u64(6),
        OplogEntry::cancel_pending_invocation(first_cancelled),
    );
    entries.insert(
        OplogIndex::from_u64(7),
        OplogEntry::cancel_pending_invocation(second_cancelled),
    );
    entries.insert(
        OplogIndex::from_u64(8),
        OplogEntry::error(
            None,
            golem_common::model::oplog::OplogErrorKind::Invocation,
            None,
            golem_common::model::oplog::AgentError::Unknown("background work trapped".to_string()),
            OplogIndex::from_u64(2),
            Some(golem_common::model::RetryPolicyState::Terminal),
            None,
            None,
        ),
    );

    // The status comes from the real status fold, with a small recent-result capacity.
    let initial = AgentStatusRecord {
        invocation_results: InvocationResultMembership::new(1, 128, 3),
        ..AgentStatusRecord::default()
    };
    let retry = golem_common::model::RetryConfig::default();
    let before_give_up = crate::worker::status::update_status_with_new_entries(
        AgentMode::Durable,
        initial,
        entries
            .range(..=OplogIndex::from_u64(7))
            .map(|(index, entry)| (*index, entry.clone()))
            .collect(),
        &retry,
    )
    .unwrap()
    .unwrap();
    let after_give_up = crate::worker::status::update_status_with_new_entries(
        AgentMode::Durable,
        before_give_up.clone(),
        entries
            .range(OplogIndex::from_u64(8)..)
            .map(|(index, entry)| (*index, entry.clone()))
            .collect(),
        &retry,
    )
    .unwrap()
    .unwrap();
    let background_failed = InvocationResultPosition {
        end: golem_common::model::InvocationEnd::BackgroundFailed {
            failure: OplogIndex::from_u64(8),
        },
        ..result_at(3)
    };
    assert!(!after_give_up.invocation_results.is_exact_complete());
    assert_eq!(
        after_give_up
            .invocation_results
            .position(&settling)
            .cloned()
            .map(|position| positions_only(InvocationResultIndexLookup::Found(position))),
        Some(InvocationResultIndexLookup::Found(
            background_failed.clone()
        ))
    );

    let (service, _oplog, owned_agent_id) = index_test_service(entries);
    // A lookup before the give-up caught the index up through 7.
    service
        .catch_up_invocation_result_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &before_give_up,
        )
        .await
        .unwrap();

    let lookup = service
        .lookup_invocation_result_index(
            &owned_agent_id,
            invocation_index_fingerprint(),
            &after_give_up,
            &settling,
        )
        .await
        .map(positions_only)
        .unwrap();
    assert_eq!(lookup, InvocationResultIndexLookup::Incomplete);
}

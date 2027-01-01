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
use golem_common::base_model::InvocationCreationRecord;
use golem_common::model::InvocationId;

use super::*;
use crate::model::ExecutionStatus;
use crate::read_only_lock;
use crate::services::golem_config::ScanBudget;
use crate::services::oplog::Oplog;
use crate::services::oplog::ScanPage;
use crate::services::oplog::UnreadableOplog;
use crate::services::shard::ShardServiceDefault;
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
use golem_common::model::agent::{FinishedTarget, PromiseState};
use golem_common::model::application::ApplicationId;
use golem_common::model::card::{
    Card, CardId, InvocationWalletPin, StoredCard, WalletVersionToken,
};
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::entity::{AgentEntity, EntityCreationRecord};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::TraceId;
use golem_common::model::oplog::{
    AwaitedRpcAcknowledgement, AwaitedRpcBinding, AwaitedRpcBindingRef, AwaitedRpcReservation,
    AwaitedRpcSource, DroppedRpcCancelDisposition, OplogPayload, PayloadId, RawOplogPayload,
};
use golem_common::model::regions::{DeletedRegions, OplogRegion};
use golem_common::model::tool::ToolName;
use golem_common::model::{
    AgentInvocationResult, AgentMetadata, PendingInvocationRef, PendingUpdateKind,
    PendingUpdateRef, ScanCursor, ShardEpoch,
};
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
    reads: StdMutex<Vec<(OplogIndex, u64)>>,
    delete_attempts: AtomicUsize,
    pause_next_read: AtomicBool,
    read_started: Notify,
    resume_read: Notify,
    retained_start: std::sync::atomic::AtomicU64,
}

impl IndexTestOplogService {
    fn new(entries: BTreeMap<OplogIndex, OplogEntry>) -> Self {
        Self {
            entries,
            stream_index: std::sync::OnceLock::new(),
            reads: StdMutex::new(Vec::new()),
            delete_attempts: AtomicUsize::new(0),
            pause_next_read: AtomicBool::new(false),
            read_started: Notify::new(),
            resume_read: Notify::new(),
            retained_start: std::sync::atomic::AtomicU64::new(OplogIndex::INITIAL.as_u64()),
        }
    }

    /// Makes the retained oplog start at `start`. The entries keep their indexes.
    fn retain_from(&self, start: u64) {
        self.retained_start.store(start, Ordering::Release);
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
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
    ) -> Result<OplogIndex, UnreadableOplog> {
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
    ) -> Result<OplogRetention, UnreadableOplog> {
        Ok(OplogRetention::at_boundary(
            OplogIndex::from_u64(self.retained_start.load(Ordering::Acquire)),
            ComponentRevision::INITIAL,
        ))
    }

    async fn delete(
        &self,
        _lifecycle: &mut OplogLifecycleGuard,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _fingerprint: golem_common::model::AgentFingerprint,
        _expected_epoch: Option<golem_common::model::ShardEpoch>,
    ) -> Result<(), crate::services::oplog::OplogError> {
        self.delete_attempts.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn read_exact(
        &self,
        _permit: &crate::services::oplog::ReadPermit,
        _owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        idx: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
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

struct UnavailableComponentService;

#[async_trait]
#[golem_async_trait::region_simple]
impl ComponentService for UnavailableComponentService {
    async fn get(
        &self,
        _engine: &wasmtime::Engine,
        _component_id: ComponentId,
        _component_revision: ComponentRevision,
    ) -> Result<(wasmtime::component::Component, Component), WorkerExecutorError> {
        Err(WorkerExecutorError::runtime(
            "component service is unavailable",
        ))
    }

    async fn get_metadata(
        &self,
        _component_id: ComponentId,
        _forced_revision: Option<ComponentRevision>,
    ) -> Result<Component, WorkerExecutorError> {
        Err(WorkerExecutorError::runtime(
            "component metadata is unavailable",
        ))
    }

    async fn resolve_component(
        &self,
        _component_reference: String,
        _resolving_environment: EnvironmentId,
        _resolving_application: ApplicationId,
        _resolving_account: AccountId,
    ) -> Result<Option<ComponentId>, WorkerExecutorError> {
        Err(WorkerExecutorError::runtime(
            "component resolution is unavailable",
        ))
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
            ancestors: Default::default(),
            timestamp: Timestamp::now_utc(),
            invocation_id: *key,
            operation: Box::new(InvocationRequestOperation::ManualUpdate {
                target_revision: ComponentRevision::INITIAL,
            }),
            payload: OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::ManualUpdate {
                requester: golem_common::model::caller::Caller::anonymous(),
                drain: Default::default(),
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
                Box::new(AgentInvocationResult::AgentInitialization.into()),
            )),
            method_name: None,
            consumed_fuel: 0,
            component_revision: ComponentRevision::INITIAL,
            awaits_settlement: false,
            tool_contract: None,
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
        stderr: Default::default(),
        terminal: OplogIndex::from_u64(terminal),
        request: Some(OplogIndex::from_u64(terminal - 1)),
        end: golem_common::model::InvocationEnd::Completed,
        operation: None,
        accepted_at: None,
        changed_at: golem_common::model::Timestamp::from(0),
        creation_record: None,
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

#[test]
async fn get_recovers_non_agent_standalone_tool_owner() {
    assert_recovers_standalone_tool_owner(false).await;
}

#[test]
async fn get_recovers_componentless_host_standalone_tool_owner() {
    assert_recovers_standalone_tool_owner(true).await;
}

async fn assert_recovers_standalone_tool_owner(host_only: bool) {
    use golem_common::model::entity::FilesystemCapability;
    use golem_common::model::oplog::StandaloneToolInvocation;
    use golem_common::model::tool::{
        CompiledToolBinding, ToolActivationSnapshot, ToolBindingOwner, ToolFilesystemAccess,
        ToolName, ToolRegistration, ToolSource,
    };
    let component_id = ComponentId::new();
    let environment_id = EnvironmentId::new();
    let invocation_id = InvocationId::new();
    let agent_id = AgentId::standalone_tool_invocation(
        environment_id,
        7u32.try_into().unwrap(),
        invocation_id,
    );
    let tool_name = ToolName::try_from("stored-tool").unwrap();
    let source = if host_only {
        ToolSource::Host {
            host_tool_id: "test-host".to_string().try_into().unwrap(),
            implementation_version: "1".into(),
        }
    } else {
        ToolSource::Component {
            component_id,
            component_revision: ComponentRevision::INITIAL,
            component_name: "test:tool".parse().unwrap(),
        }
    };
    let account_id = AccountId::new();
    let activation = ToolActivationSnapshot {
        declaration_revision: golem_common::model::tool::ToolDeclarationRevision::INITIAL,
        registered_tool: ToolRegistration {
            shell: false,
            name: tool_name.clone(),
            deployment_revision: golem_common::model::deployment::DeploymentRevision::INITIAL,
            release_id: None,
            definition: golem_common::schema::tool::Tool {
                version: "1.0.0".into(),
                requires_filesystem: false,
                http_mount: None,
                commands: golem_common::schema::tool::CommandTree { nodes: vec![] },
                schema: golem_common::schema::SchemaGraph::empty(),
            },
            configuration: golem_common::model::tool::ToolDeclarationConfig {
                tools: Default::default(),
                provision: Default::default(),
                binding: Default::default(),
                initial_permissions: Default::default(),
            },
            source: source.clone(),
            owner_account_id: account_id,
            owner_account_email: "test@golem".into(),
            metadata_version: String::new(),
            metadata_digest: Default::default(),
            initial_card: None,
        },
        binding: CompiledToolBinding {
            deployment_revision: golem_common::model::deployment::DeploymentRevision::INITIAL,
            release_id: None,
            owner: ToolBindingOwner::Declaration,
            tool_name: tool_name.clone(),
            version: "1.0.0".into(),
            metadata_version: String::new(),
            metadata_digest: Default::default(),
            account_id,
            account_email: "test@golem".into(),
            parameters: golem_common::model::json::NormalizedJsonValue::new(
                serde_json::Value::Null,
            ),
            config_keys_readable: Default::default(),
            secret_keys_readable: Default::default(),
            secret_keys_revealable: Default::default(),
            filesystem_access: ToolFilesystemAccess::Denied,
            shell: false,
            source,
        },
        filesystem: FilesystemCapability::Incapable,
        middleware_chain: None,
        mcp_import: None,
    };
    let owned_agent_id = OwnedAgentId::new(environment_id, &agent_id);
    let consumer = crate::test_tools::consumer_identity(environment_id);
    let create = OplogEntry::Create {
        timestamp: Timestamp::now_utc(),
        parameters: Box::new(golem_common::model::oplog::CreateParameters {
            standalone_tool: Some(Box::new(StandaloneToolInvocation {
                consumer: consumer.clone(),
                tool_name,
                command_path: vec![],
                invocation_id,
                caller: golem_common::model::caller::Caller::anonymous(),
                activation,
            })),
            agent_id,
            component_id: (!host_only).then_some(component_id),
            agent_type_name: None,
            canonical_key: None,
            owner_kind: golem_common::model::agent::OwnerKind::StandaloneTool,
            agent_mode: AgentMode::Durable,
            component_revision: ComponentRevision::INITIAL,
            env: Vec::new(),
            environment_id,
            created_by: consumer.account_id,
            parent: None,
            component_size: u64::from(!host_only),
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
        Arc::new(UnavailableComponentService),
        Arc::new(GolemConfig::default()),
    );

    let result = service.get(&owned_agent_id).await.unwrap().unwrap();

    assert_eq!(result.initial_worker_metadata.agent_id, agent_id);
    assert_eq!(
        result.initial_worker_metadata.component_id,
        (!host_only).then_some(component_id)
    );
    let accepted = result
        .initial_worker_metadata
        .standalone_tool
        .as_ref()
        .unwrap();
    assert_eq!(
        result.initial_worker_metadata.created_by_email,
        accepted.consumer.account_email
    );
    assert_ne!(
        accepted.consumer.account_id,
        accepted.activation.registered_tool.owner_account_id
    );
    assert!(result.last_known_status.is_some());
}

#[test]
async fn unreadable_status_cache_is_refolded_and_not_written_back() {
    let storage = Arc::new(InMemoryKeyValueStorage::new());
    let owned_agent_id = test_owned_agent_id("unreadable-status-cache");
    let fingerprint = AgentFingerprint::new();
    let service = DefaultWorkerService::new(
        storage.clone(),
        Arc::new(ShardServiceDefault::new()),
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
    assert!(!metadata.status_is_cached);
    let status = metadata.last_known_status.unwrap();
    assert_eq!(status.status, AgentStatus::Exited);
    assert_eq!(status.oplog_idx, OplogIndex::from_u64(2));
    assert_eq!(
        storage
            .with_entity("test", "read", "status")
            .get_raw(namespace, status::STATUS_CORE_FIELD)
            .await
            .unwrap()
            .as_deref(),
        Some(b"\xffprivate payload".as_slice()),
        "a cold read writes no status back"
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
    source.invocations_since_snapshot = 7;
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

/// A binding of the source call that started at `start_index`, with an input of `input_bytes`.
fn sample_binding(start_index: u64, input_bytes: usize) -> AwaitedRpcBinding {
    let environment_id = EnvironmentId::new();
    AwaitedRpcBinding {
        source: AwaitedRpcSource {
            owner: OwnedAgentId::new(environment_id, &AgentId::from_parts(72, 3)),
            fingerprint: golem_common::model::AgentFingerprint(uuid::Uuid::from_u128(5)),
            start_index: OplogIndex::from_u64(start_index),
        },
        target: OwnedAgentId::new(environment_id, &AgentId::from_parts(71, 9)),
        target_fingerprint: golem_common::model::AgentFingerprint(uuid::Uuid::from_u128(6)),
        request_key: golem_common::model::InvocationRequestKey::Internal(
            golem_common::model::IdempotencyKey::new(format!("call-{start_index}")),
        ),
        method_name: "x".repeat(input_bytes),
        payload: StoredAgentInvocationPayload::SaveSnapshot {
            caller: golem_common::model::caller::Caller::anonymous(),
        },
        source_request_digest: [3; 32],
        logical_streaming_origin: None,
    }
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
    status.awaited_rpc.reservations.insert(
        InvocationId(uuid::Uuid::from_u128(1000)),
        AwaitedRpcReservation {
            index: OplogIndex::from_u64(32),
            binding_digest: [1; 32],
            disposition: Some(DroppedRpcCancelDisposition::ObserverDetached),
            observation: None,
        },
    );
    status.awaited_rpc.bindings.insert(
        OplogIndex::from_u64(33),
        AwaitedRpcBindingRef {
            index: OplogIndex::from_u64(34),
            digest: [2; 32],
            invocation_id: InvocationId(uuid::Uuid::from_u128(1001)),
        },
    );
    status
        .awaited_rpc
        .binding_records
        .insert(OplogIndex::from_u64(33), Arc::new(sample_binding(33, 1)));
    status
        .awaited_rpc
        .pending_cancellations
        .insert(OplogIndex::from_u64(36), OplogIndex::from_u64(34));
    status.awaited_rpc.acknowledgements.insert(
        OplogIndex::from_u64(20),
        AwaitedRpcAcknowledgement {
            cancelled_index: OplogIndex::from_u64(24),
            binding_index: OplogIndex::from_u64(22),
            disposition: DroppedRpcCancelDisposition::Requested,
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
    status.webhooks.insert(
        3,
        WebhookRecord {
            kind: golem_common::model::webhook::WebhookKind::Multishot,
            options: golem_common::model::webhook::WebhookOptions {
                methods: vec!["POST".to_string()],
                max_body_bytes: 1024,
                buffered_count: 4,
            },
            state: golem_common::model::agent::WebhookState::Closed,
            pending_count: 1,
            pending_bytes: 9,
            gate_open: false,
            removed_by_age: 0,
            removed_after_failure: 0,
        },
    );
    status
        .promises
        .insert(4, promise_record(PromiseState::Open));
    status.webhook_deliveries.insert(
        idempotency_key("delivery"),
        QueuedWebhookDelivery {
            webhook_number: 3,
            request_bytes: 9,
        },
    );
    status.finished_targets.insert(
        2,
        OplogIndex::from_u64(12),
        FinishedTarget::Promise(promise_record(PromiseState::Sent(OplogIndex::from_u64(12)))),
        true,
    );
    status.latest_promise_send = Some(OplogIndex::from_u64(12));
    status
}

fn promise_record(state: PromiseState) -> PromiseRecord {
    PromiseRecord {
        schema_entry: OplogIndex::from_u64(11),
        schema: golem_common::model::oplog::OplogPayload::SerializedInline {
            bytes: golem_common::serialization::serialize(
                &golem_common::schema::SchemaGraph::empty(),
            )
            .unwrap(),
            cached: None,
        },
        state,
        creating_invocation_id: idempotency_key("creator"),
    }
}

/// Each open webhook, open promise and queued delivery has a field of its own, and the finished
/// records share one field. So the core does not grow with them, and a status change that
/// touches none of them writes the core only.
#[test]
fn webhook_and_promise_records_stay_out_of_the_core() {
    let previous = sample_status();
    let mut crowded = previous.clone();
    for number in 100..300 {
        crowded
            .promises
            .insert(number, promise_record(PromiseState::Open));
        crowded.finished_targets.insert(
            number + 1000,
            OplogIndex::from_u64(number),
            FinishedTarget::Promise(promise_record(PromiseState::Sent(OplogIndex::from_u64(
                number,
            )))),
            true,
        );
    }
    assert_eq!(
        serialize(&status_core(&crowded)).unwrap().len(),
        serialize(&status_core(&previous)).unwrap().len(),
        "the core does not grow with the records"
    );

    let mut store = HashMap::new();
    {
        let mut core = previous.clone();
        let parts = split_status(&mut core);
        let (sets, _) = compute_status_field_writes(None, &[], &core, &parts).unwrap();
        for (field, bytes) in sets {
            store.insert(field, bytes);
        }
    }
    let written = |previous: &AgentStatusRecord, new: &AgentStatusRecord| {
        let mut core = new.clone();
        let parts = split_status(&mut core);
        compute_status_field_writes(Some(previous), &[], &core, &parts).unwrap()
    };

    let mut unrelated = previous.clone();
    unrelated.oplog_idx = OplogIndex::from_u64(50);
    unrelated.status = AgentStatus::Idle;
    let (sets, dels) = written(&previous, &unrelated);
    assert_eq!(
        sets.iter()
            .map(|(field, _)| field.as_str())
            .collect::<Vec<_>>(),
        vec![STATUS_CORE_FIELD],
        "an unrelated change writes the core only"
    );
    assert!(dels.is_empty());
    assert_eq!(
        apply_and_reassemble(&mut store, sets, dels).as_ref(),
        Some(&unrelated)
    );

    let mut finished = unrelated.clone();
    finished.oplog_idx = OplogIndex::from_u64(51);
    finished.promises.remove(&4);
    finished.finished_targets.insert(
        4,
        OplogIndex::from_u64(51),
        FinishedTarget::Promise(promise_record(PromiseState::Sent(OplogIndex::from_u64(51)))),
        true,
    );
    finished.latest_promise_send = Some(OplogIndex::from_u64(51));
    finished.webhooks.get_mut(&3).unwrap().gate_open = true;
    let (sets, dels) = written(&unrelated, &finished);
    assert_eq!(
        sets.iter()
            .map(|(field, _)| field.as_str())
            .collect::<HashSet<_>>(),
        HashSet::from([STATUS_CORE_FIELD, STATUS_FINISHED_TARGETS_FIELD, "wh:3"]),
        "a changed record writes its own field"
    );
    assert_eq!(
        dels,
        vec!["pr:4".to_string()],
        "a finished promise leaves its field"
    );
    assert_eq!(
        apply_and_reassemble(&mut store, sets, dels).as_ref(),
        Some(&finished)
    );
}

/// A target keeps every awaited RPC reservation, so each one has a field of its own: the core does
/// not grow with them, and a change writes only the reservations it touches.
#[test]
fn awaited_rpc_reservations_stay_out_of_the_core() {
    let id = |number: u128| InvocationId(uuid::Uuid::from_u128(number));
    let reservation = |index: u64| AwaitedRpcReservation {
        index: OplogIndex::from_u64(index),
        binding_digest: [7; 32],
        disposition: None,
        observation: Some(OplogIndex::from_u64(index + 1)),
    };
    let empty = sample_status();
    let mut previous = empty.clone();
    for number in 1..=200 {
        previous
            .awaited_rpc
            .reservations
            .insert(id(number), reservation(number as u64));
    }
    assert_eq!(
        serialize(&status_core(&previous)).unwrap(),
        serialize(&status_core(&empty)).unwrap()
    );

    let mut store = HashMap::new();
    let mut core = previous.clone();
    let parts = split_status(&mut core);
    let (sets, dels) = compute_status_field_writes(None, &[], &core, &parts).unwrap();
    assert_eq!(
        apply_and_reassemble(&mut store, sets, dels).as_ref(),
        Some(&previous)
    );

    let mut new = previous.clone();
    new.awaited_rpc.reservations[&id(3)].disposition =
        Some(DroppedRpcCancelDisposition::ObserverDetached);
    new.awaited_rpc.reservations.remove(&id(5));
    new.awaited_rpc
        .reservations
        .insert(id(201), reservation(201));
    let mut core = new.clone();
    let parts = split_status(&mut core);
    let (sets, dels) = compute_status_field_writes(Some(&previous), &[], &core, &parts).unwrap();
    assert_eq!(
        sets.iter()
            .map(|(field, _)| field.clone())
            .collect::<HashSet<_>>(),
        HashSet::from([
            STATUS_CORE_FIELD.to_string(),
            format!("ar:{}", id(3)),
            format!("ar:{}", id(201)),
        ])
    );
    assert_eq!(dels, vec![format!("ar:{}", id(5))]);
    assert_eq!(
        apply_and_reassemble(&mut store, sets, dels).as_ref(),
        Some(&new)
    );

    let stale = format!("ar:{}", id(999));
    let (_, dels) =
        compute_status_field_writes(None, std::slice::from_ref(&stale), &core, &parts).unwrap();
    assert_eq!(dels, vec![stale], "a rebuild removes stale reservations");
}

/// An agent keeps the creation record of every tool invocation, so each one has a field of its own:
/// a new tool invocation writes its record only.
#[test]
fn tool_creation_records_are_written_once_and_survive_the_cache() {
    let index = OplogIndex::from_u64;
    let accepted = |tool: &str, bytes: &[u8]| EntityCreationRecord {
        entity: AgentEntity::Tool(ToolName::try_from(tool).unwrap()),
        record: InvocationCreationRecord(bytes.to_vec()),
    };
    let mut previous = sample_status();
    previous
        .tool_creation_records
        .insert(index(11), accepted("one", &[1, 0, 255]));
    previous
        .tool_creation_records
        .insert(index(12), accepted("two", &[]));
    let mut store = HashMap::new();
    let mut core = previous.clone();
    let parts = split_status(&mut core);
    let (sets, dels) = compute_status_field_writes(None, &[], &core, &parts).unwrap();
    assert_eq!(
        apply_and_reassemble(&mut store, sets, dels).as_ref(),
        Some(&previous)
    );

    let mut new = previous.clone();
    new.tool_creation_records.remove(&index(11));
    new.tool_creation_records
        .insert(index(13), accepted("one", &[2]));
    let mut core = new.clone();
    let parts = split_status(&mut core);
    let (sets, dels) = compute_status_field_writes(Some(&previous), &[], &core, &parts).unwrap();
    assert_eq!(
        sets.iter()
            .map(|(field, _)| field.as_str())
            .collect::<HashSet<_>>(),
        HashSet::from([STATUS_CORE_FIELD, "tc:13"])
    );
    assert_eq!(dels, ["tc:11"]);
    assert_eq!(
        apply_and_reassemble(&mut store, sets, dels).as_ref(),
        Some(&new)
    );
}

/// The input of an open source call is unbounded, so its binding has a field of its own, which
/// leaves with the binding. A cache that lost such a field is a miss, not a status without it.
#[test]
fn awaited_rpc_bindings_stay_out_of_the_core() {
    let start = OplogIndex::from_u64(40);
    let bind = |status: &mut AgentStatusRecord, start_index: u64| {
        let binding = sample_binding(start_index, 64 * 1024);
        status.awaited_rpc.bindings.insert(
            OplogIndex::from_u64(start_index),
            AwaitedRpcBindingRef {
                index: OplogIndex::from_u64(start_index + 1),
                digest: binding.digest().unwrap(),
                invocation_id: binding.invocation_id(),
            },
        );
        status
            .awaited_rpc
            .binding_records
            .insert(OplogIndex::from_u64(start_index), Arc::new(binding));
    };
    let mut previous = sample_status();
    bind(&mut previous, 40);
    assert!(
        serialize(&status_core(&previous)).unwrap().len() < 16 * 1024,
        "the core keeps no input"
    );

    let mut store = HashMap::new();
    let mut core = previous.clone();
    let parts = split_status(&mut core);
    let (sets, dels) = compute_status_field_writes(None, &[], &core, &parts).unwrap();
    assert!(
        sets.iter()
            .any(|(field, _)| *field == format!("ab:{}", start.as_u64()))
    );
    assert_eq!(
        apply_and_reassemble(&mut store, sets, dels).as_ref(),
        Some(&previous)
    );

    let mut new = previous.clone();
    new.awaited_rpc.bindings.remove(&start);
    new.awaited_rpc.binding_records.remove(&start);
    bind(&mut new, 50);
    let mut core = new.clone();
    let parts = split_status(&mut core);
    let (sets, dels) = compute_status_field_writes(Some(&previous), &[], &core, &parts).unwrap();
    assert_eq!(
        sets.iter()
            .map(|(field, _)| field.clone())
            .collect::<HashSet<_>>(),
        HashSet::from([STATUS_CORE_FIELD.to_string(), "ab:50".to_string()])
    );
    assert_eq!(dels, vec!["ab:40".to_string()]);
    assert_eq!(
        apply_and_reassemble(&mut store, sets, dels).as_ref(),
        Some(&new)
    );

    assert_eq!(
        apply_and_reassemble(&mut store, vec![], vec!["ab:50".to_string()]),
        None,
        "a binding without its record is a cache miss"
    );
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
    full.invocations_since_snapshot = 7;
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
async fn a_written_status_is_a_complete_baseline_for_the_next_write() {
    let service = DefaultWorkerService::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        Arc::new(ShardServiceDefault::new()),
        Arc::new(IndexTestOplogService::new(BTreeMap::new())),
        Arc::new(IndexTestComponentService),
        Arc::new(GolemConfig::default()),
    );
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 4));
    let namespace =
        DefaultWorkerService::status_namespace(&owned_agent_id, AgentFingerprint::new());
    let mut status = sample_status();
    let mut entries = BTreeMap::new();
    let key = InvocationId::new();
    invocation_pair(&mut entries, 40, &key);
    let index = OplogIndex::from_u64(40);
    let entry = decode::<OplogEntry>(&serialize(&entries[&index]).unwrap()).unwrap();
    status.history.requests.insert(
        index,
        Arc::new(golem_common::model::agent::InvocationPayloadRef::from_entry(&entry).unwrap()),
    );
    status.history.initialization = Some((index, key));
    let written = service
        .write_split_status(&owned_agent_id, namespace.clone(), None, status.clone())
        .await
        .unwrap();

    assert_eq!(
        written, status,
        "a part missing from the baseline is written again on every flush"
    );
    status.oplog_idx = status.oplog_idx.next();
    status.history.requests.clear();
    service
        .write_split_status(
            &owned_agent_id,
            namespace.clone(),
            Some(&written),
            status.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        service
            .read_split_status(&owned_agent_id, namespace)
            .await
            .unwrap(),
        Some(status)
    );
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
fn missing_required_field_is_a_cache_miss() {
    let full = sample_status();
    let mut core = full.clone();
    let parts = split_status(&mut core);
    let (sets, _) = compute_status_field_writes(None, &[], &core, &parts).unwrap();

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

fn promise_created_entry(number: u64) -> OplogEntry {
    OplogEntry::promise_created(
        number,
        OplogPayload::Inline(Box::new(golem_common::schema::SchemaGraph::anonymous(
            golem_common::schema::SchemaType::u64(),
        ))),
        idempotency_key("creator"),
        None,
    )
}

fn promise_completed_entry(number: u64) -> OplogEntry {
    OplogEntry::promise_completed(
        number,
        OplogPayload::Inline(Box::new(golem_common::schema::TypedSchemaValue::new(
            golem_common::schema::SchemaGraph::anonymous(golem_common::schema::SchemaType::u64()),
            golem_common::schema::SchemaValue::U64(number),
        ))),
    )
}

async fn lookup_finished_target(
    service: &DefaultWorkerService,
    owned_agent_id: &OwnedAgentId,
    status: &AgentStatusRecord,
    number: u64,
) -> FinishedTargetLookup {
    service
        .lookup_webhook_and_promise_index(
            owned_agent_id,
            invocation_index_fingerprint(),
            status,
            number,
        )
        .await
        .unwrap()
}

/// The catch-up carries the open webhooks and promises and the queued deliveries from chunk to
/// chunk, so a target created in one chunk and finished in a later one is indexed. A close of a
/// used one-shot webhook in a later chunk than its finish makes the indexed webhook closed.
#[test]
async fn webhook_and_promise_index_resumes_across_chunks_and_keeps_a_later_close() {
    use golem_common::model::agent::WebhookState;
    use golem_common::model::webhook::{WebhookKind, WebhookOptions, WebhookRequest};

    let delivery = idempotency_key("delivery");
    let request = WebhookRequest {
        method: "POST".to_string(),
        headers: Vec::new(),
        body: b"one".to_vec(),
    };
    // The chunk size is 2, so the chunks are 1-2, 3-4, 5-6, 7-8 and 9.
    let entries: BTreeMap<_, _> = [
        OplogEntry::recovery_succeeded(),
        OplogEntry::webhook_created(
            0,
            WebhookKind::OneShot,
            Box::new(WebhookOptions {
                methods: vec!["POST".to_string()],
                max_body_bytes: 1024,
                buffered_count: 1,
            }),
            None,
        ),
        promise_created_entry(1),
        OplogEntry::pending_agent_invocation(
            None,
            delivery,
            Box::new(InvocationRequestOperation::WebhookDelivery {
                webhook_number: 0,
                request_bytes: request.size_bytes(),
            }),
            OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::WebhookDelivery {
                accepted_at: Timestamp::from(1_000),
                request: Box::new(request),
                caller: golem_common::model::caller::Caller::anonymous(),
            })),
            TraceId::generate(),
            Vec::new(),
            Vec::new(),
            Box::default(),
            false,
            None,
        ),
        promise_completed_entry(1),
        promise_created_entry(2),
        OplogEntry::cancel_pending_invocation(delivery, None, None),
        OplogEntry::recovery_succeeded(),
        OplogEntry::webhook_closed(0),
    ]
    .into_iter()
    .zip(1..)
    .map(|(entry, index)| (OplogIndex::from_u64(index), entry))
    .collect();
    let (service, _oplog, owned_agent_id) = index_test_service(entries);
    let status = invocation_status(9, 2, &[], 0, DeletedRegions::new());

    assert_eq!(
        lookup_finished_target(&service, &owned_agent_id, &status, 1).await,
        FinishedTargetLookup::Incomplete,
        "the index answers nothing before its catch-up"
    );
    service
        .catch_up_webhook_and_promise_index(
            &owned_agent_id,
            AgentMode::Durable,
            invocation_index_fingerprint(),
            &status,
        )
        .await
        .unwrap();

    let FinishedTargetLookup::Found(promise) =
        lookup_finished_target(&service, &owned_agent_id, &status, 1).await
    else {
        panic!("the sent promise is indexed");
    };
    assert_eq!(promise.finished_at, OplogIndex::from_u64(5));
    assert!(matches!(
        promise.target,
        FinishedTarget::Promise(PromiseRecord {
            state: PromiseState::Sent(sent_at),
            schema_entry,
            ..
        }) if sent_at == OplogIndex::from_u64(5) && schema_entry == OplogIndex::from_u64(3)
    ));
    let FinishedTargetLookup::Found(webhook) =
        lookup_finished_target(&service, &owned_agent_id, &status, 0).await
    else {
        panic!("the used webhook is indexed");
    };
    assert_eq!(webhook.finished_at, OplogIndex::from_u64(7));
    let FinishedTarget::Webhook(webhook) = webhook.target else {
        panic!("number 0 is a webhook");
    };
    assert_eq!(webhook.state, WebhookState::Closed);
    for open_or_unknown in [2, 3] {
        assert_eq!(
            lookup_finished_target(&service, &owned_agent_id, &status, open_or_unknown).await,
            FinishedTargetLookup::DefinitiveMiss
        );
    }
    assert_eq!(
        lookup_finished_target(
            &service,
            &owned_agent_id,
            &invocation_status(10, 2, &[], 0, DeletedRegions::new()),
            1
        )
        .await,
        FinishedTargetLookup::Incomplete,
        "the index answers only for a status that it covers"
    );
}

/// A revert makes the index of the earlier revert generation unusable. The catch-up rebuilds it
/// with the dropped region, so the reverted send is a miss and the later send is found.
#[test]
async fn webhook_and_promise_index_is_rebuilt_after_a_revert() {
    let entries: BTreeMap<_, _> = [
        OplogEntry::recovery_succeeded(),
        promise_created_entry(0),
        promise_completed_entry(0),
        OplogEntry::revert(
            OplogRegion::from_index_range(OplogIndex::from_u64(3)..=OplogIndex::from_u64(3)),
            ComponentRevision::INITIAL,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        ),
        promise_completed_entry(0),
    ]
    .into_iter()
    .zip(1..)
    .map(|(entry, index)| (OplogIndex::from_u64(index), entry))
    .collect();
    let (service, _oplog, owned_agent_id) = index_test_service(entries);
    let catch_up = |status: AgentStatusRecord| {
        let service = service.clone();
        let owned_agent_id = owned_agent_id.clone();
        async move {
            service
                .catch_up_webhook_and_promise_index(
                    &owned_agent_id,
                    AgentMode::Durable,
                    invocation_index_fingerprint(),
                    &status,
                )
                .await
                .unwrap();
        }
    };
    let finished_at = |lookup: FinishedTargetLookup| match lookup {
        FinishedTargetLookup::Found(record) => Some(record.finished_at),
        FinishedTargetLookup::DefinitiveMiss => None,
        FinishedTargetLookup::Incomplete => panic!("the index is incomplete"),
    };
    let dropped = || {
        DeletedRegions::from_regions([OplogRegion::from_index_range(
            OplogIndex::from_u64(3)..=OplogIndex::from_u64(3),
        )])
    };

    let before = invocation_status(3, 2, &[], 0, DeletedRegions::new());
    catch_up(before.clone()).await;
    assert_eq!(
        finished_at(lookup_finished_target(&service, &owned_agent_id, &before, 0).await),
        Some(OplogIndex::from_u64(3))
    );

    let reverted = invocation_status(4, 2, &[], 1, dropped());
    assert_eq!(
        lookup_finished_target(&service, &owned_agent_id, &reverted, 0).await,
        FinishedTargetLookup::Incomplete,
        "an index of an earlier revert generation answers nothing"
    );
    catch_up(reverted.clone()).await;
    assert_eq!(
        finished_at(lookup_finished_target(&service, &owned_agent_id, &reverted, 0).await),
        None,
        "the revert dropped the send"
    );

    let sent_again = invocation_status(5, 2, &[], 1, dropped());
    catch_up(sent_again.clone()).await;
    assert_eq!(
        finished_at(lookup_finished_target(&service, &owned_agent_id, &sent_again, 0).await),
        Some(OplogIndex::from_u64(5))
    );
}

/// A revert that drops the start of the only delivery of a one-shot webhook finishes the webhook
/// as used at that start. The index keeps the record after the status evicts it, also when the
/// index is rebuilt, so a send gets the same refusal before and after the eviction.
#[test]
async fn webhook_and_promise_index_keeps_a_used_webhook_whose_delivery_start_was_reverted() {
    use golem_common::model::agent::{FinishedTargets, WebhookState};
    use golem_common::model::webhook::{WebhookKind, WebhookOptions, WebhookRequest};

    let delivery = idempotency_key("delivery");
    let request = WebhookRequest {
        method: "POST".to_string(),
        headers: Vec::new(),
        body: b"one".to_vec(),
    };
    let operation = InvocationRequestOperation::WebhookDelivery {
        webhook_number: 0,
        request_bytes: request.size_bytes(),
    };
    let payload = OplogPayload::Inline(Box::new(StoredAgentInvocationPayload::WebhookDelivery {
        accepted_at: Timestamp::from(1_000),
        request: Box::new(request),
        caller: golem_common::model::caller::Caller::anonymous(),
    }));
    let started_at = OplogIndex::from_u64(4);
    let entries: BTreeMap<_, _> = [
        OplogEntry::recovery_succeeded(),
        OplogEntry::webhook_created(
            0,
            WebhookKind::OneShot,
            Box::new(WebhookOptions {
                methods: vec!["POST".to_string()],
                max_body_bytes: 1024,
                buffered_count: 1,
            }),
            None,
        ),
        OplogEntry::pending_agent_invocation(
            None,
            delivery,
            Box::new(operation.clone()),
            payload.clone(),
            TraceId::generate(),
            Vec::new(),
            Vec::new(),
            Box::default(),
            false,
            None,
        ),
        OplogEntry::AgentInvocationStarted {
            ancestors: Default::default(),
            timestamp: Timestamp::now_utc(),
            invocation_id: delivery,
            operation: Box::new(operation),
            payload,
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
        OplogEntry::revert(
            OplogRegion::from_index_range(started_at..=started_at),
            ComponentRevision::INITIAL,
            Box::new(golem_common::model::caller::Caller::anonymous()),
        ),
        promise_created_entry(1),
        promise_completed_entry(1),
    ]
    .into_iter()
    .zip(1..)
    .map(|(entry, index)| (OplogIndex::from_u64(index), entry))
    .collect();
    // The status keeps one finished target.
    let fold = |through: u64| {
        crate::worker::status::update_status_with_new_entries(
            AgentMode::Durable,
            AgentStatusRecord {
                finished_targets: FinishedTargets::new(1),
                ..AgentStatusRecord::default()
            },
            entries
                .range(..=OplogIndex::from_u64(through))
                .map(|(index, entry)| (*index, entry.clone()))
                .collect(),
            &golem_common::model::RetryConfig::default(),
        )
        .unwrap()
        .unwrap()
    };
    let used_at_the_reverted_start = |record: &FinishedTargetRecord| {
        record.finished_at == started_at
            && matches!(
                &record.target,
                FinishedTarget::Webhook(webhook) if webhook.state == WebhookState::Used
            )
    };
    let catch_up = |service: Arc<DefaultWorkerService>,
                    owned_agent_id: OwnedAgentId,
                    status: AgentStatusRecord| async move {
        service
            .catch_up_webhook_and_promise_index(
                &owned_agent_id,
                AgentMode::Durable,
                invocation_index_fingerprint(),
                &status,
            )
            .await
            .unwrap();
    };

    let reverted = fold(5);
    let recent = reverted
        .finished_targets
        .get(0)
        .expect("the status keeps the used webhook in its recent set");
    assert!(used_at_the_reverted_start(recent));

    let evicted = fold(7);
    assert!(
        evicted.finished_targets.get(0).is_none() && evicted.finished_targets.evicted(),
        "the sent promise evicts the webhook from the recent set"
    );

    let (service, _oplog, owned_agent_id) = index_test_service(entries.clone());
    catch_up(service.clone(), owned_agent_id.clone(), reverted).await;
    catch_up(service.clone(), owned_agent_id.clone(), evicted.clone()).await;
    let FinishedTargetLookup::Found(indexed) =
        lookup_finished_target(&service, &owned_agent_id, &evicted, 0).await
    else {
        panic!("the index that followed the status keeps the used webhook");
    };
    assert!(used_at_the_reverted_start(&indexed));

    let (rebuilt, _oplog, owned_agent_id) = index_test_service(entries);
    catch_up(rebuilt.clone(), owned_agent_id.clone(), evicted.clone()).await;
    let FinishedTargetLookup::Found(indexed) =
        lookup_finished_target(&rebuilt, &owned_agent_id, &evicted, 0).await
    else {
        panic!("the index rebuilt from the oplog keeps the used webhook");
    };
    assert!(used_at_the_reverted_start(&indexed));
}

/// The retained oplog starts after the creation of promise 2 and keeps its completion. A
/// rebuild of the index from the retained start would miss the creation and answer promise 2 as
/// unknown, so the catch-up fails as expired. The `Create` entry alone is not needed, and an
/// index that already covers the dropped entries continues.
#[test]
async fn webhook_and_promise_index_catch_up_fails_as_expired_without_a_needed_entry() {
    let entries: BTreeMap<_, _> = [
        OplogEntry::recovery_succeeded(),
        promise_created_entry(2),
        promise_created_entry(3),
        promise_completed_entry(2),
        promise_completed_entry(3),
    ]
    .into_iter()
    .zip(1..)
    .map(|(entry, index)| (OplogIndex::from_u64(index), entry))
    .collect();
    let status = invocation_status(5, 2, &[], 0, DeletedRegions::new());
    let catch_up = |service: Arc<DefaultWorkerService>,
                    owned_agent_id: OwnedAgentId,
                    status: AgentStatusRecord| async move {
        service
            .catch_up_webhook_and_promise_index(
                &owned_agent_id,
                AgentMode::Durable,
                invocation_index_fingerprint(),
                &status,
            )
            .await
    };
    let found = |lookup: FinishedTargetLookup| matches!(lookup, FinishedTargetLookup::Found(_));

    let (without_create, oplog, owned_agent_id) = index_test_service(entries.clone());
    oplog.retain_from(2);
    catch_up(
        without_create.clone(),
        owned_agent_id.clone(),
        status.clone(),
    )
    .await
    .expect("the fold does not need the Create entry");
    assert!(found(
        lookup_finished_target(&without_create, &owned_agent_id, &status, 2).await
    ));

    let (without_creation, oplog, owned_agent_id) = index_test_service(entries.clone());
    oplog.retain_from(3);
    let expired = catch_up(
        without_creation.clone(),
        owned_agent_id.clone(),
        status.clone(),
    )
    .await;
    assert!(
        matches!(
            expired,
            Err(WorkerExecutorError::OplogFailed {
                failure: golem_service_base::error::worker_executor::OplogFailure::Expired {
                    retained_start,
                },
                ..
            }) if retained_start == OplogIndex::from_u64(3)
        ),
        "the catch-up needs the creation of promise 2: {expired:?}"
    );
    assert_eq!(
        lookup_finished_target(&without_creation, &owned_agent_id, &status, 2).await,
        FinishedTargetLookup::Incomplete,
        "the index never answers promise 2 as unknown"
    );

    let (covered, oplog, owned_agent_id) = index_test_service(entries);
    catch_up(
        covered.clone(),
        owned_agent_id.clone(),
        invocation_status(2, 2, &[], 0, DeletedRegions::new()),
    )
    .await
    .unwrap();
    oplog.retain_from(3);
    catch_up(covered.clone(), owned_agent_id.clone(), status.clone())
        .await
        .expect("the index already covers the entries that the oplog dropped");
    assert!(found(
        lookup_finished_target(&covered, &owned_agent_id, &status, 2).await
    ));
}

/// A lookup of the sent promise 0 reads the coverage of the index, the record and its close.
/// The open promises are in a field of their own, so unrelated open promises do not change the
/// bytes that the lookup reads.
#[test]
async fn webhook_and_promise_index_lookup_reads_no_open_promise() {
    let indexed_with = |unrelated: u64| async move {
        let mut history = vec![
            OplogEntry::recovery_succeeded(),
            promise_created_entry(0),
            promise_completed_entry(0),
        ];
        history.extend((1..=unrelated).map(promise_created_entry));
        let last = history.len() as u64;
        let entries: BTreeMap<_, _> = history
            .into_iter()
            .zip(1..)
            .map(|(entry, index)| (OplogIndex::from_u64(index), entry))
            .collect();
        let faults = KeyValueStorageFaults::default();
        let storage = Arc::new(FaultInjectingKeyValueStorage::new(
            Arc::new(InMemoryKeyValueStorage::new()),
            faults.clone(),
        ));
        let service = index_test_service_with(
            storage.clone(),
            Arc::new(IndexTestOplogService::new(entries)),
        );
        let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 1));
        let status = invocation_status(last, 2, &[], 0, DeletedRegions::new());
        service
            .catch_up_webhook_and_promise_index(
                &owned_agent_id,
                AgentMode::Durable,
                invocation_index_fingerprint(),
                &status,
            )
            .await
            .unwrap();
        let before = faults.bytes_read("lookup_webhook_and_promise_index");
        assert!(matches!(
            lookup_finished_target(&service, &owned_agent_id, &status, 0).await,
            FinishedTargetLookup::Found(_)
        ));
        let read_by_lookup = faults.bytes_read("lookup_webhook_and_promise_index") - before;
        let open = storage
            .with_entity("test", "read_webhook_and_promise_index", "open")
            .get_raw(
                DefaultWorkerService::webhook_and_promise_index_namespace(
                    &owned_agent_id,
                    invocation_index_fingerprint(),
                ),
                WEBHOOK_AND_PROMISE_INDEX_OPEN_FIELD,
            )
            .await
            .unwrap()
            .map_or(0, |value| value.len());
        (read_by_lookup, open)
    };

    let (read_with_none, open_with_none) = indexed_with(0).await;
    let (read_with_many, open_with_many) = indexed_with(100).await;
    assert!(read_with_none > 0, "the lookup reads the index");
    assert_eq!(read_with_many, read_with_none);
    assert!(
        open_with_many > open_with_none + 100,
        "the open state holds the unrelated promises: {open_with_none} and {open_with_many} bytes"
    );
}

/// The acceptance, the start and the result are in different chunks, so the catch-up carries the
/// creation record of the acceptance to the indexed result.
#[test]
async fn invocation_result_index_keeps_the_creation_record_of_an_earlier_chunk() {
    let key = idempotency_key("recorded");
    let record = InvocationCreationRecord(vec![1, 0, 255]);
    let mut entries = BTreeMap::from([
        (OplogIndex::INITIAL, OplogEntry::recovery_succeeded()),
        (
            OplogIndex::from_u64(2),
            OplogEntry::PendingAgentInvocation {
                timestamp: Timestamp::now_utc(),
                not_before: None,
                invocation_id: key,
                operation: Box::new(InvocationRequestOperation::ManualUpdate {
                    target_revision: ComponentRevision::INITIAL,
                }),
                payload: OplogPayload::Inline(Box::new(
                    StoredAgentInvocationPayload::ManualUpdate {
                        requester: golem_common::model::caller::Caller::anonymous(),
                        drain: Default::default(),
                    },
                )),
                trace_id: TraceId::generate(),
                trace_states: Vec::new(),
                invocation_context: Vec::new(),
                ancestors: Default::default(),
                caller_waits: true,
                creation_record: Some(Box::new(record.clone())),
            },
        ),
    ]);
    invocation_pair(&mut entries, 3, &key);
    let mut config = GolemConfig::default();
    config.invocation_results.physical_index_catch_up_chunk_size = 1;
    let service = DefaultWorkerService::new(
        Arc::new(InMemoryKeyValueStorage::new()),
        Arc::new(ShardServiceDefault::new()),
        Arc::new(IndexTestOplogService::new(entries)),
        Arc::new(IndexTestComponentService),
        Arc::new(config),
    );
    let owned_agent_id = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 1));
    let status = invocation_status(4, 0, &[(&key, 4)], 0, DeletedRegions::new());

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
        panic!("the finished invocation is not in the index");
    };
    assert_eq!(position.terminal, OplogIndex::from_u64(4));
    assert_eq!(position.creation_record, Some(record));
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
            Box::new(golem_common::model::caller::Caller::anonymous()),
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
            Box::new(golem_common::model::caller::Caller::anonymous()),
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
            .read_cached_status(&owned_agent_id, first, AgentMode::Durable)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        service
            .read_cached_status(&owned_agent_id, second, AgentMode::Durable)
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
        assignment_tracking_members(&storage, &owned_agent_id, number_of_shards).await,
        vec![RunningWorker {
            owned_agent_id: owned_agent_id.clone(),
            fingerprint: second,
        }]
    );
}

#[test]
fn tracks_workers_with_pending_invocations_for_assignment_recovery() {
    let mut status = AgentStatusRecord {
        status: AgentStatus::Idle,
        ..AgentStatusRecord::default()
    };
    status.pending_invocations.push(PendingInvocationRef {
        ancestors_here: Default::default(),
        timestamp: Timestamp::now_utc(),
        not_before: None,
        oplog_index: OplogIndex::INITIAL,
        idempotency_key: None,
        manual_update_target_revision: Some(
            golem_common::model::component::ComponentRevision::INITIAL,
        ),
        operation: None,
        caller_waits: true,
        creation_record: None,
        drain_deadline: None,
    });

    assert!(DefaultWorkerService::should_track_for_assignment_recovery(
        &status
    ));

    let mut scheduled = status.pending_invocations.remove(0);
    scheduled.not_before = Some(Timestamp::from(
        Timestamp::now_utc().to_millis() + 3_600_000,
    ));
    status.pending_invocations.push(scheduled);
    assert!(!DefaultWorkerService::should_track_for_assignment_recovery(
        &status
    ));
    let mut due = status.pending_invocations.remove(0);
    due.not_before = Some(Timestamp::from(0));
    status.pending_invocations.push(due);
    assert!(DefaultWorkerService::should_track_for_assignment_recovery(
        &status
    ));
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

#[test]
fn tracks_unfinished_stream_session_completion_for_assignment_recovery() {
    use golem_common::model::DurableStreamSessionStatus;
    use golem_common::model::oplog::OplogErrorKind;

    let key = test_invocation_id("stream-completion".into());
    for (owner, error_kind, ended, expected) in [
        (AgentStatus::Idle, None, false, false),
        (AgentStatus::Idle, None, true, true),
        (
            AgentStatus::Failed,
            Some(OplogErrorKind::Invocation),
            false,
            true,
        ),
        (AgentStatus::Exited, None, false, true),
        (
            AgentStatus::Failed,
            Some(OplogErrorKind::Recovery),
            false,
            false,
        ),
    ] {
        for never_live in [false, true] {
            for finished in [None, Some(OplogIndex::from_u64(4))] {
                let mut status = AgentStatusRecord {
                    status: owner,
                    last_error_kind: error_kind,
                    never_live,
                    ..Default::default()
                };
                status.durable_stream_sessions.insert(
                    key,
                    DurableStreamSessionStatus {
                        session_key: Some(key),
                        prepared: Some(OplogIndex::from_u64(2)),
                        invocation_ended: ended,
                        finished,
                        ..Default::default()
                    },
                );
                assert_eq!(
                    DefaultWorkerService::should_track_for_assignment_recovery(&status),
                    expected && !never_live && finished.is_none(),
                    "owner={owner:?}, kind={error_kind:?}, ended={ended}, never_live={never_live}, finished={finished:?}"
                );
            }
        }
    }
}

#[test]
fn stream_session_completion_survives_recent_invocation_result_eviction() {
    use golem_common::model::DurableStreamSessionStatus;

    let key = test_invocation_id("cancelled-stream".into());
    let mut initial = AgentStatusRecord {
        invocation_results: InvocationResultMembership::new(1, 128, 3),
        ..Default::default()
    };
    initial.durable_stream_sessions.insert(
        key,
        DurableStreamSessionStatus {
            session_key: Some(key),
            prepared: Some(OplogIndex::INITIAL),
            ..Default::default()
        },
    );
    let mut entries = BTreeMap::from([
        (OplogIndex::INITIAL, OplogEntry::recovery_succeeded()),
        (
            OplogIndex::from_u64(2),
            OplogEntry::cancel_pending_invocation(key, None, None),
        ),
    ]);
    invocation_pair(&mut entries, 3, &test_invocation_id("later-one".into()));
    invocation_pair(&mut entries, 5, &test_invocation_id("later-two".into()));
    let status = crate::worker::status::update_status_with_new_entries(
        AgentMode::Durable,
        initial,
        entries,
        &golem_common::model::RetryConfig::default(),
    )
    .unwrap()
    .unwrap();

    assert_eq!(status.status, AgentStatus::Idle);
    assert!(!status.invocation_results.is_exact_complete());
    assert!(status.invocation_results.position(&key).is_none());
    assert!(status.invocation_results.might_contain(&key));
    let session = status.durable_stream_sessions.get(&key).unwrap();
    assert!(session.invocation_ended);
    assert!(session.invocation_result.is_none());
    assert!(status.has_pending_stream_session_completion());
    assert!(DefaultWorkerService::should_track_for_assignment_recovery(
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
    ) -> Result<OplogRetention, UnreadableOplog> {
        Ok(OplogRetention::FULL)
    }

    async fn delete(
        &self,
        _lifecycle: &mut OplogLifecycleGuard,
        _owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _fingerprint: golem_common::model::AgentFingerprint,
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
        _permit: &crate::services::oplog::ReadPermit,
        owned_agent_id: &OwnedAgentId,
        _agent_mode: AgentMode,
        _idx: OplogIndex,
        _n: u64,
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
        _permit: &crate::services::oplog::ReadPermit,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        _idx: OplogIndex,
        _n: u64,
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
        component_id: Some(golem_common::model::component::ComponentId(
            uuid::Uuid::nil(),
        )),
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
        owned_agent_id: stranded.clone(),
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

    // The worker's oplog answers; its cached status does not.
    let oplog = FakeOplogService {
        initial_entries: HashMap::from([(
            (stranded.clone(), AgentMode::Durable),
            test_create_entry(&stranded, AgentMode::Durable, stranded_member.fingerprint),
        )]),
        ..FakeOplogService::default()
    };
    let shard_service = Arc::new(ShardServiceDefault::new());
    shard_service.install_unexpiring(1, &HashMap::from([(ShardId::new(0), ShardEpoch(0))]));
    let service = DefaultWorkerService::new(
        Arc::new(FaultInjectingKeyValueStorage::new(storage, faults)),
        shard_service,
        Arc::new(oplog),
        Arc::new(IndexTestComponentService),
        Arc::new(GolemConfig::default()),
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

    let oplog = RetainedOplog::new().await;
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
        Arc::new(GolemConfig::default()),
    );
    let status = invocation_status(5, 0, &[], 0, DeletedRegions::new());
    let fingerprint = invocation_index_fingerprint();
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
                drain: Default::default(),
            })),
            TraceId::generate(),
            Vec::new(),
            Vec::new(),
            Default::default(),
            true,
            None,
        ),
    );
    entries.insert(
        OplogIndex::from_u64(5),
        OplogEntry::cancel_pending_invocation(key, None, None),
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
                drain: Default::default(),
            })),
            TraceId::generate(),
            Vec::new(),
            Vec::new(),
            Default::default(),
            true,
            None,
        ),
    );
    entries.insert(
        OplogIndex::from_u64(9),
        OplogEntry::cancel_pending_invocation(cancelled, None, None),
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
            ancestors_here: Default::default(),
            timestamp: Timestamp::now_utc(),
            not_before: None,
            oplog_index: OplogIndex::from_u64(8),
            idempotency_key: Some(cancelled),
            manual_update_target_revision: None,
            operation: None,
            caller_waits: true,
            creation_record: None,
            drain_deadline: None,
        }]
        .into(),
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
                drain: Default::default(),
            })),
            TraceId::generate(),
            Vec::new(),
            Vec::new(),
            Default::default(),
            true,
            None,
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
        OplogEntry::cancel_pending_invocation(first_cancelled, None, None),
    );
    entries.insert(
        OplogIndex::from_u64(7),
        OplogEntry::cancel_pending_invocation(second_cancelled, None, None),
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

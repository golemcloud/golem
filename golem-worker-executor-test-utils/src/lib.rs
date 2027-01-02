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

// `store_component_with` in `dsl_impl.rs` is an instrumented async fn whose
// layout needs more depth than rustc's default of 128. On rustc 1.98 the
// observed minimum is 129; 256 matches `golem-worker-executor-tests/tests/lib.rs`.
#![recursion_limit = "256"]

pub mod agent_deployments_service;
pub mod blob_storage_decorator;
pub mod callers;
pub mod checkpoint_server;
pub mod component_service;
pub mod component_service_outage;
pub mod component_writer;
pub mod creation_records;
pub mod dsl_impl;
pub mod emulated_registry_service;
pub mod emulated_worker_service;
pub mod executor_test;
pub mod invocation_session;
pub mod request_payload_outage;
pub mod restart;
pub mod rpc_decorator;
pub mod scheduler_storage_decorator;
pub mod snapshot_recovery_events;
pub mod standalone_tool;
pub mod stored_oplog_view;
pub mod tool_deployment;

pub use blob_storage_decorator::{
    BlobStorageDecorator, BlobStorageInner, DecoratedBlobStorage, WrappedBlobStorage,
};
pub use checkpoint_server::{
    CrashCheckpoint, CrashCheckpointServer, PromiseCheckpoint, PromiseCheckpointServer,
};
pub use component_service_outage::{ComponentServiceOutage, FetchGate};
pub use emulated_registry_service::EmulatedRegistryService;
pub use emulated_worker_service::{
    EmulatedWorkerService, RecordedCardTransfer, RemoteRpcEvidence, WorkerServiceOptions,
};
pub use executor_test::ExecutorTest;
pub use golem_test_framework::assert_worker_error;
pub use golem_test_framework::dsl::invocation_error::{InvocationError, InvocationErrorExt};
pub use golem_test_framework::dsl::invocation_session::{
    InvocationSession, InvocationSessionResultExt, InvocationStartBuilder, SessionOutcome,
    SessionTerminal, id_target, key_target, resume_attach, start_target_id, stream_reference,
};
pub use request_payload_outage::RequestPayloadOutage;
pub use restart::{Teardown, is_abandoned_checkpoint};
pub use rpc_decorator::{DecoratedRpc, RpcDecorator};
pub use snapshot_recovery_events::{
    SNAPSHOT_RECOVERY_TIMEOUT, assert_snapshot_recovery_failed, assert_snapshot_recovery_loaded,
    recovered_snapshot,
};
pub use stored_oplog_view::{InvocationCounts, StoredInvocationRecord, StoredOplogView};
pub use tool_deployment::ToolDeployment;

use self::agent_deployments_service::{
    ConfiguredRetryPoliciesEnvironmentStateService, DisabledEnvironmentStateService,
};
use self::component_writer::FileSystemComponentWriter;
use crate::component_service::ComponentServiceLocalFileSystem;
use anyhow::{Error, anyhow};
use async_trait::async_trait;

use golem_api_grpc::proto::golem::worker::awaited_rpc_relay_request;
use golem_api_grpc::proto::golem::workerexecutor::v1::worker_executor_client::WorkerExecutorClient;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    GetRunningWorkersMetadataRequest, get_running_workers_metadata_response,
};
use golem_common::base_model::InvocationCreationRecord;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::{AgentMode, AgentTypeName, ParsedAgentKey, ResolvedOwnerContext};
use golem_common::model::application::ApplicationId;
use golem_common::model::auth::{AccountRole, TokenSecret};
use golem_common::model::caller::Caller;
use golem_common::model::card::recipient::RecipientPattern;
use golem_common::model::card::{
    Card, CardId, CardManagedByRuntimeDerived, StoredCard, parse_permission_fields,
};
use golem_common::model::component::{ComponentId, ComponentRevision, PluginInstallationId};
use golem_common::model::durable_stream::{
    AttemptId, StreamExportForkAdmittedRecord, StreamSessionKey, StreamSessionRecord,
};
use golem_common::model::entity::{
    EntityInvocationScope, FilesystemCapability, InvocationExecutionMode, OwnerRuntime,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::golem_issuer::GolemIssuer;
use golem_common::model::invocation_context::{InvocationContextStack, SpanId};
use golem_common::model::oplog::{
    AgentError, DurableFunctionType, HostResponse, HostResponseEntityInvocation,
    HostResponseP3HttpClientConsumeBodyChunk, OplogEntry, OplogPayload, PayloadId, RawOplogPayload,
    SnapshotAssistedUpdateDetails, UpdateDescription, host_functions::HostFunctionName,
    types::ObjectMetadata, types::SerializableEntityBodyExecution,
    types::SerializableP3HttpBodyChunk,
};
use golem_common::model::regions::OplogRegion;
use golem_service_support::config::{DbSqliteConfig, RedisConfig};
mod oplog_fixture;
use golem_common::model::InterruptKind;
use golem_common::model::agent::{AgentConfigEntryDto, AgentMetadataDto};
use golem_common::model::plan::PlanId;
use golem_common::model::retry_policy::NamedRetryPolicy;
use golem_common::model::tool::ToolName;
use golem_common::model::{
    AgentFilter, AgentFingerprint, AgentId, AgentInvocationOutput, AgentStatusRecord,
    IdempotencyKey, OplogIndex, OwnedAgentId, RdbmsPoolKey, ShardAssignment, ShardDeliveryOutcome,
    ShardEpoch, ShardId, ShardLeaseRevision, TransactionId,
};
use golem_common::resource_runtime::ResourceTypeId;
use golem_common::schema::{FromSchema, SchemaValue, TypedSchemaValue};
use golem_service_base::clients::registry::RegistryService;
use golem_service_base::config::{BlobStorageConfig, LocalFileSystemBlobStorageConfig};
use golem_service_base::error::worker_executor::{GolemSpecificWasmTrap, WorkerExecutorError};
use golem_service_base::grpc::server::GrpcServerTlsConfig;
use golem_service_base::model::auth::{AuthCtx, UserAuthCtx};
use golem_service_base::model::component::Component;
use golem_service_base::service::compiled_component::{
    CompiledComponentServiceConfig, CompiledComponentServiceEnabledConfig,
    DefaultCompiledComponentService,
};
use golem_service_base::service::initial_agent_files::InitialAgentFilesService;
use golem_service_base::storage::blob::BlobStorage;
use golem_service_base::storage::blob::fs::FileSystemBlobStorage;
use golem_test_framework::components::redis::Redis;
use golem_test_framework::components::redis::spawned::SpawnedRedis;
use golem_test_framework::components::redis_monitor::RedisMonitor;
use golem_test_framework::components::redis_monitor::spawned::SpawnedRedisMonitor;
pub use golem_test_framework::dsl::PrecompiledComponent;
use golem_test_framework::dsl::{SETTLE_TIMEOUT, default_test_agent_initial_permissions, within};
use golem_worker_executor::durable_host::{
    DurableResourceLimiter, DurableWorkerCtx, DurableWorkerCtxView, PublicDurableWorkerState,
    SnapshotBoundaryBlocker,
};
use golem_worker_executor::model::{
    AgentConfig, ExecutionStatus, HydratedUpdate, LastError, TrapType,
};
use golem_worker_executor::native_tool::{
    NativeFileOptions, NativeToolAdapter, NativeToolCatalog, NativeToolRegistration,
};
use golem_worker_executor::preview2::golem::agent::host::{
    HostInvocation, HostWasmRpc, Invocation, WasmRpc,
};
use golem_worker_executor::resource_runtime::{ResourceStore, Uri};
use golem_worker_executor::services::HasWorker;
use golem_worker_executor::services::active_agents::memory_probe::{FixedProbe, MemoryProbe};
use golem_worker_executor::services::active_agents::{ActiveAgents, InvocationLoops};
use golem_worker_executor::services::agent_types::AgentTypesService;
use golem_worker_executor::services::agent_webhooks::AgentWebhooksService;
use golem_worker_executor::services::blob_store::{
    BlobStoreError, BlobStoreMutation, BlobStoreService, DefaultBlobStoreService,
};
use golem_worker_executor::services::card::{
    CardService, CardServiceDefault, CardState, NoopCardService, RuntimeCardCreation,
};
use golem_worker_executor::services::card_interest::CardInterestIndex;
use golem_worker_executor::services::component::ComponentService;
use golem_worker_executor::services::direct_invocation_auth::{
    DirectInvocationAuthService, NoOpDirectInvocationAuthService,
};
use golem_worker_executor::services::environment_state::EnvironmentStateService;
use golem_worker_executor::services::file_loader::FileLoader;

use golem_worker_executor::services::golem_config::{
    AgentTypesServiceConfig, AgentTypesServiceLocalConfig, EngineConfig,
    EnvironmentStateServiceConfig, GolemConfig, GrpcApiConfig, HttpClientConfig,
    IndexedStorageConfig, IndexedStorageKVStoreSqliteConfig, KeyValueStorageCacheConfig,
    KeyValueStorageConfig, KeyValueStorageInnerConfig, KeyValueStorageNamespaceRoutedConfig,
    MemoryConfig, OplogConfig, ResourceLimitsConfig, ResourceLimitsDisabledConfig,
    ResourceUsageMeteringConfig, SchedulerStorageConfig, SnapshotPolicy,
};

use golem_worker_executor::services::key_value::{DefaultKeyValueService, KeyValueService};
use golem_worker_executor::services::oplog::{
    CallTracking, CommitLevel, DurableStreamBatchBuilder, IndexedReservedStartBuilder, Oplog,
    OplogAddReceipt, OplogOps, OplogService, OrderedOplogStart, RawOplogPayloadDownloadError,
    ReservedRawStartBuilder, RetainedSnapshot, TEST_READ, UnreadableOplog,
};
use golem_worker_executor::services::promise::PromiseService;
use golem_worker_executor::services::quota::QuotaService;
use golem_worker_executor::services::rdbms::ignite::IgniteType;
use golem_worker_executor::services::rdbms::mysql::MysqlType;
use golem_worker_executor::services::rdbms::postgres::PostgresType;
use golem_worker_executor::services::rdbms::{
    DbResult, DbResultStream, DbTransaction, Rdbms, RdbmsService, RdbmsStatus,
    RdbmsTransactionStatus, RdbmsType,
};
use golem_worker_executor::services::resource_limits::{
    AtomicResourceEntry, ResourceLimits, ResourceLimitsDisabled,
};
use golem_worker_executor::services::rpc::{Rpc, RpcDemand, RpcError as ServiceRpcError};
use golem_worker_executor::services::scheduler::SchedulerService;
use golem_worker_executor::services::shard::{ShardService, ShardServiceDefault};
use golem_worker_executor::services::worker::WorkerService;
use golem_worker_executor::services::worker_enumeration::WorkerEnumerationService;
use golem_worker_executor::services::worker_event::WorkerEventService;
use golem_worker_executor::services::worker_fork::WorkerForkService;
use golem_worker_executor::services::worker_proxy::{RemoteWorkerProxy, WorkerProxy};
use golem_worker_executor::services::{
    HasActiveAgents, HasAll, HasComponentService, HasWorkerService, NoAdditionalDeps, rdbms,
};
use golem_worker_executor::storage::indexed::sqlite::SqliteIndexedStorage;
use golem_worker_executor::storage::indexed::{IndexedStorage, IndexedStorageNamespace};
use golem_worker_executor::storage::keyvalue::KeyValueStorage;
use golem_worker_executor::storage::scheduler::SchedulerStorage;
use golem_worker_executor::worker::target::ResolvedTarget;
use golem_worker_executor::worker::{
    InvocationFailureDecision, RetryDecision, Worker, WorkerDeletionHook,
};
pub use golem_worker_executor::workerctx::ReplayAdmissionStage;
use golem_worker_executor::workerctx::{
    CallCountManagement, EntityCallIdentity, EntityInvocationBodyHook, EntityInvocationManagement,
    ExternalOperations, FuelManagement, GuestCallEnd, InvocationContextManagement, InvocationHooks,
    InvocationManagement, LogEventEmitBehaviour, P3HttpBodyProducerHook, PreparedInstance,
    ResultRecordedAt, StatusManagement, UpdateManagement, WorkerCtx, WorkerFilesystemContext,
};
use golem_worker_executor::{
    Bootstrap, RunDetails, bootstrap_and_run_worker_executor, derive_disjoint_sqlite_config,
};
use prometheus::Registry;
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::{Debug, Formatter};
use std::future::Future;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, RwLock, Weak};
use std::time::Duration;
use tempfile::TempDir;
use tokio::runtime::Handle;
use tokio::task::JoinSet;
use tonic::transport::Channel;
use tonic_tracing_opentelemetry::middleware::client::OtelGrpcService;
use tower::ServiceBuilder;
use tracing::{Level, debug, info};
use uuid::{Uuid, uuid};
use wasmtime::component::{Resource, ResourceAny};
use wasmtime::{MemoryKind, ResourceLimiterAsync, Store};
use wasmtime_wasi::WasiView;

#[cfg(test)]
test_r::enable!();

mod executor_release;

/// A handle to either an owned `TempDir` (parent process) or a borrowed
/// on-disk path (worker process).
///
/// Phase 3.4 makes [`WorkerExecutorTestDependencies`] a `Hosted` test-dep:
/// the parent owns the live `TempDir`s and ships only their paths over to
/// worker subprocesses through the `HostedDep` descriptor. Workers must
/// **not** delete the parent's directories on drop. This wrapper exposes
/// the same `path()` API in both cases while constraining `Drop` to the
/// owner.
pub enum TestTempDir {
    /// Parent-owned: dropping this also removes the underlying directory.
    Owned(TempDir),
    /// Worker-borrowed: dropping this does NOT remove the underlying
    /// directory. Lifetime is controlled by whichever process holds the
    /// matching `Owned` value.
    Borrowed(PathBuf),
}

impl TestTempDir {
    pub fn path(&self) -> &Path {
        match self {
            Self::Owned(td) => td.path(),
            Self::Borrowed(p) => p.as_path(),
        }
    }
}

impl Debug for TestTempDir {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "TestTempDir({:?})", self.path())
    }
}

/// Defines a `#[test_dep(scope = Shared)]` function that pre-warms the analysis cache for a
/// test component during test-r dependency initialization.
///
/// Usage: `test_component!(function_name, "tag_name", "wasm_file_name", "package:name");`
///
/// Each invocation must use a unique `tag_name` because test-r identifies deps
/// of the same type by their tag. The tag is also used in test function parameters
/// via `#[tagged_as("tag_name")] param: &PrecompiledComponent`.
#[macro_export]
macro_rules! test_component {
    ($fn_name:ident, $tag:expr, $wasm_name:expr, $package_name:expr) => {
        #[test_dep(scope = Shared, tagged_as = $tag, label("golem.wasm", $wasm_name))]
        pub async fn $fn_name(deps: &WorkerExecutorTestDependencies) -> PrecompiledComponent {
            tracing::info!(
                "Pre-compiling test component '{}' (package: '{}')",
                $wasm_name,
                $package_name
            );
            let wasm_path = deps
                .component_directory
                .join(format!("{}.wasm", $wasm_name));
            deps.component_writer
                .warm_cache(&wasm_path)
                .await
                .expect(concat!("Failed to warm cache for component ", $wasm_name));
            tracing::info!(
                "Pre-compiled test component '{}' (package: '{}') successfully",
                $wasm_name,
                $package_name
            );
            PrecompiledComponent::new($wasm_name, $package_name)
        }
    };
}

#[derive(Clone)]
pub struct WorkerExecutorTestDependencies {
    pub redis: Arc<dyn Redis>,
    pub redis_monitor: Arc<dyn RedisMonitor>,
    pub component_writer: Arc<FileSystemComponentWriter>,
    pub initial_agent_files_service: Arc<InitialAgentFilesService>,
    pub component_directory: PathBuf,
    pub component_temp_directory: Arc<TestTempDir>,
    pub component_service_directory: PathBuf,
    data_dir: Arc<TestTempDir>,
}

impl Debug for WorkerExecutorTestDependencies {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "WorkerExecutorTestDependencies")
    }
}

/// Wire format for the [`HostedDep`] descriptor of
/// [`WorkerExecutorTestDependencies`].
///
/// The parent serialises this once after constructing the live owner;
/// each spawned worker subprocess deserialises it and reconstructs an
/// equivalent struct whose handles attach to the parent's resources
/// (already-running Redis, on-disk caches, etc.) instead of spawning new
/// ones. See [`WorkerExecutorTestDependencies::from_descriptor`] for the
/// reconstruction logic.
#[derive(serde::Serialize, serde::Deserialize)]
struct WorkerExecutorTestDependenciesDescriptor {
    redis_host: String,
    redis_port: u16,
    redis_prefix: String,
    blob_storage_root: PathBuf,
    component_directory: PathBuf,
    component_service_directory: PathBuf,
    component_temp_directory: PathBuf,
    data_dir_path: PathBuf,
}

impl WorkerExecutorTestDependencies {
    pub fn blob_storage_root(&self) -> PathBuf {
        self.data_dir.path().join("blobs")
    }

    pub async fn new() -> Self {
        // The AWS SDK crates transitively pull in both aws-lc-rs and ring as rustls backends,
        // so rustls cannot pick one automatically. Install ring as the process default; ignore
        // the error if another test in the same process already installed a provider.
        let _ = rustls::crypto::ring::default_provider().install_default();

        let config = golem_test_framework::config::EnvBasedTestDependenciesConfig::new();
        let redis: Arc<dyn Redis> = Arc::new(SpawnedRedis::new(
            config.redis_port,
            config.redis_key_prefix,
            Level::INFO,
            Level::ERROR,
        ));
        let redis_monitor: Arc<dyn RedisMonitor> = Arc::new(SpawnedRedisMonitor::new(
            redis.clone(),
            Level::TRACE,
            Level::ERROR,
        ));

        let data_dir = TempDir::new().unwrap();
        let blob_storage_root = data_dir.path().join("blobs");
        let component_service_directory = data_dir.path().join("components");

        let blob_storage = Arc::new(
            FileSystemBlobStorage::new(&blob_storage_root)
                .await
                .unwrap(),
        );

        let initial_agent_files_service =
            Arc::new(InitialAgentFilesService::new(blob_storage.clone()));

        let component_directory = Path::new("../test-components").to_path_buf();

        let component_writer: Arc<FileSystemComponentWriter> =
            Arc::new(FileSystemComponentWriter::new(&component_service_directory).await);

        // `FileSystemComponentWriter::new` `remove_dir_all`s the root and
        // then only re-creates subdirectories lazily on the first component
        // write. The `HostedDep::descriptor` impl below eagerly
        // canonicalises `component_service_directory`, so we materialise
        // the empty root here to keep `descriptor()` valid even before any
        // test has written a component.
        tokio::fs::create_dir_all(&component_service_directory)
            .await
            .unwrap();

        Self {
            redis,
            redis_monitor,
            component_directory,
            component_service_directory,
            component_writer,
            initial_agent_files_service: initial_agent_files_service.clone(),
            component_temp_directory: Arc::new(TestTempDir::Owned(TempDir::new().unwrap())),
            data_dir: Arc::new(TestTempDir::Owned(data_dir)),
        }
    }
}

impl test_r::core::HostedDep for WorkerExecutorTestDependencies {
    fn descriptor(&self) -> Vec<u8> {
        // Canonicalize every on-disk path before shipping it to workers:
        // worker subprocesses may run with a different cwd than the parent
        // (e.g. the runner's stamping), so the descriptor must not contain
        // relative paths like `../test-components` (Phase 3.4 hardening
        // from the oracle review).
        fn canonical(path: &Path) -> PathBuf {
            std::fs::canonicalize(path).unwrap_or_else(|e| {
                panic!(
                    "WorkerExecutorTestDependencies::descriptor: \
                     cannot canonicalize {path:?}: {e}"
                )
            })
        }

        let descriptor = WorkerExecutorTestDependenciesDescriptor {
            redis_host: self.redis.private_host().to_string(),
            redis_port: self.redis.private_port(),
            redis_prefix: self.redis.prefix().to_string(),
            blob_storage_root: canonical(&self.blob_storage_root()),
            component_directory: canonical(&self.component_directory),
            component_service_directory: canonical(&self.component_service_directory),
            component_temp_directory: canonical(self.component_temp_directory.path()),
            data_dir_path: canonical(self.data_dir.path()),
        };
        serde_json::to_vec(&descriptor)
            .expect("serializing WorkerExecutorTestDependenciesDescriptor must not fail")
    }

    fn from_descriptor(bytes: &[u8]) -> Self {
        // `new()` installs the rustls CryptoProvider on the parent, but worker
        // subprocesses created by test-r reconstruct the dep via
        // `from_descriptor` and so never run `new()`. Without a process-level
        // CryptoProvider, `HttpConnectionPool::new` (called from the executor
        // bootstrap in every test) panics because the AWS SDK transitively
        // enables both `aws-lc-rs` and `ring` rustls backends and rustls
        // refuses to auto-pick one. Install ring here as well; the result is
        // ignored if another `from_descriptor` call has already installed it
        // in this worker process.
        let _ = rustls::crypto::ring::default_provider().install_default();

        let descriptor: WorkerExecutorTestDependenciesDescriptor = serde_json::from_slice(bytes)
            .expect("deserializing WorkerExecutorTestDependenciesDescriptor must not fail");

        let redis: Arc<dyn Redis> = Arc::new(
            golem_test_framework::components::redis::provided::ProvidedRedis::new(
                descriptor.redis_host,
                descriptor.redis_port,
                descriptor.redis_prefix,
            ),
        );
        let redis_monitor: Arc<dyn RedisMonitor> = Arc::new(
            golem_test_framework::components::redis_monitor::provided::ProvidedRedisMonitor::new(),
        );

        // Worker side: attach to the parent's on-disk blob storage without
        // touching its layout. `FileSystemBlobStorage::attach_existing` is
        // sync (the parent already created the directory tree).
        let blob_storage = Arc::new(
            FileSystemBlobStorage::attach_existing(&descriptor.blob_storage_root)
                .expect("attach to parent-prepared blob storage"),
        );
        let initial_agent_files_service =
            Arc::new(InitialAgentFilesService::new(blob_storage.clone()));

        // Worker side: do NOT call `FileSystemComponentWriter::new` here —
        // it would `remove_dir_all` the parent's already-warmed component
        // store. Use `attach_existing` to reuse the parent's on-disk cache.
        let component_writer: Arc<FileSystemComponentWriter> = Arc::new(
            FileSystemComponentWriter::attach_existing(&descriptor.component_service_directory),
        );

        Self {
            redis,
            redis_monitor,
            component_directory: descriptor.component_directory,
            component_service_directory: descriptor.component_service_directory,
            component_writer,
            initial_agent_files_service,
            component_temp_directory: Arc::new(TestTempDir::Borrowed(
                descriptor.component_temp_directory,
            )),
            data_dir: Arc::new(TestTempDir::Borrowed(descriptor.data_dir_path)),
        }
    }
}

#[cfg(test)]
mod hosted_descriptor_tests {
    use super::*;
    use test_r::core::HostedDep;
    use test_r::test;

    /// Phase 3.4 regression: when a worker reconstructs
    /// `WorkerExecutorTestDependencies` via `HostedDep::from_descriptor`
    /// and the resulting struct is dropped, the parent's TempDirs must
    /// survive. Dropping a borrowed `TestTempDir` is a no-op by
    /// construction; this test pins that invariant.
    #[test]
    fn worker_side_drop_does_not_delete_parent_temp_dirs() {
        // Stand in for the parent's data + component-temp directories.
        let parent_data = TempDir::new().unwrap();
        let parent_component_temp = TempDir::new().unwrap();
        let blob_storage_root = parent_data.path().join("blobs");
        let component_service_directory = parent_data.path().join("components");
        std::fs::create_dir_all(&blob_storage_root).unwrap();
        std::fs::create_dir_all(&component_service_directory).unwrap();

        let descriptor = WorkerExecutorTestDependenciesDescriptor {
            redis_host: "localhost".to_string(),
            redis_port: 6379,
            redis_prefix: "".to_string(),
            blob_storage_root: blob_storage_root.clone(),
            component_directory: Path::new("../test-components").to_path_buf(),
            component_service_directory: component_service_directory.clone(),
            component_temp_directory: parent_component_temp.path().to_path_buf(),
            data_dir_path: parent_data.path().to_path_buf(),
        };
        let bytes = serde_json::to_vec(&descriptor).unwrap();

        // Worker reconstructs and immediately drops.
        {
            let worker = WorkerExecutorTestDependencies::from_descriptor(&bytes);
            // Borrowed temp-dir wrappers must point at the parent paths.
            assert_eq!(worker.data_dir.path(), parent_data.path());
            assert_eq!(
                worker.component_temp_directory.path(),
                parent_component_temp.path()
            );
            assert_eq!(worker.blob_storage_root(), blob_storage_root);
            drop(worker);
        }

        // After the worker handle drops, the parent's directories must
        // still exist — Borrowed must not delete on drop.
        assert!(parent_data.path().exists(), "parent data_dir was removed");
        assert!(
            parent_component_temp.path().exists(),
            "parent component_temp_directory was removed"
        );
        assert!(
            blob_storage_root.exists(),
            "parent blob storage root was removed"
        );
        assert!(
            component_service_directory.exists(),
            "parent component service directory was removed"
        );
    }

    /// Phase 3.4 regression: `from_descriptor` must NOT call
    /// `FileSystemComponentWriter::new()` because that would
    /// `remove_dir_all` the parent's already-warmed component cache.
    #[test]
    fn worker_side_attach_does_not_destroy_component_service_directory() {
        let parent_data = TempDir::new().unwrap();
        let blob_storage_root = parent_data.path().join("blobs");
        let component_service_directory = parent_data.path().join("components");
        std::fs::create_dir_all(&blob_storage_root).unwrap();
        std::fs::create_dir_all(&component_service_directory).unwrap();

        // Sentinel file written by the "parent" warm-cache step.
        let sentinel = component_service_directory.join("warmed.txt");
        std::fs::write(&sentinel, b"warmed").unwrap();

        let descriptor = WorkerExecutorTestDependenciesDescriptor {
            redis_host: "localhost".to_string(),
            redis_port: 6379,
            redis_prefix: "".to_string(),
            blob_storage_root,
            component_directory: Path::new("../test-components").to_path_buf(),
            component_service_directory: component_service_directory.clone(),
            component_temp_directory: parent_data.path().join("ctemp"),
            data_dir_path: parent_data.path().to_path_buf(),
        };
        std::fs::create_dir_all(&descriptor.component_temp_directory).unwrap();
        let bytes = serde_json::to_vec(&descriptor).unwrap();

        let _worker = WorkerExecutorTestDependencies::from_descriptor(&bytes);
        // Sentinel must survive worker-side attach. If `from_descriptor`
        // ever switches back to calling `FileSystemComponentWriter::new`,
        // this assertion will fire because `new` deletes the root.
        assert!(
            sentinel.exists(),
            "worker-side attach destroyed the parent's component cache"
        );
    }

    /// Phase 3.4 hardening (oracle review): the worker-side
    /// `FileSystemComponentWriter::attach_existing` must fail fast if the
    /// parent-prepared directory does not exist, instead of silently
    /// creating a fresh per-worker store on first write.
    #[test]
    fn attach_existing_fails_fast_when_component_dir_missing() {
        use crate::component_writer::FileSystemComponentWriter;

        let parent_data = TempDir::new().unwrap();
        let missing = parent_data.path().join("never-prepared");

        let result = std::panic::catch_unwind(|| {
            FileSystemComponentWriter::attach_existing(&missing);
        });
        assert!(
            result.is_err(),
            "attach_existing must panic when {missing:?} does not exist"
        );
    }
}

type PrimaryContextProbe = Box<
    dyn for<'a> FnOnce(
            &'a mut DurableWorkerCtx<TestWorkerCtx>,
        ) -> futures::future::BoxFuture<'a, Result<(), WorkerExecutorError>>
        + Send,
>;

type InstancePreparationProbe = Box<
    dyn for<'a> FnOnce(
            &'a mut Store<TestWorkerCtx>,
        ) -> futures::future::BoxFuture<'a, Result<(), WorkerExecutorError>>
        + Send,
>;

#[derive(Clone)]
pub struct TestWorkerExecutor {
    _join_set: Arc<JoinSet<anyhow::Result<()>>>,
    /// Holds the `RunDetails` to keep the shutdown token (and epoch thread)
    /// alive for the duration of the test. Dropping this triggers the
    /// graph-wide shutdown signal.
    _run_details: Arc<RunDetails>,
    pub deps: WorkerExecutorTestDependencies,
    pub client: WorkerExecutorClient<OtelGrpcService<Channel>>,
    pub context: TestContext,
    /// Same `AdditionalTestDeps` instance that the worker context received via
    /// `Bootstrap::create_additional_deps`. Tests use it to evict a worker's
    /// wasmtime instance while keeping the `Worker` shell (and its read-only
    /// cache) alive, and to read per-agent instance load counts.
    additional_test_deps: AdditionalTestDeps,
    services: Option<golem_worker_executor::services::All<TestWorkerCtx>>,
    production_active_agents:
        Option<Arc<ActiveAgents<golem_worker_executor::workerctx::default::Context>>>,
    /// The oplog service of an executor that runs the production worker context, which has no
    /// test service graph.
    production_oplog: Option<Arc<dyn golem_worker_executor::services::oplog::OplogService>>,
    concurrent_resource_entry: Option<Arc<AtomicResourceEntry>>,
    leak_detector: std::sync::Weak<()>,
    caller: Option<AuthCtx>,
    /// The start function that created this executor, which `restart` calls again.
    started_with: Option<restart::StartedWith>,
    requester: Option<Caller>,
}

impl TestWorkerExecutor {
    /// The port the executor's gRPC API listens on.
    pub fn grpc_port(&self) -> u16 {
        self._run_details.grpc_port
    }

    /// The executor's shutdown signal, for connections owned by an in-process fixture.
    pub fn shutdown_token(&self) -> tokio_util::sync::CancellationToken {
        self._run_details.shutdown.token()
    }

    /// Exercises executor-internal external-tool admission without introducing a public transport.
    /// Resolves only an already-persisted owner, including when it is cold after an executor
    /// restart; unlike ordinary invocation ingress, this cannot create a missing owner.
    pub async fn invoke_external_tool(
        &self,
        agent_id: &AgentId,
        expected_fingerprint: AgentFingerprint,
        idempotency_key: IdempotencyKey,
        tool_name: ToolName,
        command_path: Vec<String>,
        input: TypedSchemaValue,
        invocation_context: InvocationContextStack,
        caller: Caller,
        scope_card: Option<golem_common::model::card::ScopeCard>,
    ) -> Result<AgentInvocationOutput, WorkerExecutorError> {
        self.invoke_external_tool_in_environment(
            self.context.default_environment_id,
            agent_id,
            expected_fingerprint,
            idempotency_key,
            tool_name,
            command_path,
            input,
            invocation_context,
            caller,
            scope_card,
        )
        .await
    }

    pub async fn invoke_external_tool_in_environment(
        &self,
        environment_id: EnvironmentId,
        agent_id: &AgentId,
        expected_fingerprint: AgentFingerprint,
        idempotency_key: IdempotencyKey,
        tool_name: ToolName,
        command_path: Vec<String>,
        input: TypedSchemaValue,
        invocation_context: InvocationContextStack,
        caller: Caller,
        scope_card: Option<golem_common::model::card::ScopeCard>,
    ) -> Result<AgentInvocationOutput, WorkerExecutorError> {
        self.invoke_external_tool_with_env_overlay(
            environment_id,
            agent_id,
            expected_fingerprint,
            idempotency_key,
            tool_name,
            command_path,
            input,
            invocation_context,
            caller,
            scope_card,
            Default::default(),
        )
        .await
    }

    /// Starts an external tool invocation on an existing agent with an env overlay.
    pub async fn invoke_external_tool_with_env_overlay(
        &self,
        environment_id: EnvironmentId,
        agent_id: &AgentId,
        expected_fingerprint: AgentFingerprint,
        idempotency_key: IdempotencyKey,
        tool_name: ToolName,
        command_path: Vec<String>,
        input: TypedSchemaValue,
        invocation_context: InvocationContextStack,
        caller: Caller,
        scope_card: Option<golem_common::model::card::ScopeCard>,
        env_overlay: golem_common::model::entity::EnvOverlay,
    ) -> Result<AgentInvocationOutput, WorkerExecutorError> {
        let services = self
            .services
            .as_ref()
            .expect("test service graph is captured");
        let owned_agent_id = OwnedAgentId::new(environment_id, agent_id);
        let worker = Worker::get_exact_existing_suspended(services, &owned_agent_id).await?;
        let invocation_id = golem_common::model::InvocationRequestKey::Internal(idempotency_key)
            .finalize(
                *agent_id,
                expected_fingerprint,
                &golem_common::model::InvocationOperation::tool_operation(
                    &tool_name,
                    &command_path,
                ),
            )
            .id();
        worker
            .invoke_external_tool(
                expected_fingerprint,
                invocation_id,
                tool_name,
                command_path,
                input,
                invocation_context,
                caller,
                scope_card,
                env_overlay,
                Some(self.auth_ctx().request_authority()),
            )
            .await
    }

    /// Waits for every executor task to exit. The first panic of a test process reads the symbols
    /// of the whole test binary for its backtrace, so a task that panics can exit late.
    pub async fn shutdown_and_wait_for_invocation_loops(&self) -> anyhow::Result<()> {
        self._run_details.shutdown.cancel();
        tokio::time::timeout(
            SETTLE_TIMEOUT,
            self._run_details.invocation_loops.wait_for_exit(),
        )
        .await
        .map_err(|_| {
            anyhow!(
                "executor tasks did not retire within {SETTLE_TIMEOUT:?}: {}",
                self._run_details.invocation_loops.describe_pending_exit()
            )
        })?
        .map_err(anyhow::Error::msg)?;
        let grace = golem_worker_executor::services::shutdown::SHUTDOWN_GRACE;
        anyhow::ensure!(
            self._run_details.shutdown.wait_for_tracked(grace).await,
            "executor shutdown cleanup did not finish within {grace:?}"
        );
        Ok(())
    }

    pub async fn remove_cached_status(&self, agent_id: &AgentId) -> anyhow::Result<()> {
        let fingerprint = self.agent_fingerprint(agent_id).await?;
        self.services
            .as_ref()
            .expect("test service graph is captured")
            .worker_service()
            .remove_cached_status(
                &OwnedAgentId::new(self.context.default_environment_id, agent_id),
                fingerprint,
            )
            .await?;
        Ok(())
    }

    /// The fingerprint of the current incarnation of a durable agent, read from its `Create`
    /// entry.
    pub async fn agent_fingerprint(&self, agent_id: &AgentId) -> anyhow::Result<AgentFingerprint> {
        use golem_worker_executor::services::HasOplogService;

        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let create = self
            .services
            .as_ref()
            .expect("test service graph is captured")
            .oplog_service()
            .read_exact(
                TEST_READ,
                &owned_agent_id,
                AgentMode::Durable,
                OplogIndex::INITIAL,
                1,
            )
            .await?
            .remove(&OplogIndex::INITIAL)
            .ok_or_else(|| anyhow!("agent create entry is missing: {owned_agent_id}"))?;
        let OplogEntry::Create { parameters, .. } = create else {
            return Err(anyhow!("first oplog entry is not create: {owned_agent_id}"));
        };
        Ok(AgentFingerprint(parameters.instance_id))
    }

    /// The number of captures of agent filesystems on this executor with the metric label
    /// `outcome`, such as `unchanged`. The metric counts the captures of every executor of the
    /// process; this counts this executor only.
    pub fn filesystem_captures(&self, outcome: &str) -> u64 {
        use golem_worker_executor::services::HasAgentFilesystemSnapshots;

        self.services
            .as_ref()
            .expect("test service graph is captured")
            .agent_filesystem_snapshots()
            .captures(outcome)
    }

    /// The callers that the durable agent recorded, in oplog order: one row per `Create` entry
    /// (named `create`), per pending invocation (named `pending <name>`), per started invocation
    /// (named after the invocation) and per tool or middleware invocation that the agent's code
    /// started (named `entity <tool or middleware name>`). Rows of invocations without a caller
    /// are left out.
    pub async fn recorded_callers(&self, agent_id: &AgentId) -> Vec<(String, Caller)> {
        use golem_worker_executor::services::HasOplogService;

        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let oplog = match (&self.services, &self.production_oplog) {
            (Some(services), _) => services.oplog_service(),
            (None, Some(oplog)) => Arc::clone(oplog),
            (None, None) => panic!("the executor has no captured oplog service"),
        };
        let mut rows = Vec::new();
        for entry in self.stored_oplog(agent_id).await {
            let (prefix, operation, payload) = match entry {
                OplogEntry::Create { parameters, .. } => {
                    rows.push(("create".to_string(), parameters.create_request.caller));
                    continue;
                }
                OplogEntry::PendingAgentInvocation {
                    operation, payload, ..
                } => ("pending ", operation, payload),
                OplogEntry::AgentInvocationStarted {
                    operation, payload, ..
                } => ("", operation, payload),
                OplogEntry::Start {
                    function_name,
                    request: Some(request),
                    ..
                } if function_name.to_string() == "golem::entity::invoke" => {
                    let request: golem_common::model::oplog::HostRequest = match request {
                        OplogPayload::Inline(value) => *value,
                        OplogPayload::SerializedInline { bytes, .. } => {
                            golem_common::serialization::decode(&bytes)
                                .expect("the stored entity request decodes")
                        }
                        OplogPayload::External {
                            payload_id,
                            md5_hash,
                            ..
                        } => golem_common::serialization::decode(
                            &oplog
                                .download_raw_payload(
                                    &owned_agent_id,
                                    AgentMode::Durable,
                                    payload_id,
                                    md5_hash,
                                )
                                .await
                                .expect("the stored entity request downloads"),
                        )
                        .expect("the stored entity request decodes"),
                    };
                    let golem_common::model::oplog::HostRequest::EntityInvocation(request) =
                        request
                    else {
                        panic!("an entity invocation Start holds an entity invocation request")
                    };
                    let metadata: golem_common::model::entity::EntityInvocationRequest =
                        desert_rust::deserialize(&request.metadata)
                            .expect("the entity invocation metadata decodes");
                    rows.push((
                        format!("entity {}", metadata.entity.name()),
                        metadata.caller,
                    ));
                    continue;
                }
                _ => continue,
            };
            let stored: golem_common::model::StoredAgentInvocationPayload = match payload {
                OplogPayload::Inline(value) => *value,
                OplogPayload::SerializedInline { bytes, .. } => {
                    golem_common::serialization::decode(&bytes)
                        .expect("the stored invocation payload decodes")
                }
                OplogPayload::External {
                    payload_id,
                    md5_hash,
                    ..
                } => golem_common::serialization::decode(
                    &oplog
                        .download_raw_payload(
                            &owned_agent_id,
                            AgentMode::Durable,
                            payload_id,
                            md5_hash,
                        )
                        .await
                        .expect("the stored invocation payload downloads"),
                )
                .expect("the stored invocation payload decodes"),
            };
            let invocation = stored
                .with_operation(*operation)
                .expect("the stored invocation payload matches its operation");
            use golem_common::model::AgentInvocationPayload as Payload;
            let (name, caller) = match invocation {
                Payload::AgentInitialization { caller, .. } => ("initialize".to_string(), caller),
                Payload::AgentMethod {
                    method_name,
                    caller,
                    ..
                } => (method_name, caller),
                Payload::ExternalTool {
                    tool_name,
                    command_path,
                    caller,
                    ..
                } => (format!("{tool_name}:{}", command_path.join("/")), caller),
                Payload::LoadSnapshot { caller, .. } => ("load-snapshot".to_string(), caller),
                Payload::SaveSnapshot { caller } => ("save-snapshot".to_string(), caller),
                Payload::ProcessOplogEntries { caller, .. } => {
                    ("process-oplog-entries".to_string(), caller)
                }
                Payload::WebhookDelivery { caller, .. } => ("webhook-delivery".to_string(), caller),
                Payload::ManualUpdate { .. } => continue,
            };
            rows.push((format!("{prefix}{name}"), caller));
        }
        rows
    }

    /// Reads the stored oplog of the durable agent from the oplog service. It does not ask the
    /// executor, so it works when the shard of the agent is no longer assigned here. It works with
    /// the test worker context and with the production worker context.
    pub async fn stored_oplog(&self, agent_id: &AgentId) -> Vec<OplogEntry> {
        self.stored_oplog_in_mode(agent_id, AgentMode::Durable)
            .await
    }

    /// The stored oplog of an agent of `agent_mode`, which selects the storage the entries are in.
    pub async fn stored_oplog_in_mode(
        &self,
        agent_id: &AgentId,
        agent_mode: AgentMode,
    ) -> Vec<OplogEntry> {
        use golem_worker_executor::services::HasOplogService;

        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let oplog = match (&self.services, &self.production_oplog) {
            (Some(services), _) => services.oplog_service(),
            (None, Some(oplog)) => Arc::clone(oplog),
            (None, None) => panic!("the executor has no captured oplog service"),
        };
        let last = oplog
            .get_last_index(&owned_agent_id, agent_mode)
            .await
            .expect("the oplog of the test agent reads");
        oplog
            .read_exact(
                TEST_READ,
                &owned_agent_id,
                agent_mode,
                OplogIndex::INITIAL,
                last.as_u64(),
            )
            .await
            .expect("the oplog of the test agent reads")
            .into_values()
            .collect()
    }

    pub async fn stored_payload<T>(
        &self,
        agent_id: &AgentId,
        payload: OplogPayload<T>,
    ) -> anyhow::Result<T>
    where
        T: desert_rust::BinaryCodec + std::fmt::Debug + Clone + PartialEq + Send + Sync + 'static,
    {
        use golem_worker_executor::services::{HasOplogService, oplog::OplogServiceOps};
        let service = match (&self.services, &self.production_oplog) {
            (Some(services), _) => services.oplog_service(),
            (None, Some(oplog)) => Arc::clone(oplog),
            (None, None) => panic!("the executor has no captured oplog service"),
        };
        Ok(service
            .download_payload(
                &OwnedAgentId::new(self.context.default_environment_id, agent_id),
                AgentMode::Durable,
                payload,
            )
            .await?)
    }

    pub async fn export_fork_admission_records(
        &self,
        agent_id: &AgentId,
    ) -> anyhow::Result<Vec<StreamExportForkAdmittedRecord>> {
        Ok(self
            .stored_stream_session_records(agent_id)
            .await?
            .into_iter()
            .filter_map(|record| match record {
                StreamSessionRecord::ExportForkAdmitted(record) => Some(record),
                _ => None,
            })
            .collect())
    }

    /// The durable agent's stream-session records, read from oplog storage. Unlike the oplog API,
    /// this also reads the oplog of an agent whose shard this executor no longer owns.
    pub async fn stored_stream_session_records(
        &self,
        agent_id: &AgentId,
    ) -> anyhow::Result<Vec<StreamSessionRecord>> {
        use golem_worker_executor::services::HasOplogService;
        use golem_worker_executor::services::oplog::OplogServiceOps;

        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let oplog = self
            .services
            .as_ref()
            .expect("test service graph is captured")
            .oplog_service();
        let entries = oplog
            .read_exact(
                TEST_READ,
                &owned_agent_id,
                AgentMode::Durable,
                OplogIndex::INITIAL,
                oplog
                    .get_last_index(&owned_agent_id, AgentMode::Durable)
                    .await?
                    .as_u64(),
            )
            .await?;
        let mut records = Vec::new();
        for entry in entries.into_values() {
            if let OplogEntry::StreamSession { record, .. } = entry {
                records.push(
                    oplog
                        .download_payload(&owned_agent_id, AgentMode::Durable, record)
                        .await
                        .map_err(Error::msg)?,
                );
            }
        }
        Ok(records)
    }

    /// The stream session records of the agent's public oplog, in oplog order. A record that does
    /// not decode is skipped.
    pub async fn stream_session_records(
        &self,
        agent_id: &OwnedAgentId,
    ) -> anyhow::Result<Vec<StreamSessionRecord>> {
        Ok(
            golem_test_framework::dsl::TestDsl::get_oplog(self, agent_id, OplogIndex::INITIAL)
                .await?
                .iter()
                .filter_map(|entry| {
                    let golem_common::model::oplog::PublicOplogEntry::StreamSession(session) =
                        &entry.entry
                    else {
                        return None;
                    };
                    StreamSessionRecord::from_value(session.record.value()).ok()
                })
                .collect(),
        )
    }

    pub async fn export_fork_admissions(
        &self,
        agent_id: &AgentId,
    ) -> anyhow::Result<golem_common::model::ExportForkAdmissions> {
        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let (worker, _response_lease) = Worker::find_durable_stream_worker(
            self.services
                .as_ref()
                .expect("test service graph is captured"),
            &owned_agent_id,
        )
        .await
        .map_err(|error| anyhow!("{error:?}"))?
        .ok_or_else(|| anyhow!("worker does not exist: {owned_agent_id}"))?;
        Ok(worker
            .get_last_known_status()
            .await
            .export_fork_admissions
            .clone())
    }

    pub async fn acquire_account_concurrent_agent_permit(
        &self,
        agent_id: AgentId,
    ) -> golem_worker_executor::services::active_agents::ConcurrentAgentPermit {
        let active_agents = self
            .production_active_agents
            .as_ref()
            .expect("executor was not started with production active agents");
        let resource_entry = self
            .concurrent_resource_entry
            .as_ref()
            .expect("executor has no concurrent resource entry");
        active_agents
            .register_account_concurrency(self.context.account_id, resource_entry.clone())
            .await
            .acquire(agent_id)
            .await
    }

    pub fn native_test_helper_effect_count(&self) -> usize {
        self.additional_test_deps
            .native_test_helper_effects
            .load(Ordering::SeqCst)
    }

    pub fn native_test_effect_count(&self) -> usize {
        self.additional_test_deps
            .native_test_effects
            .load(Ordering::SeqCst)
    }

    /// Returns a weak reference that can be used to verify that the
    /// service graph (`All`) was properly deallocated after the executor
    /// is dropped. If `upgrade()` returns `Some`, services have leaked.
    pub fn leak_detector(&self) -> std::sync::Weak<()> {
        self.leak_detector.clone()
    }

    /// Removes the agents from the cache of the executor, drops the executor, and waits until
    /// its service graph and tracked shutdown cleanup are released, for at most 30 seconds.
    /// Cached agents retain the graph. Dropping the executor only asks its tasks to stop.
    /// A test calls this before a replacement starts so that the old executor cannot retain
    /// the exclusive lock of a managed XFS root or remove the replacement's directories.
    pub async fn release(self) -> anyhow::Result<()> {
        let released = self.leak_detector();
        let shutdown = self._run_details.shutdown.clone();
        let invocation_loops = self._run_details.invocation_loops.clone();
        if let Some(services) = &self.services {
            remove_cached_agents(&services.active_agents()).await?;
        }
        if let Some(active_agents) = &self.production_active_agents {
            remove_cached_agents(active_agents).await?;
        }
        drop(self);
        executor_release::wait_for_release(&shutdown, &invocation_loops, released).await
    }

    /// A handle to the same executor whose DSL calls authenticate as `caller` instead of the
    /// test account, and so derive their invocation IDs in the caller's idempotency scope.
    pub fn as_caller(&self, caller: AuthCtx) -> Self {
        Self {
            caller: Some(caller),
            ..self.clone()
        }
    }

    /// The same executor, whose management controls (interrupt, resume, revert, cancel and update)
    /// carry `requester` as their caller instead of the anonymous caller.
    pub fn as_requester(&self, requester: Caller) -> Self {
        Self {
            requester: Some(requester),
            ..self.clone()
        }
    }

    /// The caller that the management controls of this executor handle carry.
    pub fn requester(&self) -> Caller {
        self.requester.clone().unwrap_or_else(Caller::anonymous)
    }

    pub fn auth_ctx(&self) -> AuthCtx {
        if let Some(caller) = &self.caller {
            return caller.clone();
        }
        AuthCtx::User(UserAuthCtx {
            account_id: self.context.account_id,
            account_email: golem_common::model::account::AccountEmail::new("test@golem"),
            account_plan_id: self.context.account_plan_id,
            account_roles: self.context.account_roles.clone(),
            effective_surface: golem_common::model::card::EffectiveSurface {
                source_card_ids: Vec::new(),
                lower: Vec::new(),
                upper: Vec::new(),
            },
            delegation_surface: None,
            authenticated_by: None,
        })
    }

    /// The caller scope of the idempotency keys of this executor's DSL requests: the scope that
    /// the worker service gives a REST request with this authority, which is the scope of the
    /// account's pair. A system request has no scope.
    pub fn idempotency_scope(&self) -> Option<golem_common::model::IdempotencyScope> {
        let auth = self.auth_ctx();
        match &auth {
            AuthCtx::System => None,
            _ => auth.idempotency_scope(&callers::account(auth.account_id())),
        }
    }

    /// The ID of the keyed agent of `key` in `environment_id`, as the executor issues it. Worker
    /// executor tests run without a registry, so the type ID is the executor's local one. The
    /// agent need not exist.
    pub fn keyed_agent_id(
        &self,
        environment_id: EnvironmentId,
        key: &ParsedAgentKey,
    ) -> anyhow::Result<OwnedAgentId> {
        let agent_key = golem_common::model::agent::AgentKey::new(
            key.agent_type.clone(),
            key.parameters.clone(),
        )
        .map_err(|err| anyhow::anyhow!("Invalid agent key {key}: {err}"))?;
        let agent_id = AgentId::keyed(
            environment_id,
            golem_worker_executor::services::agent_types::local_type_id(
                environment_id,
                &key.agent_type,
            ),
            &agent_key,
        );
        Ok(OwnedAgentId::new(environment_id, &agent_id))
    }

    /// The ID of the instance that runs the DSL's ephemeral invocation of `operation` with
    /// `idempotency_key` on an agent type of `environment_id`.
    pub fn ephemeral_invocation_agent_id(
        &self,
        environment_id: EnvironmentId,
        agent_type: &AgentTypeName,
        idempotency_key: &IdempotencyKey,
        operation: &str,
    ) -> OwnedAgentId {
        let request_key = golem_common::model::InvocationRequestKey::external(
            self.idempotency_scope(),
            Some(idempotency_key),
        );
        let agent_id = AgentId::ephemeral_invocation(
            environment_id,
            golem_worker_executor::services::agent_types::local_type_id(environment_id, agent_type),
            &request_key.owner_key(operation),
        );
        OwnedAgentId::new(environment_id, &agent_id)
    }

    /// The invocation ID this executor's DSL caller gets for `key` on `operation` of the current
    /// incarnation of `agent_id`, as the UUID stored in the agent's oplog.
    pub async fn external_invocation_key(
        &self,
        agent_id: &AgentId,
        key: &IdempotencyKey,
        operation: &str,
    ) -> anyhow::Result<golem_common::model::InvocationId> {
        let request_key = golem_common::model::InvocationRequestKey::external(
            self.idempotency_scope(),
            Some(key),
        );
        self.finalized_invocation_key(agent_id, &request_key, operation)
            .await
    }

    /// The invocation ID that `request_key` finalizes to on `operation` of the current
    /// incarnation of `agent_id`, as the UUID stored in the agent's oplog.
    pub async fn finalized_invocation_key(
        &self,
        agent_id: &AgentId,
        request_key: &golem_common::model::InvocationRequestKey,
        operation: &str,
    ) -> anyhow::Result<golem_common::model::InvocationId> {
        let fingerprint = golem_test_framework::dsl::TestDsl::get_worker_metadata(
            self,
            &OwnedAgentId::new(self.context.default_environment_id, agent_id),
        )
        .await?
        .fingerprint;
        Ok(request_key.finalize(*agent_id, fingerprint, operation).id())
    }

    /// Returns the number of entries the agent's opened oplog returned from `Oplog::read_exact`.
    pub fn oplog_entries_read(&self, agent_id: &AgentId) -> u64 {
        self.additional_test_deps
            .oplog_entries_read(&OwnedAgentId::new(
                self.context.default_environment_id,
                agent_id,
            ))
    }

    /// The entries of each commit of the agent's opened oplog that stored entries, in commit
    /// order: one list of indices per commit made at a level other than `ReportOnly`.
    pub fn oplog_commit_writes(&self, agent_id: &AgentId) -> Vec<Vec<OplogIndex>> {
        self.additional_test_deps
            .oplog_commit_writes(&OwnedAgentId::new(
                self.context.default_environment_id,
                agent_id,
            ))
    }

    /// Returns the start index and the count of each `OplogService::read_exact` call for the
    /// agent, in call order.
    pub fn oplog_service_reads(&self, agent_id: &AgentId) -> Vec<(OplogIndex, u64)> {
        self.additional_test_deps
            .oplog_service_reads(&OwnedAgentId::new(
                self.context.default_environment_id,
                agent_id,
            ))
    }

    /// Queues `retention` as the answer of an `OplogService::retention` lookup of the agent,
    /// instead of the stored retention. Each lookup takes the oldest queued answer, and a lookup
    /// without a queued answer reads the stored retention. A test uses it to move the retained
    /// start between two lookups of one call, as deleting and creating the agent again does.
    pub fn answer_next_oplog_retention(
        &self,
        agent_id: &AgentId,
        retention: golem_worker_executor::services::oplog::retention::OplogRetention,
    ) {
        self.additional_test_deps
            .oplog_retention_answers
            .lock()
            .unwrap()
            .entry(OwnedAgentId::new(
                self.context.default_environment_id,
                agent_id,
            ))
            .or_default()
            .push_back(retention);
    }

    pub fn oplog_service_call_count(&self, agent_id: &AgentId, api: &'static str) -> usize {
        self.additional_test_deps.oplog_call_count(
            &OwnedAgentId::new(self.context.default_environment_id, agent_id),
            api,
        )
    }

    pub fn gate_next_oplog_function_end(
        &self,
        agent_id: &AgentId,
        function: HostFunctionName,
        fail: bool,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        self.gate_oplog_function_end(agent_id, function, None, fail)
    }

    /// Fails the append of the agent's next `Start` of `function`, as a crash right before that
    /// `Start` became durable.
    pub fn fail_next_oplog_start(&self, agent_id: &AgentId, function: HostFunctionName) {
        self.additional_test_deps
            .oplog_start_failures
            .lock()
            .unwrap()
            .insert(*agent_id, function);
    }

    /// Holds the End receipt of an already-started call. Concurrent calls with the same
    /// function name must select their recorded Start, not whichever Start is observed first.
    pub fn gate_oplog_function_end_at(
        &self,
        agent_id: &AgentId,
        function: HostFunctionName,
        start: OplogIndex,
        fail: bool,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        self.gate_oplog_function_end(agent_id, function, Some(start), fail)
    }

    fn gate_oplog_function_end(
        &self,
        agent_id: &AgentId,
        function: HostFunctionName,
        start: Option<OplogIndex>,
        fail: bool,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        self.additional_test_deps
            .oplog_end_gates
            .lock()
            .unwrap()
            .insert(
                *agent_id,
                (
                    function,
                    start,
                    fail,
                    OplogReadGate {
                        entered_tx,
                        release_rx,
                    },
                ),
            );
        (entered_rx, release_tx)
    }

    /// Holds the receipt of the next stdin terminal selection, after ordinary enqueue admission.
    pub fn gate_next_stdin_terminal_receipt(
        &self,
        agent_id: &AgentId,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        self.additional_test_deps
            .stdin_terminal_receipt_gates
            .lock()
            .unwrap()
            .insert(
                *agent_id,
                OplogReadGate {
                    entered_tx,
                    release_rx,
                },
            );
        (entered_rx, release_tx)
    }

    /// Observes the first mutable host-context access after the selected entity's guest settlement.
    /// This uses the test context's fuel-accounting boundary, without adding a production hook.
    pub fn probe_entity_settlement_access(
        &self,
        agent_id: &AgentId,
        entity_start: OplogIndex,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.additional_test_deps
            .entity_settlement_access
            .lock()
            .unwrap()
            .insert((*agent_id, Some(entity_start)), (false, sender));
        receiver
    }

    /// Observes primary guest settlement before the tool-child settlement barrier.
    pub fn probe_primary_settlement_access(
        &self,
        agent_id: &AgentId,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.additional_test_deps
            .entity_settlement_access
            .lock()
            .unwrap()
            .insert((*agent_id, None), (false, sender));
        receiver
    }

    /// Stores the automatic snapshot entries at `indexes` as rejected for the incarnation of the
    /// agent, as a start that could not load them does. A later start of the agent selects none
    /// of them.
    pub async fn reject_automatic_snapshots(
        &self,
        agent_id: &AgentId,
        indexes: impl IntoIterator<Item = OplogIndex>,
    ) -> anyhow::Result<()> {
        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let worker = self
            .additional_test_deps
            .try_get_worker(&owned_agent_id)
            .await
            .ok_or_else(|| anyhow!("worker is not loaded: {owned_agent_id}"))?;
        worker
            .record_periodic_snapshot_rejections(indexes.into_iter().collect())
            .await?;
        Ok(())
    }

    /// The oplog index of the cached status of the agent, after which a fold of its status reads
    /// the oplog, or `None` when the agent has no cached status.
    pub async fn cached_status_index(
        &self,
        agent_id: &AgentId,
    ) -> anyhow::Result<Option<OplogIndex>> {
        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        Ok(self
            .services
            .as_ref()
            .ok_or_else(|| anyhow!("the test service graph is not captured"))?
            .worker_service()
            .get(&owned_agent_id)
            .await?
            .filter(|metadata| metadata.status_is_cached)
            .and_then(|metadata| metadata.last_known_status)
            .map(|status| status.oplog_idx))
    }

    /// Evicts the cached status of the agent, and with it its persisted result index, as an
    /// archive does. The oplog stays.
    pub async fn evict_cached_status(&self, agent_id: &AgentId) -> anyhow::Result<()> {
        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let worker_service = self
            .services
            .as_ref()
            .ok_or_else(|| anyhow!("the test service graph is not captured"))?
            .worker_service();
        let metadata = worker_service
            .get(&owned_agent_id)
            .await?
            .ok_or_else(|| anyhow!("no metadata for {owned_agent_id}"))?;
        worker_service
            .remove_cached_status(
                &owned_agent_id,
                metadata.initial_worker_metadata.fingerprint,
            )
            .await?;
        Ok(())
    }

    /// The automatic snapshot entries that a start of the agent rejected and stored for its
    /// incarnation, so no later start selects them.
    pub async fn rejected_automatic_snapshots(
        &self,
        agent_id: &AgentId,
    ) -> anyhow::Result<std::collections::BTreeSet<OplogIndex>> {
        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let worker = self
            .additional_test_deps
            .try_get_worker(&owned_agent_id)
            .await
            .ok_or_else(|| anyhow!("worker is not loaded: {owned_agent_id}"))?;
        let metadata = worker.get_latest_worker_metadata().await;
        Ok(metadata
            .last_known_status
            .rejected_periodic_snapshots
            .as_ref()
            .filter(|(owner, _)| *owner == metadata.fingerprint)
            .map(|(_, indexes)| indexes.iter().copied().collect())
            .unwrap_or_default())
    }

    pub fn fail_next_oplog_download(&self, agent_id: &AgentId) {
        self.additional_test_deps
            .fail_next_oplog_download(*agent_id);
    }

    pub fn set_oplog_download_outage(&self, agent_id: &AgentId, active: bool) {
        self.additional_test_deps
            .set_oplog_download_outage(*agent_id, active);
    }

    pub fn set_oplog_download_outage_for_payload(&self, agent_id: &AgentId, payload_id: PayloadId) {
        self.additional_test_deps
            .set_oplog_download_outage_for_payload(*agent_id, payload_id);
    }

    pub fn set_oplog_download_corruption(&self, agent_id: &AgentId, payload_id: PayloadId) {
        self.additional_test_deps
            .set_oplog_download_corruption(*agent_id, payload_id);
    }

    pub fn oplog_download_outage_hits(&self, agent_id: &AgentId) -> Vec<PayloadId> {
        self.additional_test_deps
            .oplog_download_outage_hits(agent_id)
    }

    pub fn instance_load_count(&self, agent_id: &AgentId) -> usize {
        self.additional_test_deps.instance_load_count(agent_id)
    }

    /// Runs once after the next primary durable context is constructed, before its guest instance.
    pub fn probe_next_primary_context(
        &self,
        agent_id: &AgentId,
        probe: impl for<'a> FnOnce(
            &'a mut DurableWorkerCtx<TestWorkerCtx>,
        )
            -> futures::future::BoxFuture<'a, Result<(), WorkerExecutorError>>
        + Send
        + 'static,
    ) -> tokio::sync::oneshot::Receiver<Result<(), WorkerExecutorError>> {
        let (send, receive) = tokio::sync::oneshot::channel();
        let mut probes = self
            .additional_test_deps
            .primary_context_probes
            .lock()
            .unwrap();
        assert!(
            !probes.contains_key(agent_id),
            "primary context probe already armed"
        );
        probes.insert(
            *agent_id,
            Box::new(move |ctx| {
                Box::pin(async move {
                    let result = probe(ctx).await;
                    let _ = send.send(result.clone());
                    result
                })
            }),
        );
        receive
    }

    /// Pauses after a terminal failure callback returns, before the invocation loop continues.
    /// The receiver reports the caller's stream-terminal details, unchanged by the callback.
    pub fn gate_next_invocation_failure_return(
        &self,
        agent_id: &AgentId,
    ) -> (
        tokio::sync::oneshot::Receiver<String>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        assert!(
            self.additional_test_deps
                .invocation_failure_return_gates
                .lock()
                .unwrap()
                .insert(*agent_id, (entered_tx, release_rx))
                .is_none()
        );
        (entered_rx, release_tx)
    }

    /// Runs once around the next primary instance preparation. The first probe owns the Store
    /// before recovery; the second observes it only after successful preparation. Both probes
    /// are consumed by that attempt, including when preparation fails or requests a retry.
    pub fn probe_next_instance_preparation(
        &self,
        agent_id: &AgentId,
        before: impl for<'a> FnOnce(
            &'a mut Store<TestWorkerCtx>,
        )
            -> futures::future::BoxFuture<'a, Result<(), WorkerExecutorError>>
        + Send
        + 'static,
        after: impl for<'a> FnOnce(
            &'a mut Store<TestWorkerCtx>,
        )
            -> futures::future::BoxFuture<'a, Result<(), WorkerExecutorError>>
        + Send
        + 'static,
    ) {
        let mut probes = self
            .additional_test_deps
            .instance_preparation_probes
            .lock()
            .unwrap();
        assert!(
            !probes.contains_key(agent_id),
            "instance preparation probe already armed"
        );
        probes.insert(*agent_id, (Box::new(before), Box::new(after)));
    }

    pub fn probe_runtime_disposal(
        &self,
        agent_id: &AgentId,
    ) -> tokio::sync::mpsc::UnboundedReceiver<usize> {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.additional_test_deps
            .runtime_disposal_probes
            .lock()
            .unwrap()
            .insert(*agent_id, sender);
        receiver
    }

    /// The clean status checkpoint of the agent, which a fold of its status starts from when the
    /// cached status is gone.
    pub async fn status_checkpoint(
        &self,
        agent_id: &AgentId,
    ) -> anyhow::Result<Option<AgentStatusRecord>> {
        use golem_worker_executor::services::HasOplogService;

        let services = self
            .services
            .as_ref()
            .expect("test service graph is captured");
        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let create = services
            .oplog_service()
            .read_exact(
                TEST_READ,
                &owned_agent_id,
                AgentMode::Durable,
                OplogIndex::INITIAL,
                1,
            )
            .await?
            .remove(&OplogIndex::INITIAL)
            .ok_or_else(|| anyhow!("agent create entry is missing: {owned_agent_id}"))?;
        let OplogEntry::Create { parameters, .. } = create else {
            return Err(anyhow!("first oplog entry is not create: {owned_agent_id}"));
        };
        Ok(services
            .worker_service()
            .read_status_checkpoint(
                &owned_agent_id,
                AgentFingerprint(parameters.instance_id),
                AgentMode::Durable,
            )
            .await?)
    }

    /// Sends `send` to the existing durable agent of the incarnation `fingerprint`, through the
    /// executor's one append path for webhook deliveries and promise sends.
    pub async fn send_to_owner(
        &self,
        agent_id: &AgentId,
        fingerprint: AgentFingerprint,
        send: golem_worker_executor::worker::OwnerSend,
    ) -> Result<golem_worker_executor::worker::SendOutcome, WorkerExecutorError> {
        Worker::send_to_owner(
            self.services
                .as_ref()
                .expect("test service graph is captured"),
            &OwnedAgentId::new(self.context.default_environment_id, agent_id),
            Some(fingerprint),
            send,
        )
        .await
    }

    pub async fn attached_agent_status(
        &self,
        agent_id: &AgentId,
    ) -> anyhow::Result<AgentStatusRecord> {
        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let (worker, _response_lease) = Worker::find_durable_stream_worker(
            self.services
                .as_ref()
                .expect("test service graph is captured"),
            &owned_agent_id,
        )
        .await
        .map_err(|error| anyhow!("{error:?}"))?
        .ok_or_else(|| anyhow!("worker does not exist: {owned_agent_id}"))?;
        Ok((*worker.get_last_known_status().await).clone())
    }

    pub async fn external_end_payload_id(
        &self,
        agent_id: &AgentId,
        end_index: OplogIndex,
    ) -> anyhow::Result<PayloadId> {
        use golem_worker_executor::services::HasOplogService;
        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let oplog = self
            .services
            .as_ref()
            .expect("test service graph is captured")
            .oplog_service();
        let entries = oplog
            .read_exact(TEST_READ, &owned_agent_id, AgentMode::Durable, end_index, 1)
            .await?;
        match entries.get(&end_index) {
            Some(OplogEntry::End {
                response:
                    Some(OplogPayload::External {
                        payload_id,
                        cached: None,
                        ..
                    }),
                ..
            }) => Ok(payload_id.clone()),
            entry => Err(anyhow!(
                "expected uncached external End payload at {end_index}, got {entry:?}"
            )),
        }
    }

    pub fn set_worker_deletion_hook(&self, hook: Arc<dyn WorkerDeletionHook>) {
        self.additional_test_deps.set_worker_deletion_hook(hook);
    }

    /// Rejects one linear-memory growth after the next RPC creation completes.
    pub fn fail_memory_growth_after_rpc_creation(&self, agent_id: &AgentId) {
        self.additional_test_deps
            .rpc_memory_failures
            .lock()
            .unwrap()
            .insert(
                *agent_id,
                RpcMemoryFailure::new(RpcMemoryBoundary::CreationCompleted),
            );
    }

    pub fn fail_memory_growth_after_rpc_completion(&self, agent_id: &AgentId) {
        self.additional_test_deps
            .rpc_memory_failures
            .lock()
            .unwrap()
            .insert(
                *agent_id,
                RpcMemoryFailure::new(RpcMemoryBoundary::InvocationCompleted),
            );
    }

    pub fn fail_memory_growth_after_rpc_delivery(&self, agent_id: &AgentId) {
        self.additional_test_deps
            .rpc_memory_failures
            .lock()
            .unwrap()
            .insert(
                *agent_id,
                RpcMemoryFailure::new(RpcMemoryBoundary::CompletionDelivered),
            );
    }

    pub fn rpc_memory_failure_triggered(&self, agent_id: &AgentId) -> bool {
        self.additional_test_deps
            .rpc_memory_failures
            .lock()
            .unwrap()
            .get(agent_id)
            .is_some_and(|failure| failure.triggered)
    }

    pub fn fail_snapshot_download_once(&self, agent_id: &AgentId, snapshot_index: OplogIndex) {
        self.additional_test_deps
            .snapshot_download_failures
            .lock()
            .unwrap()
            .insert(
                (*agent_id, snapshot_index),
                (PayloadId::new(), SnapshotDownloadFailure::Once),
            );
    }

    /// Makes the payload of the snapshot at `snapshot_index` missing from its store, for every
    /// download.
    pub fn lose_snapshot_payload(&self, agent_id: &AgentId, snapshot_index: OplogIndex) {
        self.additional_test_deps
            .snapshot_download_failures
            .lock()
            .unwrap()
            .insert(
                (*agent_id, snapshot_index),
                (PayloadId::new(), SnapshotDownloadFailure::Missing),
            );
    }

    /// Replaces only the selected snapshot's bytes on read, leaving the persisted oplog intact.
    pub async fn return_empty_snapshot_payload(
        &self,
        agent_id: &AgentId,
        snapshot_index: OplogIndex,
    ) -> anyhow::Result<()> {
        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let worker = self
            .additional_test_deps
            .try_get_worker(&owned_agent_id)
            .await
            .ok_or_else(|| anyhow!("worker is not loaded: {owned_agent_id}"))?;
        let entry = golem_worker_executor::services::HasOplog::oplog(worker.as_ref())
            .read(TEST_READ, snapshot_index)
            .await?;
        match entry {
            OplogEntry::Snapshot { .. } => {}
            OplogEntry::PendingUpdate {
                description:
                    golem_common::model::oplog::UpdateDescription::SnapshotBased {
                        payload: OplogPayload::External { payload_id, .. },
                        ..
                    },
                ..
            } => {
                // A pending update downloads the description's payload directly. Only a
                // subsequent recovery resolves this entry through retained_snapshot.
                self.additional_test_deps
                    .snapshot_download_failures
                    .lock()
                    .unwrap()
                    .insert(
                        (*agent_id, snapshot_index),
                        (payload_id, SnapshotDownloadFailure::Empty),
                    );
                return Ok(());
            }
            OplogEntry::PendingUpdate {
                description: golem_common::model::oplog::UpdateDescription::SnapshotBased { .. },
                ..
            } => {}
            _ => return Err(anyhow!("{snapshot_index} is not a snapshot")),
        }
        self.additional_test_deps
            .empty_snapshot_payloads
            .lock()
            .unwrap()
            .insert((*agent_id, snapshot_index));
        Ok(())
    }

    pub fn omit_snapshot_once(&self, agent_id: &AgentId, index: OplogIndex) {
        self.additional_test_deps
            .omitted_snapshots
            .lock()
            .unwrap()
            .insert((*agent_id, index));
    }

    /// Pauses the agent's next `Oplog::wait_for_replicas` before it waits. Dropping the release
    /// sender also unblocks it.
    pub fn gate_next_replica_wait(
        &self,
        agent_id: &AgentId,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        self.additional_test_deps
            .replica_wait_gates
            .lock()
            .unwrap()
            .insert(
                *agent_id,
                OplogReadGate {
                    entered_tx,
                    release_rx,
                },
            );
        (entered_rx, release_tx)
    }

    /// Holds the append owner's answer to the next open-call check during stopped settlement.
    pub fn gate_next_call_check(&self, agent_id: &AgentId) -> IndexedExecutionGateHandle {
        IndexedExecutionGate::install(&self.additional_test_deps.call_check_gates, *agent_id)
    }

    /// Pauses one `Oplog::read` or `read_exact` starting at the given index before accessing storage.
    /// Dropping the release sender also unblocks it; `OplogService::read` is not intercepted.
    pub fn gate_next_oplog_read(
        &self,
        agent_id: &AgentId,
        oplog_index: OplogIndex,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        self.additional_test_deps
            .oplog_read_gates
            .lock()
            .unwrap()
            .insert(
                (*agent_id, oplog_index),
                OplogReadGate {
                    entered_tx,
                    release_rx,
                },
            );
        (entered_rx, release_tx)
    }

    /// Pauses the next `OplogService::read_exact` of the agent's oplog that starts at the given
    /// index, before it reads the storage. The executor reads the oplog of an agent that it does
    /// not load, such as for the public oplog reads and the guest oplog reads, through this call;
    /// it resolves the identity of an agent with `read_source`, which this gate does not pause.
    /// Dropping the release sender also unblocks the read.
    pub fn gate_next_oplog_service_read(
        &self,
        agent_id: &AgentId,
        oplog_index: OplogIndex,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        assert!(
            self.additional_test_deps
                .oplog_service_read_gates
                .lock()
                .unwrap()
                .insert(
                    (*agent_id, oplog_index),
                    OplogReadGate {
                        entered_tx,
                        release_rx
                    }
                )
                .is_none(),
            "an oplog service read gate is already registered for this agent and index"
        );
        (entered_rx, release_tx)
    }

    /// Pauses one `OplogService::read_source` of the initial entry before accessing storage.
    /// Only reads for this agent and mode count towards `reads_to_skip`.
    pub fn gate_identity_read_after(
        &self,
        agent: &OwnedAgentId,
        mode: AgentMode,
        reads_to_skip: usize,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        self.additional_test_deps
            .identity_read_faults
            .lock()
            .unwrap()
            .insert(
                (agent.clone(), mode),
                (
                    reads_to_skip,
                    IdentityReadFault::Pause(OplogReadGate {
                        entered_tx,
                        release_rx,
                    }),
                ),
            );
        (entered_rx, release_tx)
    }

    /// Fails one initial-entry source read after the specified matching reads have passed.
    pub fn fail_identity_read_after(
        &self,
        agent: &OwnedAgentId,
        mode: AgentMode,
        reads_to_skip: usize,
        detail: &str,
    ) {
        self.additional_test_deps
            .identity_read_faults
            .lock()
            .unwrap()
            .insert(
                (agent.clone(), mode),
                (
                    reads_to_skip,
                    IdentityReadFault::Unavailable(detail.to_string()),
                ),
            );
    }

    /// Holds one prepared attachment-authority response after reading the real oplog status.
    /// No production lock is held, and dropping the release sender returns the captured response.
    pub fn gate_prepared_session_authority(
        &self,
        session_key: StreamSessionKey,
        attempt_id: AttemptId,
        epoch: u64,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        self.additional_test_deps
            .prepared_session_authority_gates
            .lock()
            .unwrap()
            .insert(
                (session_key, attempt_id, epoch),
                OplogReadGate {
                    entered_tx,
                    release_rx,
                },
            );
        (entered_rx, release_tx)
    }

    /// Holds one external-payload download in the oplog dependency wrapper. The receipt
    /// follows an actual Pending poll of the withheld delivery, not a native filesystem poll.
    pub fn gate_next_oplog_payload_read(
        &self,
        agent_id: &AgentId,
        payload_id: PayloadId,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let owner = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        assert!(
            self.additional_test_deps
                .oplog_payload_read_gates
                .lock()
                .unwrap()
                .insert(
                    (owner, payload_id.0),
                    OplogReadGate {
                        entered_tx,
                        release_rx
                    }
                )
                .is_none(),
            "a payload read gate is already registered for this owner and payload"
        );
        (entered_rx, release_tx)
    }

    /// Holds the next external-payload download of the agent, whatever its payload, like
    /// `gate_next_oplog_payload_read`. A gate for a specific payload takes precedence.
    pub fn gate_next_oplog_payload_read_of_agent(
        &self,
        agent_id: &AgentId,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        self.gate_next_oplog_payload_read(agent_id, PayloadId(Uuid::nil()))
    }

    /// Holds one actual oplog-service delete call before storage changes. The receipt
    /// observes dependency entry, not native filesystem Pending or completed deletion.
    pub fn gate_next_oplog_delete(
        &self,
        owner: &OwnedAgentId,
        mode: AgentMode,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        assert!(
            self.additional_test_deps
                .oplog_delete_gates
                .lock()
                .unwrap()
                .insert(
                    (owner.clone(), mode),
                    OplogReadGate {
                        entered_tx,
                        release_rx
                    }
                )
                .is_none(),
            "a delete interest is already registered for this owner and mode"
        );
        (entered_rx, release_tx)
    }

    /// Pauses a runtime-card audit lookup only in the task that claimed its real Start.
    pub fn gate_next_runtime_card_audit_lookup(
        &self,
        agent_id: &AgentId,
        start: OplogIndex,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let previous = self
            .additional_test_deps
            .runtime_card_audit_gates
            .lock()
            .unwrap()
            .insert(
                (*agent_id, start),
                RuntimeCardAuditGate {
                    pause: OplogReadGate {
                        entered_tx,
                        release_rx,
                    },
                    issuing_task: None,
                },
            );
        assert!(
            previous.is_none(),
            "runtime-card audit gate is already armed"
        );
        (entered_rx, release_tx)
    }

    /// Pauses after a card install commits to storage, before the status owner can publish it.
    pub fn gate_next_wallet_install_commit(
        &self,
        agent_id: &AgentId,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        self.additional_test_deps
            .wallet_install_commit_gates
            .lock()
            .unwrap()
            .insert(
                *agent_id,
                OplogReadGate {
                    entered_tx,
                    release_rx,
                },
            );
        (entered_rx, release_tx)
    }

    /// Pauses the next reconstruction of the agent after `prepare_instance` returns, before the
    /// invocation loop takes a queued interrupt. Dropping the release sender also unblocks it.
    pub fn gate_next_prepared_instance(
        &self,
        agent_id: &AgentId,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        self.additional_test_deps
            .prepared_instance_gates
            .lock()
            .unwrap()
            .insert(
                *agent_id,
                OplogReadGate {
                    entered_tx,
                    release_rx,
                },
            );
        (entered_rx, release_tx)
    }

    /// Activates the cached worker for the automatic update that the `PendingUpdate` at
    /// `admission_index` admitted, as an update request does after its admission.
    pub async fn activate_admitted_update(
        &self,
        owned_agent_id: &OwnedAgentId,
        admission_index: OplogIndex,
    ) -> anyhow::Result<()> {
        let worker = self
            .additional_test_deps
            .try_get_worker(owned_agent_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("{owned_agent_id} is not cached"))?;
        Worker::activate_admitted_update(worker, admission_index).await?;
        Ok(())
    }

    /// Appends a buffered lifecycle hint after the next source commit has flushed.
    pub fn append_after_next_oplog_commit(&self, agent_id: &AgentId) {
        self.additional_test_deps
            .append_after_commit
            .lock()
            .unwrap()
            .insert(
                *agent_id,
                OplogEntry::Suspend {
                    timestamp: golem_common::model::Timestamp::now_utc(),
                },
            );
    }

    /// Appends the `PendingUpdate` that an automatic update request writes, buffered after the
    /// next source commit has flushed.
    pub fn append_automatic_update_after_next_oplog_commit(
        &self,
        agent_id: &AgentId,
        target_revision: ComponentRevision,
    ) {
        self.additional_test_deps
            .append_after_commit
            .lock()
            .unwrap()
            .insert(
                *agent_id,
                OplogEntry::pending_update(
                    UpdateDescription::Automatic { target_revision },
                    None,
                    Box::new(Caller::anonymous()),
                ),
            );
    }

    pub async fn commit_oplog(&self, agent_id: &AgentId) -> anyhow::Result<()> {
        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        if let Some(active) = self.production_active_agent(&owned_agent_id).await {
            golem_worker_executor::services::HasOplog::oplog(active.primary().as_ref())
                .commit(CommitLevel::Always)
                .await
                .map_err(|error| anyhow!("oplog commit failed: {error}"))?;
            return Ok(());
        }
        let worker = self
            .additional_test_deps
            .try_get_worker(&owned_agent_id)
            .await
            .ok_or_else(|| anyhow!("worker is not loaded: {owned_agent_id}"))?;
        golem_worker_executor::services::HasOplog::oplog(worker.as_ref())
            .commit(CommitLevel::Always)
            .await
            .map_err(|error| anyhow!("oplog commit failed: {error}"))?;
        Ok(())
    }

    /// The bus every caller parked in `Worker::wait_for_invocation_result`
    /// subscribes to, so a test can flood it. There is one per executor, built
    /// in `create_worker_executor_impl` and shared by `Arc`, so any loaded
    /// agent's handle is the executor's; the agent only has to be resident at
    /// the moment this is called, and the handle outlives it.
    pub async fn event_bus(
        &self,
        agent_id: &AgentId,
    ) -> anyhow::Result<Arc<golem_worker_executor::services::events::Events>> {
        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let worker = self
            .additional_test_deps
            .try_get_worker(&owned_agent_id)
            .await
            .ok_or_else(|| anyhow!("worker is not loaded: {owned_agent_id}"))?;
        Ok(golem_worker_executor::services::HasEvents::events(
            worker.as_ref(),
        ))
    }

    /// Adds an entry to the loaded worker's oplog and commits it through the worker, so the
    /// status owner folds it as it folds the entries of production producers.
    pub async fn add_and_commit_oplog_entry(
        &self,
        agent_id: &AgentId,
        entry: OplogEntry,
    ) -> anyhow::Result<OplogIndex> {
        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let worker = self
            .additional_test_deps
            .try_get_worker(&owned_agent_id)
            .await
            .ok_or_else(|| anyhow!("worker is not loaded: {owned_agent_id}"))?;
        Ok(worker.add_and_commit_oplog(entry).await?)
    }

    pub async fn commit_oplog_entry_bypassing_worker_status(
        &self,
        agent_id: &AgentId,
        entry: OplogEntry,
    ) -> anyhow::Result<OplogIndex> {
        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let worker = self
            .additional_test_deps
            .try_get_worker(&owned_agent_id)
            .await
            .ok_or_else(|| anyhow!("worker is not loaded: {owned_agent_id}"))?;
        let oplog = golem_worker_executor::services::HasOplog::oplog(worker.as_ref());
        let oplog_index = oplog.add(entry).await?;
        oplog.commit(CommitLevel::Always).await?;
        Ok(oplog_index)
    }

    /// Queues an interrupt of `kind` on the loaded worker, as a shard move or an executor-side
    /// stop does. Unlike the interrupt API, it also reaches a worker whose status is idle.
    pub async fn interrupt_loaded_worker(
        &self,
        agent_id: &AgentId,
        kind: golem_common::model::InterruptKind,
    ) -> anyhow::Result<()> {
        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let worker = self
            .additional_test_deps
            .try_get_worker(&owned_agent_id)
            .await
            .ok_or_else(|| anyhow!("worker is not loaded: {owned_agent_id}"))?;
        let _ = worker.set_interrupting(kind).await;
        Ok(())
    }

    /// Signals a simulated crash of the loaded worker, as `simulated_crash` does, but returns as
    /// soon as the running Store has been signalled. The returned future waits for the Store to
    /// unwind; release any test gate the Store is blocked on before awaiting it.
    pub async fn signal_simulated_crash(
        &self,
        agent_id: &AgentId,
    ) -> anyhow::Result<impl Future<Output = anyhow::Result<()>> + use<>> {
        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let worker = self
            .additional_test_deps
            .try_get_worker(&owned_agent_id)
            .await
            .ok_or_else(|| anyhow!("worker is not loaded: {owned_agent_id}"))?;
        let receiver = worker.set_interrupting(InterruptKind::Restart).await?;
        Ok(async move {
            if let Some(mut receiver) = receiver {
                receiver.recv().await?;
            }
            Ok(())
        })
    }

    pub async fn queue_card_revocation(
        &self,
        agent_id: &AgentId,
        card_id: CardId,
    ) -> anyhow::Result<()> {
        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let worker = self
            .additional_test_deps
            .try_get_worker(&owned_agent_id)
            .await
            .ok_or_else(|| anyhow!("worker is not loaded: {owned_agent_id}"))?;
        worker.queue_card_revocation(card_id).await?;
        Ok(())
    }

    pub async fn queue_card_install(
        &self,
        agent_id: &AgentId,
        card: StoredCard,
    ) -> anyhow::Result<()> {
        let owned_agent_id = OwnedAgentId::new(self.context.default_environment_id, agent_id);
        let worker = self
            .additional_test_deps
            .try_get_worker(&owned_agent_id)
            .await
            .ok_or_else(|| anyhow!("worker is not loaded: {owned_agent_id}"))?;
        worker
            .add_and_commit_oplog(OplogEntry::card_event_queued(
                None,
                Box::new(golem_common::base_model::oplog::QueuedCardEvent::install(
                    card,
                )),
            ))
            .await?;
        Ok(())
    }

    /// Returns the real interest-routing service for executor instance-layer tests.
    pub fn active_agents(&self) -> Arc<ActiveAgents<TestWorkerCtx>> {
        self.additional_test_deps
            .active_agents
            .get()
            .unwrap()
            .clone()
    }

    /// Returns the owner-keyed active-agent group for executor instance-layer tests.
    pub async fn active_agent(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Option<Arc<golem_worker_executor::services::active_agents::ActiveAgent<TestWorkerCtx>>>
    {
        self.services
            .as_ref()?
            .active_agents()
            .try_get_active_agent(owned_agent_id)
            .await
    }

    pub async fn production_active_agent(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Option<
        Arc<
            golem_worker_executor::services::active_agents::ActiveAgent<
                golem_worker_executor::workerctx::default::Context,
            >,
        >,
    > {
        self.production_active_agents
            .as_ref()?
            .try_get_active_agent(owned_agent_id)
            .await
    }

    pub async fn active_entity_metadata(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Option<golem_worker_executor::services::active_agents::ActiveAgentEntityMetadata> {
        self.additional_test_deps
            .active_agents
            .get()?
            .entity_metadata(owned_agent_id)
            .await
    }

    pub async fn store_component_with_id(
        &self,
        name: &str,
        component_id: &ComponentId,
        environment_id: &EnvironmentId,
    ) -> anyhow::Result<Component> {
        let source_path = self.deps.component_directory.join(format!("{name}.wasm"));
        self.deps
            .component_writer
            .add_component_with_id(
                &source_path,
                component_id,
                name,
                *environment_id,
                self.context.application_id,
                self.context.account_id,
            )
            .await
    }

    /// Returns `true` iff the `Worker` shell for `owned_agent_id` is currently
    /// registered in `ActiveAgents` *and* has a loaded wasmtime instance.
    /// Returns `false` when:
    ///   - no `Worker` shell is currently in `ActiveAgents` for this id, or
    ///   - the shell is present but the wasmtime instance has been unloaded
    ///     (e.g. after memory-pressure eviction).
    ///
    /// Used by tests that need to prove a wasmtime instance is resident.
    pub async fn worker_is_loaded(&self, owned_agent_id: &OwnedAgentId) -> bool {
        if let Some(active_agents) = &self.production_active_agents {
            return active_agents
                .worker_is_loaded_for_test(owned_agent_id)
                .await;
        }
        match self
            .additional_test_deps
            .try_get_worker(owned_agent_id)
            .await
        {
            Some(worker) => worker.is_loaded().await,
            None => false,
        }
    }

    pub async fn worker_has_pending_startup(&self, owned_agent_id: &OwnedAgentId) -> bool {
        self.production_active_agents
            .as_ref()
            .expect("executor was not started with production active agents")
            .worker_has_pending_startup_for_test(owned_agent_id)
            .await
    }

    /// Returns whether a Worker shell is currently in `ActiveAgents` without
    /// refreshing its last-access time.
    pub async fn worker_is_cached(&self, owned_agent_id: &OwnedAgentId) -> bool {
        match self.services.as_ref() {
            Some(services) => {
                services
                    .active_agents()
                    .contains_cached_agent(owned_agent_id)
                    .await
            }
            None => false,
        }
    }

    /// Waits until the executor no longer holds the agent in its cache.
    pub async fn wait_until_uncached(
        &self,
        owned_agent_id: &OwnedAgentId,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        golem_test_framework::dsl::within(
            timeout,
            format!("{owned_agent_id} to leave the cache"),
            async {
                while self.worker_is_cached(owned_agent_id).await {
                    tokio::task::yield_now().await;
                }
            },
        )
        .await
    }

    pub async fn tracked_card_ids(&self) -> Vec<CardId> {
        match self.additional_test_deps.active_agents.get() {
            Some(active_agents) => active_agents.tracked_card_ids().await,
            None => Vec::new(),
        }
    }

    /// Drops an unloaded worker's shell from `ActiveAgents`, as the idle-expiry sweep would once
    /// its TTL passed, so the next activation has to rebuild the worker from storage.
    pub async fn retire_unloaded_worker(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> anyhow::Result<()> {
        let active_agents = self
            .additional_test_deps
            .active_agents
            .get()
            .ok_or_else(|| anyhow!("ActiveAgents has not been created"))?;
        if self.worker_is_loaded(owned_agent_id).await {
            return Err(anyhow!("worker {owned_agent_id} is still loaded"));
        }
        if let Some(worker) = self
            .additional_test_deps
            .try_get_worker(owned_agent_id)
            .await
        {
            active_agents.remove_worker(&worker, false).await;
        }
        Ok(())
    }

    /// Retries [`TestWorkerExecutor::stop_worker_if_idle`] until it stops the agent. Fails after
    /// `timeout`.
    pub async fn stop_when_idle(
        &self,
        agent_id: &OwnedAgentId,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        golem_test_framework::dsl::within(timeout, format!("{agent_id} to stop when idle"), async {
            while !self.stop_worker_if_idle(agent_id).await? {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            anyhow::Ok(())
        })
        .await?
    }

    pub async fn stop_worker_if_idle(&self, owned_agent_id: &OwnedAgentId) -> anyhow::Result<bool> {
        let worker = self
            .additional_test_deps
            .try_get_worker(owned_agent_id)
            .await
            .ok_or_else(|| anyhow!("worker {owned_agent_id} is not currently in ActiveAgents"))?;
        Ok(worker.stop_if_idle().await)
    }

    /// Returns this executor's websocket connection pool if a worker context
    /// has been created on this executor, `None` otherwise.
    pub fn websocket_connection_pool(
        &self,
    ) -> Option<golem_worker_executor::durable_host::websocket::WebSocketConnectionPool> {
        self.additional_test_deps.websocket_connection_pool()
    }

    /// Returns the current eviction classification for the worker shell
    /// registered in `ActiveAgents`, or `None` if the worker is missing or
    /// non-evictable. Used by tests to wait until the worker is `LoadedIdle`
    /// before triggering memory-pressure eviction.
    pub async fn worker_eviction_class(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Option<golem_worker_executor::worker::EvictionClass> {
        let worker = self
            .additional_test_deps
            .try_get_worker(owned_agent_id)
            .await?;
        worker.eviction_class().await
    }

    /// Arms a one-shot gate that pauses `agent_id`'s next consume-body chunk
    /// `End(Data)` append after the entry is durable in the underlying oplog
    /// but before the wrapper's `Oplog::add` returns, so a test can race a
    /// guest-side body-reader drop against an already-persisted chunk
    /// delivery. Await the returned handle's `appended()` to learn the
    /// producer is paused, then `release()` it. Must be armed before the
    /// invocation that performs the gated read; re-arming replaces a
    /// previously fired gate. See
    /// [`AdditionalTestDeps::gate_first_consume_body_chunk_end`].
    pub async fn gate_first_consume_body_chunk_end(
        &self,
        agent_id: &AgentId,
    ) -> ConsumeBodyChunkEndGateHandle {
        self.additional_test_deps
            .gate_first_consume_body_chunk_end(*agent_id)
            .await
    }

    /// Pauses immediately before the first initialization invocation for this agent is appended.
    /// The `Create` entry is already durable at this point, allowing a test to reproduce a crash
    /// between logical agent creation and initialization enqueueing.
    pub async fn gate_next_agent_initialization_enqueue(
        &self,
        agent_id: &AgentId,
    ) -> AgentInitializationEnqueueGateHandle {
        self.additional_test_deps
            .gate_next_agent_initialization_enqueue(*agent_id)
            .await
    }

    /// Pauses the invocation loop inside its enqueue of the next manual update, immediately before
    /// the `PendingUpdate` entry is appended, with the worker lifecycle lock held.
    pub async fn gate_next_pending_update_enqueue(
        &self,
        agent_id: &AgentId,
    ) -> AgentInitializationEnqueueGateHandle {
        self.additional_test_deps
            .gate_next_pending_update_enqueue(*agent_id)
            .await
    }

    /// Holds a real memory-growth hint after an invocation Started append, before the
    /// wrapped oplog is called. Core instantiation growth is not a lifecycle-actor job.
    /// The handle records the intercepted entry; it does not request guest growth.
    pub async fn gate_next_memory_growth_append(
        &self,
        agent_id: &AgentId,
    ) -> AgentInitializationEnqueueGateHandle {
        let handle = self
            .additional_test_deps
            .gate_next_append(*agent_id, |entry| {
                matches!(entry, OplogEntry::GrowMemory { .. })
            })
            .await;
        handle
            .gate
            .wait_for_invocation_start
            .store(true, Ordering::SeqCst);
        handle
    }

    /// Pauses at the next durable-call End, committing the retained prefix first.
    /// After-End mode stops before the host call can publish its completion token.
    pub async fn gate_next_call_end(
        &self,
        agent_id: &AgentId,
        after_end: bool,
    ) -> AgentInitializationEnqueueGateHandle {
        let handle = self
            .additional_test_deps
            .gate_next_append(*agent_id, |entry| matches!(entry, OplogEntry::End { .. }))
            .await;
        handle.gate.after_append.store(after_end, Ordering::SeqCst);
        handle.gate.commit_prefix.store(true, Ordering::SeqCst);
        handle
    }

    /// Pauses at the next filesystem ordering point append, committing the retained prefix first.
    /// In after-append mode the ordering point is committed too, so a crash at the pause keeps it;
    /// in before-append mode it never reaches the oplog.
    pub async fn gate_next_filesystem_ordering_point_append(
        &self,
        agent_id: &AgentId,
        after_append: bool,
    ) -> AgentInitializationEnqueueGateHandle {
        let handle = self
            .additional_test_deps
            .gate_next_append(*agent_id, |entry| {
                matches!(entry, OplogEntry::FilesystemOrderingPoint { .. })
            })
            .await;
        handle
            .gate
            .after_append
            .store(after_append, Ordering::SeqCst);
        handle.gate.commit_prefix.store(true, Ordering::SeqCst);
        handle
    }

    /// Pauses at the next update outcome append, committing the retained prefix first. In
    /// after-append mode the outcome is committed too, so a crash at the pause keeps it; in
    /// before-append mode it never reaches the oplog.
    pub async fn gate_next_update_outcome_append(
        &self,
        agent_id: &AgentId,
        after_append: bool,
    ) -> AgentInitializationEnqueueGateHandle {
        let handle = self
            .additional_test_deps
            .gate_next_append(*agent_id, |entry| {
                matches!(
                    entry,
                    OplogEntry::SuccessfulUpdate { .. } | OplogEntry::FailedUpdate { .. }
                )
            })
            .await;
        handle
            .gate
            .after_append
            .store(after_append, Ordering::SeqCst);
        handle.gate.commit_prefix.store(true, Ordering::SeqCst);
        handle
    }

    /// Pauses before the next remote transaction terminal append (`CommittedRemoteTransaction`
    /// or `RolledBackRemoteTransaction`), committing the retained prefix first, so the oplog ends
    /// with the transaction's pre-commit or pre-rollback marker and no terminal.
    pub async fn gate_next_remote_transaction_terminal_append(
        &self,
        agent_id: &AgentId,
    ) -> AgentInitializationEnqueueGateHandle {
        let handle = self
            .additional_test_deps
            .gate_next_append(*agent_id, |entry| {
                matches!(
                    entry,
                    OplogEntry::CommittedRemoteTransaction { .. }
                        | OplogEntry::RolledBackRemoteTransaction { .. }
                )
            })
            .await;
        handle.gate.commit_prefix.store(true, Ordering::SeqCst);
        handle
    }

    /// Holds the next queued source-transfer payload append before it changes storage.
    pub async fn gate_next_source_transfer_queued_append(
        &self,
        agent_id: &AgentId,
    ) -> AgentInitializationEnqueueGateHandle {
        self.additional_test_deps
            .gate_next_append(*agent_id, |entry| {
                matches!(
                    entry,
                    OplogEntry::CardEventQueued { event, .. }
                        if matches!(
                            event.as_ref(),
                            golem_common::base_model::oplog::QueuedCardEvent::TransferStarted(_)
                        )
                )
            })
            .await
    }

    /// Holds the real invocation Started append before it changes storage.
    pub async fn gate_next_invocation_started_append(
        &self,
        agent_id: &AgentId,
    ) -> AgentInitializationEnqueueGateHandle {
        self.additional_test_deps
            .gate_next_append(*agent_id, |entry| {
                matches!(entry, OplogEntry::AgentInvocationStarted { .. })
            })
            .await
    }

    /// Holds a successful invocation's actual Finished append before storage changes.
    pub async fn gate_next_invocation_finished_append(
        &self,
        agent_id: &AgentId,
    ) -> AgentInitializationEnqueueGateHandle {
        self.additional_test_deps
            .gate_next_append(*agent_id, |entry| {
                matches!(entry, OplogEntry::AgentInvocationFinished { .. })
            })
            .await
    }

    /// Holds the explicit commit after a matching entry has been buffered, before storage.
    /// Unlike an append gate, this lets the writer receive its append index and reach the
    /// actual acceptance or completion commit barrier. Threshold auto-commits must be disabled.
    pub async fn gate_before_next_oplog_commit(
        &self,
        agent_id: &AgentId,
        matches: fn(&OplogEntry) -> bool,
    ) -> AgentInitializationEnqueueGateHandle {
        let handle = self
            .additional_test_deps
            .gate_next_append(*agent_id, matches)
            .await;
        handle.gate.before_commit.store(true, Ordering::SeqCst);
        handle
    }

    /// Holds a selected invocation writer at its real terminal append, before storage changes.
    pub async fn gate_next_invocation_outcome_append(
        &self,
        agent_id: &AgentId,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<bool>,
    ) {
        let mut gate = self
            .additional_test_deps
                .gate_next_append(*agent_id, |entry| {
                    match entry {
                        OplogEntry::AgentInvocationFinished { .. }
                        | OplogEntry::Interrupted { .. }
                        | OplogEntry::Suspend { .. }
                        | OplogEntry::Exited { .. } => true,
                        OplogEntry::Error {
                            kind: golem_common::model::oplog::OplogErrorKind::Invocation,
                            error,
                            ..
                        } => !matches!(error, AgentError::TransientError(message) if message == "in-function retry"),
                        _ => false,
                    }
                })
            .await;
        let (notify, entered) = tokio::sync::oneshot::channel();
        let (release, mut released) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let appended = tokio::select! {
                _ = gate.entered() => true,
                _ = &mut released => false,
            };
            if appended && notify.send(()).is_ok() {
                assert!(
                    !released.await.unwrap_or(false),
                    "append fixture cannot inject a runtime panic"
                );
            }
            // The existing handle releases the actual append on every exit, including observer loss.
            drop(gate);
        });
        (entered, release)
    }

    /// Holds the matching writer before its append can change the oplog.
    pub async fn gate_before_next_append(
        &self,
        agent_id: &AgentId,
        matches: fn(&OplogEntry) -> bool,
    ) -> AgentInitializationEnqueueGateHandle {
        self.additional_test_deps
            .gate_next_append(*agent_id, matches)
            .await
    }

    /// Pauses after the next entry that `matches` is appended for `agent_id`, committing the
    /// retained prefix first. The host call that appends the entry waits until the handle is
    /// dropped, so a test can change agent state at that exact point of the guest's execution.
    pub async fn gate_after_next_append(
        &self,
        agent_id: &AgentId,
        matches: fn(&OplogEntry) -> bool,
    ) -> AgentInitializationEnqueueGateHandle {
        let handle = self
            .additional_test_deps
            .gate_next_append(*agent_id, matches)
            .await;
        handle.gate.after_append.store(true, Ordering::SeqCst);
        handle.gate.commit_prefix.store(true, Ordering::SeqCst);
        handle
    }

    /// Arms a one-shot gate immediately before the next p3 HTTP consume-body scope
    /// `Start` is appended for `agent_id`.
    pub async fn gate_next_consume_body_scope_start(
        &self,
        agent_id: &AgentId,
    ) -> ConsumeBodyScopeStartGateHandle {
        self.additional_test_deps
            .gate_next_consume_body_scope_start(*agent_id)
            .await
    }

    /// Arms a one-shot gate immediately before the next p3 HTTP consume-body scope
    /// `End` is appended for `agent_id`. Must be armed before the invocation appends the scope's
    /// `Start` (the gate is consulted when tracking scope `Start` appends too).
    pub async fn gate_next_consume_body_scope_end(
        &self,
        agent_id: &AgentId,
    ) -> ConsumeBodyScopeEndGateHandle {
        self.additional_test_deps
            .gate_next_consume_body_scope_end(*agent_id)
            .await
    }

    /// Pauses after committing the selected checkpoint of the next RPC for
    /// `agent_id`: a trigger, a schedule, an awaited call or an invocation handle's await.
    pub async fn gate_next_rpc_commit(
        &self,
        agent_id: &AgentId,
        checkpoint: RpcCheckpoint,
    ) -> RpcCommitGateHandle {
        self.additional_test_deps
            .gate_next_rpc_commit(*agent_id, checkpoint)
            .await
    }

    /// Defers the first ready consume-body reply until the matching guest read
    /// is polled again, allowing a test to initiate `stream.cancel-read` while
    /// the reply is queued. Must be armed before the invocation creates its
    /// response body.
    pub async fn defer_first_consume_body_reply(
        &self,
        agent_id: &AgentId,
    ) -> ConsumeBodyReplyDeferHandle {
        self.additional_test_deps
            .defer_first_consume_body_reply(*agent_id)
            .await
    }

    /// Pauses the next completed historical entity reconstruction after its body returns but
    /// before its completion is published to the reconstruction supervisor.
    pub fn gate_next_completed_entity_reconstruction(
        &self,
        agent_id: &AgentId,
    ) -> EntityReconstructionBodyGateHandle {
        self.additional_test_deps
            .gate_next_completed_entity_reconstruction(*agent_id)
    }

    /// Reports destruction of this agent's entity Store contexts, keyed by durable Start.
    pub fn probe_entity_store_disposal(
        &self,
        agent_id: &AgentId,
    ) -> tokio::sync::mpsc::UnboundedReceiver<OplogIndex> {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.additional_test_deps
            .entity_store_disposal_probes
            .lock()
            .unwrap()
            .insert(*agent_id, sender);
        receiver
    }

    /// Reports each removal of an entity invocation from one of this agent's entity Stores, with
    /// the caller that the Store held right before and right after the removal.
    pub fn probe_entity_scope_removal(
        &self,
        agent_id: &AgentId,
    ) -> tokio::sync::mpsc::UnboundedReceiver<EntityScopeRemoval> {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.additional_test_deps
            .entity_scope_removal_probes
            .lock()
            .unwrap()
            .insert(*agent_id, sender);
        receiver
    }

    /// Pauses the next live entity body after its guest export returns but before its durable
    /// terminal is selected.
    pub fn gate_next_live_entity_body_completion(
        &self,
        agent_id: &AgentId,
        entity_name: &str,
    ) -> EntityReconstructionBodyGateHandle {
        self.additional_test_deps
            .gate_next_live_entity_body_completion(*agent_id, entity_name.to_string())
    }

    /// Pauses the next matching incomplete-replay entity body after its guest export returns but
    /// before the original durable Start receives a terminal.
    pub fn gate_next_incomplete_entity_reconstruction(
        &self,
        agent_id: &AgentId,
        entity_name: &str,
    ) -> EntityReconstructionBodyGateHandle {
        self.additional_test_deps
            .gate_next_incomplete_entity_reconstruction(*agent_id, entity_name.to_string())
    }

    /// Pauses the next successful agent invocation after the guest call and its tail work finish,
    /// but before the success is persisted to the owner oplog.
    pub fn gate_next_agent_invocation_success(
        &self,
        agent_id: &AgentId,
    ) -> AgentInvocationSuccessGateHandle {
        self.additional_test_deps
            .gate_next_agent_invocation_success(*agent_id, None)
    }

    /// Selects one function so earlier replayed successes do not consume the gate.
    pub fn gate_next_agent_function_success(
        &self,
        agent_id: &AgentId,
        function: &str,
    ) -> AgentInvocationSuccessGateHandle {
        self.additional_test_deps
            .gate_next_agent_invocation_success(*agent_id, Some(function.to_string()))
    }

    /// Pauses the next entity body immediately before invoking its guest export.
    pub fn gate_next_entity_body_start(
        &self,
        agent_id: &AgentId,
    ) -> EntityReconstructionBodyGateHandle {
        self.additional_test_deps
            .gate_next_entity_body_start(*agent_id)
    }

    /// Commits and pauses the next live monotonic clock call after its real Start, before End.
    pub async fn gate_next_monotonic_clock_start(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> anyhow::Result<golem_worker_executor::worker::instance::ClockNowGateHandle> {
        let worker = self
            .additional_test_deps
            .try_get_worker(owned_agent_id)
            .await
            .ok_or_else(|| anyhow!("worker {owned_agent_id} is not currently in ActiveAgents"))?;
        Ok(worker
            .owner_execution()
            .test_gate_next_monotonic_clock_start())
    }

    /// Pauses the next invocation once its `AgentInvocationStarted` is buffered and before it is
    /// committed, so the entry sits in the buffer while the test acts.
    pub async fn gate_next_invocation_started(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> anyhow::Result<IndexedExecutionGateHandle> {
        Ok(IndexedExecutionGate::install(
            &self.additional_test_deps.invocation_started_gates,
            owned_agent_id.agent_id,
        ))
    }

    /// Mutates the next completed historical entity body's in-memory response before terminal
    /// validation, without changing its recorded oplog terminal.
    pub fn diverge_next_completed_entity_reconstruction(&self, agent_id: &AgentId) {
        self.additional_test_deps
            .diverge_next_completed_entity_reconstruction(*agent_id);
    }

    /// Pauses the next historical entity reconstruction immediately after its resolver-owned
    /// reconstruction claim becomes visible.
    pub fn gate_next_entity_reconstruction_claim(
        &self,
        agent_id: &AgentId,
    ) -> IndexedExecutionGateHandle {
        self.additional_test_deps
            .gate_next_entity_reconstruction_claim(*agent_id)
    }

    /// Leaves earlier claims alone and pauses reconstruction of the exact recorded entity Start.
    pub fn gate_entity_reconstruction_claim_at(
        &self,
        agent_id: &AgentId,
        start: OplogIndex,
    ) -> IndexedExecutionGateHandle {
        let handle = self.gate_next_entity_reconstruction_claim(agent_id);
        handle
            .gate
            .expected_index
            .store(u64::from(start), Ordering::Release);
        handle
    }

    /// Pauses the given agent's next replayed accessor-call admission whose function name ends
    /// with `function_suffix`, at the given stage, until the returned handle is released.
    pub fn gate_next_replay_access_admission(
        &self,
        agent_id: &AgentId,
        function_suffix: &str,
        stage: ReplayAdmissionStage,
    ) -> ReplayAdmissionGateHandle {
        self.additional_test_deps.gate_next_replay_access_admission(
            *agent_id,
            function_suffix.to_string(),
            stage,
        )
    }

    /// Fires once the given agent's next direct (Store-holding) replay wait — a durable call
    /// waiting for its recorded terminal, or a positional read of an expected marker entry —
    /// whose function or expected marker name ends with `name_suffix` is reached.
    pub fn signal_next_direct_replay_wait(
        &self,
        agent_id: &AgentId,
        name_suffix: &str,
    ) -> DirectReplayWaitSignalHandle {
        self.additional_test_deps
            .signal_next_direct_replay_wait(*agent_id, name_suffix.to_string())
    }

    /// Signals while the Store queues the next HTTP contents-write acknowledgement.
    pub fn signal_next_http_contents_write_ready(
        &self,
        agent_id: &AgentId,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let (send, receive) = tokio::sync::oneshot::channel();
        self.additional_test_deps
            .http_contents_write_ready_signals
            .lock()
            .unwrap()
            .insert(*agent_id, send);
        receive
    }

    /// Whether the owner has published live admission after reconstruction settlement.
    pub async fn owner_replay_is_live(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> anyhow::Result<bool> {
        let worker = self
            .additional_test_deps
            .try_get_worker(owned_agent_id)
            .await
            .ok_or_else(|| anyhow!("worker {owned_agent_id} is not currently in ActiveAgents"))?;
        Ok(worker.owner_execution().test_replay_is_live().await?)
    }

    /// Whether the owner has clamped replay and is waiting to settle completed reconstructions.
    pub async fn owner_replay_is_settling(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> anyhow::Result<bool> {
        let worker = self
            .additional_test_deps
            .try_get_worker(owned_agent_id)
            .await
            .ok_or_else(|| anyhow!("worker {owned_agent_id} is not currently in ActiveAgents"))?;
        Ok(worker.owner_execution().test_replay_is_settling().await?)
    }

    /// Waits for the active owner generation to select a tool-owner failure and returns the same
    /// tool-operation metadata exposed through active entity inspection.
    pub async fn wait_for_tool_owner_failure(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> anyhow::Result<golem_worker_executor::durable_host::tool::ToolOperationSetMetadata> {
        let worker = self
            .additional_test_deps
            .try_get_worker(owned_agent_id)
            .await
            .ok_or_else(|| anyhow!("worker {owned_agent_id} is not currently in ActiveAgents"))?;
        Ok(worker
            .owner_execution()
            .test_wait_for_tool_owner_failure()
            .await)
    }

    /// Returns the per-worker memory requirement that the executor uses when
    /// reserving from the worker memory semaphore. Lets tests sanity-check that
    /// they have constrained the memory budget tightly enough to force
    /// eviction.
    pub async fn worker_memory_requirement(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> anyhow::Result<u64> {
        let worker = self
            .additional_test_deps
            .try_get_worker(owned_agent_id)
            .await
            .ok_or_else(|| anyhow!("worker {owned_agent_id} is not currently in ActiveAgents"))?;
        Ok(worker.memory_requirement().await?)
    }

    /// Lists the running agents of one agent type of the environment.
    pub async fn get_running_workers_metadata(
        &self,
        environment_id: &EnvironmentId,
        agent_type: &AgentTypeName,
        filter: Option<AgentFilter>,
    ) -> anyhow::Result<Vec<AgentMetadataDto>> {
        let response = self
            .client
            .clone()
            .get_running_workers_metadata(GetRunningWorkersMetadataRequest {
                type_id: golem_worker_executor::services::agent_types::local_type_id(
                    *environment_id,
                    agent_type,
                )
                .get(),
                environment_id: Some((*environment_id).into()),
                filter: filter.map(|f| f.into()),
                auth_ctx: Some(self.auth_ctx().into()),
            })
            .await
            .expect("Failed to get running workers metadata")
            .into_inner();

        match response.result {
            None => panic!("No response from get_running_workers_metadata"),
            Some(get_running_workers_metadata_response::Result::Success(success)) => Ok(success
                .workers
                .into_iter()
                .map(|w| w.try_into())
                .collect::<Result<_, _>>()
                .map_err(|e| anyhow!("Failed converting worker metadata: {e}"))?),
            Some(get_running_workers_metadata_response::Result::Failure(error)) => {
                Err(anyhow!("Failed to get worker metadata: {error:?}"))
            }
        }
    }
}

/// A single global, monotonically-increasing id allocator shared by
/// every test-r worker in the suite.
///
/// Workers parameterise tests on [`LastUniqueId`] (a type alias for the
/// auto-generated `UniqueIdsStub`); each call to `next()` round-trips via
/// the IPC HostedRpc transport to the parent-hosted [`LastUniqueIdOwner`]
/// and returns a fresh id. There is no per-worker partitioning anymore —
/// uniqueness is enforced by the single shared `AtomicU64` in the parent.
#[test_r::hosted_rpc]
pub trait UniqueIds {
    fn next(&self) -> u64;
}

/// Parent-side owner: lives in the top-level test process and serves
/// [`UniqueIds::next`] calls from every worker subprocess.
///
/// Intentionally **does not** derive [`Default`]: the derived zero-value
/// default would silently re-introduce `0` as the first id and break the
/// "never returns 0" contract preserved from the previous
/// `AtomicU16`-based shape. The manual `Default` impl below forwards to
/// [`LastUniqueIdOwner::new`] so callers using either entry point get a
/// counter that starts at `1`.
#[derive(Debug)]
pub struct LastUniqueIdOwner {
    next_id: AtomicU64,
}

impl LastUniqueIdOwner {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
        }
    }
}

impl Default for LastUniqueIdOwner {
    fn default() -> Self {
        Self::new()
    }
}

impl UniqueIds for LastUniqueIdOwner {
    fn next(&self) -> u64 {
        // Uniqueness is the only requirement — `Relaxed` is sufficient
        // because every distinct `fetch_add` necessarily yields a
        // distinct value, and HostedRpc dispatch is already serialised
        // per-dep at the runtime level.
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }
}

impl test_r::core::HostedRpcDep for LastUniqueIdOwner {
    type Stub = UniqueIdsStub;

    fn dispatch(&mut self, method_idx: u32, args: &[u8]) -> Result<Vec<u8>, String> {
        UniqueIdsDispatch::dispatch_unique_ids(self, method_idx, args)
    }

    fn build_stub(channel: test_r::core::HostedRpcChannel) -> Self::Stub {
        UniqueIdsStub::new(channel)
    }
}

/// Public name kept stable for downstream tests; internally this is the
/// macro-generated worker-side stub for the [`UniqueIds`] trait.
///
/// This is a type alias (not a wrapper), so:
/// - `&LastUniqueId` parameters and `inherit_test_dep!(LastUniqueId)`
///   downstream sites continue to compile unchanged.
/// - `LastUniqueId::next` resolves through the [`UniqueIds`] trait, so
///   callers in **other** crates that want to invoke it directly need
///   `use golem_worker_executor_test_utils::UniqueIds;` in scope.
/// - `Debug` output and panic messages will refer to the value as a
///   `UniqueIdsStub`, not as `LastUniqueId`.
pub type LastUniqueId = UniqueIdsStub;

#[cfg(test)]
mod last_unique_id_owner_tests {
    use super::{LastUniqueIdOwner, UniqueIds};
    use test_r::test;

    /// Pin the "never returns 0" contract preserved from the previous
    /// `AtomicU16`-based shape: the first id allocated by a fresh
    /// owner must be `1`, not `0`.
    #[test]
    fn new_starts_at_one() {
        let owner = LastUniqueIdOwner::new();
        assert_eq!(
            owner.next(),
            1,
            "first id from LastUniqueIdOwner::new() must be 1 to preserve the never-returns-0 contract"
        );
    }

    /// Pin that the manual `Default` impl forwards to `new()`. If a
    /// future refactor lets the derived `Default` slip back in, this
    /// test fires because the derived default would yield `0` first.
    #[test]
    fn default_starts_at_one() {
        let owner = <LastUniqueIdOwner as Default>::default();
        assert_eq!(
            owner.next(),
            1,
            "first id from LastUniqueIdOwner::default() must be 1; \
             a derived Default would re-introduce 0 here"
        );
    }

    /// Subsequent calls must produce distinct, monotonically increasing
    /// ids. This is the core uniqueness contract.
    #[test]
    fn next_is_strictly_monotonic_and_unique() {
        let owner = LastUniqueIdOwner::new();
        let a = owner.next();
        let b = owner.next();
        let c = owner.next();
        assert!(
            a < b && b < c,
            "ids must be strictly increasing: got {a}, {b}, {c}"
        );
        assert_ne!(a, 0, "no id may be 0");
    }
}

#[derive(Debug, Clone)]
pub struct TestContext {
    base_prefix: String,
    unique_id: u64,

    // account id to use during tests
    pub account_id: AccountId,
    // plan of the account id to use
    pub account_plan_id: PlanId,
    // roles of the account plan
    pub account_roles: BTreeSet<AccountRole>,
    // tokens of account to use
    pub account_token: TokenSecret,
    // application id to use during tests
    pub application_id: ApplicationId,
    // default environment id to use during tests
    pub default_environment_id: EnvironmentId,
    /// Invocation loops of every executor started on this context. All of them share the
    /// context's storage, so before a further executor is started, the loops of the already
    /// shut-down ones must have exited: an in-process executor is not a process, and dropping it
    /// does not by itself stop its workers from writing to their oplogs.
    executor_invocation_loops: Arc<std::sync::Mutex<Vec<InvocationLoops>>>,
}

impl TestContext {
    pub fn new(last_unique_id: &LastUniqueId) -> Self {
        let base_prefix = Uuid::new_v4().to_string();
        let unique_id = last_unique_id.next();

        let account_id = AccountId::new();
        let account_plan_id = PlanId::new();
        let account_roles = BTreeSet::new();
        let application_id = ApplicationId::new();
        let default_environment_id = EnvironmentId::new();
        let account_token = TokenSecret::new();

        Self {
            base_prefix,
            unique_id,
            account_id,
            account_plan_id,
            account_roles,
            account_token,
            application_id,
            default_environment_id,
            executor_invocation_loops: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    pub fn redis_prefix(&self) -> String {
        format!("test-{}-{}:", self.base_prefix, self.unique_id)
    }

    /// Waits until the workers of every shut-down executor previously started on this context
    /// stopped executing. Executors that are still running are left alone.
    pub async fn wait_for_shut_down_executors(&self) -> anyhow::Result<()> {
        let previous = self.executor_invocation_loops.lock().unwrap().clone();
        let mut drained = Vec::new();
        for loops in &previous {
            if !loops.is_shut_down() {
                continue;
            }
            let result = tokio::time::timeout(Duration::from_secs(10), loops.wait_for_exit())
                .await
                .map_err(|_| anyhow!(
                    "Executor tasks did not exit within 10s; refusing to start a replacement over the same storage ({})",
                    loops.describe_pending_exit()
                ))?;
            result.map_err(anyhow::Error::msg)?;
            drained.push(loops.clone());
        }
        self.executor_invocation_loops
            .lock()
            .unwrap()
            .retain(|loops| !drained.iter().any(|drained| loops.same_executor(drained)));
        Ok(())
    }

    fn register_executor(&self, invocation_loops: InvocationLoops) {
        self.executor_invocation_loops
            .lock()
            .unwrap()
            .push(invocation_loops);
    }
}

pub async fn start(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
) -> anyhow::Result<TestWorkerExecutor> {
    start_with_overrides(deps, context, TestExecutorOverrides::default()).await
}

pub async fn start_with_snapshot_policy(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    snapshot_policy: SnapshotPolicy,
) -> anyhow::Result<TestWorkerExecutor> {
    let overrides = TestExecutorOverrides::configured(move |config| {
        config.oplog.default_snapshotting = snapshot_policy.clone();
    });
    start_with_overrides(deps, context, overrides).await
}

pub async fn start_with_http_client_config(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    http_client: HttpClientConfig,
) -> anyhow::Result<TestWorkerExecutor> {
    let overrides = TestExecutorOverrides::configured(move |config| {
        config.http_client = http_client.clone();
    });
    start_with_overrides(deps, context, overrides).await
}

pub async fn start_with_oplog_config(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    oplog_config_override: Option<OplogConfig>,
) -> anyhow::Result<TestWorkerExecutor> {
    let overrides = TestExecutorOverrides::configured(move |config| {
        if let Some(oplog) = &oplog_config_override {
            config.oplog = oplog.clone();
        }
    });
    start_with_overrides(deps, context, overrides).await
}

pub async fn start_with_redis_cache(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
) -> anyhow::Result<TestWorkerExecutor> {
    let redis = deps.redis.clone();
    redis.assert_valid();

    let mut config = make_base_test_config(deps);
    apply_sqlite_storage_config(&mut config, deps, context);
    config.key_value_storage =
        KeyValueStorageConfig::NamespaceRouted(KeyValueStorageNamespaceRoutedConfig {
            cache: KeyValueStorageCacheConfig::Redis(RedisConfig {
                port: redis.public_port(),
                key_prefix: context.redis_prefix(),
                ..Default::default()
            }),
            persistent: KeyValueStorageInnerConfig::Sqlite(sqlite_storage_config(deps, context)),
        });
    config.indexed_storage = IndexedStorageConfig::Sqlite(derive_disjoint_sqlite_config(
        &sqlite_storage_config(deps, context),
        "indexed",
    ));

    let mut executor =
        start_executor_with_config(deps, context, config, TestExecutorOverrides::default()).await?;
    executor.started_with = Some(restart::StartedWith::RedisCache);
    Ok(executor)
}

/// Overrides for customizing the test executor. Allows wrapping services with
/// failure-injecting wrappers and modifying the GolemConfig.
type ConfigureFn = dyn Fn(&mut GolemConfig) + Send + Sync;
type WrapKeyValueServiceFn =
    dyn Fn(Arc<dyn KeyValueService>) -> Arc<dyn KeyValueService> + Send + Sync;
type WrapKeyValueStorageFn = dyn Fn(Arc<dyn KeyValueStorage + Send + Sync>) -> Arc<dyn KeyValueStorage + Send + Sync>
    + Send
    + Sync;
type WrapSchedulerStorageFn = scheduler_storage_decorator::WrapSchedulerStorage;
type WrapBlobStorageFn = dyn Fn(Arc<dyn BlobStorage>) -> Arc<dyn BlobStorage> + Send + Sync;
type WrapBlobStoreServiceFn =
    dyn Fn(Arc<dyn BlobStoreService>) -> Arc<dyn BlobStoreService> + Send + Sync;
type WrapRdbmsServiceFn = dyn Fn(Arc<dyn RdbmsService>) -> Arc<dyn RdbmsService> + Send + Sync;
type WrapComponentServiceFn =
    dyn Fn(Arc<dyn ComponentService>) -> Arc<dyn ComponentService> + Send + Sync;
type WrapRpcFn = dyn Fn(Arc<dyn Rpc>) -> Arc<dyn Rpc> + Send + Sync;
type WrapWorkerEnumerationServiceFn =
    dyn Fn(Arc<dyn WorkerEnumerationService>) -> Arc<dyn WorkerEnumerationService> + Send + Sync;
type CreateCardServiceFn = dyn Fn() -> Arc<dyn CardService> + Send + Sync;
type CreateDirectInvocationAuthFn = dyn Fn() -> Arc<dyn DirectInvocationAuthService> + Send + Sync;
type WrapShardServiceFn = dyn Fn(Arc<dyn ShardService>) -> Arc<dyn ShardService> + Send + Sync;
type CreateMemoryProbeFn = dyn Fn(u64) -> Box<dyn MemoryProbe> + Send + Sync;

#[derive(Clone, Default)]
pub struct TestExecutorOverrides {
    pub configure: Option<Arc<ConfigureFn>>,
    pub wrap_key_value_service: Option<Arc<WrapKeyValueServiceFn>>,
    /// Wraps the key-value *storage* every executor service is built on, above the retry
    /// decorator, so injected failures reach the services as an outage that outlived the retry
    /// budget would.
    pub wrap_key_value_storage: Option<Arc<WrapKeyValueStorageFn>>,
    /// Wraps the configured scheduler backend, allowing tests to gate the real persistence call.
    pub wrap_scheduler_storage: Option<Arc<WrapSchedulerStorageFn>>,
    /// Wraps the blob storage every executor service is built on, so injected failures reach
    /// the services as an outage that outlived the retry budget of the backend would.
    pub wrap_blob_storage: Option<Arc<WrapBlobStorageFn>>,
    pub wrap_blob_store_service: Option<Arc<WrapBlobStoreServiceFn>>,
    pub wrap_rdbms_service: Option<Arc<WrapRdbmsServiceFn>>,
    pub wrap_component_service: Option<Arc<WrapComponentServiceFn>>,
    pub wrap_rpc: Option<Arc<WrapRpcFn>>,
    pub wrap_worker_enumeration_service: Option<Arc<WrapWorkerEnumerationServiceFn>>,
    /// Wraps the executor's `ShardService`, so a test can observe or fake which
    /// agents this executor owns. Everything that gates on ownership reads it,
    /// including the periodic re-check a caller parked in
    /// `Worker::wait_for_invocation_result` runs.
    pub wrap_shard_service: Option<Arc<WrapShardServiceFn>>,
    pub create_card_service: Option<Arc<CreateCardServiceFn>>,
    /// Creates the measured-admission probe for the limit pinned by
    /// `system_memory_override`, in place of the fixed probe that reports no usage.
    pub create_memory_probe: Option<Arc<CreateMemoryProbeFn>>,
    /// Starts the production invalidation subscriber against the configured registry.
    pub start_registry_invalidation_handler: bool,
    pub create_direct_invocation_auth: Option<Arc<CreateDirectInvocationAuthFn>>,
    pub environment_state_service: Option<Arc<dyn EnvironmentStateService>>,
    /// Replaces the named quota service so tests can assert the owner environment used by
    /// quota-token operations.
    pub quota_service: Option<Arc<dyn QuotaService>>,
    /// Replaces configured account limits for the `TestWorkerCtx` bootstrap.
    pub resource_limits: Option<Arc<dyn ResourceLimits>>,
    pub native_tool_metadata: Option<golem_common::schema::tool::Tool>,
    pub native_replay_upgrade_probe: Option<Arc<NativeReplayUpgradeProbe>>,
    pub native_scratch_probe: Option<Arc<NativeScratchProbe>>,
    pub native_cancellation_probe: Option<Arc<NativeCancellationProbe>>,
    /// Named retry policies that the executor's `EnvironmentStateService`
    /// should expose to running agents (mirrors `retryPolicyDefaults` in
    /// `golem.yaml`).  When `None`, an empty policy list is used.
    pub retry_policies: Option<Vec<NamedRetryPolicy>>,
    /// Keeps filesystem snapshots in this store, with these upload settings, on any storage
    /// mode. A test keeps the store across restarts of the executor. When `None`, the
    /// configuration decides.
    pub filesystem_snapshot_store: Option<(
        golem_worker_executor::filesystem_snapshot_testing::TestFilesystemSnapshotStore,
        golem_worker_executor::services::golem_config::FilesystemSnapshotUploadConfig,
    )>,
    /// The worker service that the executor calls; see
    /// [`TestExecutorOverrides::with_worker_service`].
    pub worker_service: Option<EmulatedWorkerService>,
    /// The owner of the creation records of accepted invocations; see
    /// [`TestExecutorOverrides::with_creation_records`]. When `None`, no invocation has one.
    pub creation_records: Option<Arc<creation_records::CreationRecordSupplier>>,
}

impl TestExecutorOverrides {
    /// Overrides that only change the executor configuration with `configure`.
    pub fn configured(configure: impl Fn(&mut GolemConfig) + Send + Sync + 'static) -> Self {
        Self {
            configure: Some(Arc::new(configure)),
            ..Default::default()
        }
    }

    /// Overrides that turn on `wasi:sockets` for agents, which the executor refuses by default.
    pub fn agent_sockets_enabled() -> Self {
        Self::default().with_agent_sockets()
    }

    /// Turns on `wasi:sockets` for agents after any `configure` already set.
    pub fn with_agent_sockets(self) -> Self {
        let configure = self.configure.clone();
        Self {
            configure: Some(Arc::new(move |config| {
                if let Some(configure) = &configure {
                    configure(config);
                }
                config.agent_sockets.enabled = true;
            })),
            ..self
        }
    }

    /// Points the executor's `public_worker_api` at `worker_service`, after any `configure`
    /// already set, and connects the service to the executor on each start, including
    /// `restart`. Panics when the overrides already have a worker service, because replacing
    /// it would silently drop what the caller's emulator records.
    pub fn with_worker_service(self, worker_service: &EmulatedWorkerService) -> Self {
        assert!(
            self.worker_service.is_none(),
            "the overrides already have an emulated worker service"
        );
        let configure = self.configure.clone();
        let port = worker_service.port();
        Self {
            configure: Some(Arc::new(move |config| {
                if let Some(configure) = &configure {
                    configure(config);
                }
                config.public_worker_api.host = "127.0.0.1".to_string();
                config.public_worker_api.port = port;
            })),
            worker_service: Some(worker_service.clone()),
            ..self
        }
    }

    /// Gives the executor the production card service, `CardServiceDefault`, over a registry
    /// client that calls `registry`. Each start, including `restart`, builds a new card service
    /// with an empty cache over the same `registry`.
    pub fn with_registry(self, registry: &EmulatedRegistryService) -> Self {
        let registry = registry.clone();
        Self {
            create_card_service: Some(Arc::new(move || {
                Arc::new(CardServiceDefault::new(Arc::new(registry.client())))
            })),
            ..self
        }
    }

    /// Connects the executor's registry clients and production invalidation subscriber to
    /// `registry`, in addition to using its production card service.
    pub fn with_registry_invalidations(self, registry: &EmulatedRegistryService) -> Self {
        let overrides = self.with_registry(registry);
        let configure = overrides.configure.clone();
        let registry_config = registry.config();
        Self {
            start_registry_invalidation_handler: true,
            configure: Some(Arc::new(move |config| {
                if let Some(configure) = &configure {
                    configure(config);
                }
                config.registry_service = registry_config.clone();
            })),
            ..overrides
        }
    }

    /// Gives the executor `service` as its environment state service, on each start including
    /// `restart`.
    pub fn with_environment_state<S: EnvironmentStateService + 'static>(
        self,
        service: &Arc<S>,
    ) -> Self {
        Self {
            environment_state_service: Some(service.clone()),
            ..self
        }
    }
}

fn make_base_test_config(deps: &WorkerExecutorTestDependencies) -> GolemConfig {
    GolemConfig {
        golem_issuer: Arc::new(OnceLock::from(
            "https://issuer.golem-test.example"
                .parse::<GolemIssuer>()
                .unwrap(),
        )),
        blob_storage: BlobStorageConfig::LocalFileSystem(LocalFileSystemBlobStorageConfig {
            root: deps.data_dir.path().join("blobs"),
        }),
        http_port: 0,
        grpc: GrpcApiConfig {
            port: 0,
            tls: GrpcServerTlsConfig::disabled(),
            ..Default::default()
        },
        compiled_component_service: CompiledComponentServiceConfig::Enabled(
            CompiledComponentServiceEnabledConfig {},
        ),
        agent_types_service: AgentTypesServiceConfig::Local(AgentTypesServiceLocalConfig {}),
        engine: EngineConfig {
            enable_fs_cache: true,
        },
        // Use Disabled resource limits so Worker::new() can call initialize_account
        // without attempting a gRPC connection to a registry service that does
        // not exist in this test setup.
        resource_limits: ResourceLimitsConfig::Disabled(ResourceLimitsDisabledConfig {}),
        resource_usage_metering: ResourceUsageMeteringConfig::all_enabled(),
        ..Default::default()
    }
}

pub fn sqlite_storage_config(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
) -> DbSqliteConfig {
    let database = deps
        .data_dir
        .path()
        .join(format!(
            "worker-executor-{}.db",
            context.redis_prefix().replace(':', "_")
        ))
        .to_string_lossy()
        .into_owned();

    DbSqliteConfig {
        database,
        max_connections: 8,
        foreign_keys: false,
    }
}

pub fn scheduler_sqlite_storage_config(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
) -> DbSqliteConfig {
    let database = deps
        .data_dir
        .path()
        .join(format!(
            "worker-executor-scheduler-{}.db",
            context.redis_prefix().replace(':', "_")
        ))
        .to_string_lossy()
        .into_owned();

    DbSqliteConfig {
        database,
        max_connections: 8,
        foreign_keys: false,
    }
}

/// Raises the owning epoch stored for `owned_agent_id`'s oplog to `epoch`, as a newer owner
/// opening it on another executor would. The executor's own shard assignment is left alone, so
/// its next oplog write is refused: this is the zombie side of a shard move.
///
/// Reaches the storage of executors started with the SQLite storage config (`start`,
/// `start_with_overrides`), whose indexed storage lives in its own file next to
/// the key-value one.
pub async fn take_agent_oplog_over_at_epoch(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    owned_agent_id: &OwnedAgentId,
    epoch: u64,
) -> anyhow::Result<()> {
    let storage = SqliteIndexedStorage::configured(&derive_disjoint_sqlite_config(
        &sqlite_storage_config(deps, context),
        "indexed",
    ))
    .await
    .map_err(|err| anyhow!(err))?;
    // The namespace and key the executor's own open records its epoch under.
    storage
        .set_key_epoch(
            "oplog",
            "test_take_over",
            IndexedStorageNamespace::OpLog {
                owned_agent_id: owned_agent_id.clone(),
                agent_mode: AgentMode::Durable,
            },
            &owned_agent_id.storage_key(),
            ShardEpoch(epoch),
        )
        .await?;
    Ok(())
}

/// Moves the retained start of the agent's oplog forward to `index`, in the persistent key-value
/// storage that executors started with either storage config read it from. Call it while no
/// executor runs; the next executor opens the oplog with the new start.
pub async fn force_oplog_retained_start(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    owned_agent_id: &OwnedAgentId,
    index: OplogIndex,
) -> anyhow::Result<()> {
    use golem_worker_executor::services::oplog::retention::OplogRetention;
    use golem_worker_executor::storage::keyvalue::KeyValueStorageNamespace;

    let storage =
        golem_worker_executor::storage::keyvalue::sqlite::SqliteKeyValueStorage::configured(
            &sqlite_storage_config(deps, context),
        )
        .await
        .map_err(|err| anyhow!(err))?;
    let retention = OplogRetention::at_boundary(index, ComponentRevision::INITIAL);
    let encoded = golem_common::serialization::serialize(&retention).map_err(|err| anyhow!(err))?;
    storage
        .set(
            "oplog",
            "force_retained_start",
            "oplog_retention",
            KeyValueStorageNamespace::AgentOplogRetention {
                owned_agent_id: owned_agent_id.clone(),
            },
            "Durable",
            &encoded,
        )
        .await?;
    Ok(())
}

/// Removes the cached status and the invocation result index of the agent incarnation
/// `fingerprint` from the key-value storage of executors started with the SQLite storage config.
/// The clean status checkpoint stays. Call it while no executor runs; the next executor then
/// answers the status and the results by key from the checkpoint and the oplog. Gives the number
/// of status keys and the number of result index keys that it removed.
pub async fn remove_cached_status_and_result_index(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    owned_agent_id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
) -> anyhow::Result<(usize, usize)> {
    use golem_worker_executor::storage::keyvalue::KeyValueStorageNamespace;

    let storage =
        golem_worker_executor::storage::keyvalue::sqlite::SqliteKeyValueStorage::configured(
            &sqlite_storage_config(deps, context),
        )
        .await
        .map_err(|err| anyhow!(err))?;
    let storage = &storage;
    let namespaces = [
        KeyValueStorageNamespace::AgentStatus {
            owned_agent_id: owned_agent_id.clone(),
            fingerprint,
        },
        KeyValueStorageNamespace::AgentInvocationResultIndex {
            owned_agent_id: owned_agent_id.clone(),
            fingerprint,
        },
    ];
    let [status, result_index] =
        namespaces.map(|namespace| remove_key_value_namespace(storage, namespace));
    futures::future::try_join(status, result_index).await
}

/// Removes the clean status checkpoint of the agent incarnation `fingerprint` from the key-value
/// storage of executors started with the SQLite storage config. Call it while no executor runs.
/// Gives the number of keys that it removed.
pub async fn remove_status_checkpoint(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    owned_agent_id: &OwnedAgentId,
    fingerprint: AgentFingerprint,
) -> anyhow::Result<usize> {
    let storage =
        golem_worker_executor::storage::keyvalue::sqlite::SqliteKeyValueStorage::configured(
            &sqlite_storage_config(deps, context),
        )
        .await
        .map_err(|err| anyhow!(err))?;
    remove_key_value_namespace(
        &storage,
        golem_worker_executor::storage::keyvalue::KeyValueStorageNamespace::AgentStatusCheckpoint {
            owned_agent_id: owned_agent_id.clone(),
            fingerprint,
        },
    )
    .await
}

/// Removes every key of `namespace` and gives the number of keys that it removed.
async fn remove_key_value_namespace(
    storage: &golem_worker_executor::storage::keyvalue::sqlite::SqliteKeyValueStorage,
    namespace: golem_worker_executor::storage::keyvalue::KeyValueStorageNamespace,
) -> anyhow::Result<usize> {
    let keys = storage
        .keys("test", "remove_cached_status", namespace.clone())
        .await?;
    let count = keys.len();
    storage
        .del_many("test", "remove_cached_status", namespace, keys.into())
        .await?;
    Ok(count)
}

/// The indexed storage of executors started with the SQLite storage config (`start`,
/// `start_with_overrides`, `start_with_oplog_config`).
async fn sqlite_indexed_storage(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
) -> anyhow::Result<SqliteIndexedStorage> {
    SqliteIndexedStorage::configured(&derive_disjoint_sqlite_config(
        &sqlite_storage_config(deps, context),
        "indexed",
    ))
    .await
    .map_err(|err| anyhow!(err))
}

/// The chunks that the compressed archive `level` holds for the durable agent, as stored: each
/// with the oplog index of its last entry. Read without going through any executor.
pub async fn archived_oplog_chunks(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    owned_agent_id: &OwnedAgentId,
    level: usize,
) -> anyhow::Result<Vec<(u64, Vec<u8>)>> {
    let storage = sqlite_indexed_storage(deps, context).await?;
    Ok(storage
        .read(
            "compressed_oplog",
            "test_read",
            "compressed_entry",
            IndexedStorageNamespace::CompressedOpLog {
                owned_agent_id: owned_agent_id.clone(),
                agent_mode: AgentMode::Durable,
                level,
            },
            &owned_agent_id.storage_key(),
            0,
            i64::MAX as u64,
        )
        .await?)
}

/// Replaces the chunk at `position` (0 is the oldest) of the compressed archive `level` of the
/// durable agent with a truncated encoding of its entries: the chunk decompresses, but its entries
/// do not deserialize, as with a chunk whose write was cut short. The other chunks stay as they
/// are. The storage is reached as by [`take_agent_oplog_over_at_epoch`], so no executor may run on
/// it meanwhile.
pub async fn truncate_archived_oplog_chunk(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    owned_agent_id: &OwnedAgentId,
    level: usize,
    position: usize,
) -> anyhow::Result<()> {
    use golem_worker_executor::services::oplog::CompressedOplogChunk;

    let chunks = archived_oplog_chunks(deps, context, owned_agent_id, level).await?;
    let (truncated_id, stored) = chunks.get(position).ok_or_else(|| {
        anyhow!(
            "archive level {level} holds {} chunks of {owned_agent_id}, none at {position}",
            chunks.len()
        )
    })?;
    let chunk: CompressedOplogChunk =
        golem_common::serialization::deserialize(stored).map_err(|err| anyhow!(err))?;
    let entries = chunk.decompress()?;
    let encoded = golem_common::serialization::serialize(&entries).map_err(|err| anyhow!(err))?;
    let truncated = CompressedOplogChunk {
        count: chunk.count,
        compressed_data: zstd::encode_all(&encoded[..encoded.len() / 2], 0)?,
        pin: chunk.pin,
    };

    let storage = sqlite_indexed_storage(deps, context).await?;
    let namespace = IndexedStorageNamespace::CompressedOpLog {
        owned_agent_id: owned_agent_id.clone(),
        agent_mode: AgentMode::Durable,
        level,
    };
    let key = owned_agent_id.storage_key();
    let (last_id, _) = chunks.last().expect("the chunks are not empty");
    storage
        .drop_prefix(
            "compressed_oplog",
            "test_truncate",
            namespace.clone(),
            &key,
            *last_id,
            None,
        )
        .await?;
    for (id, value) in &chunks {
        let value = if id == truncated_id {
            golem_common::serialization::serialize(&truncated).map_err(|err| anyhow!(err))?
        } else {
            value.clone()
        };
        storage
            .append(
                "compressed_oplog",
                "test_truncate",
                "compressed_entry",
                namespace.clone(),
                &key,
                *id,
                value,
                None,
            )
            .await?;
    }
    Ok(())
}

/// Writes the `Create` entry of the durable agent `source`, with the ID of `target`, as the whole
/// durable oplog of `target`. `target` then exists and owns the key of `source`, as when two keys
/// derive the same ID. The storage is reached as by [`take_agent_oplog_over_at_epoch`], so no
/// executor may run on it meanwhile.
pub async fn copy_create_entry_to(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    source: &OwnedAgentId,
    target: &OwnedAgentId,
) -> anyhow::Result<()> {
    let storage = sqlite_indexed_storage(deps, context).await?;
    let namespace = |owned_agent_id: &OwnedAgentId| IndexedStorageNamespace::OpLog {
        owned_agent_id: owned_agent_id.clone(),
        agent_mode: AgentMode::Durable,
    };
    let stored = storage
        .read(
            "oplog",
            "test_read",
            "entry",
            namespace(source),
            &source.storage_key(),
            OplogIndex::INITIAL.as_u64(),
            OplogIndex::INITIAL.as_u64(),
        )
        .await?;
    let (id, value) = stored
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("the oplog of {source} is empty"))?;
    let mut entry: OplogEntry =
        golem_common::serialization::deserialize(&value).map_err(|err| anyhow!(err))?;
    let OplogEntry::Create { parameters, .. } = &mut entry else {
        anyhow::bail!("the first entry of {source} is not a Create entry");
    };
    parameters.agent_id = target.agent_id;
    storage
        .append(
            "oplog",
            "test_copy_create",
            "entry",
            namespace(target),
            &target.storage_key(),
            id,
            golem_common::serialization::serialize(&entry).map_err(|err| anyhow!(err))?,
            None,
        )
        .await?;
    Ok(())
}

/// Copies a durable agent's complete oplog to another ID while retaining the source's key.
/// Both executors must be stopped, as for [`copy_create_entry_to`].
pub async fn copy_agent_oplog_to(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    source: &OwnedAgentId,
    target: &OwnedAgentId,
) -> anyhow::Result<()> {
    copy_create_entry_to(deps, context, source, target).await?;
    let storage = sqlite_indexed_storage(deps, context).await?;
    let namespace = |agent: &OwnedAgentId| IndexedStorageNamespace::OpLog {
        owned_agent_id: agent.clone(),
        agent_mode: AgentMode::Durable,
    };
    let last = storage
        .last_id(
            "oplog",
            "test_read",
            "entry",
            namespace(source),
            &source.storage_key(),
        )
        .await?
        .ok_or_else(|| anyhow!("the oplog of {source} is empty"))?;
    let entries = storage
        .read(
            "oplog",
            "test_read",
            "entry",
            namespace(source),
            &source.storage_key(),
            OplogIndex::INITIAL.as_u64() + 1,
            last,
        )
        .await?;
    for (id, value) in entries {
        storage
            .append(
                "oplog",
                "test_copy",
                "entry",
                namespace(target),
                &target.storage_key(),
                id,
                value,
                None,
            )
            .await?;
    }
    Ok(())
}

/// Replaces the stored bytes of the entry at `index` in the primary oplog of the durable agent with
/// bytes that do not decode as an oplog entry. Every other entry keeps its bytes. Call it while no
/// executor runs.
pub async fn corrupt_primary_oplog_entry(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    owned_agent_id: &OwnedAgentId,
    index: OplogIndex,
) -> anyhow::Result<()> {
    let storage = sqlite_indexed_storage(deps, context).await?;
    let namespace = IndexedStorageNamespace::OpLog {
        owned_agent_id: owned_agent_id.clone(),
        agent_mode: AgentMode::Durable,
    };
    let key = owned_agent_id.storage_key();
    let prefix = storage
        .read(
            "oplog",
            "test_read",
            "entry",
            namespace.clone(),
            &key,
            OplogIndex::INITIAL.as_u64(),
            index.as_u64(),
        )
        .await?;
    anyhow::ensure!(
        prefix.last().map(|(id, _)| *id) == Some(index.as_u64()),
        "the primary oplog of {owned_agent_id} has no entry at {index}"
    );
    storage
        .drop_prefix(
            "oplog",
            "test_corrupt",
            namespace.clone(),
            &key,
            index.as_u64(),
            None,
        )
        .await?;
    for (id, value) in prefix {
        let value = if id == index.as_u64() {
            vec![0xff; 8]
        } else {
            value
        };
        storage
            .append(
                "oplog",
                "test_corrupt",
                "entry",
                namespace.clone(),
                &key,
                id,
                value,
                None,
            )
            .await?;
    }
    Ok(())
}

/// The entries from `first` to `last`, both included, that the primary oplog of the durable agent
/// holds in storage. The read goes through no executor and no retention layer, so it also reads
/// the entries below the retained start.
pub async fn stored_primary_oplog_entries(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    owned_agent_id: &OwnedAgentId,
    first: OplogIndex,
    last: OplogIndex,
) -> anyhow::Result<Box<[(OplogIndex, OplogEntry)]>> {
    let storage = sqlite_indexed_storage(deps, context).await?;
    storage
        .read(
            "oplog",
            "test_read",
            "entry",
            IndexedStorageNamespace::OpLog {
                owned_agent_id: owned_agent_id.clone(),
                agent_mode: AgentMode::Durable,
            },
            &owned_agent_id.storage_key(),
            first.as_u64(),
            last.as_u64(),
        )
        .await?
        .into_iter()
        .map(|(index, bytes)| {
            golem_common::serialization::deserialize(&bytes)
                .map(|entry| (OplogIndex::from_u64(index), entry))
                .map_err(|err| anyhow!(err))
        })
        .collect()
}

/// How many entries the agent's durable oplog holds in storage, read without going through any
/// executor - the same storage [`take_agent_oplog_over_at_epoch`] writes to.
pub async fn agent_oplog_length(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    owned_agent_id: &OwnedAgentId,
) -> anyhow::Result<u64> {
    let storage = SqliteIndexedStorage::configured(&derive_disjoint_sqlite_config(
        &sqlite_storage_config(deps, context),
        "indexed",
    ))
    .await
    .map_err(|err| anyhow!(err))?;
    Ok(storage
        .length(
            "oplog",
            "test_length",
            IndexedStorageNamespace::OpLog {
                owned_agent_id: owned_agent_id.clone(),
                agent_mode: AgentMode::Durable,
            },
            &owned_agent_id.storage_key(),
        )
        .await?)
}

fn apply_sqlite_storage_config(
    config: &mut GolemConfig,
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
) {
    config.key_value_storage = KeyValueStorageConfig::Sqlite(sqlite_storage_config(deps, context));
    config.indexed_storage =
        IndexedStorageConfig::KVStoreSqlite(IndexedStorageKVStoreSqliteConfig {});
    config.scheduler_storage =
        SchedulerStorageConfig::Sqlite(scheduler_sqlite_storage_config(deps, context));
}

/// Removes every cached agent of `agents`, so that no cached agent keeps the service graph of
/// the executor. Fails at once, and names the agent, when the cache refuses a removal.
async fn remove_cached_agents<Ctx: WorkerCtx>(agents: &ActiveAgents<Ctx>) -> anyhow::Result<()> {
    use futures::{StreamExt as _, TryStreamExt as _};
    futures::stream::iter(agents.snapshot().await)
        .map(Ok)
        .try_for_each(|(agent_id, worker)| async move {
            if agents.remove_worker(&worker, false).await {
                Ok(())
            } else {
                Err(anyhow!(
                    "the cached agent {agent_id} was not removed from the released executor"
                ))
            }
        })
        .await
}

async fn start_executor_with_config(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    config: GolemConfig,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<TestWorkerExecutor> {
    let prometheus = golem_worker_executor::metrics::register_all();

    let handle = Handle::current();
    let mut join_set = JoinSet::new();

    // Allocate the AdditionalTestDeps here so that the same instance is shared
    // between the bootstrap (via `create_additional_deps`) and the
    // `TestWorkerExecutor` returned to the test (so tests can observe and
    // mutate per-worker test-only state, e.g. eviction).
    let additional_test_deps = AdditionalTestDeps {
        creation_records: overrides.creation_records.clone(),
        ..AdditionalTestDeps::new()
    };
    let services = Arc::new(Mutex::new(None));
    let worker_service = overrides.worker_service.clone();

    context.wait_for_shut_down_executors().await?;
    // The future of an executor start is large. It lives on the heap, so a test that starts
    // several executors keeps a small stack.
    let details = Box::pin(run(
        config,
        prometheus.clone(),
        handle,
        deps.component_service_directory.clone(),
        overrides,
        additional_test_deps.clone(),
        services.clone(),
        &mut join_set,
    ))
    .await?;
    context.register_executor(details.invocation_loops.clone());
    let grpc_port = details.grpc_port;
    let leak_detector = details.leak_detector.clone();
    let details = Arc::new(details);

    let start = std::time::Instant::now();
    loop {
        info!("Waiting for worker-executor to be reachable on port {grpc_port}");
        let channel = Channel::from_shared(format!("http://127.0.0.1:{grpc_port}"))
            .expect("Valid URI")
            .connect()
            .await;

        if let Ok(channel) = channel {
            let otel_channel = ServiceBuilder::new()
                .layer(tonic_tracing_opentelemetry::middleware::client::OtelGrpcLayer)
                .service(channel);
            let client = WorkerExecutorClient::new(otel_channel)
                .max_decoding_message_size(32 * 1024 * 1024)
                .max_encoding_message_size(32 * 1024 * 1024);
            if let Some(worker_service) = &worker_service {
                let component_service = services
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|services| services.component_service());
                worker_service.attach(client.clone(), component_service, details.shutdown.token());
            }
            break Ok(TestWorkerExecutor {
                _join_set: Arc::new(join_set),
                _run_details: details,
                deps: deps.clone(),
                client,
                context: context.clone(),
                additional_test_deps,
                services: services.lock().unwrap().take(),
                production_active_agents: None,
                production_oplog: None,
                concurrent_resource_entry: None,
                leak_detector,
                caller: None,
                started_with: None,
                requester: None,
            });
        } else if start.elapsed().as_secs() > 10 {
            break Err(anyhow::anyhow!("Timeout waiting for server to start"));
        }
    }
}

pub async fn start_with_overrides(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<TestWorkerExecutor> {
    let mut config = make_base_test_config(deps);
    apply_sqlite_storage_config(&mut config, deps, context);
    config.memory = MemoryConfig {
        ..Default::default()
    };

    if let Some(configure) = &overrides.configure {
        configure(&mut config);
    }

    let mut executor = start_executor_with_config(deps, context, config, overrides.clone()).await?;
    executor.started_with = Some(restart::StartedWith::Overrides(Box::new(overrides)));
    Ok(executor)
}

async fn run(
    golem_config: GolemConfig,
    prometheus_registry: Registry,
    runtime: Handle,
    component_service_directory: PathBuf,
    overrides: TestExecutorOverrides,
    additional_test_deps: AdditionalTestDeps,
    services: Arc<Mutex<Option<golem_worker_executor::services::All<TestWorkerCtx>>>>,
    join_set: &mut JoinSet<Result<(), Error>>,
) -> Result<RunDetails, Error> {
    info!("Golem Worker Executor starting up...");

    let start_registry_invalidation_handler = overrides.start_registry_invalidation_handler;
    bootstrap_and_run_worker_executor(
        &TestServerBootstrap {
            component_service_directory,
            overrides,
            additional_test_deps,
            services,
        },
        golem_config,
        prometheus_registry,
        runtime,
        join_set,
        start_registry_invalidation_handler,
    )
    .await
}

pub struct TestWorkerCtx {
    durable_ctx: DurableWorkerCtx<TestWorkerCtx>,
    additional_test_deps: AdditionalTestDeps,
    agent_id: AgentId,
    // Last so the durable context and its resources are destroyed before the receipts are sent.
    entity_disposal: EntityDisposalReceipt,
    _runtime_disposal: RuntimeDisposalReceipt,
}

#[derive(Default)]
struct EntityDisposalReceipt(Option<(tokio::sync::mpsc::UnboundedSender<OplogIndex>, OplogIndex)>);

/// The caller that an entity Store held for the invocation that its loop runs, right before and
/// right after the Store removed its entity invocation.
#[derive(Clone, Debug)]
pub struct EntityScopeRemoval {
    pub caller_before: Option<Caller>,
    pub caller_after: Option<Caller>,
}

impl Drop for EntityDisposalReceipt {
    fn drop(&mut self) {
        if let Some((sender, start)) = self.0.take() {
            let _ = sender.send(start);
        }
    }
}

#[derive(Default)]
struct RuntimeDisposalReceipt(Option<(tokio::sync::mpsc::UnboundedSender<usize>, usize)>);

impl Drop for RuntimeDisposalReceipt {
    fn drop(&mut self) {
        if let Some((sender, generation)) = self.0.take() {
            let _ = sender.send(generation);
        }
    }
}

/// The response body limit of the native test helper's HTTP calls.
pub const NATIVE_TEST_MAX_HTTP_BODY: usize = 1024 * 1024;

type NativeTestContext = golem_worker_executor::native_tool::NativeToolContext<TestWorkerCtx>;

#[golem_native_tool::tool_definition(version = "1.0.0")]
trait NativeDurableHelper {
    async fn touch(&self, context: &mut NativeTestContext) -> golem_native_tool::HostResult<()>;
    async fn custom_receipt(
        &self,
        context: &mut NativeTestContext,
        uri: String,
    ) -> golem_native_tool::HostResult<String>;
    async fn http_then_receipt(
        &self,
        context: &mut NativeTestContext,
        uri: String,
    ) -> golem_native_tool::HostResult<String>;
    async fn filesystem_rights(
        &self,
        context: &mut NativeTestContext,
    ) -> golem_native_tool::HostResult<String>;
    async fn cancel_http(
        &self,
        context: &mut NativeTestContext,
        uri: String,
    ) -> golem_native_tool::HostResult<u16>;
    async fn head(
        &self,
        context: &mut NativeTestContext,
        uri: String,
    ) -> golem_native_tool::HostResult<u16>;
    async fn exchange(
        &self,
        context: &mut NativeTestContext,
        uri: String,
        body: String,
    ) -> golem_native_tool::HostResult<String>;
    async fn bounded_exchange(
        &self,
        context: &mut NativeTestContext,
        uri: String,
        max_body_bytes: u64,
    ) -> golem_native_tool::HostResult<String>;
    async fn scratch(
        &self,
        context: &mut NativeTestContext,
        value: String,
    ) -> golem_native_tool::HostResult<String>;
}

/// Makes concurrent native scratch writers meet before they read, and records each read as
/// `(live, value, nonce)`.
pub struct NativeScratchProbe {
    barrier: tokio::sync::Barrier,
    reads: std::sync::Mutex<Vec<(bool, String, u64)>>,
}

impl NativeScratchProbe {
    pub fn new(writers: usize) -> Self {
        Self {
            barrier: tokio::sync::Barrier::new(writers),
            reads: Default::default(),
        }
    }

    pub fn reads(&self) -> Vec<(bool, String, u64)> {
        self.reads.lock().unwrap().clone()
    }
}

struct NativeDurableHelperImpl(Arc<AtomicUsize>, Option<Arc<NativeScratchProbe>>);

#[derive(golem_common::schema::IntoSchema, FromSchema)]
struct NativeNonce {
    purpose: String,
    value: u64,
}

impl NativeDurableHelperImpl {
    async fn next_nonce(&self, ctx: &mut NativeTestContext) -> anyhow::Result<u64> {
        let input = NativeNonce {
            purpose: "owner-nonce".to_string(),
            value: 17,
        };
        let response = ctx
            .custom_durable_call(
                "test:native::next-nonce",
                DurableFunctionType::ReadLocal,
                &input,
                async |body, _, _| {
                    let value = body
                        .custom_durable_call(
                            "test:native::nonce-effect",
                            DurableFunctionType::ReadLocal,
                            &input,
                            async |_, _, _| {
                                self.0.fetch_add(1, Ordering::SeqCst);
                                Ok(Ok::<_, String>(Uuid::new_v4().as_u128() as u64))
                            },
                        )
                        .await?
                        .map_err(anyhow::Error::msg)?;
                    body.get_environment().await?;
                    Ok(Ok::<_, String>(NativeNonce {
                        purpose: input.purpose.clone(),
                        value,
                    }))
                },
            )
            .await?
            .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            response.purpose == input.purpose,
            "custom payload lost its purpose"
        );
        Ok(response.value)
    }
}

#[golem_native_tool::tool_implementation]
impl NativeDurableHelper for NativeDurableHelperImpl {
    async fn touch(&self, ctx: &mut NativeTestContext) -> golem_native_tool::HostResult<()> {
        self.next_nonce(ctx).await?;
        ctx.get_environment().await?;
        Ok(())
    }

    async fn custom_receipt(
        &self,
        ctx: &mut NativeTestContext,
        uri: String,
    ) -> golem_native_tool::HostResult<String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let receipt = ctx.custom_durable_call(
            "test:native::custom-receipt",
            DurableFunctionType::WriteRemote,
            &uri,
            async |body, _, key| {
                let nonce = self.next_nonce(body).await?;
                let uri: axum::http::Uri = uri.parse()?;
                let mut peer = tokio::net::TcpStream::connect(uri.authority().unwrap().as_str()).await?;
                peer.write_all(format!(
                    "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Length: 0\r\nConnection: close\r\nIdempotency-Key: {}\r\nX-Native-Nonce: {}\r\n\r\n",
                    uri.path(), uri.authority().unwrap(), key.value, nonce,
                ).as_bytes()).await?;
                let mut response = Vec::new();
                peer.read_to_end(&mut response).await?;
                anyhow::ensure!(response.ends_with(b"receipt-29"), "custom peer did not return its receipt");
                body.get_environment().await?;
                Ok(Ok::<_, String>(NativeNonce {
                    purpose: key.value.to_string(), value: nonce,
                }))
            },
        ).await?.map_err(anyhow::Error::msg)?;
        // A completed outer replay skips all of its children, but not the next root call.
        ctx.get_environment().await?;
        let next = self.next_nonce(ctx).await?;
        Ok(format!("{}|{}|{}", receipt.purpose, receipt.value, next))
    }

    async fn http_then_receipt(
        &self,
        ctx: &mut NativeTestContext,
        uri: String,
    ) -> golem_native_tool::HostResult<String> {
        let status = ctx
            .custom_durable_call(
                "test:native::custom-http",
                DurableFunctionType::WriteRemote,
                &uri,
                async |body, _, _| {
                    Ok(Ok::<_, String>(
                        self.head(body, format!("{uri}/inside")).await?,
                    ))
                },
            )
            .await?
            .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(status == 204);
        self.custom_receipt(ctx, uri).await
    }

    async fn cancel_http(
        &self,
        ctx: &mut NativeTestContext,
        uri: String,
    ) -> golem_native_tool::HostResult<u16> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let live = ctx.is_live();
        let request = axum::http::Request::builder()
            .uri(format!("{uri}/cancel"))
            .body(bytes::Bytes::new())?;
        tokio::select! {
            biased;
            result = ctx.send_http(request, None, NATIVE_TEST_MAX_HTTP_BODY) => anyhow::bail!("cancelled request returned: {}", result.is_ok()),
            signal = async {
                if live {
                    let uri: axum::http::Uri = uri.parse()?;
                    let mut peer = tokio::net::TcpStream::connect(uri.authority().unwrap().as_str()).await?;
                    peer.write_all(b"GET /cancel-control HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await?;
                    let mut response = Vec::new();
                    peer.read_to_end(&mut response).await?;
                }
                Ok::<_, anyhow::Error>(())
            } => signal?,
        }
        ctx.get_environment().await?;
        self.head(ctx, format!("{uri}/after")).await
    }

    /// The outcome of the descriptor checks on a file of the agent, and then on one in `TMPDIR`.
    async fn filesystem_rights(
        &self,
        ctx: &mut NativeTestContext,
    ) -> golem_native_tool::HostResult<String> {
        let environment = ctx.get_environment().await?;
        let (_, scratch) = environment
            .iter()
            .find(|(name, _)| name == "TMPDIR")
            .ok_or_else(|| anyhow!("TMPDIR is not set"))?;
        let scratch = scratch.trim_start_matches('/');
        let file = "native-rights.txt";
        Ok(format!(
            "{};{}",
            check_descriptor_rights(ctx, file).await?,
            check_descriptor_rights(ctx, &format!("{scratch}{file}")).await?
        ))
    }

    async fn head(
        &self,
        ctx: &mut NativeTestContext,
        uri: String,
    ) -> golem_native_tool::HostResult<u16> {
        let response = ctx
            .send_http(
                axum::http::Request::builder()
                    .method(axum::http::Method::HEAD)
                    .uri(uri)
                    .body(bytes::Bytes::new())?,
                None,
                NATIVE_TEST_MAX_HTTP_BODY,
            )
            .await?
            .map_err(|error| anyhow!("HTTP: {error:?}"))?;
        anyhow::ensure!(response.response.version() == axum::http::Version::HTTP_11);
        anyhow::ensure!(response.response.extensions().is_empty());
        Ok(response.response.status().as_u16())
    }

    async fn exchange(
        &self,
        ctx: &mut NativeTestContext,
        uri: String,
        body: String,
    ) -> golem_native_tool::HostResult<String> {
        let response = ctx
            .send_http(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri(uri)
                    .header("te", "trailers")
                    .header("content-length", body.len())
                    .body(bytes::Bytes::from(body))?,
                None,
                NATIVE_TEST_MAX_HTTP_BODY,
            )
            .await?;
        match response {
            Ok(response) => {
                anyhow::ensure!(response.response.version() == axum::http::Version::HTTP_11);
                anyhow::ensure!(
                    response
                        .trailers
                        .as_ref()
                        .is_none_or(|trailers| !trailers.contains_key("connection"))
                );
                Ok(format!(
                    "{}|{}|{}",
                    response.response.status().as_u16(),
                    String::from_utf8(response.response.into_body().to_vec())?,
                    response
                        .trailers
                        .as_ref()
                        .and_then(|trailers| trailers.get("x-native-trailer"))
                        .map(|value| value.to_str())
                        .transpose()?
                        .unwrap_or("none")
                ))
            }
            Err(error) => Ok(format!("error:{error:?}")),
        }
    }

    async fn bounded_exchange(
        &self,
        ctx: &mut NativeTestContext,
        uri: String,
        max_body_bytes: u64,
    ) -> golem_native_tool::HostResult<String> {
        let response = ctx
            .send_http(
                axum::http::Request::builder()
                    .method(axum::http::Method::GET)
                    .uri(uri)
                    .body(bytes::Bytes::new())?,
                None,
                usize::try_from(max_body_bytes)?,
            )
            .await?;
        Ok(match response {
            Ok(response) => format!("body:{}", response.response.body().len()),
            Err(error) => format!("error:{error:?}"),
        })
    }

    async fn scratch(
        &self,
        ctx: &mut NativeTestContext,
        value: String,
    ) -> golem_native_tool::HostResult<String> {
        let nonce = self.next_nonce(ctx).await?;
        let live = ctx.is_live();
        let probe = self.1.as_ref().expect("native scratch probe configured");
        let path = "native-owner-scratch.txt";
        let file = ctx
            .open_file(
                path,
                golem_worker_executor::native_tool::NativeFileOptions {
                    read: true,
                    write: true,
                    create: true,
                    exclusive: true,
                    ..Default::default()
                },
            )
            .await?;
        let mut writer = file.write_via_stream(Some(0)).await?;
        let split = value.len() / 3;
        let first = writer
            .write(value.as_bytes()[..split].to_vec().into())
            .await?;
        let second = writer
            .write(value.as_bytes()[split..].to_vec().into())
            .await?;
        writer.finish().await?;
        anyhow::ensure!(
            first + second == value.len(),
            "scratch write was incomplete"
        );
        probe.barrier.wait().await;
        let mut reader = file.read_via_stream(0).await?;
        let mut bytes = Vec::new();
        loop {
            let chunk = reader.read(17003).await?;
            if chunk.is_empty() {
                break;
            }
            bytes.extend_from_slice(&chunk);
        }
        let observed = String::from_utf8(bytes)?;
        probe
            .reads
            .lock()
            .unwrap()
            .push((live, observed.clone(), nonce));
        Ok(observed)
    }
}

/// Checks that a descriptor of the new file `path` allows only what its open asked for. Gives
/// `read-only` when the filesystem refuses to create the file. The type of that error is private to
/// the executor, so its text tells it.
async fn check_descriptor_rights(
    ctx: &NativeTestContext,
    path: &str,
) -> golem_native_tool::HostResult<&'static str> {
    use wasmtime_wasi::p3::bindings::filesystem::types::ErrorCode;

    match ctx
        .open_file(
            path,
            NativeFileOptions {
                read: true,
                write: true,
                create: true,
                ..Default::default()
            },
        )
        .await
    {
        Ok(mut file) => {
            file.write_at(0, bytes::Bytes::from_static(b"rights-17"))
                .await?;
        }
        Err(error) if error.to_string() == "filesystem directory lacks mutation capability" => {
            return Ok("read-only");
        }
        Err(error) => return Err(error),
    }
    let read_only = ctx
        .open_file(
            path,
            NativeFileOptions {
                read: true,
                ..Default::default()
            },
        )
        .await?;
    match read_only.write_via_stream(None).await {
        Err(error) => {
            anyhow::ensure!(matches!(
                error.downcast_ref::<ErrorCode>(),
                Some(ErrorCode::NotPermitted)
            ))
        }
        Ok(_) => anyhow::bail!("read-only descriptor accepted a write"),
    }
    let write_only = ctx
        .open_file(
            path,
            NativeFileOptions {
                write: true,
                ..Default::default()
            },
        )
        .await?;
    match write_only.read_via_stream(0).await {
        Err(error) => {
            anyhow::ensure!(matches!(
                error.downcast_ref::<ErrorCode>(),
                Some(ErrorCode::NotPermitted)
            ))
        }
        Ok(_) => anyhow::bail!("write-only descriptor accepted a read"),
    }
    let mut reader = read_only.read_via_stream(0).await?;
    anyhow::ensure!(reader.read(100).await? == "rights-17");
    Ok("descriptor-rights-enforced")
}

#[golem_native_tool::tool_definition(version = "1.0.0")]
trait NativeTestTool {
    #[arg(stderr, channel = "stderr")]
    async fn run(
        &self,
        context: &mut NativeTestContext,
        mode: String,
        cancellation: golem_native_tool::NativeToolCancellation,
        stdin: Option<golem_native_tool::NativeToolStdin<NativeTestContext>>,
        stdout: Option<golem_native_tool::NativeToolOutput<NativeTestContext>>,
        stderr: Option<golem_native_tool::NativeToolOutput<NativeTestContext>>,
        caller: golem_native_tool::Caller,
    ) -> golem_native_tool::HostResult<()>;
}

#[derive(Default)]
pub struct NativeReplayUpgradeProbe {
    pub original_ready: tokio::sync::Notify,
    pub replay_ready: tokio::sync::Notify,
    pub release_replay: tokio::sync::Notify,
    pub reconstructed_prefixes: AtomicUsize,
    replay_gate_taken: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
pub struct NativeCancellationProbe {
    pub observations: std::sync::Mutex<Vec<futures::future::BoxFuture<'static, ()>>>,
}

struct NativeTestToolImpl(
    Arc<AtomicUsize>,
    Option<Arc<NativeReplayUpgradeProbe>>,
    Option<Arc<NativeCancellationProbe>>,
);

#[golem_native_tool::tool_implementation]
impl NativeTestTool for NativeTestToolImpl {
    async fn run(
        &self,
        ctx: &mut NativeTestContext,
        mode: String,
        cancellation: golem_native_tool::NativeToolCancellation,
        mut stdin: Option<golem_native_tool::NativeToolStdin<NativeTestContext>>,
        mut stdout: Option<golem_native_tool::NativeToolOutput<NativeTestContext>>,
        mut stderr: Option<golem_native_tool::NativeToolOutput<NativeTestContext>>,
        _caller: golem_native_tool::Caller,
    ) -> golem_native_tool::HostResult<()> {
        let wait_for_count = mode
            .strip_prefix("wait-counter:")
            .map(str::parse::<usize>)
            .transpose()
            .map_err(anyhow::Error::msg)?;
        let reads_counter = mode == "read-counter" || wait_for_count.is_some();
        let is_live = ctx.is_live();

        if !reads_counter && is_live {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        if let Some(uri) = mode.strip_prefix("filesystem-overlap:") {
            let observed = {
                let file = ctx
                    .open_file(
                        "native-overlap.txt",
                        golem_worker_executor::native_tool::NativeFileOptions {
                            read: true,
                            write: true,
                            create: true,
                            exclusive: true,
                            ..Default::default()
                        },
                    )
                    .await?;
                let mut writer = file.write_via_stream(None).await?;
                writer
                    .write(bytes::Bytes::from_static(b"native-prefix/"))
                    .await?;
                let mut reader = file.read_via_stream(0).await?;
                let mut bytes = reader.read(100).await?.to_vec();
                anyhow::ensure!(bytes == b"native-prefix/");
                ctx.send_http(
                    axum::http::Request::get(uri).body(bytes::Bytes::new())?,
                    None,
                    NATIVE_TEST_MAX_HTTP_BODY,
                )
                .await?
                .map_err(|error| anyhow!("filesystem handover HTTP: {error:?}"))?;
                loop {
                    let chunk = reader.read(7).await?;
                    if chunk.is_empty() {
                        break;
                    }
                    bytes.extend_from_slice(&chunk);
                }
                writer
                    .write(bytes::Bytes::from_static(b"native-tail-731"))
                    .await?;
                writer.finish().await?;
                bytes
            };
            let stdout = stdout.as_mut().expect("native filesystem stdout");
            stdout
                .write(ctx, observed)
                .await
                .map_err(anyhow::Error::msg)?;
            stdout.finish(ctx).await.map_err(anyhow::Error::msg)?;
            return Ok(());
        }

        if mode == "upgrade-pressure" {
            let probe = self.1.as_ref().expect("native upgrade probe configured");
            if !is_live && !probe.replay_gate_taken.swap(true, Ordering::SeqCst) {
                probe.replay_ready.notify_one();
                probe.release_replay.notified().await;
            }
            let stdout = stdout.as_mut().expect("native upgrade stdout");
            let stderr = stderr.as_mut().expect("native upgrade stderr");
            stdout
                .write(ctx, vec![b'o'; 8 * 1024 * 1024])
                .await
                .map_err(anyhow::Error::msg)?;
            stderr
                .write(ctx, vec![b'e'; 8 * 1024 * 1024])
                .await
                .map_err(anyhow::Error::msg)?;
            if is_live {
                probe.original_ready.notify_one();
                std::future::pending::<()>().await;
            }
            probe.reconstructed_prefixes.fetch_add(1, Ordering::SeqCst);
            stdout.finish(ctx).await.map_err(anyhow::Error::msg)?;
            anyhow::bail!("native upgrade unexpectedly admitted its finish");
        }

        if let Some(key) = mode.strip_prefix("config:") {
            let expected = golem_schema::schema::wit::encode_graph(
                &golem_common::schema::SchemaGraph::anonymous(
                    golem_common::schema::SchemaType::option(
                        golem_common::schema::SchemaType::string(),
                    ),
                ),
            )?;
            let value = ctx
                .get_config_value(vec![key.to_string()], expected)
                .await?;
            let evidence = match value {
                Ok(value) => match golem_schema::schema::wit::decode_value(&value)? {
                    golem_common::schema::SchemaValue::Option { inner: Some(value) } => {
                        match *value {
                            golem_common::schema::SchemaValue::String(value) => value,
                            other => format!("unexpected:{other:?}"),
                        }
                    }
                    golem_common::schema::SchemaValue::Option { inner: None } => {
                        "missing".to_string()
                    }
                    other => format!("unexpected:{other:?}"),
                },
                Err(_) => "denied".to_string(),
            };
            if let Some(mut stdout) = stdout {
                stdout
                    .write(ctx, evidence.into_bytes())
                    .await
                    .map_err(anyhow::Error::msg)?;
                stdout.finish(ctx).await.map_err(anyhow::Error::msg)?;
            }
            return Ok(());
        }

        if is_live && let Some(expected) = wait_for_count {
            tokio::time::timeout(Duration::from_secs(10), async {
                while self.0.load(Ordering::SeqCst) < expected {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .map_err(|_| anyhow!("native effect counter did not reach {expected}"))?;
        }

        if mode == "retain-cancel-wait" {
            let probe = self
                .2
                .as_ref()
                .expect("native cancellation probe configured");
            let mut observation = Box::pin(async move { cancellation.cancelled().await });
            tokio::select! {
                biased;
                _ = &mut observation => anyhow::bail!("unexpected cancellation"),
                result = async {
                    stdout.as_mut().expect("native stdout")
                        .write(ctx, b"native:started".to_vec()).await
                        .map_err(anyhow::Error::msg)?;
                    let stdin = stdin.as_mut().expect("native stdin");
                    while let Some(item) = stdin.read(ctx).await {
                        item.map_err(anyhow::Error::msg)?;
                    }
                    anyhow::Ok(())
                } => result?,
            }
            probe.observations.lock().unwrap().push(observation);
            return Ok(());
        }

        if mode == "wait-cancel" {
            assert!(!cancellation.is_cancelled().await);
            if let Some(stdout) = &mut stdout {
                stdout
                    .write(ctx, b"native:started".to_vec())
                    .await
                    .map_err(anyhow::Error::msg)?;
            }
            if let Some(stderr) = &mut stderr {
                stderr
                    .write(ctx, b"diagnostic:started".to_vec())
                    .await
                    .map_err(anyhow::Error::msg)?;
            }
            cancellation.cancelled().await;
            assert!(cancellation.is_cancelled().await);
            return Ok(());
        }

        if let Some(mut stderr) = stderr {
            stderr
                .write(ctx, format!("diagnostic:{mode}").into_bytes())
                .await
                .map_err(anyhow::Error::msg)?;
            stderr.finish(ctx).await.map_err(anyhow::Error::msg)?;
        }

        if let Some(mut stdout) = stdout {
            if reads_counter {
                let count = wait_for_count.unwrap_or_else(|| self.0.load(Ordering::SeqCst));
                stdout
                    .write(ctx, count.to_string().into_bytes())
                    .await
                    .map_err(anyhow::Error::msg)?;
            } else {
                stdout
                    .write(ctx, b"native:".to_vec())
                    .await
                    .map_err(anyhow::Error::msg)?;
                if let Some(stdin) = &mut stdin {
                    while let Some(item) = stdin.read(ctx).await {
                        stdout
                            .write(ctx, item.map_err(anyhow::Error::msg)?)
                            .await
                            .map_err(anyhow::Error::msg)?;
                    }
                }
            }
            stdout.finish(ctx).await.map_err(anyhow::Error::msg)?;
        }

        Ok(())
    }
}

pub fn native_test_tool_metadata() -> golem_common::schema::tool::Tool {
    use golem_native_tool::NativeToolInvoker;
    NativeDurableHelperImpl(Arc::new(AtomicUsize::new(0)), None)
        .native_tool_invoker()
        .metadata()
}

pub fn native_streaming_tool_metadata() -> golem_common::schema::tool::Tool {
    use golem_native_tool::NativeToolInvoker;
    NativeTestToolImpl(Arc::new(AtomicUsize::new(0)), None, None)
        .native_tool_invoker()
        .metadata()
}

pub fn native_test_helper_definition(
    effects: Arc<AtomicUsize>,
) -> golem_native_tool::NativeToolDefinition {
    use golem_native_tool::NativeToolInvoker;
    NativeDurableHelperImpl(effects, None)
        .native_tool_invoker()
        .definition("executor-native-helper", "1.0.0")
        .unwrap()
}

impl DurableWorkerCtxView<TestWorkerCtx> for TestWorkerCtx {
    fn durable_ctx(&self) -> &DurableWorkerCtx<TestWorkerCtx> {
        &self.durable_ctx
    }

    fn durable_ctx_mut(&mut self) -> &mut DurableWorkerCtx<TestWorkerCtx> {
        {
            let key = (
                self.agent_id,
                self.durable_ctx
                    .entity_invocation_scope()
                    .map(|scope| scope.invocation_id().start_index()),
            );
            let mut probes = self
                .additional_test_deps
                .entity_settlement_access
                .lock()
                .unwrap();
            if probes.get(&key).is_some_and(|(settled, _)| *settled) {
                let (_, sender) = probes.remove(&key).unwrap();
                let _ = sender.send(());
            }
        }
        &mut self.durable_ctx
    }
}

impl wasmtime_wasi::WasiView for TestWorkerCtx {
    fn ctx(&mut self) -> wasmtime_wasi::WasiCtxView<'_> {
        self.durable_ctx.ctx()
    }
}

impl wasmtime_wasi_http::WasiHttpView for TestWorkerCtx {
    fn http(&mut self) -> wasmtime_wasi_http::WasiHttpCtxView<'_> {
        self.durable_ctx.as_wasi_http_view_p3()
    }
}

impl wasmtime_wasi::p2::bindings::cli::environment::Host for TestWorkerCtx {
    fn get_environment(
        &mut self,
    ) -> impl Future<Output = wasmtime::Result<Vec<(String, String)>>> + Send {
        wasmtime_wasi::p2::bindings::cli::environment::Host::get_environment(&mut self.durable_ctx)
    }

    fn get_arguments(&mut self) -> impl Future<Output = wasmtime::Result<Vec<String>>> + Send {
        wasmtime_wasi::p2::bindings::cli::environment::Host::get_arguments(&mut self.durable_ctx)
    }

    fn initial_cwd(&mut self) -> impl Future<Output = wasmtime::Result<Option<String>>> + Send {
        wasmtime_wasi::p2::bindings::cli::environment::Host::initial_cwd(&mut self.durable_ctx)
    }
}

impl FuelManagement for TestWorkerCtx {
    fn observe_fuel_execution(&mut self, _current_level: u64, _entering_wasm: bool) -> bool {
        false
    }
    fn fuel_metering_enabled(&self) -> bool {
        if let Some((settled, _)) = self
            .additional_test_deps
            .entity_settlement_access
            .lock()
            .unwrap()
            .get_mut(&(
                self.agent_id,
                self.durable_ctx
                    .entity_invocation_scope()
                    .map(|scope| scope.invocation_id().start_index()),
            ))
        {
            *settled = true;
        }
        false
    }

    fn ensure_fuel(&mut self, _current_level: u64) -> Result<(), AgentError> {
        Ok(())
    }

    fn return_fuel(&mut self, _current_level: u64) -> u64 {
        0
    }

    fn settle_fuel(&mut self, _current_level: u64) {}
}

impl CallCountManagement for TestWorkerCtx {
    fn reset_invocation_call_counts(&mut self) {
        self.durable_ctx.reset_invocation_call_counts();
    }

    fn record_monthly_http_call(&mut self) -> anyhow::Result<()> {
        self.durable_ctx.record_monthly_http_call()
    }

    fn record_monthly_rpc_call(&mut self) -> anyhow::Result<()> {
        self.durable_ctx.record_monthly_rpc_call()
    }
}

impl ExternalOperations<TestWorkerCtx> for TestWorkerCtx {
    type ExtraDeps = AdditionalTestDeps;

    async fn get_last_error_and_retry_count<T: HasAll<TestWorkerCtx> + Send + Sync>(
        this: &T,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        latest_worker_status: &AgentStatusRecord,
    ) -> Result<Option<LastError>, golem_worker_executor::services::oplog::UnreadableOplog> {
        DurableWorkerCtx::<TestWorkerCtx>::get_last_error_and_retry_count(
            this,
            owned_agent_id,
            agent_mode,
            latest_worker_status,
        )
        .await
    }

    fn on_invocation_accepted<T: HasAll<TestWorkerCtx> + Send + Sync>(
        this: &T,
        acceptance: &golem_worker_executor::worker::InvocationAcceptance<'_>,
    ) -> Result<Option<InvocationCreationRecord>, WorkerExecutorError> {
        this.extra_deps()
            .creation_records
            .map(|supplier| supplier.supply(acceptance))
            .transpose()
    }

    async fn prepare_instance(
        agent_id: &AgentId,
        store: &mut golem_worker_executor::worker::instance::PrimaryRuntime<TestWorkerCtx>,
    ) -> Result<PreparedInstance, WorkerExecutorError> {
        let probes = store
            .exclusive_ref()?
            .additional_test_deps
            .instance_preparation_probes
            .lock()
            .unwrap()
            .remove(agent_id);
        let after = if let Some((before, after)) = probes {
            let golem_worker_executor::worker::instance::PrimaryRuntime::Wasm { store, .. } = store
            else {
                return Err(WorkerExecutorError::runtime(
                    "Store preparation probe requires a Wasm primary",
                ));
            };
            before(store).await?;
            Some(after)
        } else {
            None
        };
        let result = DurableWorkerCtx::<TestWorkerCtx>::prepare_instance(agent_id, store).await;
        if matches!(result, Ok(PreparedInstance::Ready(_)))
            && let Some(after) = after
        {
            let golem_worker_executor::worker::instance::PrimaryRuntime::Wasm { store, .. } = store
            else {
                return Err(WorkerExecutorError::runtime(
                    "Store preparation probe requires a Wasm primary",
                ));
            };
            after(store).await?;
        }
        let Ok(ctx) = store.exclusive_ref() else {
            return result;
        };
        let gate = ctx
            .additional_test_deps
            .prepared_instance_gates
            .lock()
            .unwrap()
            .remove(agent_id);
        if let Some(gate) = gate {
            let _ = gate.entered_tx.send(());
            let _ = gate.release_rx.await;
        }
        result
    }

    async fn on_shard_assignment_changed<T: HasAll<TestWorkerCtx> + Send + Sync + 'static>(
        this: &T,
    ) -> Result<(), Error> {
        DurableWorkerCtx::<TestWorkerCtx>::on_shard_assignment_changed(this).await
    }
}

impl InvocationManagement for TestWorkerCtx {
    async fn set_current_idempotency_key(&mut self, key: golem_common::model::InvocationId) {
        self.durable_ctx.set_current_idempotency_key(key).await
    }

    async fn get_current_idempotency_key(&self) -> Option<golem_common::model::InvocationId> {
        self.durable_ctx.get_current_idempotency_key().await
    }

    async fn set_current_invocation_context(
        &mut self,
        invocation_context: InvocationContextStack,
    ) -> Result<(), WorkerExecutorError> {
        self.durable_ctx
            .set_current_invocation_context(invocation_context)
            .await
    }

    async fn get_current_invocation_context(&self) -> InvocationContextStack {
        self.durable_ctx.get_current_invocation_context().await
    }

    fn is_live(&self) -> bool {
        self.durable_ctx.is_live()
    }

    fn is_replay(&self) -> bool {
        self.durable_ctx.is_replay()
    }
}

impl StatusManagement for TestWorkerCtx {
    fn check_interrupt(&self) -> Option<InterruptKind> {
        self.durable_ctx.check_interrupt()
    }

    fn set_suspended(&self) {
        self.durable_ctx.set_suspended()
    }

    fn set_running(&self) {
        self.durable_ctx.set_running()
    }
}

impl InvocationHooks for TestWorkerCtx {
    async fn on_agent_invocation_started(
        &mut self,
        invocation: golem_worker_executor::worker::HydratedInvocation,
        input: Option<&SchemaValue>,
    ) -> Result<bool, WorkerExecutorError> {
        self.durable_ctx
            .on_agent_invocation_started(invocation, input)
            .await
    }

    async fn on_agent_invocation_finished(&mut self, end: GuestCallEnd) {
        self.durable_ctx.on_agent_invocation_finished(end).await
    }

    async fn on_invocation_failure(
        &mut self,
        full_function_name: &str,
        trap_type: &TrapType,
        streaming_session: Option<(&golem_common::model::InvocationId, String)>,
    ) -> InvocationFailureDecision {
        let details = streaming_session
            .as_ref()
            .map(|(_, details)| details.clone());
        let decision = self
            .durable_ctx
            .on_invocation_failure(full_function_name, trap_type, streaming_session)
            .await;
        if matches!(
            decision,
            InvocationFailureDecision::Rejected
                | InvocationFailureDecision::Retry(RetryDecision::None)
        ) && let Some(details) = details
        {
            let gate = self
                .additional_test_deps
                .invocation_failure_return_gates
                .lock()
                .unwrap()
                .remove(self.durable_ctx.agent_id());
            if let Some((entered, release)) = gate {
                let _ = entered.send(details);
                let _ = release.await;
            }
        }
        decision
    }

    async fn record_agent_method_failure(
        &mut self,
        full_function_name: &str,
        error: AgentError,
        recorded_at: ResultRecordedAt,
    ) -> Result<AgentError, WorkerExecutorError> {
        self.durable_ctx
            .record_agent_method_failure(full_function_name, error, recorded_at)
            .await
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn on_agent_invocation_success(
        &mut self,
        full_function_name: &str,
        consumed_fuel: u64,
        output: &mut AgentInvocationOutput,
        recorded_at: ResultRecordedAt,
    ) -> Result<(), WorkerExecutorError> {
        if let Some(gate) = self
            .additional_test_deps
            .take_agent_invocation_success_gate(&self.agent_id, full_function_name)
        {
            self.get_public_state()
                .worker()
                .commit_oplog_and_update_state(CommitLevel::Always)
                .await
                .expect("test oplog commit was refused");
            if let Some(entered_tx) = gate.entered_tx.lock().unwrap().take() {
                let _ = entered_tx.send(());
            }
            gate.release
                .acquire()
                .await
                .expect("agent invocation success gate was closed")
                .forget();
            if gate.abort_as_restart.load(Ordering::Acquire) {
                return Err(InterruptKind::Restart.into());
            }
        }
        self.durable_ctx
            .on_agent_invocation_success(full_function_name, consumed_fuel, output, recorded_at)
            .await
    }

    async fn get_current_retry_point(&self) -> OplogIndex {
        self.durable_ctx.get_current_retry_point().await
    }

    fn enter_read_only_mode(&mut self, method_name: String) {
        self.durable_ctx.enter_read_only_mode(method_name)
    }

    fn exit_read_only_mode(&mut self) {
        self.durable_ctx.exit_read_only_mode()
    }
}

#[async_trait]
impl ResourceStore for TestWorkerCtx {
    fn self_uri(&self) -> Uri {
        self.durable_ctx.self_uri()
    }

    async fn add(&mut self, resource: ResourceAny, name: ResourceTypeId) -> u64 {
        self.durable_ctx.add(resource, name).await
    }

    async fn get(&mut self, resource_id: u64) -> Option<(ResourceTypeId, ResourceAny)> {
        ResourceStore::get(&mut self.durable_ctx, resource_id).await
    }

    async fn borrow(&self, resource_id: u64) -> Option<(ResourceTypeId, ResourceAny)> {
        self.durable_ctx.borrow(resource_id).await
    }
}

impl UpdateManagement for TestWorkerCtx {
    fn snapshot_boundary_blocker(&self) -> Option<SnapshotBoundaryBlocker> {
        self.durable_ctx.snapshot_boundary_blocker()
    }

    fn begin_call_snapshotting_function(&mut self) {
        self.durable_ctx.begin_call_snapshotting_function()
    }

    fn end_call_snapshotting_function(&mut self) {
        self.durable_ctx.end_call_snapshotting_function()
    }

    async fn on_worker_update_failed(
        &self,
        failed_update: OplogEntry,
    ) -> Result<(), WorkerExecutorError> {
        self.durable_ctx
            .on_worker_update_failed(failed_update)
            .await
    }

    async fn on_worker_update_succeeded(
        &self,
        target_revision: ComponentRevision,
        new_component_size: u64,
        new_active_plugins: HashSet<PluginInstallationId>,
        snapshot_assisted_details: Option<SnapshotAssistedUpdateDetails>,
        bootstrap: Option<OplogRegion>,
    ) -> Result<(), WorkerExecutorError> {
        self.durable_ctx
            .on_worker_update_succeeded(
                target_revision,
                new_component_size,
                new_active_plugins,
                snapshot_assisted_details,
                bootstrap,
            )
            .await
    }
}

struct TestServerBootstrap {
    component_service_directory: PathBuf,
    overrides: TestExecutorOverrides,
    /// The `AdditionalTestDeps` instance that the worker context will receive
    /// from `create_additional_deps`. Shared with `TestWorkerExecutor` so tests
    /// can observe (and mutate) per-worker test-only state.
    additional_test_deps: AdditionalTestDeps,
    services: Arc<Mutex<Option<golem_worker_executor::services::All<TestWorkerCtx>>>>,
}

impl WorkerCtx for TestWorkerCtx {
    type PublicState = PublicDurableWorkerState<TestWorkerCtx>;

    const LOG_EVENT_EMIT_BEHAVIOUR: LogEventEmitBehaviour = LogEventEmitBehaviour::LiveOnly;

    fn wrap_oplog(
        owned_agent_id: OwnedAgentId,
        oplog: Arc<dyn Oplog>,
        extra_deps: Self::ExtraDeps,
    ) -> Arc<dyn Oplog> {
        Arc::new(TestOplog::new(owned_agent_id, oplog, extra_deps))
    }

    fn p3_http_body_producer_hook(&self) -> Option<Arc<dyn P3HttpBodyProducerHook>> {
        self.additional_test_deps
            .p3_http_body_producer_hook(self.agent_id)
    }

    fn entity_invocation_body_hook(&self) -> Option<Arc<dyn EntityInvocationBodyHook>> {
        let scope = self.durable_ctx.entity_invocation_scope();
        let entity_name = scope.map(|scope| scope.activation().entity().name().to_string());
        let start_index = scope.map(|scope| scope.invocation_id().start_index());
        self.additional_test_deps.entity_invocation_body_hook(
            self.agent_id,
            entity_name,
            start_index,
        )
    }

    fn worker_deletion_hook(extra_deps: &Self::ExtraDeps) -> Option<Arc<dyn WorkerDeletionHook>> {
        extra_deps.worker_deletion_hook()
    }

    async fn create(
        _account_id: AccountId,
        owned_agent_id: OwnedAgentId,
        owner_context: ResolvedOwnerContext,
        promise_service: Arc<dyn PromiseService>,
        worker_service: Arc<dyn WorkerService>,
        worker_enumeration_service: Arc<dyn WorkerEnumerationService>,
        key_value_service: Arc<dyn KeyValueService>,
        blob_store_service: Arc<dyn BlobStoreService>,
        rdbms_service: Arc<dyn rdbms::RdbmsService>,
        quota_service: Arc<dyn QuotaService>,
        event_service: Arc<dyn WorkerEventService>,
        active_agents: Arc<ActiveAgents<TestWorkerCtx>>,
        oplog_service: Arc<dyn OplogService>,
        oplog: Arc<dyn Oplog>,
        invocation_queue: Weak<Worker<TestWorkerCtx>>,
        scheduler_service: Arc<dyn SchedulerService>,
        rpc: Arc<dyn Rpc>,
        worker_proxy: Arc<dyn WorkerProxy>,
        card_service: Arc<dyn CardService>,
        card_interest_index: Arc<CardInterestIndex>,
        component_service: Arc<dyn ComponentService>,
        _native_tool_catalog: Arc<NativeToolCatalog<Self>>,
        extra_deps: Self::ExtraDeps,
        config: Arc<GolemConfig>,
        filesystem: WorkerFilesystemContext,
        linear_memory: golem_worker_executor::services::linear_memory::LinearMemoryTracker,
        worker_config: AgentConfig,
        execution_status: Arc<RwLock<ExecutionStatus>>,
        file_loader: Arc<FileLoader>,
        worker_fork: Arc<dyn WorkerForkService>,
        _resource_limits: Arc<dyn ResourceLimits>,
        agent_types_service: Arc<dyn AgentTypesService>,
        environment_state_service: Arc<dyn EnvironmentStateService>,
        agent_webhooks_service: Arc<AgentWebhooksService>,
        shard_service: Arc<dyn ShardService>,
        http_connection_pool: Option<wasmtime_wasi_http::HttpConnectionPool>,
        websocket_connection_pool: golem_worker_executor::durable_host::websocket::WebSocketConnectionPool,
        pending_update: Option<HydratedUpdate>,
        runtime: OwnerRuntime,
        entity_execution_mode: Option<InvocationExecutionMode>,
        owner_execution: Arc<golem_worker_executor::worker::instance::OwnerExecution>,
        owner_resources: Arc<golem_worker_executor::worker::instance::OwnerRuntimeResources>,
        filesystem_capability: FilesystemCapability,
        executable: golem_worker_executor::workerctx::WorkerCtxExecutable,
        entity_activation: Option<Arc<golem_common::model::entity::EntityActivation>>,
    ) -> Result<Self, WorkerExecutorError> {
        // Capture the executor's ActiveAgents handle the first time we see
        // it, so test helpers (e.g. `worker_is_loaded`) can observe worker
        // shells under memory-pressure eviction (#3393 T5).
        extra_deps.set_active_agents(active_agents.clone());
        // Capture the executor's websocket connection pool before it is moved
        // into the worker context, so test helpers can hold pool permits and
        // exercise pool saturation for any worker on this executor.
        extra_deps.set_websocket_connection_pool(websocket_connection_pool.clone());
        let worker_agent_id = owned_agent_id.agent_id;
        let primary = matches!(runtime, OwnerRuntime::Agent);
        let runtime_generation = entity_execution_mode
            .is_none()
            .then(|| extra_deps.record_instance_load(&worker_agent_id));

        let entity_reconstruction_claim_hook =
            extra_deps.entity_reconstruction_claim_hook(worker_agent_id);
        if let ResolvedOwnerContext::Agent(key) = &owner_context {
            extra_deps.record_agent_key(&worker_agent_id, key.to_string());
        }

        if !Arc::ptr_eq(&execution_status, &owner_resources.execution_status()) {
            return Err(WorkerExecutorError::runtime(
                "Store execution status does not belong to its owner runtime resources",
            ));
        }
        let account_resource_limits = owner_resources.resource_limits();

        let mut durable_ctx = DurableWorkerCtx::create(
            owned_agent_id,
            owner_context,
            promise_service,
            worker_service,
            worker_enumeration_service,
            key_value_service,
            blob_store_service,
            rdbms_service,
            quota_service,
            event_service,
            oplog_service,
            oplog,
            invocation_queue,
            scheduler_service,
            rpc,
            worker_proxy,
            card_service,
            card_interest_index,
            component_service,
            account_resource_limits.clone(),
            config,
            filesystem,
            linear_memory,
            worker_config,
            execution_status,
            file_loader,
            worker_fork,
            agent_types_service,
            environment_state_service,
            agent_webhooks_service,
            shard_service,
            http_connection_pool,
            websocket_connection_pool,
            pending_update,
            account_resource_limits.per_invocation_http_call_limit(),
            account_resource_limits.per_invocation_rpc_call_limit(),
            runtime,
            entity_execution_mode,
            owner_execution,
            owner_resources,
            entity_reconstruction_claim_hook,
            extra_deps.replay_admission_hook(worker_agent_id),
            filesystem_capability,
            executable,
            entity_activation,
        )
        .await?;
        if primary {
            let probe = extra_deps
                .primary_context_probes
                .lock()
                .unwrap()
                .remove(&worker_agent_id);
            if let Some(probe) = probe {
                probe(&mut durable_ctx).await?;
            }
        }
        let runtime_disposal = RuntimeDisposalReceipt(runtime_generation.and_then(|generation| {
            extra_deps
                .runtime_disposal_probes
                .lock()
                .unwrap()
                .get(&worker_agent_id)
                .cloned()
                .map(|sender| (sender, generation))
        }));
        Ok(Self {
            durable_ctx,
            additional_test_deps: extra_deps,
            agent_id: worker_agent_id,
            entity_disposal: EntityDisposalReceipt::default(),
            _runtime_disposal: runtime_disposal,
        })
    }

    fn as_wasi_view(&mut self) -> impl WasiView {
        self.durable_ctx.as_wasi_view()
    }

    fn get_public_state(&self) -> &Self::PublicState {
        &self.durable_ctx.public_state
    }

    fn resource_limiter(&mut self) -> &mut dyn ResourceLimiterAsync {
        self
    }

    fn agent_id(&self) -> &AgentId {
        self.durable_ctx.agent_id()
    }

    fn owned_agent_id(&self) -> &OwnedAgentId {
        self.durable_ctx.owned_agent_id()
    }

    fn parsed_agent_id(&self) -> Option<ParsedAgentKey> {
        self.durable_ctx.parsed_agent_id()
    }

    fn owner_context(&self) -> &ResolvedOwnerContext {
        self.durable_ctx.owner_context()
    }

    fn agent_type_provision_config(
        &self,
    ) -> Option<&golem_common::base_model::component_metadata::AgentTypeProvisionConfig> {
        self.durable_ctx.agent_type_provision_config()
    }

    fn agent_mode(&self) -> AgentMode {
        self.durable_ctx.agent_mode()
    }

    fn created_by(&self) -> AccountId {
        self.durable_ctx.created_by()
    }

    fn created_by_email(&self) -> &AccountEmail {
        self.durable_ctx.created_by_email()
    }

    fn executable_component_metadata(&self) -> Option<&Component> {
        self.durable_ctx.executable_component_metadata()
    }

    fn component_metadata(&self) -> Option<&Component> {
        self.durable_ctx.component_metadata()
    }

    fn is_exit(error: &Error) -> Option<i32> {
        DurableWorkerCtx::<TestWorkerCtx>::is_exit(error)
    }

    fn rpc(&self) -> Arc<dyn Rpc> {
        self.durable_ctx.rpc()
    }

    fn worker_proxy(&self) -> Arc<dyn WorkerProxy> {
        self.durable_ctx.worker_proxy()
    }

    fn card_service(&self) -> Arc<dyn CardService> {
        self.durable_ctx.card_service()
    }

    fn component_service(&self) -> Arc<dyn ComponentService> {
        self.durable_ctx.component_service()
    }

    fn worker_fork(&self) -> Arc<dyn WorkerForkService> {
        self.durable_ctx.worker_fork()
    }

    fn max_disk_space(&self) -> u64 {
        u64::MAX // no plan limit enforcement in tests by default
    }
}

impl EntityInvocationManagement for TestWorkerCtx {
    fn set_entity_invocation_scope(
        &mut self,
        scope: Option<(EntityInvocationScope, EntityCallIdentity)>,
    ) -> Result<(), WorkerExecutorError> {
        let start = scope
            .as_ref()
            .map(|(scope, _)| scope.invocation_id().start_index());
        let removal_probe = if scope.is_none() {
            self.additional_test_deps
                .entity_scope_removal_probes
                .lock()
                .unwrap()
                .get(&self.agent_id)
                .cloned()
        } else {
            None
        };
        let caller_before = self.durable_ctx.installed_invocation_caller();
        self.durable_ctx.set_entity_invocation_scope(scope)?;
        if let Some(probe) = removal_probe {
            let _ = probe.send(EntityScopeRemoval {
                caller_before,
                caller_after: self.durable_ctx.installed_invocation_caller(),
            });
        }
        if let Some(start) = start {
            self.entity_disposal.0 = self
                .additional_test_deps
                .entity_store_disposal_probes
                .lock()
                .unwrap()
                .get(&self.agent_id)
                .cloned()
                .map(|sender| (sender, start));
        }
        Ok(())
    }

    fn entity_invocation_scope(&self) -> Option<&EntityInvocationScope> {
        self.durable_ctx.entity_invocation_scope()
    }
}

impl DurableResourceLimiter<TestWorkerCtx> for TestWorkerCtx {
    fn durable_worker_ctx(&mut self) -> &mut DurableWorkerCtx<TestWorkerCtx> {
        &mut self.durable_ctx
    }
}

#[async_trait]
impl ResourceLimiterAsync for TestWorkerCtx {
    async fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
        kind: MemoryKind,
    ) -> wasmtime::Result<bool> {
        debug!(
            "Memory growing for {}: current: {}, desired: {}, kind: {:?}",
            self.agent_id(),
            current,
            desired,
            kind
        );

        if kind == MemoryKind::LinearMemory && desired > current {
            let rejected = {
                let mut failures = self
                    .additional_test_deps
                    .rpc_memory_failures
                    .lock()
                    .unwrap();
                failures.get_mut(&self.agent_id).is_some_and(|failure| {
                    if failure.armed && !failure.triggered {
                        failure.triggered = true;
                        true
                    } else {
                        false
                    }
                })
            };
            if rejected {
                self.durable_ctx.unshared_memory_growth_failed();
                return Err(GolemSpecificWasmTrap::WorkerOutOfMemory.into());
            }
        }
        self.durable_memory_growing(current, desired, maximum, kind)
            .await
    }

    fn memory_grown(&mut self, current: usize, desired: usize, _kind: MemoryKind) {
        self.durable_memory_grown(current, desired);
    }

    fn memory_grow_failed(
        &mut self,
        _error: wasmtime::Error,
        _kind: MemoryKind,
    ) -> wasmtime::Result<()> {
        self.durable_memory_grow_failed()
    }

    async fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        debug!(
            "Table growing for {}: current: {}, desired: {}",
            self.agent_id(),
            current,
            desired
        );
        Ok(true)
    }
}

impl HostWasmRpc for TestWorkerCtx {
    async fn drop(&mut self, rep: Resource<WasmRpc>) -> anyhow::Result<()> {
        HostWasmRpc::drop(&mut self.durable_ctx, rep).await
    }
}

impl HostInvocation for TestWorkerCtx {
    async fn get(
        &mut self,
        id: golem_schema::schema::wit::wire::InvocationId,
    ) -> anyhow::Result<Resource<Invocation>> {
        HostInvocation::get(&mut self.durable_ctx, id).await
    }

    async fn id(
        &mut self,
        self_: Resource<Invocation>,
    ) -> anyhow::Result<golem_schema::schema::wit::wire::InvocationId> {
        HostInvocation::id(&mut self.durable_ctx, self_).await
    }

    async fn drop(&mut self, rep: Resource<Invocation>) -> anyhow::Result<()> {
        HostInvocation::drop(&mut self.durable_ctx, rep).await
    }
}

impl InvocationContextManagement for TestWorkerCtx {
    fn remove_span(&mut self, span_id: &SpanId) -> Result<(), WorkerExecutorError> {
        self.durable_ctx.remove_span(span_id)
    }

    fn clone_as_inherited_stack(&self, current_span_id: &SpanId) -> InvocationContextStack {
        self.durable_ctx.clone_as_inherited_stack(current_span_id)
    }
}

#[async_trait]
impl Bootstrap<TestWorkerCtx> for TestServerBootstrap {
    fn wrap_oplog_service(&self, service: Arc<dyn OplogService>) -> Arc<dyn OplogService> {
        Arc::new(oplog_fixture::OplogFixtureService::new(
            service,
            self.additional_test_deps.clone(),
            false,
        ))
    }

    fn capture_services(&self, services: &golem_worker_executor::services::All<TestWorkerCtx>) {
        *self.services.lock().unwrap() = Some(services.clone());
    }

    fn create_native_tool_catalog(&self) -> anyhow::Result<Arc<NativeToolCatalog<TestWorkerCtx>>> {
        let helper_effects = self.additional_test_deps.native_test_helper_effects.clone();
        let helper = NativeDurableHelperImpl(
            helper_effects.clone(),
            self.overrides.native_scratch_probe.clone(),
        );
        let mut registrations = vec![NativeToolRegistration {
            definition: native_test_helper_definition(helper_effects),
            handler: Arc::new(NativeToolAdapter(helper.native_tool_invoker())),
        }];
        if let Some(metadata) = &self.overrides.native_tool_metadata {
            let native_test_tool = NativeTestToolImpl(
                self.additional_test_deps.native_test_effects.clone(),
                self.overrides.native_replay_upgrade_probe.clone(),
                self.overrides.native_cancellation_probe.clone(),
            );
            registrations.push(NativeToolRegistration {
                definition: golem_native_tool::NativeToolDefinition::new(
                    "executor-native-test",
                    "1.0.0",
                    metadata.clone(),
                )
                .map_err(anyhow::Error::msg)?,
                handler: Arc::new(NativeToolAdapter(native_test_tool.native_tool_invoker())),
            });
        }
        Ok(Arc::new(
            NativeToolCatalog::new(registrations).map_err(anyhow::Error::msg)?,
        ))
    }

    async fn create_active_agents(
        &self,
        golem_config: &GolemConfig,
        initial_files_service: Arc<InitialAgentFilesService>,
        shutdown_token: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<Arc<ActiveAgents<TestWorkerCtx>>> {
        Ok(Arc::new(
            in_process_active_agents(
                golem_config,
                initial_files_service,
                shutdown_token,
                self.overrides.create_memory_probe.as_deref(),
            )
            .await?,
        ))
    }

    fn create_shard_service(&self) -> Arc<dyn ShardService> {
        let shard_service: Arc<dyn ShardService> = Arc::new(ShardServiceDefault::new());

        if let Some(wrap) = &self.overrides.wrap_shard_service {
            wrap(shard_service)
        } else {
            shard_service
        }
    }

    fn create_shard_manager_service(
        &self,
        _shard_manager_client: Arc<dyn golem_service_base::clients::shard_manager::ShardManager>,
        _shard_service: Arc<dyn golem_worker_executor::services::shard::ShardService>,
        _shutdown: golem_worker_executor::services::shutdown::Shutdown,
        _golem_issuer: Arc<OnceLock<GolemIssuer>>,
    ) -> Arc<dyn golem_worker_executor::services::shard_manager::ShardManagerService> {
        Arc::new(golem_worker_executor::services::shard_manager::ShardManagerServiceSingleShard)
    }

    fn create_quota_service(
        &self,
        _shard_manager_client: Arc<dyn golem_service_base::clients::shard_manager::ShardManager>,
        _config: &golem_worker_executor::services::golem_config::QuotaServiceConfig,
        _shutdown_token: tokio_util::sync::CancellationToken,
    ) -> Arc<dyn golem_worker_executor::services::quota::QuotaService> {
        self.overrides.quota_service.clone().unwrap_or_else(|| {
            Arc::new(golem_worker_executor::services::quota::UnlimitedQuotaService)
        })
    }

    fn create_worker_proxy(&self, golem_config: &GolemConfig) -> Arc<dyn WorkerProxy> {
        Arc::new(RemoteWorkerProxy::new(&golem_config.public_worker_api))
    }

    fn filesystem_snapshot_store(
        &self,
    ) -> Option<golem_worker_executor::services::agent_filesystem_snapshots::StoreSource> {
        self.overrides
            .filesystem_snapshot_store
            .as_ref()
            .map(|(store, uploads)| store.source(uploads.clone()))
    }

    fn create_environment_state_service(
        &self,
        _config: &EnvironmentStateServiceConfig,
        _registry_service: Arc<dyn RegistryService>,
    ) -> Arc<dyn EnvironmentStateService> {
        if let Some(service) = &self.overrides.environment_state_service {
            service.clone()
        } else if let Some(policies) = &self.overrides.retry_policies {
            Arc::new(ConfiguredRetryPoliciesEnvironmentStateService {
                policies: policies.clone(),
            })
        } else {
            Arc::new(DisabledEnvironmentStateService)
        }
    }

    fn create_resource_limits(
        &self,
        golem_config: &GolemConfig,
        registry_service: Arc<dyn RegistryService>,
        shutdown_token: tokio_util::sync::CancellationToken,
    ) -> Arc<dyn ResourceLimits> {
        self.overrides.resource_limits.clone().unwrap_or_else(|| {
            golem_worker_executor::services::resource_limits::configured(
                &golem_config.resource_limits,
                golem_config.resource_usage_metering,
                registry_service,
                shutdown_token,
            )
        })
    }

    fn create_component_service(
        &self,
        _golem_config: &GolemConfig,
        _registry_service: Arc<dyn RegistryService>,
        blob_storage: Arc<dyn BlobStorage>,
    ) -> Arc<dyn ComponentService> {
        let service = Arc::new(ComponentServiceLocalFileSystem::new(
            &self.component_service_directory,
            10000,
            Duration::from_secs(3600),
            Arc::new(DefaultCompiledComponentService::new(blob_storage)),
        ));
        if let Some(wrap) = &self.overrides.wrap_component_service {
            wrap(service)
        } else {
            service
        }
    }

    fn create_card_service(
        &self,
        _registry_service: Arc<dyn RegistryService>,
    ) -> Arc<dyn CardService> {
        if let Some(create) = &self.overrides.create_card_service {
            create()
        } else {
            Arc::new(TestCardService)
        }
    }

    fn create_additional_deps(
        &self,
        _registry_service: Arc<dyn RegistryService>,
    ) -> AdditionalTestDeps {
        self.additional_test_deps.clone()
    }

    fn create_direct_invocation_auth_service(
        &self,
        _registry_service: Arc<dyn RegistryService>,
        _golem_config: &GolemConfig,
    ) -> Arc<dyn DirectInvocationAuthService> {
        if let Some(create) = &self.overrides.create_direct_invocation_auth {
            create()
        } else {
            Arc::new(NoOpDirectInvocationAuthService)
        }
    }

    fn wrap_key_value_storage(
        &self,
        key_value_storage: Arc<dyn KeyValueStorage + Send + Sync>,
    ) -> Arc<dyn KeyValueStorage + Send + Sync> {
        if let Some(wrap) = &self.overrides.wrap_key_value_storage {
            wrap(key_value_storage)
        } else {
            key_value_storage
        }
    }

    fn wrap_scheduler_storage(
        &self,
        scheduler_storage: Arc<dyn SchedulerStorage + Send + Sync>,
    ) -> Arc<dyn SchedulerStorage + Send + Sync> {
        if let Some(wrap) = &self.overrides.wrap_scheduler_storage {
            wrap(scheduler_storage)
        } else {
            scheduler_storage
        }
    }

    fn create_key_value_service(
        &self,
        key_value_storage: &Arc<dyn KeyValueStorage + Send + Sync>,
    ) -> Arc<dyn KeyValueService> {
        let key_value_service = Arc::new(DefaultKeyValueService::new(key_value_storage.clone()));

        if let Some(wrap) = &self.overrides.wrap_key_value_service {
            wrap(key_value_service)
        } else {
            key_value_service
        }
    }

    fn wrap_blob_storage(&self, blob_storage: Arc<dyn BlobStorage>) -> Arc<dyn BlobStorage> {
        if let Some(wrap) = &self.overrides.wrap_blob_storage {
            wrap(blob_storage)
        } else {
            blob_storage
        }
    }

    fn create_blob_store_service(
        &self,
        blob_storage: &Arc<dyn BlobStorage>,
    ) -> Arc<dyn BlobStoreService> {
        let blob_store_service = Arc::new(DefaultBlobStoreService::new(blob_storage.clone()));

        if let Some(wrap) = &self.overrides.wrap_blob_store_service {
            wrap(blob_store_service)
        } else {
            blob_store_service
        }
    }

    fn create_rdbms_service(
        &self,
        golem_config: &GolemConfig,
        additional_deps: &AdditionalTestDeps,
    ) -> Arc<dyn RdbmsService> {
        let service: Arc<dyn RdbmsService> =
            Arc::new(rdbms::RdbmsServiceDefault::new(golem_config.rdbms));
        let service = match &self.overrides.wrap_rdbms_service {
            Some(wrap) => wrap(service),
            None => service,
        };
        Arc::new(TestRdmsService::new(service, additional_deps.clone()))
    }

    fn wrap_rpc(&self, rpc: Arc<dyn Rpc>) -> Arc<dyn Rpc> {
        if let Some(wrap) = &self.overrides.wrap_rpc {
            wrap(rpc)
        } else {
            rpc
        }
    }

    fn wrap_worker_enumeration_service(
        &self,
        service: Arc<dyn WorkerEnumerationService>,
    ) -> Arc<dyn WorkerEnumerationService> {
        if let Some(wrap) = &self.overrides.wrap_worker_enumeration_service {
            wrap(service)
        } else {
            service
        }
    }
}

// -------------------------------------------------------------------------
// Production-Context bootstrap — uses the production Context which has real
// fuel management via FuelTracker, and real ResourceLimiterAsync enforcement
// (memory_growing / table_growing checks against AtomicResourceEntry).
// Used by start_with_fuel_tracking and start_with_table_limit.
// -------------------------------------------------------------------------

struct ProductionContextTestServerBootstrap {
    component_service_directory: PathBuf,
    resource_limits: Arc<dyn ResourceLimits>,
    create_card_service: Option<Arc<CreateCardServiceFn>>,
    wrap_shard_service: Option<Arc<WrapShardServiceFn>>,
    wrap_component_service: Option<Arc<WrapComponentServiceFn>>,
    wrap_rpc: Option<Arc<WrapRpcFn>>,
    wrap_blob_store_service: Option<Arc<WrapBlobStoreServiceFn>>,
    wrap_key_value_service: Option<Arc<WrapKeyValueServiceFn>>,
    wrap_rdbms_service: Option<Arc<WrapRdbmsServiceFn>>,
    wrap_key_value_storage: Option<Arc<WrapKeyValueStorageFn>>,
    environment_state_service: Option<Arc<dyn EnvironmentStateService>>,
    active_agents:
        Arc<OnceLock<Arc<ActiveAgents<golem_worker_executor::workerctx::default::Context>>>>,
    additional_deps: NoAdditionalDeps,
    test_oplog_deps: AdditionalTestDeps,
    oplog: Arc<std::sync::OnceLock<Arc<dyn golem_worker_executor::services::oplog::OplogService>>>,
}

/// Builds the active agents of an executor that runs in the test process.
///
/// The test process shares its RSS with the test framework, the other services and every other
/// test, so a process-RSS probe cannot see this executor's footprint. Measured admission is off
/// for ordinary tests. A test that pins a limit with `system_memory_override` keeps admission,
/// with a fixed probe that reports that limit and no usage, so admission depends only on the
/// granted accounting against the pinned limit; `worker_memory_ratio` still applies. A test
/// that supplies `create_memory_probe` gets its probe for the pinned limit instead.
async fn in_process_active_agents<Ctx: WorkerCtx>(
    golem_config: &GolemConfig,
    initial_files_service: Arc<InitialAgentFilesService>,
    shutdown_token: tokio_util::sync::CancellationToken,
    create_memory_probe: Option<&CreateMemoryProbeFn>,
) -> anyhow::Result<ActiveAgents<Ctx>> {
    if create_memory_probe.is_some() && golem_config.memory.system_memory_override.is_none() {
        return Err(anyhow!("create_memory_probe needs system_memory_override"));
    }
    Ok(match golem_config.memory.system_memory_override {
        Some(limit) => {
            ActiveAgents::new_with_probe(
                create_memory_probe.map_or_else(
                    || Box::new(FixedProbe::new(limit, 0)) as Box<dyn MemoryProbe>,
                    |create| create(limit),
                ),
                &golem_config.active_agents,
                &golem_config.memory,
                &golem_config.filesystem_storage,
                initial_files_service,
                &golem_config.agent_status_flush,
                shutdown_token,
            )
            .await?
        }
        None => {
            let mut memory_config = golem_config.memory.clone();
            memory_config.enable_measured_admission = false;
            ActiveAgents::new(
                &golem_config.active_agents,
                &memory_config,
                &golem_config.filesystem_storage,
                initial_files_service,
                &golem_config.agent_status_flush,
                shutdown_token,
            )
            .await?
        }
    })
}

#[async_trait]
impl Bootstrap<golem_worker_executor::workerctx::default::Context>
    for ProductionContextTestServerBootstrap
{
    fn wrap_oplog_service(
        &self,
        service: Arc<dyn golem_worker_executor::services::oplog::OplogService>,
    ) -> Arc<dyn golem_worker_executor::services::oplog::OplogService> {
        Arc::new(oplog_fixture::OplogFixtureService::new(
            service,
            self.test_oplog_deps.clone(),
            true,
        ))
    }

    fn create_shard_service(&self) -> Arc<dyn ShardService> {
        let shard_service: Arc<dyn ShardService> = Arc::new(ShardServiceDefault::new());

        if let Some(wrap) = &self.wrap_shard_service {
            wrap(shard_service)
        } else {
            shard_service
        }
    }

    fn create_key_value_service(
        &self,
        storage: &Arc<dyn KeyValueStorage + Send + Sync>,
    ) -> Arc<dyn KeyValueService> {
        let service = Arc::new(DefaultKeyValueService::new(storage.clone()));
        match &self.wrap_key_value_service {
            Some(wrap) => wrap(service),
            None => service,
        }
    }

    fn create_rdbms_service(
        &self,
        config: &GolemConfig,
        _additional_deps: &NoAdditionalDeps,
    ) -> Arc<dyn RdbmsService> {
        let service = Arc::new(rdbms::RdbmsServiceDefault::new(config.rdbms));
        match &self.wrap_rdbms_service {
            Some(wrap) => wrap(service),
            None => service,
        }
    }

    fn wrap_key_value_storage(
        &self,
        storage: Arc<dyn KeyValueStorage + Send + Sync>,
    ) -> Arc<dyn KeyValueStorage + Send + Sync> {
        if let Some(wrap) = &self.wrap_key_value_storage {
            wrap(storage)
        } else {
            storage
        }
    }

    fn create_blob_store_service(
        &self,
        blob_storage: &Arc<dyn BlobStorage>,
    ) -> Arc<dyn BlobStoreService> {
        let service = Arc::new(DefaultBlobStoreService::new(blob_storage.clone()));
        if let Some(wrap) = &self.wrap_blob_store_service {
            wrap(service)
        } else {
            service
        }
    }

    fn capture_services(
        &self,
        services: &golem_worker_executor::services::All<
            golem_worker_executor::workerctx::default::Context,
        >,
    ) {
        use golem_worker_executor::services::HasOplogService;

        let _ = self.oplog.set(services.oplog_service());
    }

    async fn create_active_agents(
        &self,
        golem_config: &GolemConfig,
        initial_files_service: Arc<InitialAgentFilesService>,
        shutdown_token: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<Arc<ActiveAgents<golem_worker_executor::workerctx::default::Context>>> {
        let active_agents = Arc::new(
            in_process_active_agents(golem_config, initial_files_service, shutdown_token, None)
                .await?,
        );
        self.active_agents
            .set(active_agents.clone())
            .map_err(|_| anyhow!("production ActiveAgents initialized more than once"))?;
        Ok(active_agents)
    }

    fn create_shard_manager_service(
        &self,
        _shard_manager_client: Arc<dyn golem_service_base::clients::shard_manager::ShardManager>,
        _shard_service: Arc<dyn golem_worker_executor::services::shard::ShardService>,
        _shutdown: golem_worker_executor::services::shutdown::Shutdown,
        _golem_issuer: Arc<OnceLock<GolemIssuer>>,
    ) -> Arc<dyn golem_worker_executor::services::shard_manager::ShardManagerService> {
        Arc::new(golem_worker_executor::services::shard_manager::ShardManagerServiceSingleShard)
    }

    fn create_quota_service(
        &self,
        _shard_manager_client: Arc<dyn golem_service_base::clients::shard_manager::ShardManager>,
        _config: &golem_worker_executor::services::golem_config::QuotaServiceConfig,
        _shutdown_token: tokio_util::sync::CancellationToken,
    ) -> Arc<dyn golem_worker_executor::services::quota::QuotaService> {
        Arc::new(golem_worker_executor::services::quota::UnlimitedQuotaService)
    }

    fn create_environment_state_service(
        &self,
        _config: &EnvironmentStateServiceConfig,
        _registry_service: Arc<dyn RegistryService>,
    ) -> Arc<dyn EnvironmentStateService> {
        self.environment_state_service
            .clone()
            .unwrap_or_else(|| Arc::new(DisabledEnvironmentStateService))
    }

    fn create_component_service(
        &self,
        _golem_config: &GolemConfig,
        _registry_service: Arc<dyn RegistryService>,
        blob_storage: Arc<dyn BlobStorage>,
    ) -> Arc<dyn ComponentService> {
        let service = Arc::new(ComponentServiceLocalFileSystem::new(
            &self.component_service_directory,
            10000,
            Duration::from_secs(3600),
            Arc::new(DefaultCompiledComponentService::new(blob_storage)),
        ));
        if let Some(wrap) = &self.wrap_component_service {
            wrap(service)
        } else {
            service
        }
    }

    fn create_card_service(
        &self,
        _registry_service: Arc<dyn RegistryService>,
    ) -> Arc<dyn CardService> {
        if let Some(create) = &self.create_card_service {
            create()
        } else {
            Arc::new(NoopCardService)
        }
    }

    fn create_resource_limits(
        &self,
        _golem_config: &GolemConfig,
        _registry_service: Arc<dyn RegistryService>,
        _shutdown_token: tokio_util::sync::CancellationToken,
    ) -> Arc<dyn ResourceLimits> {
        self.resource_limits.clone()
    }

    fn wrap_rpc(&self, rpc: Arc<dyn Rpc>) -> Arc<dyn Rpc> {
        if let Some(wrap) = &self.wrap_rpc {
            wrap(rpc)
        } else {
            rpc
        }
    }

    fn create_additional_deps(
        &self,
        _registry_service: Arc<dyn RegistryService>,
    ) -> NoAdditionalDeps {
        self.additional_deps.clone()
    }

    fn create_direct_invocation_auth_service(
        &self,
        _registry_service: Arc<dyn RegistryService>,
        _golem_config: &GolemConfig,
    ) -> Arc<dyn DirectInvocationAuthService> {
        Arc::new(NoOpDirectInvocationAuthService)
    }
}

/// Returns the same supplied resource entry for every account initialization.
/// Tests can retain the entry to observe or change its limits and usage.
pub struct SharedResourceLimits(pub Arc<AtomicResourceEntry>);

#[async_trait]
impl ResourceLimits for SharedResourceLimits {
    async fn initialize_account(
        &self,
        _account_id: AccountId,
    ) -> Result<Arc<AtomicResourceEntry>, WorkerExecutorError> {
        Ok(self.0.clone())
    }
}

/// A `ResourceLimits` implementation that provides a fixed table element limit
/// while keeping fuel and memory unlimited. Used by table-limit tests.
struct FixedTableLimitResourceLimits {
    max_table_elements: usize,
}

#[async_trait]
impl ResourceLimits for FixedTableLimitResourceLimits {
    async fn initialize_account(
        &self,
        _account_id: golem_common::model::account::AccountId,
    ) -> Result<
        Arc<AtomicResourceEntry>,
        golem_service_base::error::worker_executor::WorkerExecutorError,
    > {
        Ok(Arc::new(AtomicResourceEntry::new(
            u64::MAX,
            usize::MAX,
            self.max_table_elements,
            u64::MAX,
            u64::MAX,
        )))
    }
}

fn make_production_context_config(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
) -> GolemConfig {
    let mut config = make_base_test_config(deps);
    apply_sqlite_storage_config(&mut config, deps, context);
    config
}

async fn run_production_context_bootstrap(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    resource_limits: Arc<dyn ResourceLimits>,
    overrides: TestExecutorOverrides,
    concurrent_resource_entry: Option<Arc<AtomicResourceEntry>>,
    timeout_msg: &'static str,
) -> anyhow::Result<TestWorkerExecutor> {
    let prometheus = golem_worker_executor::metrics::register_all();
    let mut config = make_production_context_config(deps, context);
    if let Some(configure) = &overrides.configure {
        configure(&mut config);
    }

    let handle = tokio::runtime::Handle::current();
    let mut join_set = tokio::task::JoinSet::new();
    let production_active_agents = Arc::new(OnceLock::new());
    let additional_deps = NoAdditionalDeps::new();
    let test_oplog_deps = AdditionalTestDeps::new();
    let oplog = Arc::new(std::sync::OnceLock::new());
    let worker_service = overrides.worker_service.clone();
    context.wait_for_shut_down_executors().await?;
    let details = bootstrap_and_run_worker_executor(
        &ProductionContextTestServerBootstrap {
            component_service_directory: deps.component_service_directory.clone(),
            resource_limits,
            create_card_service: overrides.create_card_service,
            wrap_shard_service: overrides.wrap_shard_service,
            wrap_component_service: overrides.wrap_component_service,
            wrap_rpc: overrides.wrap_rpc,
            wrap_blob_store_service: overrides.wrap_blob_store_service,
            wrap_key_value_service: overrides.wrap_key_value_service,
            wrap_rdbms_service: overrides.wrap_rdbms_service,
            wrap_key_value_storage: overrides.wrap_key_value_storage,
            environment_state_service: overrides.environment_state_service,
            active_agents: production_active_agents.clone(),
            additional_deps: additional_deps.clone(),
            test_oplog_deps: test_oplog_deps.clone(),
            oplog: oplog.clone(),
        },
        config,
        prometheus.clone(),
        handle,
        &mut join_set,
        false,
    )
    .await?;
    context.register_executor(details.invocation_loops.clone());

    let grpc_port = details.grpc_port;
    let leak_detector = details.leak_detector.clone();
    let details = Arc::new(details);

    let start = std::time::Instant::now();
    loop {
        let channel =
            tonic::transport::Channel::from_shared(format!("http://127.0.0.1:{grpc_port}"))
                .expect("Valid URI")
                .connect()
                .await;

        if let Ok(channel) = channel {
            let otel_channel = tower::ServiceBuilder::new()
                .layer(tonic_tracing_opentelemetry::middleware::client::OtelGrpcLayer)
                .service(channel);
            let client = WorkerExecutorClient::new(otel_channel)
                .max_decoding_message_size(32 * 1024 * 1024)
                .max_encoding_message_size(32 * 1024 * 1024);
            if let Some(worker_service) = &worker_service {
                worker_service.attach(client.clone(), None, details.shutdown.token());
            }
            return Ok(TestWorkerExecutor {
                _join_set: Arc::new(join_set),
                _run_details: details,
                deps: deps.clone(),
                client,
                context: context.clone(),
                // The production Context stays unchanged; only its oplog dependency is wrapped.
                additional_test_deps: test_oplog_deps,
                services: None,
                production_active_agents: Some(
                    production_active_agents
                        .get()
                        .expect("production ActiveAgents must be initialized during bootstrap")
                        .clone(),
                ),
                production_oplog: oplog.get().cloned(),
                concurrent_resource_entry,
                leak_detector,
                caller: None,
                started_with: None,
                requester: None,
            });
        } else if start.elapsed().as_secs() > 10 {
            return Err(anyhow::anyhow!(timeout_msg));
        }
    }
}

/// Starts a worker executor that uses the production [`Context`] worker context,
/// which has real fuel management via [`FuelTracker`] and [`AtomicResourceEntry`].
/// Use this in tests that need to verify actual fuel consumption behaviour.
pub async fn start_with_fuel_tracking(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
) -> anyhow::Result<TestWorkerExecutor> {
    // ResourceLimitsDisabled gives unlimited fuel budget so workers are never
    // suspended, allowing fuel consumption to be measured freely.
    start_with_resource_limits(deps, context, Arc::new(ResourceLimitsDisabled)).await
}

/// Starts a worker executor that uses the production [`Context`] with a custom
/// [`ResourceLimits`] implementation. Useful for tests that need to observe
/// per-account resource initialization behaviour.
pub async fn start_with_resource_limits(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    resource_limits: Arc<dyn ResourceLimits>,
) -> anyhow::Result<TestWorkerExecutor> {
    run_production_context_bootstrap(
        deps,
        context,
        resource_limits,
        TestExecutorOverrides::default(),
        None,
        "Timeout waiting for custom-resource-limits server to start",
    )
    .await
}

pub async fn start_with_resource_limits_and_overrides(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    resource_limits: Arc<dyn ResourceLimits>,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<TestWorkerExecutor> {
    run_production_context_bootstrap(
        deps,
        context,
        resource_limits,
        overrides,
        None,
        "Timeout waiting for custom-resource-limits server with overrides to start",
    )
    .await
}

pub async fn start_with_resource_limits_and_configure(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    resource_limits: Arc<dyn ResourceLimits>,
    configure: Arc<dyn Fn(&mut GolemConfig) + Send + Sync>,
) -> anyhow::Result<TestWorkerExecutor> {
    run_production_context_bootstrap(
        deps,
        context,
        resource_limits,
        TestExecutorOverrides {
            configure: Some(configure),
            ..Default::default()
        },
        None,
        "Timeout waiting for configured custom-resource-limits server to start",
    )
    .await
}

/// Starts a worker executor that uses the production [`Context`] worker context,
/// with a specific function table element limit enforced via `table_growing`.
///
/// The resource limiter is configured with `max_table_elements` as the limit;
/// fuel and memory remain unlimited (using `u64::MAX` / `usize::MAX`).
pub async fn start_with_table_limit(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    max_table_elements: usize,
) -> anyhow::Result<TestWorkerExecutor> {
    run_production_context_bootstrap(
        deps,
        context,
        Arc::new(FixedTableLimitResourceLimits { max_table_elements }),
        TestExecutorOverrides::default(),
        None,
        "Timeout waiting for table-limit server to start",
    )
    .await
}

/// A `ResourceLimits` implementation that provides a fixed per-executor
/// concurrent agent limit while keeping all other limits unlimited.
/// Used by concurrent agent limit tests.
struct FixedConcurrentAgentLimitResourceLimits {
    max_concurrent_agents_per_executor: u64,
}

#[async_trait]
impl ResourceLimits for FixedConcurrentAgentLimitResourceLimits {
    async fn initialize_account(
        &self,
        _account_id: golem_common::model::account::AccountId,
    ) -> Result<
        Arc<AtomicResourceEntry>,
        golem_service_base::error::worker_executor::WorkerExecutorError,
    > {
        Ok(Arc::new(AtomicResourceEntry::new(
            u64::MAX,
            usize::MAX,
            usize::MAX,
            u64::MAX,
            self.max_concurrent_agents_per_executor,
        )))
    }
}

/// Starts a worker executor with a per-executor concurrent agent limit.
///
/// All agents running on this executor count against the per-account limit.
/// When the limit is reached, new agents wait until a running agent stops
/// or an idle agent is evicted.
pub async fn start_with_concurrent_agent_limit(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    max_concurrent_agents: u64,
) -> anyhow::Result<TestWorkerExecutor> {
    start_with_concurrent_agent_limit_and_overrides(
        deps,
        context,
        max_concurrent_agents,
        TestExecutorOverrides::default(),
    )
    .await
}

pub async fn start_with_concurrent_agent_limit_and_overrides(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    max_concurrent_agents: u64,
    overrides: TestExecutorOverrides,
) -> anyhow::Result<TestWorkerExecutor> {
    let resource_entry = Arc::new(AtomicResourceEntry::new(
        u64::MAX,
        usize::MAX,
        usize::MAX,
        u64::MAX,
        max_concurrent_agents,
    ));
    run_production_context_bootstrap(
        deps,
        context,
        Arc::new(FixedConcurrentAgentLimitResourceLimits {
            max_concurrent_agents_per_executor: max_concurrent_agents,
        }),
        overrides,
        Some(resource_entry),
        "Timeout waiting for concurrent-agent-limit server to start",
    )
    .await
}

/// A `ResourceLimits` implementation that provides a fixed per-worker disk
/// space limit while keeping fuel, memory, and table elements unlimited.
/// Used by storage quota tests.
struct FixedFilesystemStorageQuotaResourceLimits {
    max_disk_space_bytes: u64,
}

#[derive(Clone)]
pub struct MutableFilesystemStorageQuota {
    entry: Arc<AtomicResourceEntry>,
}

impl MutableFilesystemStorageQuota {
    pub async fn set_limit(&self, allocated_bytes: u64) -> anyhow::Result<()> {
        self.entry
            .apply_agent_filesystem_limit(allocated_bytes)
            .await
            .map_err(|(agent_id, error)| {
                anyhow::anyhow!("failed to apply filesystem limit to agent {agent_id}: {error}")
            })
    }

    pub fn flush_durable_storage_byte_seconds(&self) -> i64 {
        self.entry.flush_durable_storage_byte_seconds_for_test()
    }
}

#[async_trait]
impl ResourceLimits for FixedFilesystemStorageQuotaResourceLimits {
    async fn initialize_account(
        &self,
        _account_id: golem_common::model::account::AccountId,
    ) -> Result<
        Arc<AtomicResourceEntry>,
        golem_service_base::error::worker_executor::WorkerExecutorError,
    > {
        Ok(Arc::new(AtomicResourceEntry::new(
            u64::MAX,
            usize::MAX,
            usize::MAX,
            self.max_disk_space_bytes,
            u64::MAX,
        )))
    }
}

/// A `ResourceLimits` implementation that enforces fixed per-invocation HTTP and RPC
/// call limits while keeping fuel, memory, and table elements unlimited.
/// Used by per-invocation call-limit tests.
struct FixedInvocationLimitResourceLimits {
    per_invocation_http_call_limit: u64,
    per_invocation_rpc_call_limit: u64,
}

#[async_trait]
impl ResourceLimits for FixedInvocationLimitResourceLimits {
    async fn initialize_account(
        &self,
        _account_id: golem_common::model::account::AccountId,
    ) -> Result<
        Arc<AtomicResourceEntry>,
        golem_service_base::error::worker_executor::WorkerExecutorError,
    > {
        Ok(Arc::new(AtomicResourceEntry::new_with_invocation_limits(
            u64::MAX,
            usize::MAX,
            usize::MAX,
            u64::MAX,
            self.per_invocation_http_call_limit,
            self.per_invocation_rpc_call_limit,
        )))
    }
}

/// Starts a worker executor that uses the production [`Context`] worker context,
/// with specific per-invocation HTTP and RPC call limits enforced.
///
/// Fuel, memory, and table elements remain unlimited.
pub async fn start_with_invocation_limits(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    per_invocation_http_call_limit: u64,
    per_invocation_rpc_call_limit: u64,
) -> anyhow::Result<TestWorkerExecutor> {
    run_production_context_bootstrap(
        deps,
        context,
        Arc::new(FixedInvocationLimitResourceLimits {
            per_invocation_http_call_limit,
            per_invocation_rpc_call_limit,
        }),
        TestExecutorOverrides::default(),
        None,
        "Timeout waiting for invocation-limit server to start",
    )
    .await
}

/// A `ResourceLimits` implementation that enforces fixed monthly account-level
/// HTTP and RPC call budgets while keeping everything else unlimited.
struct FixedMonthlyCallLimitResourceLimits {
    monthly_http_calls: u64,
    monthly_rpc_calls: u64,
}

#[async_trait]
impl ResourceLimits for FixedMonthlyCallLimitResourceLimits {
    async fn initialize_account(
        &self,
        _account_id: golem_common::model::account::AccountId,
    ) -> Result<
        Arc<AtomicResourceEntry>,
        golem_service_base::error::worker_executor::WorkerExecutorError,
    > {
        Ok(Arc::new(AtomicResourceEntry::new_with_all_limits(
            u64::MAX,
            usize::MAX,
            usize::MAX,
            u64::MAX,
            u64::MAX,
            u64::MAX,
            self.monthly_http_calls,
            self.monthly_rpc_calls,
            AtomicResourceEntry::UNLIMITED_CONCURRENT_AGENTS,
            AtomicResourceEntry::UNLIMITED_OPLOG_WRITES_PER_SECOND,
        )))
    }
}

/// Starts a worker executor that uses the production [`Context`] worker context,
/// with specific monthly account-level HTTP and RPC call budgets enforced.
///
/// When the budget is exhausted the worker is suspended (not trapped) — the same
/// mechanism as fuel exhaustion. Per-invocation limits, fuel, memory, and disk
/// remain unlimited.
pub async fn start_with_monthly_call_limits(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    monthly_http_calls: u64,
    monthly_rpc_calls: u64,
) -> anyhow::Result<TestWorkerExecutor> {
    run_production_context_bootstrap(
        deps,
        context,
        Arc::new(FixedMonthlyCallLimitResourceLimits {
            monthly_http_calls,
            monthly_rpc_calls,
        }),
        TestExecutorOverrides::default(),
        None,
        "Timeout waiting for monthly-call-limit server to start",
    )
    .await
}

#[derive(Clone)]
struct TestOplog {
    owned_agent_id: OwnedAgentId,
    oplog: Arc<dyn Oplog>,
    additional_test_deps: AdditionalTestDeps,
    /// Indices of `Start` entries this agent appended for durable consume-body
    /// chunk reads, so the gated append below can recognize their matching `End`
    /// appends (an `End` only carries its `start_index`).
    consume_body_chunk_starts: Arc<std::sync::Mutex<HashSet<OplogIndex>>>,
    /// Indices of consume-body scope `Start` entries this agent
    /// appended, so the scope `End` gate below can recognize their matching
    /// `End` appends (an `End` only carries its `start_index`).
    consume_body_scope_starts: Arc<std::sync::Mutex<HashSet<OplogIndex>>>,
    rpc_starts: Arc<std::sync::Mutex<HashSet<OplogIndex>>>,
}

impl TestOplog {
    /// These boundaries are not storage commit timestamps. In particular, an enqueued
    /// delivery marker's receipt can be polled after the guest has continued.
    fn trace_append(&self, entry: &OplogEntry, index: Option<OplogIndex>, boundary: &str) {
        let (kind, start_index, parent_start_index, function, invocation_id) = match entry {
            OplogEntry::Start {
                parent_start_index,
                function_name,
                ..
            } => (
                "Start",
                index,
                *parent_start_index,
                Some(function_name),
                None,
            ),
            OplogEntry::End { start_index, .. } => ("End", Some(*start_index), None, None, None),
            OplogEntry::CompletionDelivered { start_index, .. } => {
                ("CompletionDelivered", Some(*start_index), None, None, None)
            }
            OplogEntry::AgentInvocationStarted { invocation_id, .. } => (
                "AgentInvocationStarted",
                None,
                None,
                None,
                Some(invocation_id),
            ),
            OplogEntry::AgentInvocationFinished { invocation_id, .. } => (
                "AgentInvocationFinished",
                None,
                None,
                None,
                Some(invocation_id),
            ),
            _ => return,
        };
        debug!(
            target: "golem_worker_executor_test_utils::oplog_timing",
            agent_id = %self.owned_agent_id.agent_id,
            boundary,
            kind,
            ?index,
            ?start_index,
            ?parent_start_index,
            ?function,
            ?invocation_id,
            "Oplog append boundary"
        );
    }

    fn observe_rpc_memory_end(&self, start_index: OplogIndex) {
        let mut failures = self
            .additional_test_deps
            .rpc_memory_failures
            .lock()
            .unwrap();
        if let Some(failure) = failures.get_mut(&self.owned_agent_id.agent_id)
            && failure.boundary != RpcMemoryBoundary::CompletionDelivered
            && failure.start_index == Some(start_index)
        {
            failure.armed = true;
        }
    }

    fn observe_rpc_memory_delivery(&self, start_index: OplogIndex) {
        let mut failures = self
            .additional_test_deps
            .rpc_memory_failures
            .lock()
            .unwrap();
        if let Some(failure) = failures.get_mut(&self.owned_agent_id.agent_id)
            && failure.boundary == RpcMemoryBoundary::CompletionDelivered
            && failure.start_index == Some(start_index)
        {
            failure.armed = true;
        }
    }

    fn observe_rpc_memory_boundary(&self, index: OplogIndex, entry: &OplogEntry) {
        let mut failures = self
            .additional_test_deps
            .rpc_memory_failures
            .lock()
            .unwrap();
        if let Some(failure) = failures.get_mut(&self.owned_agent_id.agent_id) {
            let expected_start = match failure.boundary {
                RpcMemoryBoundary::CreationCompleted => HostFunctionName::GolemRpcWasmRpcUpsert,
                RpcMemoryBoundary::InvocationCompleted | RpcMemoryBoundary::CompletionDelivered => {
                    HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult
                }
            };
            match entry {
                OplogEntry::Start { function_name, .. }
                    if !failure.armed && *function_name == expected_start =>
                {
                    failure.start_index = Some(index);
                }
                _ => {}
            }
        }
    }

    fn new(
        owned_agent_id: OwnedAgentId,
        oplog: Arc<dyn Oplog>,
        additional_test_deps: AdditionalTestDeps,
    ) -> Self {
        Self {
            owned_agent_id,
            oplog,
            additional_test_deps,
            consume_body_chunk_starts: Arc::new(std::sync::Mutex::new(HashSet::new())),
            consume_body_scope_starts: Arc::new(std::sync::Mutex::new(HashSet::new())),
            rpc_starts: Arc::new(std::sync::Mutex::new(HashSet::new())),
        }
    }

    /// Commits an RPC checkpoint entry and holds it at the armed gate. A gate that simulates
    /// process loss refuses the append once the executor shutdown fenced the oplog, so the
    /// call writes nothing after the committed prefix and its task still ends.
    async fn pause_after_rpc_checkpoint(
        &self,
        index: OplogIndex,
        entry: &OplogEntry,
    ) -> Result<(), golem_worker_executor::services::oplog::OplogError> {
        let checkpoint = match entry {
            OplogEntry::Start {
                function_name:
                    HostFunctionName::GolemRpcWasmRpcTrigger
                    | HostFunctionName::GolemRpcWasmRpcSchedule
                    | HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult
                    | HostFunctionName::GolemRpcInvocationAwait,
                ..
            } => {
                self.rpc_starts.lock().unwrap().insert(index);
                Some(RpcCheckpoint::Start)
            }
            OplogEntry::Start {
                span_started: Some(_),
                ..
            } if !self.rpc_starts.lock().unwrap().is_empty() => Some(RpcCheckpoint::StartSpan),
            OplogEntry::End { start_index, .. }
                if self.rpc_starts.lock().unwrap().contains(start_index) =>
            {
                Some(RpcCheckpoint::End)
            }
            OplogEntry::AwaitedRpc { .. } => Some(RpcCheckpoint::AwaitedBinding),
            OplogEntry::StreamSession { record, .. }
                if self
                    .additional_test_deps
                    .has_rpc_commit_gate(
                        &self.owned_agent_id.agent_id,
                        RpcCheckpoint::ResultJournal,
                    )
                    .await =>
            {
                match self
                    .oplog
                    .download_payload::<StreamSessionRecord>(record.clone())
                    .await
                    .expect("the result journal payload reads")
                {
                    StreamSessionRecord::RemoteResult(_) => Some(RpcCheckpoint::ResultJournal),
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some(checkpoint) = checkpoint
            && self
                .additional_test_deps
                .has_rpc_commit_gate(&self.owned_agent_id.agent_id, checkpoint)
                .await
        {
            self.oplog
                .commit(CommitLevel::Always)
                .await
                .expect("oplog commit failed at the RPC checkpoint");
            self.additional_test_deps
                .pause_after_rpc_commit(&self.owned_agent_id.agent_id, checkpoint)
                .await?;
        }
        Ok(())
    }

    /// Recognizes the `End` of a tracked consume-body chunk `Start` whose
    /// response is a `Data` frame (the shape the vanished-demand-receiver gate
    /// must pause at; terminal `End`/`Cancelled` chunk records don't qualify).
    fn is_consume_body_chunk_data_end(&self, entry: &OplogEntry) -> bool {
        let OplogEntry::End {
            start_index,
            response: Some(response),
            ..
        } = entry
        else {
            return false;
        };
        self.consume_body_chunk_starts
            .lock()
            .unwrap()
            .contains(start_index)
            && response_is_body_data_chunk(response)
    }

    /// Pauses at an armed consume-body chunk `End` gate: signals the test that
    /// the entry (already appended by the caller) is durable, then blocks until
    /// the test releases the gate. Fires at most once per gate.
    async fn pause_at_consume_body_chunk_end_gate(&self) {
        let Some(gate) = self
            .additional_test_deps
            .consume_body_chunk_end_gate(&self.owned_agent_id.agent_id)
            .await
        else {
            return;
        };
        if !gate.armed.swap(false, Ordering::SeqCst) {
            return;
        }
        if let Some(appended_tx) = gate.appended_tx.lock().unwrap().take() {
            let _ = appended_tx.send(());
        }
        let permit = gate
            .release
            .acquire()
            .await
            .expect("the consume-body chunk End gate semaphore was closed");
        permit.forget();
    }

    async fn pause_at_test_append(
        &self,
        entry: &OplogEntry,
        after_append: bool,
    ) -> Result<(), golem_worker_executor::services::oplog::OplogError> {
        let Some(gate) = self
            .additional_test_deps
            .agent_initialization_enqueue_gate(&self.owned_agent_id.agent_id)
            .await
        else {
            return Ok(());
        };
        if gate.before_commit.load(Ordering::SeqCst) {
            if after_append && gate.armed.load(Ordering::SeqCst) && (gate.matches)(entry) {
                *gate.entry.lock().unwrap() = Some(entry.clone());
            }
            return Ok(());
        }
        if after_append && matches!(entry, OplogEntry::AgentInvocationStarted { .. }) {
            gate.wait_for_invocation_start
                .store(false, Ordering::SeqCst);
        }
        if gate.wait_for_invocation_start.load(Ordering::SeqCst)
            || gate.after_append.load(Ordering::SeqCst) != after_append
            || !(gate.matches)(entry)
        {
            return Ok(());
        }
        if !gate.armed.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        self.pause_at_claimed_test_append(entry, gate).await
    }

    async fn pause_at_claimed_test_append(
        &self,
        entry: &OplogEntry,
        gate: Arc<AgentInitializationEnqueueGate>,
    ) -> Result<(), golem_worker_executor::services::oplog::OplogError> {
        *gate.entry.lock().unwrap() = Some(entry.clone());
        if gate.commit_prefix.load(Ordering::SeqCst) {
            if let OplogEntry::End { start_index, .. } = entry {
                *gate.start_index.lock().unwrap() = Some(*start_index);
            }
            self.oplog
                .commit(CommitLevel::Always)
                .await
                .expect("test checkpoint commit failed");
        }
        if let Some(entered_tx) = gate.entered_tx.lock().unwrap().take() {
            let _ = entered_tx.send(());
        }
        gate.release.acquire().await.unwrap().forget();
        if gate.abort_append.load(Ordering::SeqCst) {
            gate.shutdown.cancelled().await;
            return Err(golem_worker_executor::services::oplog::OplogError::Payload(
                restart::ABANDONED_CHECKPOINT.into(),
            ));
        }
        Ok(())
    }

    fn is_consume_body_scope_start(entry: &OplogEntry) -> bool {
        matches!(
            entry,
            OplogEntry::Start {
                function_name: HostFunctionName::P3HttpClientConsumeBody,
                ..
            }
        )
    }

    async fn pause_before_consume_body_scope_start(&self) -> bool {
        let Some(gate) = self
            .additional_test_deps
            .consume_body_scope_start_gate(&self.owned_agent_id.agent_id)
            .await
        else {
            return false;
        };
        if !gate.armed.swap(false, Ordering::SeqCst) {
            return false;
        }
        Self::hold_at_consume_body_scope_start_gate(&gate).await
    }

    /// Signals that the gated scope `Start` was reached, waits for the test to release the gate
    /// and returns whether the append must be aborted.
    async fn hold_at_consume_body_scope_start_gate(gate: &ConsumeBodyScopeStartGate) -> bool {
        if let Some(reached_tx) = gate.reached_tx.lock().unwrap().take() {
            let _ = reached_tx.send(());
        }
        let permit = gate
            .release
            .acquire()
            .await
            .expect("the consume-body scope Start gate semaphore was closed");
        permit.forget();
        gate.abort_append.load(Ordering::SeqCst)
    }

    /// Wraps a reserved `Start` builder so that an armed consume-body scope `Start` gate refuses
    /// the scope `Start` inside the leaf's ordering step. The leaf then appends nothing, and
    /// [`Self::hold_intercepted_consume_body_scope_start`] holds the append like the request-less
    /// path of [`Self::add`] does.
    fn intercept_consume_body_scope_start(
        gate: Option<Arc<ConsumeBodyScopeStartGate>>,
        intercepted: Arc<AtomicBool>,
        build_start: ReservedRawStartBuilder,
    ) -> ReservedRawStartBuilder {
        let Some(gate) = gate else {
            return build_start;
        };
        Box::new(move |raw| {
            let entry = build_start(raw)?;
            if Self::is_consume_body_scope_start(&entry) && gate.armed.swap(false, Ordering::SeqCst)
            {
                intercepted.store(true, Ordering::SeqCst);
                return Err("the consume-body scope Start gate intercepted the append".into());
            }
            Ok(entry)
        })
    }

    /// Holds a scope `Start` that [`Self::intercept_consume_body_scope_start`] refused. An aborted
    /// gate holds the append until executor shutdown fences the oplog, so dropping the executor
    /// simulates process loss before the scope `Start` became durable. The caller may hold the
    /// owner boundary across this append, so the hold must end at shutdown for the executor's
    /// tasks to exit. The refused `Start` cannot be appended after the fact, so releasing the
    /// gate without aborting fails the append.
    async fn hold_intercepted_consume_body_scope_start(
        gate: Option<Arc<ConsumeBodyScopeStartGate>>,
    ) -> Result<OrderedOplogStart, golem_worker_executor::services::oplog::OplogError> {
        let gate = gate.expect("an intercepted consume-body scope Start has a gate");
        if Self::hold_at_consume_body_scope_start_gate(&gate).await {
            gate.shutdown.cancelled().await;
            return Err(golem_worker_executor::services::oplog::OplogError::Payload(
                "consume-body scope Start abandoned at executor shutdown".into(),
            ));
        }
        Err(golem_worker_executor::services::oplog::OplogError::Payload(
            "a payload-carrying consume-body scope Start gate supports only abort_append".into(),
        ))
    }

    /// Tracks a consume-body scope `Start` appended through a reserved-payload path, so that the
    /// scope `End` gate recognizes its `End`.
    async fn track_reserved_consume_body_scope_start(&self, ordered: &OrderedOplogStart) {
        if Self::is_consume_body_scope_start(&ordered.entry)
            && self
                .additional_test_deps
                .consume_body_scope_end_gate(&self.owned_agent_id.agent_id)
                .await
                .is_some()
        {
            self.consume_body_scope_starts
                .lock()
                .unwrap()
                .insert(ordered.index);
        }
    }

    /// Recognizes the `End` of a tracked consume-body scope `Start`.
    fn is_consume_body_scope_end(&self, entry: &OplogEntry) -> bool {
        let OplogEntry::End { start_index, .. } = entry else {
            return false;
        };
        self.consume_body_scope_starts
            .lock()
            .unwrap()
            .contains(start_index)
    }

    /// Pauses at an armed consume-body scope `End` gate before the entry is
    /// appended: signals the test that the append was reached, then blocks
    /// until the test releases the gate. Fires at most once per gate. Returns
    /// whether the append must be aborted (left pending forever) to simulate a
    /// crash before the scope `End` became durable.
    async fn pause_before_consume_body_scope_end(&self) -> bool {
        let Some(gate) = self
            .additional_test_deps
            .consume_body_scope_end_gate(&self.owned_agent_id.agent_id)
            .await
        else {
            return false;
        };
        if !gate.armed.swap(false, Ordering::SeqCst) {
            return false;
        }
        if let Some(reached_tx) = gate.reached_tx.lock().unwrap().take() {
            let _ = reached_tx.send(());
        }
        let permit = gate
            .release
            .acquire()
            .await
            .expect("the consume-body scope End gate semaphore was closed");
        permit.forget();
        gate.abort_append.load(Ordering::SeqCst)
    }

    fn take_targeted_end_gate(
        &self,
        entry: &OplogEntry,
    ) -> Option<(OplogIndex, bool, OplogReadGate)> {
        let mut gates = self.additional_test_deps.oplog_end_gates.lock().unwrap();
        if let OplogEntry::End { start_index, .. } = entry
            && gates
                .get(&self.owned_agent_id.agent_id)
                .is_some_and(|(_, start, _, _)| *start == Some(*start_index))
        {
            let (_, _, fail, gate) = gates.remove(&self.owned_agent_id.agent_id).unwrap();
            return Some((*start_index, fail, gate));
        }
        None
    }

    fn observe_end_failure_target(&self, index: OplogIndex, function: &HostFunctionName) {
        if let Some((target, start, _, _)) = self
            .additional_test_deps
            .oplog_end_gates
            .lock()
            .unwrap()
            .get_mut(&self.owned_agent_id.agent_id)
            && target == function
            && start.is_none()
        {
            *start = Some(index);
        }
    }

    async fn check_oplog_add(&self, entry: &OplogEntry) -> Result<(), String> {
        self.additional_test_deps
            .take_oplog_start_failure(&self.owned_agent_id.agent_id, entry)?;
        if let Some((start, fail, gate)) = self.take_targeted_end_gate(entry) {
            let _ = gate.entered_tx.send(());
            let _ = gate.release_rx.await;
            if fail {
                return Err(format!("injected End append failure for Start {start}"));
            }
        }
        let entry_name = match entry {
            OplogEntry::BeginRemoteTransaction { .. } => "BeginRemoteTransaction",
            OplogEntry::PreRollbackRemoteTransaction { .. } => "PreRollbackRemoteTransaction",
            OplogEntry::PreCommitRemoteTransaction { .. } => "PreCommitRemoteTransaction",
            OplogEntry::CommittedRemoteTransaction { .. } => "CommittedRemoteTransaction",
            OplogEntry::RolledBackRemoteTransaction { .. } => "RolledBackRemoteTransaction",
            OplogEntry::GrowMemory { .. } => "GrowMemory",
            OplogEntry::Start { .. } => "Start",
            OplogEntry::End { .. } => "End",
            OplogEntry::Cancelled { .. } => "Cancelled",
            _ => "Other",
        };

        // FailOplogAdd{times}On{entry} in the agent key
        let re = Regex::new(r"FailOplogAdd(\d+)On([A-Za-z]+)").unwrap();

        let agent_key = self
            .additional_test_deps
            .agent_key(&self.owned_agent_id.agent_id)
            .unwrap_or_default();
        if let Some(captures) = re.captures(&agent_key) {
            let times = &captures[1].parse::<usize>().unwrap_or_default();
            let entry = &captures[2];
            if entry == entry_name {
                let failed_before = self
                    .additional_test_deps
                    .get_oplog_failures_count(self.owned_agent_id.agent_id, entry_name.to_string())
                    .await;

                if failed_before >= *times {
                    Ok(())
                } else {
                    self.additional_test_deps
                        .add_oplog_failure(self.owned_agent_id.agent_id, entry_name.to_string())
                        .await;

                    info!("Failing worker as it hit marked oplog entry");

                    Err(format!(
                        "worker {agent_key} failed on {entry_name} {} times",
                        failed_before + 1
                    ))
                }
            } else {
                Ok(())
            }
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl Oplog for TestOplog {
    fn executor_shutdown_handle(
        &self,
    ) -> golem_worker_executor::services::oplog::OplogShutdownHandle {
        let shutdown = self.oplog.executor_shutdown_handle();
        let close = shutdown.clone();
        let deps = self.additional_test_deps.clone();
        let agent_id = self.owned_agent_id.agent_id;
        golem_worker_executor::services::oplog::OplogShutdownHandle::new(
            move || {
                shutdown.fence();
                // Owned terminal tasks must join during teardown. Release their intercepted
                // receipts only after the oplog fence also refuses completion markers.
                let _ = deps
                    .agent_initialization_enqueue_gates
                    .read_sync(&agent_id, |_, gate| gate.shutdown.cancel());
                let _ = deps
                    .consume_body_scope_start_gates
                    .read_sync(&agent_id, |_, gate| gate.shutdown.cancel());
                let _ = deps
                    .consume_body_scope_end_gates
                    .read_sync(&agent_id, |_, gate| gate.shutdown.cancel());
                let _ = deps
                    .rpc_commit_gates
                    .read_sync(&agent_id, |_, gate| gate.shutdown.cancel());
            },
            move || {
                let close = close.clone();
                Box::pin(async move { close.close_and_wait().await })
            },
        )
    }

    fn retire(&self) {
        self.oplog.retire();
    }

    fn is_retired(&self) -> bool {
        self.oplog.is_retired()
    }

    fn closed(&self) -> golem_worker_executor::services::oplog::OplogCloseCompletion {
        self.oplog.closed()
    }

    fn task_owner(&self) -> Option<&golem_worker_executor::services::oplog::WorkerTasks> {
        self.oplog.task_owner()
    }

    async fn add(
        &self,
        entry: OplogEntry,
    ) -> Result<OplogIndex, golem_worker_executor::services::oplog::OplogError> {
        self.trace_append(&entry, None, "submission");
        self.pause_at_test_append(&entry, false).await?;
        // Tests inject write failures by entry name.
        if let Err(details) = self.check_oplog_add(&entry).await {
            return Err(golem_worker_executor::services::oplog::OplogError::Payload(
                details,
            ));
        }
        if Self::is_consume_body_scope_start(&entry)
            && self.pause_before_consume_body_scope_start().await
        {
            return std::future::pending().await;
        }
        if self.is_consume_body_scope_end(&entry)
            && self.pause_before_consume_body_scope_end().await
        {
            return std::future::pending().await;
        }
        let track_scope_start = Self::is_consume_body_scope_start(&entry);
        let gated = self.is_consume_body_chunk_data_end(&entry);
        let ended_start = match &entry {
            OplogEntry::End { start_index, .. } => Some(*start_index),
            _ => None,
        };
        let delivered_start = match &entry {
            OplogEntry::CompletionDelivered { start_index, .. } => Some(*start_index),
            _ => None,
        };
        // A refused write never reaches storage, so the boundaries below stay unarmed and the
        // error propagates to the fence handling instead.
        let index = self.oplog.add(entry.clone()).await?;
        self.trace_append(&entry, Some(index), "receipt");
        if let OplogEntry::Start { function_name, .. } = &entry {
            self.observe_end_failure_target(index, function_name);
        }
        self.pause_at_test_append(&entry, true).await?;
        if matches!(entry, OplogEntry::AgentInvocationStarted { .. }) {
            IndexedExecutionGate::enter_and_wait(
                &self.additional_test_deps.invocation_started_gates,
                &self.owned_agent_id.agent_id,
                index,
            )
            .await;
        }
        if let Some(start_index) = ended_start {
            self.observe_rpc_memory_end(start_index);
        }
        if let Some(start_index) = delivered_start {
            self.observe_rpc_memory_delivery(start_index);
        }
        self.pause_after_rpc_checkpoint(index, &entry).await?;
        if track_scope_start
            && self
                .additional_test_deps
                .consume_body_scope_end_gate(&self.owned_agent_id.agent_id)
                .await
                .is_some()
        {
            self.consume_body_scope_starts.lock().unwrap().insert(index);
        }
        if gated {
            self.pause_at_consume_body_chunk_end_gate().await;
        }
        Ok(index)
    }

    async fn add_atomic_batch(
        &self,
        entries: Vec<OplogEntry>,
    ) -> Result<Vec<(OplogIndex, OplogEntry)>, golem_worker_executor::services::oplog::OplogError>
    {
        self.oplog.add_atomic_batch(entries).await
    }

    fn enqueue_add_with_assignment(
        &self,
        entry: OplogEntry,
        assigned: golem_worker_executor::services::oplog::OplogAssignment,
    ) -> OplogAddReceipt {
        self.trace_append(&entry, None, "submission");
        if matches!(&entry, OplogEntry::ToolAttachmentControl { attachment, transition, .. }
            if attachment.slot == golem_common::model::oplog::attachment::ToolAttachmentSlot::Stdin
                && matches!(transition, golem_common::model::oplog::attachment::ToolAttachmentControl::TerminalSelected(_)))
        {
            let gate = self
                .additional_test_deps
                .stdin_terminal_receipt_gates
                .lock()
                .unwrap()
                .remove(&self.owned_agent_id.agent_id);
            if let Some(gate) = gate {
                let pending = self.oplog.enqueue_add_with_assignment(entry, assigned);
                return Box::pin(async move {
                    let _ = gate.entered_tx.send(());
                    let _ = gate.release_rx.await;
                    pending.await
                });
            }
        }
        if let Some((start, fail, gate)) = self.take_targeted_end_gate(&entry) {
            let pending = (!fail).then(|| self.oplog.enqueue_add_with_assignment(entry, assigned));
            return Box::pin(async move {
                let _ = gate.entered_tx.send(());
                let _ = gate.release_rx.await;
                match pending {
                    Some(pending) => pending.await,
                    None => Err(golem_worker_executor::services::oplog::OplogError::Payload(
                        format!("injected End append failure for Start {start}"),
                    )),
                }
            });
        }
        let call_end_gate = self
            .additional_test_deps
            .agent_initialization_enqueue_gates
            .read_sync(&self.owned_agent_id.agent_id, |_, gate| {
                if gate.commit_prefix.load(Ordering::SeqCst)
                    && (gate.matches)(&entry)
                    && gate.armed.swap(false, Ordering::SeqCst)
                {
                    Some(gate.clone())
                } else {
                    None
                }
            })
            .flatten();
        if let Some(gate) = call_end_gate {
            // Successful appends reserve their position synchronously, even while their
            // receipt is gated. The before-End checkpoint only simulates a refused write.
            let pending = gate.after_append.load(Ordering::SeqCst).then(|| {
                self.oplog
                    .enqueue_add_with_assignment(entry.clone(), assigned)
            });
            let this = self.clone();
            return Box::pin(async move {
                let index = match pending {
                    Some(pending) => Some(pending.await?),
                    None => None,
                };
                this.pause_at_claimed_test_append(&entry, gate).await?;
                index.ok_or_else(|| {
                    golem_worker_executor::services::oplog::OplogError::Payload(
                        "test before-End checkpoint refused append".into(),
                    )
                })
            });
        }
        if self.is_consume_body_scope_end(&entry) {
            let scope_end_gate = self
                .additional_test_deps
                .consume_body_scope_end_gates
                .read_sync(&self.owned_agent_id.agent_id, |_, gate| {
                    gate.armed
                        .swap(false, Ordering::SeqCst)
                        .then(|| gate.clone())
                })
                .flatten();
            if let Some(gate) = scope_end_gate {
                // The scope `End` is never enqueued: a later release cannot restore its ordering
                // position, so this path supports only `abort_append`, which simulates process
                // loss before the `End` became durable and ends at the executor shutdown fence.
                return Box::pin(async move {
                    if let Some(reached_tx) = gate.reached_tx.lock().unwrap().take() {
                        let _ = reached_tx.send(());
                    }
                    gate.release.acquire().await.unwrap().forget();
                    if gate.abort_append.load(Ordering::SeqCst) {
                        gate.shutdown.cancelled().await;
                    }
                    Err(golem_worker_executor::services::oplog::OplogError::Payload(
                        "consume-body scope End abandoned by its test gate".into(),
                    ))
                });
            }
        }
        let gated = self.is_consume_body_chunk_data_end(&entry);
        let ended_start = match &entry {
            OplogEntry::End { start_index, .. } => Some(*start_index),
            _ => None,
        };
        let delivered_start = match &entry {
            OplogEntry::CompletionDelivered { start_index, .. } => Some(*start_index),
            _ => None,
        };
        let started_function = match &entry {
            OplogEntry::Start { function_name, .. } => Some(function_name.clone()),
            _ => None,
        };
        let rpc_checkpoint_entry = matches!(
            &entry,
            OplogEntry::Start { .. } | OplogEntry::End { .. } | OplogEntry::AwaitedRpc { .. }
        )
        .then(|| entry.clone());
        let pending = self.oplog.enqueue_add_with_assignment(entry, assigned);
        // Delivery hands its receipt to the drain queue and resumes the guest immediately.
        // Arm at enqueue time so the guest's next memory growth cannot race receipt polling.
        if let Some(start_index) = delivered_start {
            self.observe_rpc_memory_delivery(start_index);
        }
        let this = self.clone();
        Box::pin(async move {
            // A refused receipt means the entry never landed, so the end boundary stays unarmed.
            let index = pending.await?;
            if let Some(function) = started_function {
                this.observe_end_failure_target(index, &function);
            }
            if let Some(start_index) = ended_start {
                this.observe_rpc_memory_end(start_index);
            }
            if let Some(entry) = rpc_checkpoint_entry {
                this.trace_append(&entry, Some(index), "receipt");
                this.pause_after_rpc_checkpoint(index, &entry).await?;
            }
            if gated {
                this.pause_at_consume_body_chunk_end_gate().await;
            }
            Ok(index)
        })
    }

    async fn add_durable_stream_batch(
        &self,
        make_batch: DurableStreamBatchBuilder,
    ) -> Result<Vec<(OplogIndex, OplogEntry)>, golem_worker_executor::services::oplog::OplogError>
    {
        let entries = self.oplog.add_durable_stream_batch(make_batch).await?;
        for (index, entry) in &entries {
            self.trace_append(entry, Some(*index), "receipt");
            self.pause_at_test_append(entry, true).await?;
            self.pause_after_rpc_checkpoint(*index, entry).await?;
        }
        Ok(entries)
    }

    async fn drop_prefix(&self, last_dropped_id: OplogIndex) -> u64 {
        self.oplog.drop_prefix(last_dropped_id).await
    }

    async fn commit(
        &self,
        level: CommitLevel,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, golem_worker_executor::services::oplog::OplogError>
    {
        self.additional_test_deps
            .record_oplog_call(&self.owned_agent_id, "commit");
        let mut status_refusal = None;
        let mut selected_entry = None;
        let gate = if level != CommitLevel::ReportOnly {
            self.additional_test_deps
                .agent_initialization_enqueue_gate(&self.owned_agent_id.agent_id)
                .await
        } else {
            None
        };
        if let Some(gate) = &gate
            && gate.before_commit.load(Ordering::SeqCst)
        {
            let entry = gate.entry.lock().unwrap().clone();
            if let Some(entry) = entry
                && gate.armed.swap(false, Ordering::SeqCst)
            {
                self.pause_at_claimed_test_append(&entry, gate.clone())
                    .await?;
                selected_entry = Some(entry);
                status_refusal = gate.status_refusal.lock().unwrap().take();
            }
        }
        let committed = self.oplog.commit(level).await;
        if level != CommitLevel::ReportOnly
            && let Ok(entries) = &committed
            && !entries.is_empty()
        {
            self.additional_test_deps
                .record_oplog_commit_write(&self.owned_agent_id, entries.keys().copied().collect());
        }
        let report_outage = gate.and_then(|gate| gate.report_outage.lock().unwrap().clone());
        if let Some(error) =
            status_refusal.or_else(|| report_outage.as_ref().map(|outage| outage.error.clone()))
        {
            let entries = committed?;
            if let Some(entry) = selected_entry {
                assert!(
                    entries.values().any(|stored| stored == &entry),
                    "a status refusal requires the selected entry to have reached storage"
                );
            }
            if let Some(outage) = report_outage {
                outage.injections.fetch_add(1, Ordering::SeqCst);
            }
            return Err(
                golem_worker_executor::services::oplog::OplogError::Unreadable(
                    golem_worker_executor::services::oplog::UnreadableOplog::new(
                        &self.owned_agent_id.agent_id,
                        error,
                    ),
                ),
            );
        }
        if committed.as_ref().is_ok_and(|entries| {
            entries
                .values()
                .any(|entry| matches!(entry, OplogEntry::CardInstalled { .. }))
        }) {
            let gate = self
                .additional_test_deps
                .wallet_install_commit_gates
                .lock()
                .unwrap()
                .remove(&self.owned_agent_id.agent_id);
            if let Some(gate) = gate {
                let _ = gate.entered_tx.send(());
                let _ = gate.release_rx.await;
            }
        }
        if committed.as_ref().is_ok_and(|committed| {
            committed.values().any(|entry| {
                matches!(
                    entry,
                    OplogEntry::End {
                        span_finished: Some(_),
                        ..
                    }
                )
            })
        }) {
            self.additional_test_deps
                .record_oplog_call(&self.owned_agent_id, "commit-span-finish");
        }
        let append = self
            .additional_test_deps
            .append_after_commit
            .lock()
            .unwrap()
            .remove(&self.owned_agent_id.agent_id);
        if let Some(entry) = append {
            // The injected entry is the point of the hook, so a refusal fails the test rather
            // than letting it pass against an oplog that never received it.
            self.oplog
                .add(entry)
                .await
                .expect("the entry appended after the next commit was refused by the oplog");
        }
        committed
    }

    async fn track_calls(&self, request: CallTracking) -> (OplogIndex, bool) {
        let check = matches!(request, CallTracking::Check(..));
        let result = self.oplog.track_calls(request).await;
        if check {
            IndexedExecutionGate::enter_and_wait(
                &self.additional_test_deps.call_check_gates,
                &self.owned_agent_id.agent_id,
                result.0,
            )
            .await;
        }
        result
    }

    async fn current_oplog_index(&self) -> OplogIndex {
        self.oplog.current_oplog_index().await
    }

    async fn raw_durable_stream_session_status(
        &self,
        session_key: &golem_common::model::durable_stream::StreamSessionKey,
    ) -> golem_worker_executor::services::oplog::RawDurableStreamSessionStatus {
        let raw = self
            .oplog
            .raw_durable_stream_session_status(session_key)
            .await;
        let gate = match &raw.status {
            Ok(Some(status))
                if status.first_prepared.is_some()
                    && status.attachment_attached == Some(true)
                    && !status.cancellation_requested
                    && !status.expired
                    && status.lifecycle_error.is_none() =>
            {
                status
                    .attachment_attempt_id
                    .zip(status.attachment_epoch)
                    .and_then(|(attempt, epoch)| {
                        self.additional_test_deps
                            .prepared_session_authority_gates
                            .lock()
                            .unwrap()
                            .remove(&(session_key.clone(), attempt, epoch))
                    })
            }
            _ => None,
        };
        if let Some(gate) = gate {
            let _ = gate.entered_tx.send(());
            let _ = gate.release_rx.await;
        }
        raw
    }

    async fn last_added_non_hint_entry(&self) -> Option<OplogIndex> {
        self.oplog.last_added_non_hint_entry().await
    }

    async fn wait_for_replicas(
        &self,
        replicas: u8,
        timeout: Duration,
    ) -> Result<bool, golem_worker_executor::services::oplog::OplogError> {
        let gate = self
            .additional_test_deps
            .replica_wait_gates
            .lock()
            .unwrap()
            .remove(&self.owned_agent_id.agent_id);
        if let Some(gate) = gate {
            let _ = gate.entered_tx.send(());
            let _ = gate.release_rx.await;
        }
        self.oplog.wait_for_replicas(replicas, timeout).await
    }

    async fn read(
        &self,
        permit: &golem_worker_executor::services::oplog::ReadPermit,
        oplog_index: OplogIndex,
    ) -> Result<OplogEntry, UnreadableOplog> {
        let gate = {
            let mut gates = self.additional_test_deps.oplog_read_gates.lock().unwrap();
            let key = (self.owned_agent_id.agent_id, oplog_index);
            gates.remove(&key)
        };
        if let Some(gate) = gate {
            let _ = gate.entered_tx.send(());
            let _ = gate.release_rx.await;
        }
        self.oplog.read(permit, oplog_index).await
    }

    fn retained_snapshot(
        &self,
        agent_id: &AgentId,
        status: &AgentStatusRecord,
        oplog_index: OplogIndex,
    ) -> Result<Option<RetainedSnapshot>, UnreadableOplog> {
        let Some((mut data, mime)) = self
            .oplog
            .retained_snapshot(agent_id, status, oplog_index)?
        else {
            return Ok(None);
        };
        if self
            .additional_test_deps
            .omitted_snapshots
            .lock()
            .unwrap()
            .remove(&(*agent_id, oplog_index))
        {
            return Ok(None);
        }
        if status.history.snapshots.contains_key(&oplog_index) {
            self.additional_test_deps
                .record_oplog_call(&self.owned_agent_id, "read_automatic_snapshot");
        }
        if let Some((payload_id, _)) = self
            .additional_test_deps
            .snapshot_download_failures
            .lock()
            .unwrap()
            .get(&(self.owned_agent_id.agent_id, oplog_index))
        {
            data = OplogPayload::External {
                payload_id: payload_id.clone(),
                md5_hash: Vec::new(),
                cached: None,
            };
        }
        if self
            .additional_test_deps
            .empty_snapshot_payloads
            .lock()
            .unwrap()
            .contains(&(self.owned_agent_id.agent_id, oplog_index))
        {
            data = OplogPayload::Inline(Box::new(Vec::new()));
        }
        Ok(Some((data, mime)))
    }

    async fn read_exact(
        &self,
        permit: &golem_worker_executor::services::oplog::ReadPermit,
        oplog_index: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        let gate = {
            let mut gates = self.additional_test_deps.oplog_read_gates.lock().unwrap();
            let key = (self.owned_agent_id.agent_id, oplog_index);
            gates.remove(&key)
        };
        if let Some(gate) = gate {
            let _ = gate.entered_tx.send(());
            let _ = gate.release_rx.await;
        }
        self.additional_test_deps
            .record_oplog_call(&self.owned_agent_id, "read_exact");
        self.additional_test_deps
            .record_oplog_entries_read(&self.owned_agent_id, n);
        self.oplog.read_exact(permit, oplog_index, n).await
    }

    async fn read_source(
        &self,
        permit: &golem_worker_executor::services::oplog::ReadPermit,
        oplog_index: OplogIndex,
        n: u64,
    ) -> Result<BTreeMap<OplogIndex, OplogEntry>, UnreadableOplog> {
        self.oplog.read_source(permit, oplog_index, n).await
    }

    async fn length(&self) -> Result<u64, UnreadableOplog> {
        self.oplog.length().await
    }

    async fn upload_raw_payload(&self, data: Vec<u8>) -> Result<RawOplogPayload, String> {
        self.oplog.upload_raw_payload(data).await
    }

    async fn download_raw_payload(
        &self,
        payload_id: PayloadId,
        md5_hash: Vec<u8>,
    ) -> Result<Vec<u8>, String> {
        self.download_raw_payload_classified(payload_id, md5_hash)
            .await
            .map_err(|error| error.to_string())
    }

    async fn download_raw_payload_classified(
        &self,
        payload_id: PayloadId,
        md5_hash: Vec<u8>,
    ) -> Result<Vec<u8>, RawOplogPayloadDownloadError> {
        let gate = {
            let mut gates = self
                .additional_test_deps
                .oplog_payload_read_gates
                .lock()
                .unwrap();
            gates
                .remove(&(self.owned_agent_id.clone(), payload_id.0))
                .or_else(|| gates.remove(&(self.owned_agent_id.clone(), Uuid::nil())))
        };
        if let Some(OplogReadGate {
            entered_tx,
            mut release_rx,
        }) = gate
        {
            let mut entered = Some(entered_tx);
            let _ = futures::future::poll_fn(|cx| {
                let result = std::future::Future::poll(std::pin::Pin::new(&mut release_rx), cx);
                if result.is_pending()
                    && let Some(entered) = entered.take()
                {
                    let _ = entered.send(());
                }
                result
            })
            .await;
        }
        {
            let mut failures = self
                .additional_test_deps
                .snapshot_download_failures
                .lock()
                .unwrap();
            let found = failures
                .iter()
                .find_map(|(key, (id, failure))| (id == &payload_id).then_some((*key, *failure)));
            match found {
                Some((key, SnapshotDownloadFailure::Once)) => {
                    failures.remove(&key);
                    return Err(RawOplogPayloadDownloadError::Backend(anyhow::anyhow!(
                        "injected snapshot payload download failure"
                    )));
                }
                Some((_, SnapshotDownloadFailure::Missing)) => {
                    return Err(RawOplogPayloadDownloadError::Missing(payload_id));
                }
                Some((_, SnapshotDownloadFailure::Empty)) => {
                    return Ok(golem_common::serialization::serialize(&Vec::<u8>::new()).unwrap());
                }
                None => {}
            }
        }
        if self
            .additional_test_deps
            .has_oplog_download_outage(&self.owned_agent_id.agent_id, &payload_id)
        {
            self.additional_test_deps.record_oplog_download_outage_hit(
                &self.owned_agent_id.agent_id,
                payload_id.clone(),
            );
            return Err(RawOplogPayloadDownloadError::Backend(anyhow::anyhow!(
                "injected oplog payload download failure"
            )));
        }
        if self
            .additional_test_deps
            .has_oplog_download_corruption(&self.owned_agent_id.agent_id, &payload_id)
        {
            self.additional_test_deps.record_oplog_download_outage_hit(
                &self.owned_agent_id.agent_id,
                payload_id.clone(),
            );
            return Err(RawOplogPayloadDownloadError::Missing(payload_id));
        }
        if self
            .additional_test_deps
            .take_oplog_download_failure(&self.owned_agent_id.agent_id)
        {
            return Err(RawOplogPayloadDownloadError::Backend(anyhow::anyhow!(
                "injected oplog payload download failure"
            )));
        }
        self.oplog
            .download_raw_payload_classified(payload_id, md5_hash)
            .await
    }

    async fn add_start_with_reserved_raw_payload(
        &self,
        serialized_request: Vec<u8>,
        build_start: Box<dyn FnOnce(RawOplogPayload) -> Result<OplogEntry, String> + Send>,
    ) -> Result<OrderedOplogStart, golem_worker_executor::services::oplog::OplogError> {
        let gate = self
            .additional_test_deps
            .consume_body_scope_start_gate(&self.owned_agent_id.agent_id)
            .await;
        let intercepted = Arc::new(AtomicBool::new(false));
        let build_start = Self::intercept_consume_body_scope_start(
            gate.clone(),
            intercepted.clone(),
            build_start,
        );
        let ordered = match self
            .oplog
            .add_start_with_reserved_raw_payload(serialized_request, build_start)
            .await
        {
            Err(_) if intercepted.load(Ordering::SeqCst) => {
                return Self::hold_intercepted_consume_body_scope_start(gate).await;
            }
            result => result?,
        };
        self.trace_append(&ordered.entry, Some(ordered.index), "receipt");
        self.pause_at_test_append(&ordered.entry, true).await?;
        self.track_reserved_consume_body_scope_start(&ordered).await;
        if let OplogEntry::Start { function_name, .. } = &ordered.entry {
            self.observe_end_failure_target(ordered.index, function_name);
        }
        self.observe_rpc_memory_boundary(ordered.index, &ordered.entry);
        self.pause_after_rpc_checkpoint(ordered.index, &ordered.entry)
            .await?;
        if matches!(
            &ordered.entry,
            OplogEntry::Start {
                function_name: HostFunctionName::P3HttpClientConsumeBodyChunk,
                ..
            }
        ) && self
            .additional_test_deps
            .consume_body_chunk_end_gate(&self.owned_agent_id.agent_id)
            .await
            .is_some()
        {
            self.consume_body_chunk_starts
                .lock()
                .unwrap()
                .insert(ordered.index);
        }
        Ok(ordered)
    }

    async fn add_start_with_indexed_reserved_raw_payload(
        &self,
        build_request: IndexedReservedStartBuilder,
    ) -> Result<OrderedOplogStart, golem_worker_executor::services::oplog::OplogError> {
        let gate = self
            .additional_test_deps
            .consume_body_scope_start_gate(&self.owned_agent_id.agent_id)
            .await;
        let intercepted = Arc::new(AtomicBool::new(false));
        let build_request: IndexedReservedStartBuilder = {
            let gate = gate.clone();
            let intercepted = intercepted.clone();
            let test_deps = self.additional_test_deps.clone();
            let agent_id = self.owned_agent_id.agent_id;
            Box::new(move |start_index| {
                let (serialized_request, build_start) = build_request(start_index)?;
                let build_start: ReservedRawStartBuilder = Box::new(move |raw| {
                    let entry = build_start(raw)?;
                    test_deps.take_oplog_start_failure(&agent_id, &entry)?;
                    Ok(entry)
                });
                Ok((
                    serialized_request,
                    Self::intercept_consume_body_scope_start(gate, intercepted, build_start),
                ))
            })
        };
        let ordered = match self
            .oplog
            .add_start_with_indexed_reserved_raw_payload(build_request)
            .await
        {
            Err(_) if intercepted.load(Ordering::SeqCst) => {
                return Self::hold_intercepted_consume_body_scope_start(gate).await;
            }
            result => result?,
        };
        self.trace_append(&ordered.entry, Some(ordered.index), "receipt");
        self.pause_at_test_append(&ordered.entry, true).await?;
        self.track_reserved_consume_body_scope_start(&ordered).await;
        if let OplogEntry::Start { function_name, .. } = &ordered.entry {
            self.observe_end_failure_target(ordered.index, function_name);
        }
        self.observe_rpc_memory_boundary(ordered.index, &ordered.entry);
        self.pause_after_rpc_checkpoint(ordered.index, &ordered.entry)
            .await?;
        if matches!(
            &ordered.entry,
            OplogEntry::Start {
                function_name: HostFunctionName::P3HttpClientConsumeBodyChunk,
                ..
            }
        ) && self
            .additional_test_deps
            .consume_body_chunk_end_gate(&self.owned_agent_id.agent_id)
            .await
            .is_some()
        {
            self.consume_body_chunk_starts
                .lock()
                .unwrap()
                .insert(ordered.index);
        }
        Ok(ordered)
    }

    fn enqueue_add_pair(
        &self,
        start: OplogEntry,
        make_second: Box<dyn FnOnce(OplogIndex) -> OplogEntry + Send>,
    ) -> golem_worker_executor::services::oplog::OplogAddPairReceipt {
        self.trace_append(&start, None, "submission");
        let this = self.clone();
        let first = start.clone();
        let make_second: Box<dyn FnOnce(OplogIndex) -> OplogEntry + Send> =
            Box::new(move |index| {
                this.trace_append(&first, Some(index), "index_assigned");
                let second = make_second(index);
                this.trace_append(&second, None, "constructed");
                second
            });
        let gate = self
            .additional_test_deps
            .agent_initialization_enqueue_gates
            .read_sync(&self.owned_agent_id.agent_id, |_, gate| {
                gate.before_commit
                    .load(Ordering::SeqCst)
                    .then(|| gate.clone())
            })
            .flatten();
        if let Some(gate) = gate {
            let first = start.clone();
            return self.oplog.enqueue_add_pair(
                start,
                Box::new(move |index| {
                    let second = make_second(index);
                    // Observe both entries inside the atomic writer job, without splitting the
                    // pair or depending on its receipt being polled before the next commit.
                    if gate.armed.load(Ordering::SeqCst) {
                        if (gate.matches)(&first) {
                            *gate.entry.lock().unwrap() = Some(first);
                        } else if (gate.matches)(&second) {
                            *gate.entry.lock().unwrap() = Some(second.clone());
                        }
                    }
                    second
                }),
            );
        }
        self.oplog.enqueue_add_pair(start, make_second)
    }

    async fn add_pair(
        &self,
        start: OplogEntry,
        make_second: Box<dyn FnOnce(OplogIndex) -> OplogEntry + Send>,
    ) -> Result<(OplogIndex, OplogIndex), golem_worker_executor::services::oplog::OplogError> {
        // The second entry is only built once the first has its index, so the injected failure
        // check covers the pair through the first entry alone.
        if let Err(details) = self.check_oplog_add(&start).await {
            return Err(golem_worker_executor::services::oplog::OplogError::Payload(
                details,
            ));
        }
        self.enqueue_add_pair(start, make_second).await
    }

    fn inner(&self) -> Option<Arc<dyn Oplog>> {
        Some(self.oplog.clone())
    }
}

impl Debug for TestOplog {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.oplog)
    }
}

#[derive(Clone)]
struct TestRdmsService {
    ignite: Arc<dyn Rdbms<IgniteType> + Send + Sync>,
    mysql: Arc<dyn Rdbms<MysqlType> + Send + Sync>,
    postgres: Arc<dyn Rdbms<PostgresType> + Send + Sync>,
}

impl TestRdmsService {
    fn new(rdbms: Arc<dyn rdbms::RdbmsService>, additional_test_deps: AdditionalTestDeps) -> Self {
        let ignite: Arc<dyn Rdbms<IgniteType> + Send + Sync> =
            Arc::new(TestRdms::new(rdbms.ignite(), additional_test_deps.clone()));
        let mysql: Arc<dyn Rdbms<MysqlType> + Send + Sync> =
            Arc::new(TestRdms::new(rdbms.mysql(), additional_test_deps.clone()));
        let postgres: Arc<dyn Rdbms<PostgresType> + Send + Sync> = Arc::new(TestRdms::new(
            rdbms.postgres(),
            additional_test_deps.clone(),
        ));
        Self {
            ignite,
            mysql,
            postgres,
        }
    }
}

impl rdbms::RdbmsService for TestRdmsService {
    fn ignite(&self) -> Arc<dyn Rdbms<IgniteType>> {
        self.ignite.clone()
    }

    fn mysql(&self) -> Arc<dyn Rdbms<MysqlType>> {
        self.mysql.clone()
    }

    fn postgres(&self) -> Arc<dyn Rdbms<PostgresType>> {
        self.postgres.clone()
    }
}

#[derive(Clone)]
struct TestRdms<T: RdbmsType> {
    rdbms: Arc<dyn Rdbms<T>>,
    additional_test_deps: AdditionalTestDeps,
}

impl<T: RdbmsType> TestRdms<T> {
    fn new(rdbms: Arc<dyn Rdbms<T>>, additional_test_deps: AdditionalTestDeps) -> Self {
        Self {
            rdbms,
            additional_test_deps,
        }
    }

    async fn check_rdbms_tx(
        &self,
        agent_id: &AgentId,
        entry_name: &str,
    ) -> Result<(), rdbms::RdbmsError> {
        // FailRdbmsTx{times}On{entry} in the agent key
        let re = Regex::new(r"FailRdbmsTx(\d+)On([A-Za-z]+)").unwrap();

        let agent_key = self
            .additional_test_deps
            .agent_key(agent_id)
            .unwrap_or_default();
        if let Some(captures) = re.captures(&agent_key) {
            let times = &captures[1].parse::<usize>().unwrap_or_default();
            let entry = &captures[2];
            if entry == entry_name {
                let failed_before = self
                    .additional_test_deps
                    .get_rdbms_tx_failures_count(*agent_id, entry_name.to_string())
                    .await;

                if failed_before >= *times {
                    Ok(())
                } else {
                    self.additional_test_deps
                        .add_rdbms_tx_failure(*agent_id, entry_name.to_string())
                        .await;
                    Err(rdbms::RdbmsError::Other(format!(
                        "worker {} failed on {} {} times",
                        agent_key,
                        entry_name,
                        failed_before + 1
                    )))
                }
            } else {
                Ok(())
            }
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl<T: RdbmsType> Rdbms<T> for TestRdms<T> {
    async fn create(
        &self,
        address: &str,
        agent_id: &AgentId,
    ) -> Result<RdbmsPoolKey, rdbms::RdbmsError> {
        self.rdbms.create(address, agent_id).await
    }

    async fn exists(&self, key: &RdbmsPoolKey, agent_id: &AgentId) -> bool {
        self.rdbms.exists(key, agent_id).await
    }

    async fn remove(&self, key: &RdbmsPoolKey, agent_id: &AgentId) -> bool {
        self.rdbms.remove(key, agent_id).await
    }

    async fn execute(
        &self,
        key: &RdbmsPoolKey,
        agent_id: &AgentId,
        statement: &str,
        params: Vec<T::DbValue>,
    ) -> Result<u64, rdbms::RdbmsError>
    where
        <T as RdbmsType>::DbValue: 'async_trait,
    {
        self.rdbms.execute(key, agent_id, statement, params).await
    }

    async fn query_stream(
        &self,
        key: &RdbmsPoolKey,
        agent_id: &AgentId,
        statement: &str,
        params: Vec<T::DbValue>,
    ) -> Result<Arc<dyn DbResultStream<T> + Send + Sync>, rdbms::RdbmsError>
    where
        <T as RdbmsType>::DbValue: 'async_trait,
    {
        self.rdbms
            .query_stream(key, agent_id, statement, params)
            .await
    }

    async fn query(
        &self,
        key: &RdbmsPoolKey,
        agent_id: &AgentId,
        statement: &str,
        params: Vec<T::DbValue>,
    ) -> Result<DbResult<T>, rdbms::RdbmsError>
    where
        <T as RdbmsType>::DbValue: 'async_trait,
    {
        self.rdbms.query(key, agent_id, statement, params).await
    }

    async fn begin_transaction(
        &self,
        key: &RdbmsPoolKey,
        agent_id: &AgentId,
    ) -> Result<Arc<dyn DbTransaction<T> + Send + Sync>, rdbms::RdbmsError> {
        self.check_rdbms_tx(agent_id, "BeginTransaction").await?;
        self.rdbms.begin_transaction(key, agent_id).await
    }

    async fn get_transaction_status(
        &self,
        key: &RdbmsPoolKey,
        agent_id: &AgentId,
        transaction_id: &TransactionId,
    ) -> Result<RdbmsTransactionStatus, rdbms::RdbmsError> {
        self.check_rdbms_tx(agent_id, "GetTransactionStatusError")
            .await?;
        if self
            .check_rdbms_tx(agent_id, "GetTransactionStatusInProgress")
            .await
            .is_err()
        {
            return Ok(RdbmsTransactionStatus::InProgress);
        }
        let r = self
            .check_rdbms_tx(agent_id, "GetTransactionStatusNotFound")
            .await;
        if r.is_err() {
            Ok(RdbmsTransactionStatus::NotFound)
        } else {
            self.rdbms
                .get_transaction_status(key, agent_id, transaction_id)
                .await
        }
    }

    async fn cleanup_transaction(
        &self,
        key: &RdbmsPoolKey,
        agent_id: &AgentId,
        transaction_id: &TransactionId,
    ) -> Result<(), rdbms::RdbmsError> {
        self.check_rdbms_tx(agent_id, "CleanupTransaction").await?;
        self.rdbms
            .cleanup_transaction(key, agent_id, transaction_id)
            .await
    }

    async fn status(&self) -> RdbmsStatus {
        self.rdbms.status().await
    }
}

#[derive(Clone, Copy, PartialEq)]
enum RpcMemoryBoundary {
    CreationCompleted,
    InvocationCompleted,
    CompletionDelivered,
}

struct RpcMemoryFailure {
    boundary: RpcMemoryBoundary,
    start_index: Option<OplogIndex>,
    armed: bool,
    triggered: bool,
}

impl RpcMemoryFailure {
    fn new(boundary: RpcMemoryBoundary) -> Self {
        Self {
            boundary,
            start_index: None,
            armed: false,
            triggered: false,
        }
    }
}

/// The injected payload of each snapshot, by agent and snapshot index, and how its download
/// fails.
type SnapshotDownloadFailures =
    HashMap<(AgentId, OplogIndex), (PayloadId, SnapshotDownloadFailure)>;

/// How the download of an injected snapshot payload fails.
#[derive(Clone, Copy)]
enum SnapshotDownloadFailure {
    /// The store fails once.
    Once,
    /// The payload is missing from the store.
    Missing,
    /// The guest receives an empty snapshot.
    Empty,
}

struct OplogReadGate {
    entered_tx: tokio::sync::oneshot::Sender<()>,
    release_rx: tokio::sync::oneshot::Receiver<()>,
}

enum IdentityReadFault {
    Pause(OplogReadGate),
    Unavailable(String),
}

type IdentityReadFaults = HashMap<(OwnedAgentId, AgentMode), (usize, IdentityReadFault)>;

struct RuntimeCardAuditGate {
    pause: OplogReadGate,
    issuing_task: Option<tokio::task::Id>,
}

type OplogEndGates = HashMap<AgentId, (HostFunctionName, Option<OplogIndex>, bool, OplogReadGate)>;
type PreparedSessionAuthorityGates = HashMap<(StreamSessionKey, AttemptId, u64), OplogReadGate>;
/// The start index and the count of each `OplogService::read_exact` call, per agent.
type OplogServiceReads = HashMap<OwnedAgentId, Vec<(OplogIndex, u64)>>;
type EntitySettlementAccess =
    HashMap<(AgentId, Option<OplogIndex>), (bool, tokio::sync::oneshot::Sender<()>)>;
type InvocationFailureReturnGates = HashMap<
    AgentId,
    (
        tokio::sync::oneshot::Sender<String>,
        tokio::sync::oneshot::Receiver<()>,
    ),
>;

#[derive(Clone)]
pub struct AdditionalTestDeps {
    creation_records: Option<Arc<creation_records::CreationRecordSupplier>>,
    primary_context_probes: Arc<std::sync::Mutex<HashMap<AgentId, PrimaryContextProbe>>>,
    invocation_failure_return_gates: Arc<std::sync::Mutex<InvocationFailureReturnGates>>,
    instance_preparation_probes: Arc<
        std::sync::Mutex<HashMap<AgentId, (InstancePreparationProbe, InstancePreparationProbe)>>,
    >,
    rpc_memory_failures: Arc<std::sync::Mutex<HashMap<AgentId, RpcMemoryFailure>>>,
    native_test_effects: Arc<AtomicUsize>,
    native_test_helper_effects: Arc<AtomicUsize>,
    oplog_failures: Arc<scc::HashMap<AgentId, scc::HashMap<String, usize>>>,
    stdin_terminal_receipt_gates: Arc<std::sync::Mutex<HashMap<AgentId, OplogReadGate>>>,
    oplog_end_gates: Arc<std::sync::Mutex<OplogEndGates>>,
    oplog_start_failures: Arc<std::sync::Mutex<HashMap<AgentId, HostFunctionName>>>,
    oplog_call_counts: Arc<std::sync::Mutex<HashMap<(OwnedAgentId, &'static str), usize>>>,
    oplog_entries_read: Arc<std::sync::Mutex<HashMap<OwnedAgentId, u64>>>,
    oplog_commit_writes: Arc<std::sync::Mutex<HashMap<OwnedAgentId, Vec<Vec<OplogIndex>>>>>,
    oplog_service_reads: Arc<std::sync::Mutex<OplogServiceReads>>,
    oplog_retention_answers: Arc<
        std::sync::Mutex<
            HashMap<
                OwnedAgentId,
                VecDeque<golem_worker_executor::services::oplog::retention::OplogRetention>,
            >,
        >,
    >,
    oplog_download_failures: Arc<std::sync::Mutex<HashSet<AgentId>>>,
    oplog_download_outages: Arc<std::sync::Mutex<HashSet<AgentId>>>,
    oplog_download_outage_targets: Arc<std::sync::Mutex<HashMap<AgentId, PayloadId>>>,
    oplog_download_corruptions: Arc<std::sync::Mutex<HashMap<AgentId, PayloadId>>>,
    oplog_download_outage_hits: Arc<std::sync::Mutex<HashMap<AgentId, Vec<PayloadId>>>>,
    instance_load_counts: Arc<std::sync::Mutex<HashMap<AgentId, usize>>>,
    /// The key text of each keyed agent that a worker context was created for. The
    /// failure-injection hooks of the oplog and RDBMS wrappers read their triggers from it.
    agent_keys: Arc<std::sync::Mutex<HashMap<AgentId, String>>>,
    runtime_disposal_probes:
        Arc<std::sync::Mutex<HashMap<AgentId, tokio::sync::mpsc::UnboundedSender<usize>>>>,
    snapshot_download_failures: Arc<std::sync::Mutex<SnapshotDownloadFailures>>,
    empty_snapshot_payloads: Arc<std::sync::Mutex<HashSet<(AgentId, OplogIndex)>>>,
    omitted_snapshots: Arc<std::sync::Mutex<HashSet<(AgentId, OplogIndex)>>>,
    oplog_read_gates: Arc<std::sync::Mutex<HashMap<(AgentId, OplogIndex), OplogReadGate>>>,
    call_check_gates: IndexedExecutionGates,
    identity_read_faults: Arc<std::sync::Mutex<IdentityReadFaults>>,
    prepared_session_authority_gates: Arc<std::sync::Mutex<PreparedSessionAuthorityGates>>,
    oplog_service_read_gates: Arc<std::sync::Mutex<HashMap<(AgentId, OplogIndex), OplogReadGate>>>,
    oplog_payload_read_gates: Arc<std::sync::Mutex<HashMap<(OwnedAgentId, Uuid), OplogReadGate>>>,
    oplog_delete_gates: Arc<std::sync::Mutex<HashMap<(OwnedAgentId, AgentMode), OplogReadGate>>>,
    runtime_card_audit_gates:
        Arc<std::sync::Mutex<HashMap<(AgentId, OplogIndex), RuntimeCardAuditGate>>>,
    wallet_install_commit_gates: Arc<std::sync::Mutex<HashMap<AgentId, OplogReadGate>>>,
    replica_wait_gates: Arc<std::sync::Mutex<HashMap<AgentId, OplogReadGate>>>,
    prepared_instance_gates: Arc<std::sync::Mutex<HashMap<AgentId, OplogReadGate>>>,
    append_after_commit: Arc<std::sync::Mutex<HashMap<AgentId, OplogEntry>>>,
    rdbms_tx_failures: Arc<scc::HashMap<AgentId, scc::HashMap<String, usize>>>,
    /// One-shot gates pausing the first consume-body chunk `End` append of an
    /// agent inside the [`TestOplog`] wrapper — after the entry is durable in
    /// the underlying oplog but before the wrapper's `Oplog::add` returns. Used
    /// to deterministically race a guest-side body-reader drop against an
    /// already-persisted chunk delivery.
    consume_body_chunk_end_gates: Arc<scc::HashMap<AgentId, Arc<ConsumeBodyChunkEndGate>>>,
    agent_initialization_enqueue_gates:
        Arc<scc::HashMap<AgentId, Arc<AgentInitializationEnqueueGate>>>,
    consume_body_scope_start_gates: Arc<scc::HashMap<AgentId, Arc<ConsumeBodyScopeStartGate>>>,
    consume_body_scope_end_gates: Arc<scc::HashMap<AgentId, Arc<ConsumeBodyScopeEndGate>>>,
    rpc_commit_gates: Arc<scc::HashMap<AgentId, Arc<RpcCommitGate>>>,
    consume_body_reply_defer_gates: Arc<scc::HashMap<AgentId, Arc<ConsumeBodyReplyDeferGate>>>,
    entity_reconstruction_body_gates:
        Arc<std::sync::Mutex<HashMap<AgentId, Arc<EntityReconstructionBodyGate>>>>,
    entity_body_start_gates:
        Arc<std::sync::Mutex<HashMap<AgentId, Arc<EntityReconstructionBodyGate>>>>,
    entity_store_disposal_probes:
        Arc<std::sync::Mutex<HashMap<AgentId, tokio::sync::mpsc::UnboundedSender<OplogIndex>>>>,
    entity_scope_removal_probes: Arc<
        std::sync::Mutex<HashMap<AgentId, tokio::sync::mpsc::UnboundedSender<EntityScopeRemoval>>>,
    >,
    entity_settlement_access: Arc<std::sync::Mutex<EntitySettlementAccess>>,
    divergent_entity_reconstructions: Arc<std::sync::Mutex<HashSet<AgentId>>>,
    entity_reconstruction_claim_gates: IndexedExecutionGates,
    invocation_started_gates: IndexedExecutionGates,
    /// One-shot gates pausing an agent's next replayed accessor-call admission
    /// for a matching function at a given stage, and one-shot signals fired when
    /// a direct (Store-holding) durable call starts waiting for its replayed
    /// resolution.
    replay_admission_gates: Arc<std::sync::Mutex<HashMap<AgentId, Vec<Arc<ReplayAdmissionGate>>>>>,
    direct_replay_wait_signals:
        Arc<std::sync::Mutex<HashMap<AgentId, Arc<DirectReplayWaitSignal>>>>,
    http_contents_write_ready_signals:
        Arc<std::sync::Mutex<HashMap<AgentId, tokio::sync::oneshot::Sender<()>>>>,
    agent_invocation_success_gates:
        Arc<std::sync::Mutex<HashMap<AgentId, Arc<AgentInvocationSuccessGate>>>>,
    worker_deletion_hook: Arc<Mutex<Option<Arc<dyn WorkerDeletionHook>>>>,
    /// Captured once on first call to [`TestWorkerCtx::create`]. Used by the
    /// read-only test helpers (`worker_is_loaded`,
    /// `worker_eviction_class`, `worker_memory_requirement`) to observe
    /// live `Worker` state for the memory-pressure-driven eviction test
    /// (issue #3393 T5).
    active_agents: Arc<std::sync::OnceLock<Arc<ActiveAgents<TestWorkerCtx>>>>,
    /// Captured once on first call to [`TestWorkerCtx::create`], before the
    /// pool is moved into `DurableWorkerCtx::create`. Lets tests hold pool
    /// permits and exercise pool saturation for any worker on this executor.
    websocket_connection_pool: Arc<
        std::sync::OnceLock<
            golem_worker_executor::durable_host::websocket::WebSocketConnectionPool,
        >,
    >,
}

impl Default for AdditionalTestDeps {
    fn default() -> Self {
        Self::new()
    }
}

impl AdditionalTestDeps {
    pub fn new() -> Self {
        let oplog_failures = Arc::new(scc::HashMap::new());
        let rdbms_tx_failures = Arc::new(scc::HashMap::new());
        Self {
            creation_records: None,
            primary_context_probes: Arc::new(std::sync::Mutex::new(HashMap::new())),
            invocation_failure_return_gates: Arc::default(),
            instance_preparation_probes: Arc::default(),
            native_test_effects: Arc::new(AtomicUsize::new(0)),
            native_test_helper_effects: Arc::new(AtomicUsize::new(0)),
            oplog_failures,
            stdin_terminal_receipt_gates: Arc::default(),
            oplog_end_gates: Arc::default(),
            oplog_start_failures: Arc::default(),
            rpc_memory_failures: Arc::new(std::sync::Mutex::new(HashMap::new())),
            oplog_call_counts: Arc::new(std::sync::Mutex::new(HashMap::new())),
            oplog_entries_read: Arc::new(std::sync::Mutex::new(HashMap::new())),
            oplog_commit_writes: Arc::new(std::sync::Mutex::new(HashMap::new())),
            oplog_service_reads: Arc::default(),
            oplog_retention_answers: Arc::default(),
            oplog_download_failures: Arc::new(std::sync::Mutex::new(HashSet::new())),
            oplog_download_outages: Arc::new(std::sync::Mutex::new(HashSet::new())),
            oplog_download_outage_targets: Arc::new(std::sync::Mutex::new(HashMap::new())),
            oplog_download_corruptions: Arc::new(std::sync::Mutex::new(HashMap::new())),
            oplog_download_outage_hits: Arc::new(std::sync::Mutex::new(HashMap::new())),
            instance_load_counts: Arc::new(std::sync::Mutex::new(HashMap::new())),
            agent_keys: Arc::default(),
            runtime_disposal_probes: Arc::new(std::sync::Mutex::new(HashMap::new())),
            snapshot_download_failures: Arc::new(std::sync::Mutex::new(HashMap::new())),
            empty_snapshot_payloads: Arc::new(std::sync::Mutex::new(HashSet::new())),
            omitted_snapshots: Arc::new(std::sync::Mutex::new(HashSet::new())),
            oplog_read_gates: Arc::new(std::sync::Mutex::new(HashMap::new())),
            call_check_gates: Arc::default(),
            identity_read_faults: Arc::default(),
            prepared_session_authority_gates: Arc::default(),
            oplog_service_read_gates: Arc::default(),
            oplog_payload_read_gates: Arc::default(),
            oplog_delete_gates: Arc::default(),
            runtime_card_audit_gates: Arc::new(std::sync::Mutex::new(HashMap::new())),
            wallet_install_commit_gates: Arc::new(std::sync::Mutex::new(HashMap::new())),
            replica_wait_gates: Arc::default(),
            prepared_instance_gates: Arc::default(),
            append_after_commit: Arc::new(std::sync::Mutex::new(HashMap::new())),
            rdbms_tx_failures,
            consume_body_chunk_end_gates: Arc::new(scc::HashMap::new()),
            agent_initialization_enqueue_gates: Arc::new(scc::HashMap::new()),
            consume_body_scope_start_gates: Arc::new(scc::HashMap::new()),
            consume_body_scope_end_gates: Arc::new(scc::HashMap::new()),
            rpc_commit_gates: Arc::new(scc::HashMap::new()),
            consume_body_reply_defer_gates: Arc::new(scc::HashMap::new()),
            entity_reconstruction_body_gates: Arc::new(std::sync::Mutex::new(HashMap::new())),
            entity_body_start_gates: Arc::new(std::sync::Mutex::new(HashMap::new())),
            entity_store_disposal_probes: Arc::new(std::sync::Mutex::new(HashMap::new())),
            entity_scope_removal_probes: Arc::new(std::sync::Mutex::new(HashMap::new())),
            entity_settlement_access: Arc::default(),
            divergent_entity_reconstructions: Arc::new(std::sync::Mutex::new(HashSet::new())),
            entity_reconstruction_claim_gates: Arc::new(std::sync::Mutex::new(HashMap::new())),
            invocation_started_gates: Arc::new(std::sync::Mutex::new(HashMap::new())),
            replay_admission_gates: Arc::new(std::sync::Mutex::new(HashMap::new())),
            direct_replay_wait_signals: Arc::new(std::sync::Mutex::new(HashMap::new())),
            http_contents_write_ready_signals: Arc::default(),
            agent_invocation_success_gates: Arc::new(std::sync::Mutex::new(HashMap::new())),
            worker_deletion_hook: Arc::new(Mutex::new(None)),
            active_agents: Arc::new(std::sync::OnceLock::new()),
            websocket_connection_pool: Arc::new(std::sync::OnceLock::new()),
        }
    }

    fn set_worker_deletion_hook(&self, hook: Arc<dyn WorkerDeletionHook>) {
        *self.worker_deletion_hook.lock().unwrap() = Some(hook);
    }

    fn worker_deletion_hook(&self) -> Option<Arc<dyn WorkerDeletionHook>> {
        self.worker_deletion_hook.lock().unwrap().clone()
    }

    fn gate_next_completed_entity_reconstruction(
        &self,
        agent_id: AgentId,
    ) -> EntityReconstructionBodyGateHandle {
        self.gate_next_entity_body_completion(
            agent_id,
            InvocationExecutionMode::ReplayingCompleted,
            None,
        )
    }

    fn gate_next_live_entity_body_completion(
        &self,
        agent_id: AgentId,
        entity_name: String,
    ) -> EntityReconstructionBodyGateHandle {
        self.gate_next_entity_body_completion(
            agent_id,
            InvocationExecutionMode::Live,
            Some(entity_name),
        )
    }

    fn gate_next_incomplete_entity_reconstruction(
        &self,
        agent_id: AgentId,
        entity_name: String,
    ) -> EntityReconstructionBodyGateHandle {
        self.gate_next_entity_body_completion(
            agent_id,
            InvocationExecutionMode::ReplayingIncomplete,
            Some(entity_name),
        )
    }

    fn gate_next_entity_body_completion(
        &self,
        agent_id: AgentId,
        execution_mode: InvocationExecutionMode,
        entity_name: Option<String>,
    ) -> EntityReconstructionBodyGateHandle {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let gate = Arc::new(EntityReconstructionBodyGate {
            entered_tx: std::sync::Mutex::new(Some(entered_tx)),
            release: tokio::sync::Semaphore::new(0),
            execution_mode: Some(execution_mode),
            entity_name,
            start_index: AtomicU64::new(0),
        });
        self.entity_reconstruction_body_gates
            .lock()
            .unwrap()
            .insert(agent_id, gate.clone());
        EntityReconstructionBodyGateHandle { entered_rx, gate }
    }

    fn gate_next_agent_invocation_success(
        &self,
        agent_id: AgentId,
        function: Option<String>,
    ) -> AgentInvocationSuccessGateHandle {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let gate = Arc::new(AgentInvocationSuccessGate {
            function,
            entered_tx: std::sync::Mutex::new(Some(entered_tx)),
            release: tokio::sync::Semaphore::new(0),
            abort_as_restart: AtomicBool::new(false),
        });
        self.agent_invocation_success_gates
            .lock()
            .unwrap()
            .insert(agent_id, gate.clone());
        AgentInvocationSuccessGateHandle { entered_rx, gate }
    }

    fn take_agent_invocation_success_gate(
        &self,
        agent_id: &AgentId,
        function: &str,
    ) -> Option<Arc<AgentInvocationSuccessGate>> {
        let mut gates = self.agent_invocation_success_gates.lock().unwrap();
        if gates.get(agent_id).is_some_and(|gate| {
            gate.function
                .as_deref()
                .is_none_or(|selected| selected == function)
        }) {
            gates.remove(agent_id)
        } else {
            None
        }
    }

    fn gate_next_entity_body_start(&self, agent_id: AgentId) -> EntityReconstructionBodyGateHandle {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let gate = Arc::new(EntityReconstructionBodyGate {
            entered_tx: std::sync::Mutex::new(Some(entered_tx)),
            release: tokio::sync::Semaphore::new(0),
            execution_mode: None,
            entity_name: None,
            start_index: AtomicU64::new(0),
        });
        self.entity_body_start_gates
            .lock()
            .unwrap()
            .insert(agent_id, gate.clone());
        EntityReconstructionBodyGateHandle { entered_rx, gate }
    }

    fn diverge_next_completed_entity_reconstruction(&self, agent_id: AgentId) {
        self.divergent_entity_reconstructions
            .lock()
            .unwrap()
            .insert(agent_id);
    }

    fn entity_invocation_body_hook(
        &self,
        agent_id: AgentId,
        entity_name: Option<String>,
        start_index: Option<OplogIndex>,
    ) -> Option<Arc<dyn EntityInvocationBodyHook>> {
        let gated = self
            .entity_reconstruction_body_gates
            .lock()
            .unwrap()
            .contains_key(&agent_id);
        let start_gated = self
            .entity_body_start_gates
            .lock()
            .unwrap()
            .contains_key(&agent_id);
        let divergent = self
            .divergent_entity_reconstructions
            .lock()
            .unwrap()
            .contains(&agent_id);
        (gated || start_gated || divergent).then(|| {
            Arc::new(TestEntityInvocationBodyHook {
                agent_id,
                entity_name,
                start_index,
                gates: self.entity_reconstruction_body_gates.clone(),
                start_gates: self.entity_body_start_gates.clone(),
                divergences: self.divergent_entity_reconstructions.clone(),
            }) as Arc<dyn EntityInvocationBodyHook>
        })
    }

    fn gate_next_entity_reconstruction_claim(
        &self,
        agent_id: AgentId,
    ) -> IndexedExecutionGateHandle {
        IndexedExecutionGate::install(&self.entity_reconstruction_claim_gates, agent_id)
    }

    fn entity_reconstruction_claim_hook(
        &self,
        agent_id: AgentId,
    ) -> Option<Arc<dyn golem_worker_executor::workerctx::EntityReconstructionClaimHook>> {
        Some(Arc::new(TestEntityReconstructionClaimHook {
            agent_id,
            gates: self.entity_reconstruction_claim_gates.clone(),
        })
            as Arc<
                dyn golem_worker_executor::workerctx::EntityReconstructionClaimHook,
            >)
    }

    fn gate_next_replay_access_admission(
        &self,
        agent_id: AgentId,
        function_suffix: String,
        stage: ReplayAdmissionStage,
    ) -> ReplayAdmissionGateHandle {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let gate = Arc::new(ReplayAdmissionGate {
            function_suffix,
            stage,
            entered_tx: std::sync::Mutex::new(Some(entered_tx)),
            release: tokio::sync::Semaphore::new(0),
        });
        self.replay_admission_gates
            .lock()
            .unwrap()
            .entry(agent_id)
            .or_default()
            .push(gate.clone());
        ReplayAdmissionGateHandle { entered_rx, gate }
    }

    fn signal_next_direct_replay_wait(
        &self,
        agent_id: AgentId,
        name_suffix: String,
    ) -> DirectReplayWaitSignalHandle {
        let (fired_tx, fired_rx) = tokio::sync::oneshot::channel();
        let signal = Arc::new(DirectReplayWaitSignal {
            name_suffix,
            fired_tx: std::sync::Mutex::new(Some(fired_tx)),
        });
        self.direct_replay_wait_signals
            .lock()
            .unwrap()
            .insert(agent_id, signal);
        DirectReplayWaitSignalHandle { fired_rx }
    }

    fn replay_admission_hook(
        &self,
        agent_id: AgentId,
    ) -> Option<Arc<dyn golem_worker_executor::workerctx::ReplayAdmissionHook>> {
        Some(Arc::new(TestReplayAdmissionHook {
            agent_id,
            gates: self.replay_admission_gates.clone(),
            signals: self.direct_replay_wait_signals.clone(),
            http_contents_write_ready_signals: self.http_contents_write_ready_signals.clone(),
            card_audits: self.runtime_card_audit_gates.clone(),
        })
            as Arc<
                dyn golem_worker_executor::workerctx::ReplayAdmissionHook,
            >)
    }

    /// Arms a one-shot gate that pauses the given agent's next consume-body
    /// chunk `End` append after it is durable but before the wrapper's
    /// `Oplog::add` returns. Must be called before the invocation that
    /// performs the gated body read (the gate is consulted by the agent's
    /// [`TestOplog`] both when tracking chunk `Start` appends and on every
    /// `End` append). Re-arming replaces a previously fired gate, so a test
    /// can gate one read per executor run.
    pub async fn gate_first_consume_body_chunk_end(
        &self,
        agent_id: AgentId,
    ) -> ConsumeBodyChunkEndGateHandle {
        let (appended_tx, appended_rx) = tokio::sync::oneshot::channel();
        let gate = Arc::new(ConsumeBodyChunkEndGate {
            armed: AtomicBool::new(true),
            appended_tx: std::sync::Mutex::new(Some(appended_tx)),
            release: tokio::sync::Semaphore::new(0),
        });
        self.consume_body_chunk_end_gates
            .entry_async(agent_id)
            .await
            .and_modify(|existing| *existing = gate.clone())
            .or_insert_with(|| gate.clone());
        ConsumeBodyChunkEndGateHandle { appended_rx, gate }
    }

    async fn consume_body_chunk_end_gate(
        &self,
        agent_id: &AgentId,
    ) -> Option<Arc<ConsumeBodyChunkEndGate>> {
        self.consume_body_chunk_end_gates
            .read_async(agent_id, |_, gate| gate.clone())
            .await
    }

    pub async fn gate_next_agent_initialization_enqueue(
        &self,
        agent_id: AgentId,
    ) -> AgentInitializationEnqueueGateHandle {
        fn is_initialization_enqueue(entry: &OplogEntry) -> bool {
            matches!(
                entry,
                OplogEntry::PendingAgentInvocation { operation, .. }
                    if **operation == golem_common::model::InvocationRequestOperation::AgentInitialization
            )
        }
        self.gate_next_append(agent_id, is_initialization_enqueue)
            .await
    }

    /// Arms a one-shot gate immediately before the next `PendingUpdate` is appended for
    /// `agent_id`: the invocation loop's own enqueue of a manual update, taken under the worker
    /// lifecycle lock.
    pub async fn gate_next_pending_update_enqueue(
        &self,
        agent_id: AgentId,
    ) -> AgentInitializationEnqueueGateHandle {
        fn is_pending_update(entry: &OplogEntry) -> bool {
            matches!(entry, OplogEntry::PendingUpdate { .. })
        }
        self.gate_next_append(agent_id, is_pending_update).await
    }

    async fn gate_next_append(
        &self,
        agent_id: AgentId,
        matches: fn(&OplogEntry) -> bool,
    ) -> AgentInitializationEnqueueGateHandle {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let gate = Arc::new(AgentInitializationEnqueueGate {
            armed: AtomicBool::new(true),
            matches,
            after_append: AtomicBool::new(false),
            before_commit: AtomicBool::new(false),
            commit_prefix: AtomicBool::new(false),
            abort_append: AtomicBool::new(false),
            status_refusal: std::sync::Mutex::new(None),
            report_outage: std::sync::Mutex::new(None),
            wait_for_invocation_start: AtomicBool::new(false),
            start_index: std::sync::Mutex::new(None),
            entry: std::sync::Mutex::new(None),
            shutdown: tokio_util::sync::CancellationToken::new(),
            entered_tx: std::sync::Mutex::new(Some(entered_tx)),
            release: tokio::sync::Semaphore::new(0),
        });
        self.agent_initialization_enqueue_gates
            .entry_async(agent_id)
            .await
            .and_modify(|existing| *existing = gate.clone())
            .or_insert_with(|| gate.clone());
        AgentInitializationEnqueueGateHandle { entered_rx, gate }
    }

    async fn agent_initialization_enqueue_gate(
        &self,
        agent_id: &AgentId,
    ) -> Option<Arc<AgentInitializationEnqueueGate>> {
        self.agent_initialization_enqueue_gates
            .read_async(agent_id, |_, gate| gate.clone())
            .await
    }

    pub async fn gate_next_consume_body_scope_start(
        &self,
        agent_id: AgentId,
    ) -> ConsumeBodyScopeStartGateHandle {
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let gate = Arc::new(ConsumeBodyScopeStartGate {
            armed: AtomicBool::new(true),
            abort_append: AtomicBool::new(false),
            shutdown: tokio_util::sync::CancellationToken::new(),
            reached_tx: std::sync::Mutex::new(Some(reached_tx)),
            release: tokio::sync::Semaphore::new(0),
        });
        self.consume_body_scope_start_gates
            .entry_async(agent_id)
            .await
            .and_modify(|existing| *existing = gate.clone())
            .or_insert_with(|| gate.clone());
        ConsumeBodyScopeStartGateHandle { reached_rx, gate }
    }

    async fn consume_body_scope_start_gate(
        &self,
        agent_id: &AgentId,
    ) -> Option<Arc<ConsumeBodyScopeStartGate>> {
        self.consume_body_scope_start_gates
            .read_async(agent_id, |_, gate| gate.clone())
            .await
    }

    pub async fn gate_next_consume_body_scope_end(
        &self,
        agent_id: AgentId,
    ) -> ConsumeBodyScopeEndGateHandle {
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let gate = Arc::new(ConsumeBodyScopeEndGate {
            armed: AtomicBool::new(true),
            abort_append: AtomicBool::new(false),
            shutdown: tokio_util::sync::CancellationToken::new(),
            reached_tx: std::sync::Mutex::new(Some(reached_tx)),
            release: tokio::sync::Semaphore::new(0),
        });
        self.consume_body_scope_end_gates
            .entry_async(agent_id)
            .await
            .and_modify(|existing| *existing = gate.clone())
            .or_insert_with(|| gate.clone());
        ConsumeBodyScopeEndGateHandle { reached_rx, gate }
    }

    async fn consume_body_scope_end_gate(
        &self,
        agent_id: &AgentId,
    ) -> Option<Arc<ConsumeBodyScopeEndGate>> {
        self.consume_body_scope_end_gates
            .read_async(agent_id, |_, gate| gate.clone())
            .await
    }

    async fn gate_next_rpc_commit(
        &self,
        agent_id: AgentId,
        checkpoint: RpcCheckpoint,
    ) -> RpcCommitGateHandle {
        let (committed_tx, committed_rx) = tokio::sync::oneshot::channel();
        let gate = Arc::new(RpcCommitGate {
            armed: AtomicBool::new(true),
            abort_return: AtomicBool::new(false),
            shutdown: tokio_util::sync::CancellationToken::new(),
            checkpoint,
            committed_tx: std::sync::Mutex::new(Some(committed_tx)),
            release: tokio::sync::Semaphore::new(0),
        });
        self.rpc_commit_gates
            .entry_async(agent_id)
            .await
            .and_modify(|existing| *existing = gate.clone())
            .or_insert_with(|| gate.clone());
        RpcCommitGateHandle { committed_rx, gate }
    }

    /// An error means that the gate simulated process loss: it waited for the executor shutdown
    /// fence, and the append must not return its entry.
    async fn pause_after_rpc_commit(
        &self,
        agent_id: &AgentId,
        checkpoint: RpcCheckpoint,
    ) -> Result<(), golem_worker_executor::services::oplog::OplogError> {
        let Some(gate) = self
            .rpc_commit_gates
            .read_async(agent_id, |_, gate| gate.clone())
            .await
        else {
            return Ok(());
        };
        if gate.checkpoint != checkpoint || !gate.armed.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        if let Some(committed_tx) = gate.committed_tx.lock().unwrap().take() {
            let _ = committed_tx.send(());
        }
        let permit = gate
            .release
            .acquire()
            .await
            .expect("the RPC commit gate semaphore was closed");
        permit.forget();
        if gate.abort_return.load(Ordering::SeqCst) {
            gate.shutdown.cancelled().await;
            return Err(golem_worker_executor::services::oplog::OplogError::Payload(
                "RPC checkpoint append abandoned by its test gate".into(),
            ));
        }
        Ok(())
    }

    async fn has_rpc_commit_gate(&self, agent_id: &AgentId, checkpoint: RpcCheckpoint) -> bool {
        self.rpc_commit_gates
            .read_async(agent_id, |_, gate| {
                gate.checkpoint == checkpoint && gate.armed.load(Ordering::SeqCst)
            })
            .await
            .unwrap_or(false)
    }

    pub async fn defer_first_consume_body_reply(
        &self,
        agent_id: AgentId,
    ) -> ConsumeBodyReplyDeferHandle {
        let (deferred_tx, deferred_rx) = tokio::sync::oneshot::channel();
        let gate = Arc::new(ConsumeBodyReplyDeferGate {
            armed: AtomicBool::new(true),
            deferred_tx: std::sync::Mutex::new(Some(deferred_tx)),
        });
        self.consume_body_reply_defer_gates
            .entry_async(agent_id)
            .await
            .and_modify(|existing| *existing = gate.clone())
            .or_insert_with(|| gate.clone());
        ConsumeBodyReplyDeferHandle { deferred_rx }
    }

    fn p3_http_body_producer_hook(
        &self,
        agent_id: AgentId,
    ) -> Option<Arc<dyn P3HttpBodyProducerHook>> {
        self.consume_body_reply_defer_gates
            .contains_sync(&agent_id)
            .then(|| {
                Arc::new(TestP3HttpBodyProducerHook {
                    agent_id,
                    gates: self.consume_body_reply_defer_gates.clone(),
                }) as Arc<dyn P3HttpBodyProducerHook>
            })
    }

    fn record_oplog_call(&self, owned_agent_id: &OwnedAgentId, api: &'static str) {
        *self
            .oplog_call_counts
            .lock()
            .unwrap()
            .entry((owned_agent_id.clone(), api))
            .or_default() += 1;
    }

    fn record_oplog_entries_read(&self, owned_agent_id: &OwnedAgentId, entries: u64) {
        *self
            .oplog_entries_read
            .lock()
            .unwrap()
            .entry(owned_agent_id.clone())
            .or_default() += entries;
    }

    fn record_oplog_commit_write(&self, owned_agent_id: &OwnedAgentId, indices: Vec<OplogIndex>) {
        self.oplog_commit_writes
            .lock()
            .unwrap()
            .entry(owned_agent_id.clone())
            .or_default()
            .push(indices);
    }

    fn oplog_commit_writes(&self, owned_agent_id: &OwnedAgentId) -> Vec<Vec<OplogIndex>> {
        self.oplog_commit_writes
            .lock()
            .unwrap()
            .get(owned_agent_id)
            .cloned()
            .unwrap_or_default()
    }

    fn record_oplog_service_read(
        &self,
        owned_agent_id: &OwnedAgentId,
        index: OplogIndex,
        count: u64,
    ) {
        self.oplog_service_reads
            .lock()
            .unwrap()
            .entry(owned_agent_id.clone())
            .or_default()
            .push((index, count));
    }

    pub(crate) fn take_oplog_retention_answer(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Option<golem_worker_executor::services::oplog::retention::OplogRetention> {
        self.oplog_retention_answers
            .lock()
            .unwrap()
            .get_mut(owned_agent_id)
            .and_then(VecDeque::pop_front)
    }

    fn oplog_service_reads(&self, owned_agent_id: &OwnedAgentId) -> Vec<(OplogIndex, u64)> {
        self.oplog_service_reads
            .lock()
            .unwrap()
            .get(owned_agent_id)
            .cloned()
            .unwrap_or_default()
    }

    fn oplog_entries_read(&self, owned_agent_id: &OwnedAgentId) -> u64 {
        self.oplog_entries_read
            .lock()
            .unwrap()
            .get(owned_agent_id)
            .copied()
            .unwrap_or_default()
    }

    fn oplog_call_count(&self, owned_agent_id: &OwnedAgentId, api: &'static str) -> usize {
        self.oplog_call_counts
            .lock()
            .unwrap()
            .get(&(owned_agent_id.clone(), api))
            .copied()
            .unwrap_or_default()
    }

    fn fail_next_oplog_download(&self, agent_id: AgentId) {
        self.oplog_download_failures
            .lock()
            .unwrap()
            .insert(agent_id);
    }

    /// Refuses `entry` when it is the `Start` that the test failed for `agent_id`.
    fn take_oplog_start_failure(
        &self,
        agent_id: &AgentId,
        entry: &OplogEntry,
    ) -> Result<(), String> {
        if let OplogEntry::Start { function_name, .. } = entry {
            let mut failures = self.oplog_start_failures.lock().unwrap();
            if failures.get(agent_id) == Some(function_name) {
                failures.remove(agent_id);
                return Err(format!("injected Start append failure for {function_name}"));
            }
        }
        Ok(())
    }

    fn take_oplog_download_failure(&self, agent_id: &AgentId) -> bool {
        self.oplog_download_failures
            .lock()
            .unwrap()
            .remove(agent_id)
    }

    fn set_oplog_download_outage(&self, agent_id: AgentId, active: bool) {
        let mut outages = self.oplog_download_outages.lock().unwrap();
        if active {
            outages.insert(agent_id);
        } else {
            outages.remove(&agent_id);
            self.oplog_download_outage_targets
                .lock()
                .unwrap()
                .remove(&agent_id);
        }
    }

    fn set_oplog_download_outage_for_payload(&self, agent_id: AgentId, payload_id: PayloadId) {
        self.oplog_download_outage_targets
            .lock()
            .unwrap()
            .insert(agent_id, payload_id);
    }

    fn has_oplog_download_outage(&self, agent_id: &AgentId, payload_id: &PayloadId) -> bool {
        self.oplog_download_outages
            .lock()
            .unwrap()
            .contains(agent_id)
            || self
                .oplog_download_outage_targets
                .lock()
                .unwrap()
                .get(agent_id)
                .is_some_and(|target| target == payload_id)
    }

    fn set_oplog_download_corruption(&self, agent_id: AgentId, payload_id: PayloadId) {
        self.oplog_download_corruptions
            .lock()
            .unwrap()
            .insert(agent_id, payload_id);
    }

    fn has_oplog_download_corruption(&self, agent_id: &AgentId, payload_id: &PayloadId) -> bool {
        self.oplog_download_corruptions
            .lock()
            .unwrap()
            .get(agent_id)
            .is_some_and(|target| target == payload_id)
    }

    fn record_oplog_download_outage_hit(&self, agent_id: &AgentId, payload_id: PayloadId) {
        self.oplog_download_outage_hits
            .lock()
            .unwrap()
            .entry(*agent_id)
            .or_default()
            .push(payload_id);
    }

    fn oplog_download_outage_hits(&self, agent_id: &AgentId) -> Vec<PayloadId> {
        self.oplog_download_outage_hits
            .lock()
            .unwrap()
            .get(agent_id)
            .cloned()
            .unwrap_or_default()
    }

    fn record_instance_load(&self, agent_id: &AgentId) -> usize {
        let mut counts = self.instance_load_counts.lock().unwrap();
        let count = counts.entry(*agent_id).or_default();
        *count += 1;
        *count
    }

    fn record_agent_key(&self, agent_id: &AgentId, key: String) {
        self.agent_keys.lock().unwrap().insert(*agent_id, key);
    }

    fn agent_key(&self, agent_id: &AgentId) -> Option<String> {
        self.agent_keys.lock().unwrap().get(agent_id).cloned()
    }

    fn instance_load_count(&self, agent_id: &AgentId) -> usize {
        self.instance_load_counts
            .lock()
            .unwrap()
            .get(agent_id)
            .copied()
            .unwrap_or_default()
    }

    /// Stores the executor's `ActiveAgents` registry on first call. Subsequent
    /// calls are no-ops because they all carry the same `Arc`.
    pub(crate) fn set_active_agents(&self, agents: Arc<ActiveAgents<TestWorkerCtx>>) {
        let _ = self.active_agents.set(agents);
    }

    /// Stores the executor's websocket connection pool on first call (before it
    /// is moved into the worker context).
    pub(crate) fn set_websocket_connection_pool(
        &self,
        pool: golem_worker_executor::durable_host::websocket::WebSocketConnectionPool,
    ) {
        let _ = self.websocket_connection_pool.set(pool.clone());
    }

    /// Returns the executor's websocket connection pool if a worker context has
    /// been created on this executor (captured pool), `None` otherwise.
    pub(crate) fn websocket_connection_pool(
        &self,
    ) -> Option<golem_worker_executor::durable_host::websocket::WebSocketConnectionPool> {
        self.websocket_connection_pool.get().cloned()
    }

    /// Look up a `Worker` shell currently registered in `ActiveAgents`.
    /// Returns `None` if the executor has not loaded any worker yet (handle
    /// not captured), or if no `Worker` for `owned_agent_id` is currently
    /// resident.
    pub(crate) async fn try_get_worker(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Option<Arc<Worker<TestWorkerCtx>>> {
        self.active_agents.get()?.try_get(owned_agent_id).await
    }

    pub async fn get_oplog_failures_count(&self, agent_id: AgentId, entry: String) -> usize {
        let inner = self.oplog_failures.get_async(&agent_id).await;
        if let Some(inner) = inner {
            inner
                .read_async(&entry, |_, v| *v)
                .await
                .unwrap_or_default()
        } else {
            0
        }
    }

    pub async fn add_oplog_failure(&self, agent_id: AgentId, entry: String) {
        let inner = self.oplog_failures.entry_async(agent_id).await.or_default();

        *inner.entry_async(entry).await.or_default().get_mut() += 1;
    }

    pub async fn get_rdbms_tx_failures_count(&self, agent_id: AgentId, entry: String) -> usize {
        let inner = self.rdbms_tx_failures.get_async(&agent_id).await;

        if let Some(inner) = inner {
            inner
                .read_async(&entry, |_, v| *v)
                .await
                .unwrap_or_default()
        } else {
            0
        }
    }

    pub async fn add_rdbms_tx_failure(&self, agent_id: AgentId, entry: String) {
        let inner = self
            .rdbms_tx_failures
            .entry_async(agent_id)
            .await
            .or_default();

        *inner.entry_async(entry).await.or_default().get_mut() += 1;
    }
}

/// A one-shot pause point at an agent's first consume-body chunk `End` append,
/// shared between [`AdditionalTestDeps`] (which arms it) and the agent's
/// [`TestOplog`] (which trips it). The gated append fires `appended_tx`
/// only after the underlying oplog append returned — the `End` is durable — and
/// then blocks until a `release` permit arrives, so a test can act (e.g. make
/// the guest drop the body reader) in between with both sides settled.
struct ConsumeBodyChunkEndGate {
    armed: AtomicBool,
    appended_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: tokio::sync::Semaphore,
}

struct AgentInitializationEnqueueGate {
    armed: AtomicBool,
    /// The entry the gate fires on; the initialization enqueue unless a test arms it otherwise.
    matches: fn(&OplogEntry) -> bool,
    after_append: AtomicBool,
    before_commit: AtomicBool,
    commit_prefix: AtomicBool,
    abort_append: AtomicBool,
    status_refusal:
        std::sync::Mutex<Option<golem_worker_executor::services::oplog::OplogReadError>>,
    report_outage: std::sync::Mutex<Option<Arc<UnreadableCommitReportState>>>,
    wait_for_invocation_start: AtomicBool,
    start_index: std::sync::Mutex<Option<OplogIndex>>,
    entry: std::sync::Mutex<Option<OplogEntry>>,
    shutdown: tokio_util::sync::CancellationToken,
    entered_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: tokio::sync::Semaphore,
}

pub struct AgentInitializationEnqueueGateHandle {
    entered_rx: tokio::sync::oneshot::Receiver<()>,
    gate: Arc<AgentInitializationEnqueueGate>,
}

struct UnreadableCommitReportState {
    error: golem_worker_executor::services::oplog::OplogReadError,
    injections: AtomicUsize,
}

/// Keeps this owner's explicit commit reports unreadable until dropped. Storage still runs.
pub struct UnreadableCommitReports {
    gate: Arc<AgentInitializationEnqueueGate>,
    state: Arc<UnreadableCommitReportState>,
}

impl UnreadableCommitReports {
    pub fn injections(&self) -> usize {
        self.state.injections.load(Ordering::SeqCst)
    }
}

impl Drop for UnreadableCommitReports {
    fn drop(&mut self) {
        let mut outage = self.gate.report_outage.lock().unwrap();
        if outage
            .as_ref()
            .is_some_and(|state| Arc::ptr_eq(state, &self.state))
        {
            *outage = None;
        }
    }
}

impl AgentInitializationEnqueueGateHandle {
    pub async fn entered(&mut self) {
        (&mut self.entered_rx)
            .await
            .expect("the agent initialization enqueue gate was dropped without firing");
    }

    pub fn entry(&self) -> OplogEntry {
        self.gate
            .entry
            .lock()
            .unwrap()
            .clone()
            .expect("the append gate has not intercepted an entry")
    }

    /// Releases the paused append or commit. Drop also releases it as failure cleanup.
    pub fn release(self) {
        drop(self);
    }

    /// Stores the selected batch, then fails its report as an unreadable status reconstruction.
    /// This does not simulate a failed storage write; later commits proceed normally.
    pub fn release_with_unreadable_commit(
        self,
        error: golem_worker_executor::services::oplog::OplogReadError,
    ) {
        assert!(self.gate.before_commit.load(Ordering::SeqCst));
        *self.gate.status_refusal.lock().unwrap() = Some(error);
        drop(self);
    }

    /// Stores the selected batch, then keeps explicit commit reports unreadable. The guard
    /// also covers empty commits, so a consumer-journal transaction cannot repair the outage.
    pub fn release_with_unreadable_commits(
        self,
        error: golem_worker_executor::services::oplog::OplogReadError,
    ) -> UnreadableCommitReports {
        assert!(self.gate.before_commit.load(Ordering::SeqCst));
        let state = Arc::new(UnreadableCommitReportState {
            error,
            injections: AtomicUsize::new(0),
        });
        *self.gate.report_outage.lock().unwrap() = Some(state.clone());
        let outage = UnreadableCommitReports {
            gate: self.gate.clone(),
            state,
        };
        drop(self);
        outage
    }

    /// Refuses the intercepted receipt only after executor shutdown fences its oplog generation.
    pub fn abort(&self) {
        self.gate.abort_append.store(true, Ordering::SeqCst);
        self.gate.release.add_permits(1);
    }

    pub fn start_index(&self) -> OplogIndex {
        self.gate
            .start_index
            .lock()
            .unwrap()
            .expect("call End gate has not fired")
    }
}

impl Drop for AgentInitializationEnqueueGateHandle {
    fn drop(&mut self) {
        self.gate.release.add_permits(1);
    }
}

/// Test-facing side of a [`ConsumeBodyChunkEndGate`]: await [`Self::appended`]
/// to learn that the gated chunk `End` is durable and the producer is paused,
/// then [`Self::release`] to let the paused append return.
pub struct ConsumeBodyChunkEndGateHandle {
    appended_rx: tokio::sync::oneshot::Receiver<()>,
    gate: Arc<ConsumeBodyChunkEndGate>,
}

impl ConsumeBodyChunkEndGateHandle {
    /// Resolves once the gated consume-body chunk `End` has been appended to
    /// the underlying oplog and the producer is paused inside `Oplog::add`.
    pub async fn appended(&mut self) {
        (&mut self.appended_rx)
            .await
            .expect("the consume-body chunk End gate was dropped without firing");
    }

    /// Releases the paused `Oplog::add`, letting the producer continue with
    /// the guest-facing delivery of the persisted chunk.
    pub fn release(&self) {
        self.gate.release.add_permits(1);
    }
}

impl Drop for ConsumeBodyChunkEndGateHandle {
    /// A handle dropped without [`Self::release`] (e.g. by a failing test) must
    /// not leave the gated producer blocked in `Oplog::add` forever, so dropping
    /// releases the gate. The extra permit is harmless after an explicit
    /// release because the gate fires at most once.
    fn drop(&mut self) {
        self.gate.release.add_permits(1);
    }
}

struct EntityReconstructionBodyGate {
    entered_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: tokio::sync::Semaphore,
    execution_mode: Option<InvocationExecutionMode>,
    entity_name: Option<String>,
    /// The durable `Start` of the only body this gate holds; zero admits any matching body.
    start_index: AtomicU64,
}

struct AgentInvocationSuccessGate {
    function: Option<String>,
    entered_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: tokio::sync::Semaphore,
    abort_as_restart: AtomicBool,
}

struct IndexedExecutionGate {
    entered_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<OplogIndex>>>,
    release: tokio::sync::Semaphore,
    expected_index: AtomicU64,
}

/// One-shot execution gates, keyed by the agent whose next indexed boundary they hold.
type IndexedExecutionGates = Arc<std::sync::Mutex<HashMap<AgentId, Arc<IndexedExecutionGate>>>>;

impl IndexedExecutionGate {
    fn install(gates: &IndexedExecutionGates, agent_id: AgentId) -> IndexedExecutionGateHandle {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let gate = Arc::new(Self {
            entered_tx: std::sync::Mutex::new(Some(entered_tx)),
            release: tokio::sync::Semaphore::new(0),
            expected_index: AtomicU64::new(0),
        });
        gates.lock().unwrap().insert(agent_id, gate.clone());
        IndexedExecutionGateHandle { entered_rx, gate }
    }

    /// Takes the agent's gate, if one is installed, reports `start_index` to its handle and waits
    /// until the handle releases it.
    async fn enter_and_wait(
        gates: &IndexedExecutionGates,
        agent_id: &AgentId,
        start_index: OplogIndex,
    ) {
        let gate = {
            let mut gates = gates.lock().unwrap();
            let matches = gates.get(agent_id).is_some_and(|gate| {
                let expected = gate.expected_index.load(Ordering::Acquire);
                expected == 0 || expected == u64::from(start_index)
            });
            matches.then(|| gates.remove(agent_id)).flatten()
        };
        if let Some(gate) = gate {
            if let Some(entered_tx) = gate.entered_tx.lock().unwrap().take() {
                let _ = entered_tx.send(start_index);
            }
            gate.release
                .acquire()
                .await
                .expect("indexed execution gate was closed")
                .forget();
        }
    }
}

pub struct AgentInvocationSuccessGateHandle {
    entered_rx: tokio::sync::oneshot::Receiver<()>,
    gate: Arc<AgentInvocationSuccessGate>,
}

impl AgentInvocationSuccessGateHandle {
    pub async fn entered(&mut self) {
        (&mut self.entered_rx)
            .await
            .expect("the agent invocation success gate was dropped without firing");
    }

    pub fn release(&self) {
        self.gate.release.add_permits(1);
    }

    pub fn abort_as_restart(&self) {
        self.gate.abort_as_restart.store(true, Ordering::Release);
        self.gate.release.add_permits(1);
    }
}

impl Drop for AgentInvocationSuccessGateHandle {
    fn drop(&mut self) {
        self.gate.release.add_permits(1);
    }
}

pub struct IndexedExecutionGateHandle {
    entered_rx: tokio::sync::oneshot::Receiver<OplogIndex>,
    gate: Arc<IndexedExecutionGate>,
}

impl IndexedExecutionGateHandle {
    pub async fn entered(&mut self) -> OplogIndex {
        (&mut self.entered_rx)
            .await
            .expect("the indexed execution gate was dropped without firing")
    }

    pub fn release(&self) {
        self.gate.release.add_permits(1);
    }
}

impl Drop for IndexedExecutionGateHandle {
    fn drop(&mut self) {
        self.gate.release.add_permits(1);
    }
}

pub struct EntityReconstructionBodyGateHandle {
    entered_rx: tokio::sync::oneshot::Receiver<()>,
    gate: Arc<EntityReconstructionBodyGate>,
}

impl EntityReconstructionBodyGateHandle {
    pub async fn entered(&mut self) {
        (&mut self.entered_rx)
            .await
            .expect("the entity reconstruction body gate was dropped without firing");
    }

    pub fn release(&self) {
        self.gate.release.add_permits(1);
    }

    /// Restricts this gate to the body whose durable `Start` is `start_index`. Other bodies of
    /// the same entity then complete without entering it.
    pub fn restrict_to_start(&self, start_index: OplogIndex) {
        self.gate
            .start_index
            .store(u64::from(start_index), Ordering::Release);
    }
}

impl Drop for EntityReconstructionBodyGateHandle {
    fn drop(&mut self) {
        self.gate.release.add_permits(1);
    }
}

struct TestEntityInvocationBodyHook {
    agent_id: AgentId,
    entity_name: Option<String>,
    start_index: Option<OplogIndex>,
    gates: Arc<std::sync::Mutex<HashMap<AgentId, Arc<EntityReconstructionBodyGate>>>>,
    start_gates: Arc<std::sync::Mutex<HashMap<AgentId, Arc<EntityReconstructionBodyGate>>>>,
    divergences: Arc<std::sync::Mutex<HashSet<AgentId>>>,
}

struct ReplayAdmissionGate {
    function_suffix: String,
    stage: ReplayAdmissionStage,
    entered_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: tokio::sync::Semaphore,
}

pub struct ReplayAdmissionGateHandle {
    entered_rx: tokio::sync::oneshot::Receiver<()>,
    gate: Arc<ReplayAdmissionGate>,
}

impl ReplayAdmissionGateHandle {
    pub async fn entered(&mut self) {
        (&mut self.entered_rx)
            .await
            .expect("the replay admission gate was dropped without firing");
    }

    pub fn release(&self) {
        self.gate.release.add_permits(1);
    }
}

impl Drop for ReplayAdmissionGateHandle {
    fn drop(&mut self) {
        self.gate.release.add_permits(1);
    }
}

struct DirectReplayWaitSignal {
    name_suffix: String,
    fired_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<(String, OplogIndex)>>>,
}

pub struct DirectReplayWaitSignalHandle {
    fired_rx: tokio::sync::oneshot::Receiver<(String, OplogIndex)>,
}

impl DirectReplayWaitSignalHandle {
    /// Waits until a matching direct replay wait of the armed agent is reached, returning the
    /// function or expected marker name and, for a durable call, its `Start` index
    /// (`OplogIndex::NONE` for a positional marker read).
    pub async fn fired(&mut self) -> (String, OplogIndex) {
        (&mut self.fired_rx)
            .await
            .expect("the direct replay wait signal was dropped without firing")
    }
}

struct TestReplayAdmissionHook {
    agent_id: AgentId,
    gates: Arc<std::sync::Mutex<HashMap<AgentId, Vec<Arc<ReplayAdmissionGate>>>>>,
    signals: Arc<std::sync::Mutex<HashMap<AgentId, Arc<DirectReplayWaitSignal>>>>,
    http_contents_write_ready_signals:
        Arc<std::sync::Mutex<HashMap<AgentId, tokio::sync::oneshot::Sender<()>>>>,
    card_audits: Arc<std::sync::Mutex<HashMap<(AgentId, OplogIndex), RuntimeCardAuditGate>>>,
}

#[async_trait]
impl golem_worker_executor::workerctx::ReplayAdmissionHook for TestReplayAdmissionHook {
    async fn before_replay_access_start(
        &self,
        function: &'static str,
        stage: ReplayAdmissionStage,
    ) {
        let gate = {
            let mut gates = self.gates.lock().unwrap();
            gates.get_mut(&self.agent_id).and_then(|gates| {
                gates.retain(|gate| {
                    gate.entered_tx
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|sender| !sender.is_closed())
                });
                let pos = gates.iter().position(|gate| {
                    gate.stage == stage && function.ends_with(gate.function_suffix.as_str())
                })?;
                Some(gates.remove(pos))
            })
        };
        if let Some(gate) = gate {
            if let Some(entered_tx) = gate.entered_tx.lock().unwrap().take() {
                let _ = entered_tx.send(());
            }
            gate.release
                .acquire()
                .await
                .expect("replay admission gate was closed")
                .forget();
        }
    }

    fn before_replay_wait(&self, function: &'static str, start_index: OplogIndex) {
        if let Some(gate) = self
            .card_audits
            .lock()
            .unwrap()
            .get_mut(&(self.agent_id, start_index))
            && function == "golem::permissions::derive::persist-derived-card"
        {
            assert!(gate.issuing_task.is_none(), "audit Start was claimed twice");
            gate.issuing_task = Some(tokio::task::id());
        }
        self.fire_direct_replay_wait(function, start_index);
    }

    async fn before_runtime_card_audit_lookup(&self, start_index: OplogIndex) {
        let gate = {
            let mut gates = self.card_audits.lock().unwrap();
            let key = (self.agent_id, start_index);
            let matches = gates.get(&key).is_some_and(|gate| {
                gate.issuing_task.is_some() && gate.issuing_task == tokio::task::try_id()
            });
            matches.then(|| gates.remove(&key)).flatten()
        };
        if let Some(gate) = gate {
            let _ = gate.pause.entered_tx.send(());
            let _ = gate.pause.release_rx.await;
        }
    }

    fn before_positional_replay_read(&self, expected: &str) {
        self.fire_direct_replay_wait(expected, OplogIndex::NONE);
    }

    fn http_request_write_ready(&self, function: &'static str) {
        if function == "http::types::request::contents-write"
            && let Some(send) = self
                .http_contents_write_ready_signals
                .lock()
                .unwrap()
                .remove(&self.agent_id)
        {
            let _ = send.send(());
        }
    }
}

impl TestReplayAdmissionHook {
    fn fire_direct_replay_wait(&self, name: &str, start_index: OplogIndex) {
        let signal = {
            let mut signals = self.signals.lock().unwrap();
            let matches = signals
                .get(&self.agent_id)
                .is_some_and(|signal| name.ends_with(signal.name_suffix.as_str()));
            matches.then(|| signals.remove(&self.agent_id)).flatten()
        };
        if let Some(signal) = signal
            && let Some(fired_tx) = signal.fired_tx.lock().unwrap().take()
        {
            let _ = fired_tx.send((name.to_string(), start_index));
        }
    }
}

#[cfg(test)]
mod entity_body_completion_gate_tests {
    use super::*;
    use test_r::test;

    #[test]
    #[test_r::timeout("30s")]
    async fn indexed_body_completion_gate_lets_same_named_sibling_complete() {
        let agent_id = AgentId::from_parts(1, 1);
        let deps = AdditionalTestDeps::default();
        let cancelled = OplogIndex::from_u64(7);
        let sibling = OplogIndex::from_u64(11);
        let mut gate =
            deps.gate_next_live_entity_body_completion(agent_id, "middleware-probe".to_string());
        gate.restrict_to_start(cancelled);
        let hook = |start_index| {
            deps.entity_invocation_body_hook(
                agent_id,
                Some("middleware-probe".to_string()),
                Some(start_index),
            )
            .expect("an installed gate supplies a body hook")
        };

        tokio::time::timeout(
            Duration::from_secs(5),
            hook(sibling).before_completion(InvocationExecutionMode::Live),
        )
        .await
        .expect("a same-named sibling must not enter the cancelled body's gate");

        let cancelled_hook = hook(cancelled);
        let completion = cancelled_hook.before_completion(InvocationExecutionMode::Live);
        tokio::pin!(completion);
        tokio::select! {
            biased;
            () = &mut completion => panic!("the gated body completed before release"),
            () = gate.entered() => {}
        }
        gate.release();
        completion.await;
    }
}

#[cfg(test)]
mod replay_admission_gate_tests {
    use super::*;
    use golem_worker_executor::workerctx::ReplayAdmissionHook;
    use test_r::test;

    #[test]
    #[test_r::timeout("30s")]
    async fn dropped_gate_does_not_steal_rearmed_matching_gate() {
        let agent_id = AgentId::from_parts(1, 2);
        let gates = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let signals = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let deps = AdditionalTestDeps {
            replay_admission_gates: gates.clone(),
            direct_replay_wait_signals: signals.clone(),
            ..Default::default()
        };

        let stale = deps.gate_next_replay_access_admission(
            agent_id,
            "monotonic-clock::now".to_string(),
            ReplayAdmissionStage::BeforeDeferredStart,
        );
        drop(stale);
        let mut current = deps.gate_next_replay_access_admission(
            agent_id,
            "monotonic-clock::now".to_string(),
            ReplayAdmissionStage::BeforeDeferredStart,
        );
        let hook = TestReplayAdmissionHook {
            agent_id,
            gates,
            signals,
            http_contents_write_ready_signals: Default::default(),
            card_audits: Default::default(),
        };

        tokio::join!(
            hook.before_replay_access_start(
                "golem:api/monotonic-clock::now",
                ReplayAdmissionStage::BeforeDeferredStart,
            ),
            async {
                current.entered().await;
                current.release();
            }
        );
    }
}

struct TestEntityReconstructionClaimHook {
    agent_id: AgentId,
    gates: IndexedExecutionGates,
}

#[async_trait]
impl golem_worker_executor::workerctx::EntityReconstructionClaimHook
    for TestEntityReconstructionClaimHook
{
    async fn after_claim(&self, start_index: OplogIndex) {
        IndexedExecutionGate::enter_and_wait(&self.gates, &self.agent_id, start_index).await;
    }
}

#[async_trait]
impl EntityInvocationBodyHook for TestEntityInvocationBodyHook {
    async fn before_invocation(&self, _execution_mode: InvocationExecutionMode) {
        let gate = self.start_gates.lock().unwrap().remove(&self.agent_id);
        if let Some(gate) = gate {
            if let Some(entered_tx) = gate.entered_tx.lock().unwrap().take() {
                let _ = entered_tx.send(());
            }
            gate.release
                .acquire()
                .await
                .expect("entity body start gate was closed")
                .forget();
        }
    }

    async fn before_completion(&self, execution_mode: InvocationExecutionMode) {
        let gate = {
            let mut gates = self.gates.lock().unwrap();
            let matches = gates.get(&self.agent_id).is_some_and(|gate| {
                let start_index = gate.start_index.load(Ordering::Acquire);
                gate.execution_mode == Some(execution_mode)
                    && gate
                        .entity_name
                        .as_ref()
                        .is_none_or(|expected| self.entity_name.as_ref() == Some(expected))
                    && (start_index == 0
                        || self.start_index == Some(OplogIndex::from_u64(start_index)))
            });
            matches.then(|| gates.remove(&self.agent_id)).flatten()
        };
        if let Some(gate) = gate {
            if let Some(entered_tx) = gate.entered_tx.lock().unwrap().take() {
                let _ = entered_tx.send(());
            }
            gate.release
                .acquire()
                .await
                .expect("entity reconstruction body gate was closed")
                .forget();
        }
    }

    fn mutate_completed_reconstruction_response(
        &self,
        response: &mut HostResponseEntityInvocation,
    ) {
        if !self.divergences.lock().unwrap().remove(&self.agent_id) {
            return;
        }
        response.terminal.body_execution = SerializableEntityBodyExecution::Skipped;
    }
}

struct ConsumeBodyScopeStartGate {
    armed: AtomicBool,
    abort_append: AtomicBool,
    shutdown: tokio_util::sync::CancellationToken,
    reached_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: tokio::sync::Semaphore,
}

pub struct ConsumeBodyScopeStartGateHandle {
    reached_rx: tokio::sync::oneshot::Receiver<()>,
    gate: Arc<ConsumeBodyScopeStartGate>,
}

impl ConsumeBodyScopeStartGateHandle {
    pub async fn reached(&mut self) {
        (&mut self.reached_rx)
            .await
            .expect("the consume-body scope Start gate was dropped without firing");
    }

    pub fn release(&self) {
        self.gate.release.add_permits(1);
    }

    /// Leaves the append future pending after the gate is released, so dropping the executor
    /// simulates process loss without ever writing the scope `Start` to the underlying oplog.
    pub fn abort_append(&self) {
        self.gate.abort_append.store(true, Ordering::SeqCst);
        self.gate.release.add_permits(1);
    }
}

impl Drop for ConsumeBodyScopeStartGateHandle {
    fn drop(&mut self) {
        self.gate.release.add_permits(1);
    }
}

struct ConsumeBodyScopeEndGate {
    armed: AtomicBool,
    abort_append: AtomicBool,
    shutdown: tokio_util::sync::CancellationToken,
    reached_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: tokio::sync::Semaphore,
}

pub struct ConsumeBodyScopeEndGateHandle {
    reached_rx: tokio::sync::oneshot::Receiver<()>,
    gate: Arc<ConsumeBodyScopeEndGate>,
}

impl ConsumeBodyScopeEndGateHandle {
    pub async fn reached(&mut self) {
        (&mut self.reached_rx)
            .await
            .expect("the consume-body scope End gate was dropped without firing");
    }

    pub fn release(&self) {
        self.gate.release.add_permits(1);
    }

    /// Leaves the append future pending after the gate is released, so dropping the executor
    /// simulates process loss without ever writing the scope `End` to the underlying oplog.
    pub fn abort_append(&self) {
        self.gate.abort_append.store(true, Ordering::SeqCst);
        self.gate.release.add_permits(1);
    }
}

impl Drop for ConsumeBodyScopeEndGateHandle {
    fn drop(&mut self) {
        self.gate.release.add_permits(1);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RpcCheckpoint {
    Start,
    StartSpan,
    AwaitedBinding,
    ResultJournal,
    End,
}

struct RpcCommitGate {
    armed: AtomicBool,
    abort_return: AtomicBool,
    /// Cancelled by the executor shutdown fence of the gated agent's oplog.
    shutdown: tokio_util::sync::CancellationToken,
    checkpoint: RpcCheckpoint,
    committed_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: tokio::sync::Semaphore,
}

pub struct RpcCommitGateHandle {
    committed_rx: tokio::sync::oneshot::Receiver<()>,
    gate: Arc<RpcCommitGate>,
}

impl RpcCommitGateHandle {
    pub async fn committed(&mut self) {
        (&mut self.committed_rx)
            .await
            .expect("the RPC commit gate was dropped without firing");
    }

    /// Simulates process loss after the committed checkpoint: the held append fails once the
    /// executor shutdown fenced the oplog, so nothing after the checkpoint reaches the oplog.
    pub fn abort_return(&self) {
        self.gate.abort_return.store(true, Ordering::SeqCst);
        self.gate.release.add_permits(1);
    }
}

impl Drop for RpcCommitGateHandle {
    fn drop(&mut self) {
        self.gate.release.add_permits(1);
    }
}

struct ConsumeBodyReplyDeferGate {
    armed: AtomicBool,
    deferred_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

pub struct ConsumeBodyReplyDeferHandle {
    deferred_rx: tokio::sync::oneshot::Receiver<()>,
}

impl ConsumeBodyReplyDeferHandle {
    /// Resolves after the body producer has taken a ready reply off its
    /// channel but left it pending for the next guest poll.
    pub async fn deferred(&mut self) {
        (&mut self.deferred_rx)
            .await
            .expect("the consume-body reply defer gate was dropped without firing");
    }
}

struct TestP3HttpBodyProducerHook {
    agent_id: AgentId,
    gates: Arc<scc::HashMap<AgentId, Arc<ConsumeBodyReplyDeferGate>>>,
}

impl P3HttpBodyProducerHook for TestP3HttpBodyProducerHook {
    fn should_defer_ready_reply(&self) -> bool {
        self.gates
            .read_sync(&self.agent_id, |_, gate| gate.armed.load(Ordering::SeqCst))
            .unwrap_or(false)
    }

    fn ready_reply_deferred(&self) {
        self.gates.read_sync(&self.agent_id, |_, gate| {
            if gate.armed.swap(false, Ordering::SeqCst)
                && let Some(deferred_tx) = gate.deferred_tx.lock().unwrap().take()
            {
                let _ = deferred_tx.send(());
            }
        });
    }
}

/// Whether a persisted consume-body chunk `End` response is a `Data` frame.
/// External payloads without an in-memory cache cannot be inspected
/// synchronously and are treated as non-matching; the gated tests use small
/// chunks that persist inline.
fn response_is_body_data_chunk(payload: &OplogPayload<HostResponse>) -> bool {
    fn is_data(response: &HostResponse) -> bool {
        matches!(
            response,
            HostResponse::P3HttpClientConsumeBodyChunk(HostResponseP3HttpClientConsumeBodyChunk {
                chunk: SerializableP3HttpBodyChunk::Data(_)
            })
        )
    }
    match payload {
        OplogPayload::Inline(response) => is_data(response),
        OplogPayload::SerializedInline {
            cached: Some(response),
            ..
        } => is_data(response),
        OplogPayload::SerializedInline {
            bytes,
            cached: None,
        } => golem_common::serialization::deserialize::<HostResponse>(bytes)
            .is_ok_and(|response| is_data(&response)),
        OplogPayload::External {
            cached: Some(response),
            ..
        } => is_data(response),
        OplogPayload::External { cached: None, .. } => false,
    }
}

/// What a [`FakeOwnership`] has been told to report, and what it has reported.
///
/// Private: tests drive it through [`OwnershipControls`], which keeps the
/// atomics and the channel ends out of the test body.
struct FakeOwnershipState {
    /// Fail every check the way an executor whose shard assignment has not
    /// arrived yet fails, with the `Unknown` that `sharding_not_ready_error`
    /// produces. That must never be read as "the agent moved".
    assignment_missing: AtomicBool,
    /// Report every check the way an executor whose shard has moved away reports
    /// it, without a revoke ever arriving. A revoke gives the agent up here and
    /// answers its callers directly, so it is the wrong instrument for a test
    /// aimed at the periodic ownership re-check.
    agent_moved: AtomicBool,
    remote_once: Mutex<Option<AgentId>>,
    /// Make the next check announce itself, wait, and only then report that the
    /// agent is not ours.
    hold_next_check: AtomicBool,
    assignment_missing_reports: AtomicUsize,
    agent_moved_reports: AtomicUsize,
    at_the_gate: SyncSender<()>,
    release: Mutex<Receiver<()>>,
}

/// A [`ShardService`] that reports what a test has told it to report, and
/// otherwise tells the truth.
///
/// Blocking inside `check_worker` is the point of the paused mode. The method is
/// synchronous, so a wrapper that waits there holds a parked caller's ownership
/// re-check open mid-flight, which is the only way a test can land an invocation
/// result inside the window that re-check has to cope with.
struct FakeOwnership {
    inner: Arc<dyn ShardService>,
    state: Arc<FakeOwnershipState>,
}

impl ShardService for FakeOwnership {
    fn check_worker(&self, agent_id: &AgentId) -> Result<(), WorkerExecutorError> {
        ObservedAwaits::ownership_checked();
        let remote_once = {
            let mut target = self.state.remote_once.lock().unwrap();
            if target.as_ref() == Some(agent_id) {
                target.take();
                true
            } else {
                false
            }
        };
        if remote_once {
            self.state
                .agent_moved_reports
                .fetch_add(1, Ordering::SeqCst);
            return Err(WorkerExecutorError::invalid_shard_id(
                ShardId::new(0),
                HashSet::new(),
            ));
        }
        if self.state.assignment_missing.load(Ordering::SeqCst) {
            self.state
                .assignment_missing_reports
                .fetch_add(1, Ordering::SeqCst);
            return Err(WorkerExecutorError::Unknown {
                details: "Sharding is not ready".to_string(),
            });
        }

        if self.state.agent_moved.load(Ordering::SeqCst) {
            self.state
                .agent_moved_reports
                .fetch_add(1, Ordering::SeqCst);
            return Err(WorkerExecutorError::invalid_shard_id(
                ShardId::new(0),
                HashSet::new(),
            ));
        }

        // Taken, not read, so concurrent checks from other calls fall straight
        // through to the truth while this one is held at the gate.
        if self.state.hold_next_check.swap(false, Ordering::SeqCst) {
            let _ = self.state.at_the_gate.send(());
            // `check_worker` is sync and is called from async code, so waiting
            // here occupies a runtime worker. `block_in_place` hands the worker
            // back rather than starving a small runtime: without it this
            // deadlocks whenever tokio has a single worker thread.
            tokio::task::block_in_place(|| {
                let _ = self
                    .state
                    .release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(60));
            });
            // Counted from the verdict rather than beside it, so the count says
            // what was actually reported. A fake that quietly started reporting
            // "still ours" would otherwise leave its tests passing vacuously.
            let verdict = Err(WorkerExecutorError::invalid_shard_id(
                ShardId::new(0),
                HashSet::new(),
            ));
            if verdict.is_err() {
                self.state
                    .agent_moved_reports
                    .fetch_add(1, Ordering::SeqCst);
            }
            return verdict;
        }

        self.inner.check_worker(agent_id)
    }

    fn is_ready(&self) -> bool {
        self.inner.is_ready()
    }

    /// Delegated rather than faked. A parked caller re-checks ownership through `check_worker`,
    /// which is where this fake does its work; faking admission as well would stand in for a path
    /// these tests never take.
    fn check_admission(&self, agent_id: &AgentId) -> Result<(), WorkerExecutorError> {
        self.inner.check_admission(agent_id)
    }

    fn assign_shards(
        &self,
        number_of_shards: usize,
        shard_epochs: &HashMap<ShardId, ShardEpoch>,
        revision: ShardLeaseRevision,
        executor_count: NonZeroUsize,
    ) -> Result<ShardDeliveryOutcome, WorkerExecutorError> {
        self.inner
            .assign_shards(number_of_shards, shard_epochs, revision, executor_count)
    }

    fn register(
        &self,
        number_of_shards: usize,
        shard_epochs: &HashMap<ShardId, ShardEpoch>,
        expires_at: Option<std::time::Instant>,
        revision: ShardLeaseRevision,
        executor_count: NonZeroUsize,
    ) -> ShardDeliveryOutcome {
        self.inner.register(
            number_of_shards,
            shard_epochs,
            expires_at,
            revision,
            executor_count,
        )
    }

    fn install_unexpiring(
        &self,
        number_of_shards: usize,
        shard_epochs: &HashMap<ShardId, ShardEpoch>,
    ) -> ShardDeliveryOutcome {
        self.inner
            .install_unexpiring(number_of_shards, shard_epochs)
    }

    fn revoke_shards(
        &self,
        shard_ids: &HashSet<ShardId>,
        revision: ShardLeaseRevision,
        executor_count: NonZeroUsize,
    ) -> Result<ShardDeliveryOutcome, WorkerExecutorError> {
        self.inner
            .revoke_shards(shard_ids, revision, executor_count)
    }

    fn update_lease(
        &self,
        shard_epochs: &HashMap<ShardId, ShardEpoch>,
        expires_at: std::time::Instant,
        revision: ShardLeaseRevision,
        executor_count: NonZeroUsize,
    ) -> Result<ShardDeliveryOutcome, WorkerExecutorError> {
        self.inner
            .update_lease(shard_epochs, expires_at, revision, executor_count)
    }

    fn clear_assignment(&self) {
        self.inner.clear_assignment()
    }

    fn current_assignment(&self) -> Result<ShardAssignment, WorkerExecutorError> {
        self.inner.current_assignment()
    }

    fn try_get_current_assignment(&self) -> Option<ShardAssignment> {
        self.inner.try_get_current_assignment()
    }

    fn executor_count(&self) -> Option<usize> {
        self.inner.executor_count()
    }
}

/// A test's handle on a [`FakeOwnership`]: what it should report, when to hold
/// a check open, and what it has reported so far.
pub struct OwnershipControls {
    state: Arc<FakeOwnershipState>,
    gate_reached: Receiver<()>,
    release: SyncSender<()>,
}

impl OwnershipControls {
    /// Routes the next lookup of this agent through the worker service, then reports truth.
    /// Admission is unchanged, so the emulated service can deliver back to this executor.
    pub fn report_remote_once(&self, agent_id: AgentId) {
        *self.state.remote_once.lock().unwrap() = Some(agent_id);
    }

    /// Report every ownership check the way an executor whose shard assignment
    /// has not arrived reports it. Lasts until [`Self::stop_pretending`].
    pub fn pretend_the_assignment_is_missing(&self) {
        self.state.assignment_missing.store(true, Ordering::SeqCst);
    }

    /// Report every ownership check the way an executor whose shard has moved
    /// away reports it. Lasts until [`Self::stop_pretending`].
    pub fn pretend_the_agent_moved(&self) {
        self.state.agent_moved.store(true, Ordering::SeqCst);
    }

    pub fn stop_pretending(&self) {
        self.state.assignment_missing.store(false, Ordering::SeqCst);
        self.state.agent_moved.store(false, Ordering::SeqCst);
    }

    /// Hold the next ownership check open, and return once one has arrived.
    ///
    /// The waiting happens inside the fake's synchronous `check_worker`, which
    /// is the only way to pause a parked caller's re-check mid-flight and land
    /// something behind it. Nothing is held after this returns until
    /// [`Self::release_the_held_check`] is called.
    pub async fn hold_the_next_check(&self) -> anyhow::Result<()> {
        self.state.hold_next_check.store(true, Ordering::SeqCst);
        tokio::task::block_in_place(|| self.gate_reached.recv_timeout(Duration::from_secs(30)))
            .map_err(|_| anyhow::anyhow!("no ownership check arrived within 30s"))?;
        Ok(())
    }

    pub fn release_the_held_check(&self) -> anyhow::Result<()> {
        self.release
            .send(())
            .map_err(|_| anyhow::anyhow!("the held ownership check stopped waiting"))
    }

    /// How many checks have been failed as "assignment not here yet". A test
    /// asserts on this so it cannot quietly pass against an executor that never
    /// had the fake installed at all.
    pub fn assignment_missing_reports(&self) -> usize {
        self.state.assignment_missing_reports.load(Ordering::SeqCst)
    }

    /// How many checks have reported that the agent has moved away.
    pub fn agent_moved_reports(&self) -> usize {
        self.state.agent_moved_reports.load(Ordering::SeqCst)
    }
}

/// Builds overrides that put a [`FakeOwnership`] in front of the real shard
/// service, plus the controls for it.
pub fn fake_ownership() -> (TestExecutorOverrides, OwnershipControls) {
    let (at_the_gate, gate_reached) = sync_channel(1);
    let (release, released) = sync_channel(1);

    let state = Arc::new(FakeOwnershipState {
        assignment_missing: AtomicBool::new(false),
        agent_moved: AtomicBool::new(false),
        remote_once: Mutex::new(None),
        hold_next_check: AtomicBool::new(false),
        assignment_missing_reports: AtomicUsize::new(0),
        agent_moved_reports: AtomicUsize::new(0),
        at_the_gate,
        release: Mutex::new(released),
    });

    let for_closure = state.clone();
    let overrides = TestExecutorOverrides {
        wrap_shard_service: Some(Arc::new(move |inner| {
            Arc::new(FakeOwnership {
                inner,
                state: for_closure.clone(),
            })
        })),
        ..Default::default()
    };

    (
        overrides,
        OwnershipControls {
            state,
            gate_reached,
            release,
        },
    )
}

/// Counts the `await()` calls on invocation handles that passed their first check and wait for
/// the invocation.
///
/// The await of a local handle checks the ownership of the target agent twice before it waits:
/// once to route the operation, and once when the wait for the result begins, which is after the
/// check that refuses a reentrant await. Both run inside the RPC operation, so a task-local of that
/// operation tells them from every other ownership check.
#[derive(Clone, Default)]
pub struct ObservedAwaits {
    waiting: Arc<tokio::sync::watch::Sender<usize>>,
}

tokio::task_local! {
    static OBSERVED_AWAIT: (std::cell::Cell<usize>, ObservedAwaits);
}

impl ObservedAwaits {
    /// Overrides that observe the awaits of an executor configured with `configure`.
    pub fn overrides(
        &self,
        configure: impl Fn(&mut GolemConfig) + Send + Sync + 'static,
    ) -> TestExecutorOverrides {
        TestExecutorOverrides {
            configure: Some(Arc::new(configure)),
            wrap_rpc: Some(Arc::new(self.clone()).wrap_rpc()),
            ..fake_ownership().0
        }
    }

    /// Waits until `count` awaits wait for their invocation.
    pub async fn wait_for(&self, count: usize) -> anyhow::Result<()> {
        within(
            SETTLE_TIMEOUT,
            "the await to pass its first check",
            self.waiting
                .subscribe()
                .wait_for(|waiting| *waiting >= count),
        )
        .await??;
        Ok(())
    }

    fn ownership_checked() {
        let _ = OBSERVED_AWAIT.try_with(|(checks, awaits)| {
            checks.set(checks.get() + 1);
            if checks.get() == 2 {
                awaits.waiting.send_modify(|waiting| *waiting += 1);
            }
        });
    }
}

#[async_trait]
impl RpcDecorator for ObservedAwaits {
    async fn invocation_handle(
        &self,
        inner: &dyn Rpc,
        invocation_id: &golem_common::model::OwnedInvocationId,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        operation: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation,
        auth: &AuthCtx,
        known_contracts: &[[u8; 32]],
    ) -> Result<
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess,
        WorkerExecutorError,
    > {
        let handled = inner.invocation_handle(
            invocation_id,
            caller,
            ancestors,
            operation,
            auth,
            known_contracts,
        );
        if operation
            == golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation::Await
        {
            OBSERVED_AWAIT
                .scope((std::cell::Cell::new(0), self.clone()), handled)
                .await
        } else {
            handled.await
        }
    }
}

pub struct FailingKeyValueService {
    inner: Arc<dyn KeyValueService>,
    remaining_failures: AtomicU32,
    remaining_set_failures: AtomicU32,
}

impl FailingKeyValueService {
    pub fn new(inner: Arc<dyn KeyValueService>, failure_count: u32) -> Self {
        Self {
            inner,
            remaining_failures: AtomicU32::new(failure_count),
            remaining_set_failures: AtomicU32::new(0),
        }
    }

    pub fn with_set_failures(inner: Arc<dyn KeyValueService>, set_failure_count: u32) -> Self {
        Self {
            inner,
            remaining_failures: AtomicU32::new(0),
            remaining_set_failures: AtomicU32::new(set_failure_count),
        }
    }
}

#[async_trait]
impl KeyValueService for FailingKeyValueService {
    async fn delete(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        key: String,
    ) -> anyhow::Result<()> {
        self.inner.delete(environment_id, bucket, key).await
    }

    async fn delete_many(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        keys: Arc<[String]>,
    ) -> anyhow::Result<()> {
        self.inner.delete_many(environment_id, bucket, keys).await
    }

    async fn exists(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        key: String,
    ) -> anyhow::Result<bool> {
        self.inner.exists(environment_id, bucket, key).await
    }

    async fn get(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        key: String,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        if self
            .remaining_failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            Err(anyhow!("transient test failure"))
        } else {
            self.inner.get(environment_id, bucket, key).await
        }
    }

    async fn get_keys(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
    ) -> anyhow::Result<Vec<String>> {
        self.inner.get_keys(environment_id, bucket).await
    }

    async fn get_many(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        keys: Arc<[String]>,
    ) -> anyhow::Result<Vec<Option<Vec<u8>>>> {
        self.inner.get_many(environment_id, bucket, keys).await
    }

    async fn set(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        key: String,
        outgoing_value: Vec<u8>,
    ) -> anyhow::Result<()> {
        if self
            .remaining_set_failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            Err(anyhow!("transient test failure"))
        } else {
            self.inner
                .set(environment_id, bucket, key, outgoing_value)
                .await
        }
    }

    async fn set_many(
        &self,
        environment_id: EnvironmentId,
        bucket: String,
        key_values: Arc<[(String, Vec<u8>)]>,
    ) -> anyhow::Result<()> {
        self.inner
            .set_many(environment_id, bucket, key_values)
            .await
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlobStoreMutationCall {
    WriteData {
        environment_id: EnvironmentId,
        container_name: String,
        object_name: String,
        data: Vec<u8>,
    },
    DeleteObjects {
        environment_id: EnvironmentId,
        container_name: String,
        object_names: Vec<String>,
    },
}

#[derive(Default)]
pub struct BlobStoreMutationRecorder {
    calls: RwLock<Vec<BlobStoreMutationCall>>,
}

impl BlobStoreMutationRecorder {
    pub fn calls(&self) -> Vec<BlobStoreMutationCall> {
        self.calls.read().unwrap().clone()
    }

    fn record(&self, call: BlobStoreMutationCall) {
        self.calls.write().unwrap().push(call);
    }
}

pub struct BlobStoreExistsGate {
    pub pending: tokio::sync::Notify,
    pub release: tokio::sync::Semaphore,
    pub attempts: std::sync::atomic::AtomicUsize,
    pub dropped: std::sync::atomic::AtomicUsize,
}

impl Default for BlobStoreExistsGate {
    fn default() -> Self {
        Self {
            pending: tokio::sync::Notify::new(),
            release: tokio::sync::Semaphore::new(0),
            attempts: std::sync::atomic::AtomicUsize::new(0),
            dropped: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

struct BlobExistsObservation<'a>(&'a BlobStoreExistsGate, bool);

impl Drop for BlobExistsObservation<'_> {
    fn drop(&mut self) {
        if !self.1 {
            self.0.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }
}

pub struct FailingBlobStoreService {
    inner: Arc<dyn BlobStoreService>,
    remaining_get_data_failures: AtomicU32,
    remaining_write_data_failures: AtomicU32,
    remaining_delete_objects_failures: AtomicU32,
    mutation_recorder: Option<Arc<BlobStoreMutationRecorder>>,
    exists_gate: Option<Arc<BlobStoreExistsGate>>,
}

impl FailingBlobStoreService {
    pub fn with_exists_gate(
        inner: Arc<dyn BlobStoreService>,
        gate: Arc<BlobStoreExistsGate>,
    ) -> Self {
        Self {
            exists_gate: Some(gate),
            ..Self::new(inner, 0)
        }
    }

    pub fn new(inner: Arc<dyn BlobStoreService>, failure_count: u32) -> Self {
        Self {
            inner,
            remaining_get_data_failures: AtomicU32::new(failure_count),
            remaining_write_data_failures: AtomicU32::new(0),
            remaining_delete_objects_failures: AtomicU32::new(0),
            mutation_recorder: None,
            exists_gate: None,
        }
    }

    pub fn with_mutation_failures(
        inner: Arc<dyn BlobStoreService>,
        write_data_failures: u32,
        delete_objects_failures: u32,
        recorder: Arc<BlobStoreMutationRecorder>,
    ) -> Self {
        Self {
            inner,
            remaining_get_data_failures: AtomicU32::new(0),
            remaining_write_data_failures: AtomicU32::new(write_data_failures),
            remaining_delete_objects_failures: AtomicU32::new(delete_objects_failures),
            mutation_recorder: Some(recorder),
            exists_gate: None,
        }
    }
}

#[async_trait]
impl BlobStoreService for FailingBlobStoreService {
    async fn clear(
        &self,
        resource_limits: Arc<AtomicResourceEntry>,
        environment_id: EnvironmentId,
        container_name: String,
    ) -> Result<BlobStoreMutation, BlobStoreError> {
        self.inner
            .clear(resource_limits, environment_id, container_name)
            .await
    }

    async fn container_exists(
        &self,
        environment_id: EnvironmentId,
        container_name: String,
    ) -> Result<bool, BlobStoreError> {
        if let Some(gate) = &self.exists_gate {
            gate.attempts.fetch_add(1, Ordering::SeqCst);
            let mut observation = BlobExistsObservation(gate, false);
            let mut acquire = Box::pin(gate.release.acquire());
            let permit = std::future::poll_fn(|cx| {
                let result = acquire.as_mut().poll(cx);
                if result.is_pending() {
                    gate.pending.notify_one();
                }
                result
            })
            .await
            .expect("exists gate closed");
            permit.forget();
            observation.1 = true;
        }
        self.inner
            .container_exists(environment_id, container_name)
            .await
    }

    async fn copy_object(
        &self,
        resource_limits: Arc<AtomicResourceEntry>,
        environment_id: EnvironmentId,
        source_container_name: String,
        source_object_name: String,
        destination_container_name: String,
        destination_object_name: String,
    ) -> Result<BlobStoreMutation, BlobStoreError> {
        self.inner
            .copy_object(
                resource_limits,
                environment_id,
                source_container_name,
                source_object_name,
                destination_container_name,
                destination_object_name,
            )
            .await
    }

    async fn create_container(
        &self,
        environment_id: EnvironmentId,
        container_name: String,
    ) -> Result<BlobStoreMutation, BlobStoreError> {
        self.inner
            .create_container(environment_id, container_name)
            .await
    }

    async fn delete_container(
        &self,
        resource_limits: Arc<AtomicResourceEntry>,
        environment_id: EnvironmentId,
        container_name: String,
    ) -> Result<BlobStoreMutation, BlobStoreError> {
        self.inner
            .delete_container(resource_limits, environment_id, container_name)
            .await
    }

    async fn delete_object(
        &self,
        resource_limits: Arc<AtomicResourceEntry>,
        environment_id: EnvironmentId,
        container_name: String,
        object_name: String,
    ) -> Result<BlobStoreMutation, BlobStoreError> {
        self.inner
            .delete_object(resource_limits, environment_id, container_name, object_name)
            .await
    }

    async fn delete_objects(
        &self,
        resource_limits: Arc<AtomicResourceEntry>,
        environment_id: EnvironmentId,
        container_name: &str,
        object_names: &[String],
    ) -> Result<BlobStoreMutation, BlobStoreError> {
        if let Some(recorder) = &self.mutation_recorder {
            recorder.record(BlobStoreMutationCall::DeleteObjects {
                environment_id,
                container_name: container_name.to_string(),
                object_names: object_names.to_vec(),
            });
        }
        if self
            .remaining_delete_objects_failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            Err(BlobStoreError::TransientBackend(
                "transient test failure".to_string(),
            ))
        } else {
            self.inner
                .delete_objects(
                    resource_limits,
                    environment_id,
                    container_name,
                    object_names,
                )
                .await
        }
    }

    async fn get_container(
        &self,
        environment_id: EnvironmentId,
        container_name: String,
    ) -> Result<Option<u64>, BlobStoreError> {
        self.inner
            .get_container(environment_id, container_name)
            .await
    }

    async fn get_data(
        &self,
        environment_id: EnvironmentId,
        container_name: String,
        object_name: String,
        start: u64,
        end: u64,
    ) -> Result<Vec<u8>, BlobStoreError> {
        if self
            .remaining_get_data_failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            Err(BlobStoreError::TransientBackend(
                "transient test failure".to_string(),
            ))
        } else {
            self.inner
                .get_data(environment_id, container_name, object_name, start, end)
                .await
        }
    }

    async fn has_object(
        &self,
        environment_id: EnvironmentId,
        container_name: String,
        object_name: String,
    ) -> Result<bool, BlobStoreError> {
        self.inner
            .has_object(environment_id, container_name, object_name)
            .await
    }

    async fn list_objects(
        &self,
        environment_id: EnvironmentId,
        container_name: String,
    ) -> Result<Vec<String>, BlobStoreError> {
        self.inner
            .list_objects(environment_id, container_name)
            .await
    }

    async fn move_object(
        &self,
        resource_limits: Arc<AtomicResourceEntry>,
        environment_id: EnvironmentId,
        source_container_name: String,
        source_object_name: String,
        destination_container_name: String,
        destination_object_name: String,
    ) -> Result<BlobStoreMutation, BlobStoreError> {
        self.inner
            .move_object(
                resource_limits,
                environment_id,
                source_container_name,
                source_object_name,
                destination_container_name,
                destination_object_name,
            )
            .await
    }

    async fn object_info(
        &self,
        environment_id: EnvironmentId,
        container_name: String,
        object_name: String,
    ) -> Result<ObjectMetadata, BlobStoreError> {
        self.inner
            .object_info(environment_id, container_name, object_name)
            .await
    }

    async fn write_data(
        &self,
        resource_limits: Arc<AtomicResourceEntry>,
        environment_id: EnvironmentId,
        container_name: &str,
        object_name: &str,
        data: &[u8],
    ) -> Result<BlobStoreMutation, BlobStoreError> {
        if let Some(recorder) = &self.mutation_recorder {
            recorder.record(BlobStoreMutationCall::WriteData {
                environment_id,
                container_name: container_name.to_string(),
                object_name: object_name.to_string(),
                data: data.to_vec(),
            });
        }
        if self
            .remaining_write_data_failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            Err(BlobStoreError::TransientBackend(
                "transient test failure".to_string(),
            ))
        } else {
            self.inner
                .write_data(
                    resource_limits,
                    environment_id,
                    container_name,
                    object_name,
                    data,
                )
                .await
        }
    }
}

/// Fails the first `failure_count` `invoke_and_await` calls with a transient remote error, and
/// forwards every other call.
pub struct FailingRpc {
    remaining_failures: AtomicU32,
}

impl FailingRpc {
    pub fn new(failure_count: u32) -> Self {
        Self {
            remaining_failures: AtomicU32::new(failure_count),
        }
    }
}

#[async_trait]
impl RpcDecorator for FailingRpc {
    async fn invoke_and_await(
        &self,
        inner: &dyn Rpc,
        target: ResolvedTarget,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: golem_common::model::agent::InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<golem_common::model::AgentFingerprint>,
        method_name: String,
        method_parameters: SchemaValue,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        scope_card: Option<golem_common::model::card::ScopeCard>,
        awaited_rpc_proof: Option<golem_common::model::oplog::AwaitedRpcProof>,
    ) -> Result<SchemaValue, ServiceRpcError> {
        if self
            .remaining_failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            Err(ServiceRpcError::RemoteInternalError {
                details: "transient test failure".to_string(),
            })
        } else {
            inner
                .invoke_and_await(
                    target,
                    idempotency_key,
                    freshness_disposition,
                    expected_callee_fingerprint,
                    method_name,
                    method_parameters,
                    self_created_by,
                    self_agent_id,
                    self_env,
                    self_stack,
                    caller,
                    ancestors,
                    parent_invocation,
                    config,
                    auth_ctx,
                    scope_card,
                    awaited_rpc_proof,
                )
                .await
        }
    }
}

/// Counts every RPC call, and records the idempotency key of each `invoke_and_await` of
/// `method_name` in `attempts`.
pub struct RecordingRpc {
    method_name: String,
    attempts: Arc<Mutex<Vec<Option<IdempotencyKey>>>>,
    call_count: Arc<AtomicUsize>,
    reservation_error: Option<(WorkerExecutorError, Arc<AtomicUsize>)>,
}

impl RecordingRpc {
    pub fn new(
        method_name: impl Into<String>,
        attempts: Arc<Mutex<Vec<Option<IdempotencyKey>>>>,
    ) -> Self {
        Self {
            method_name: method_name.into(),
            attempts,
            call_count: Arc::default(),
            reservation_error: None,
        }
    }

    pub fn with_reservation_error(
        mut self,
        error: WorkerExecutorError,
        refusals: Arc<AtomicUsize>,
    ) -> Self {
        self.reservation_error = Some((error, refusals));
        self
    }

    pub fn call_count(&self) -> Arc<AtomicUsize> {
        self.call_count.clone()
    }

    fn count(&self) {
        self.call_count.fetch_add(1, Ordering::Relaxed);
    }
}

#[async_trait]
impl RpcDecorator for RecordingRpc {
    async fn invoke_and_await_streaming(
        &self,
        inner: &dyn Rpc,
        target: ResolvedTarget,
        idempotency_key: IdempotencyKey,
        method_name: String,
        method_parameters: golem_schema::proto::golem::schema::SchemaValue,
        input_mappings: Vec<golem_api_grpc::proto::golem::worker::DurableStreamMapping>,
        expected_callee_fingerprint: golem_common::model::AgentFingerprint,
        attempt_id: uuid::Uuid,
        origin_invocation: golem_api_grpc::proto::golem::worker::StreamInvocationIdentity,
        accepted_inputs: tokio::sync::oneshot::Sender<
            golem_api_grpc::proto::golem::worker::InvocationAccepted,
        >,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        scope_card: Option<golem_common::model::card::ScopeCard>,
        awaited_rpc_proof: Option<golem_common::model::oplog::AwaitedRpcProof>,
    ) -> Result<golem_worker_executor::services::rpc::DurableRpcInvocationResult, ServiceRpcError>
    {
        self.count();
        if method_name == self.method_name {
            self.attempts
                .lock()
                .unwrap()
                .push(Some(idempotency_key.clone()));
        }
        inner
            .invoke_and_await_streaming(
                target,
                idempotency_key,
                method_name,
                method_parameters,
                input_mappings,
                expected_callee_fingerprint,
                attempt_id,
                origin_invocation,
                accepted_inputs,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                scope_card,
                awaited_rpc_proof,
            )
            .await
    }

    async fn relay_awaited_rpc(
        &self,
        inner: &dyn Rpc,
        request: golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
    ) -> Result<
        golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result,
        WorkerExecutorError,
    > {
        if matches!(
            request.operation,
            Some(awaited_rpc_relay_request::Operation::Reserve(_))
        ) && let Some((error, refusals)) = &self.reservation_error
        {
            refusals.fetch_add(1, Ordering::SeqCst);
            return Err(error.clone());
        }
        inner.relay_awaited_rpc(request).await
    }

    async fn schedule_invocation(
        &self,
        inner: &dyn Rpc,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: golem_common::model::AgentFingerprint,
        request_key: golem_common::model::InvocationRequestKey,
        invocation: golem_common::model::AgentInvocation,
        scheduled_at: jiff::Timestamp,
        self_agent_id: &AgentId,
        auth_ctx: &AuthCtx,
    ) -> Result<(), ServiceRpcError> {
        self.count();
        inner
            .schedule_invocation(
                owned_agent_id,
                expected_fingerprint,
                request_key,
                invocation,
                scheduled_at,
                self_agent_id,
                auth_ctx,
            )
            .await
    }

    async fn create_and_initialize(
        &self,
        inner: &dyn Rpc,
        target: ResolvedTarget,
        exclusive: bool,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: IdempotencyKey,
    ) -> Result<Box<dyn RpcDemand>, WorkerExecutorError> {
        self.count();
        inner
            .create_and_initialize(
                target,
                exclusive,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                idempotency_key,
            )
            .await
    }

    async fn create_demand(
        &self,
        inner: &dyn Rpc,
        target: ResolvedTarget,
        method_name: &str,
        invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: golem_common::model::agent::InvocationFreshnessDisposition,
    ) -> Result<Box<dyn RpcDemand>, ServiceRpcError> {
        self.count();
        inner
            .create_demand(
                target,
                method_name,
                invocation,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                idempotency_key,
                freshness_disposition,
            )
            .await
    }

    async fn invoke_and_await(
        &self,
        inner: &dyn Rpc,
        target: ResolvedTarget,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: golem_common::model::agent::InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<golem_common::model::AgentFingerprint>,
        method_name: String,
        method_parameters: SchemaValue,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        scope_card: Option<golem_common::model::card::ScopeCard>,
        awaited_rpc_proof: Option<golem_common::model::oplog::AwaitedRpcProof>,
    ) -> Result<SchemaValue, ServiceRpcError> {
        self.count();
        if method_name == self.method_name {
            self.attempts.lock().unwrap().push(idempotency_key.clone());
        }
        inner
            .invoke_and_await(
                target,
                idempotency_key,
                freshness_disposition,
                expected_callee_fingerprint,
                method_name,
                method_parameters,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                scope_card,
                awaited_rpc_proof,
            )
            .await
    }

    async fn invoke(
        &self,
        inner: &dyn Rpc,
        target: ResolvedTarget,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: golem_common::model::agent::InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<golem_common::model::AgentFingerprint>,
        method_name: String,
        method_parameters: SchemaValue,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
    ) -> Result<(), ServiceRpcError> {
        self.count();
        inner
            .invoke(
                target,
                idempotency_key,
                freshness_disposition,
                expected_callee_fingerprint,
                method_name,
                method_parameters,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
            )
            .await
    }
}

/// Counts the wakes of RPC waiters that the executor sends, drops or fails them, and holds
/// waiter registrations, as its switches say. Install it with [`RpcDecorator::wrap_rpc`].
///
/// A worker that an incoming local RPC started holds the executor's own RPC, not this decorator,
/// so the wakes it sends are not counted.
#[derive(Clone, Default)]
pub struct WakeRecording {
    /// The wakes whose send started, including each failed attempt.
    pub sent: Arc<AtomicUsize>,
    /// The wakes whose send returned.
    pub returned: Arc<AtomicUsize>,
    /// While set, a wake is dropped: it returns success without reaching the waiter, as a wake
    /// lost on its way to the waiter's executor.
    pub drop_wakes: Arc<AtomicBool>,
    /// The number of wakes still to fail with an error before they reach the waiter, as
    /// transient failures of the route to the waiter's executor.
    pub fail_wakes: Arc<AtomicUsize>,
    /// While set, a waiter registration never answers, as an unreachable target executor.
    pub hang_registrations: Arc<AtomicBool>,
}

#[async_trait]
impl RpcDecorator for WakeRecording {
    async fn wake_waiter(
        &self,
        inner: &dyn Rpc,
        waiter: &golem_worker_executor::services::rpc_waiters::RpcWaiter,
    ) -> Result<(), WorkerExecutorError> {
        self.sent.fetch_add(1, Ordering::SeqCst);
        let fail = self
            .fail_wakes
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok();
        let result = if fail {
            Err(WorkerExecutorError::runtime("injected wake failure"))
        } else if self.drop_wakes.load(Ordering::SeqCst) {
            Ok(())
        } else {
            inner.wake_waiter(waiter).await
        };
        self.returned.fetch_add(1, Ordering::SeqCst);
        result
    }

    async fn invocation_handle(
        &self,
        inner: &dyn Rpc,
        invocation_id: &golem_common::model::OwnedInvocationId,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        operation: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation,
        auth: &AuthCtx,
        known_contracts: &[[u8; 32]],
    ) -> Result<
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess,
        WorkerExecutorError,
    > {
        if operation
            == golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation::RegisterWaiter
            && self.hang_registrations.load(Ordering::SeqCst)
        {
            std::future::pending::<()>().await;
        }
        inner
            .invocation_handle(
                invocation_id,
                caller,
                ancestors,
                operation,
                auth,
                known_contracts,
            )
            .await
    }
}

/// Holds public and proof-bearing invocation cancels until [`HeldCancels::release`], and
/// counts them. The other non-streaming calls pass through; the streaming calls and durable
/// stream reads keep the trait's defaults.
pub struct HeldCancelRpc {
    inner: Arc<dyn Rpc>,
    cancels: Arc<AtomicUsize>,
    released: Arc<tokio::sync::watch::Sender<bool>>,
    lost_replies: Arc<AtomicUsize>,
    delay_dispatch: Arc<AtomicBool>,
    delayed_dispatch: Arc<Mutex<Option<DelayedAwaitedDispatch>>>,
    hold_reservation: Arc<AtomicBool>,
    reservation_held: Arc<AtomicBool>,
    accepted_reservations: Arc<AtomicUsize>,
}

type DelayedAwaitedDispatch =
    futures::future::BoxFuture<'static, Result<SchemaValue, ServiceRpcError>>;

/// The test's handle on a [`HeldCancelRpc`]: it counts the held cancels and releases them.
#[derive(Clone, Default)]
pub struct HeldCancels {
    cancels: Arc<AtomicUsize>,
    released: Arc<tokio::sync::watch::Sender<bool>>,
    lost_replies: Arc<AtomicUsize>,
    delay_dispatch: Arc<AtomicBool>,
    delayed_dispatch: Arc<Mutex<Option<DelayedAwaitedDispatch>>>,
    hold_reservation: Arc<AtomicBool>,
    reservation_held: Arc<AtomicBool>,
    accepted_reservations: Arc<AtomicUsize>,
}

impl HeldCancels {
    /// Wraps `inner`, holding its cancels for this handle.
    pub fn wrap(&self, inner: Arc<dyn Rpc>) -> Arc<dyn Rpc> {
        Arc::new(HeldCancelRpc {
            inner,
            cancels: self.cancels.clone(),
            released: self.released.clone(),
            lost_replies: self.lost_replies.clone(),
            delay_dispatch: self.delay_dispatch.clone(),
            delayed_dispatch: self.delayed_dispatch.clone(),
            hold_reservation: self.hold_reservation.clone(),
            reservation_held: self.reservation_held.clone(),
            accepted_reservations: self.accepted_reservations.clone(),
        })
    }

    /// The number of reservations that a target accepted, repeated ones included.
    pub fn accepted_reservations(&self) -> usize {
        self.accepted_reservations.load(Ordering::SeqCst)
    }

    /// The number of cancels that reached the wrapper.
    pub fn count(&self) -> usize {
        self.cancels.load(Ordering::SeqCst)
    }

    /// Lets the held cancels, and every later one, through.
    pub fn release(&self) {
        self.released.send_replace(true);
    }

    /// Loses a successful proof-bearing cancellation reply after the target applied it.
    pub fn lose_next_reply(&self) {
        self.lost_replies.fetch_add(1, Ordering::SeqCst);
    }

    /// Retains the next proof-bearing scalar dispatch even if its caller drops the await.
    pub fn delay_next_dispatch(&self) {
        self.delay_dispatch.store(true, Ordering::SeqCst);
    }

    /// Never sends the next reservation: it stays pending until its caller drops the call.
    pub fn hold_next_reservation(&self) {
        self.hold_reservation.store(true, Ordering::SeqCst);
    }

    pub fn has_held_reservation(&self) -> bool {
        self.reservation_held.load(Ordering::SeqCst)
    }

    pub fn has_delayed_dispatch(&self) -> bool {
        self.delayed_dispatch.lock().unwrap().is_some()
    }

    /// Sends the original retained dispatch, including its proof and original arguments.
    pub async fn release_dispatch(&self) -> Result<SchemaValue, ServiceRpcError> {
        let dispatch = self.delayed_dispatch.lock().unwrap().take().unwrap();
        dispatch.await
    }
}

#[async_trait]
impl Rpc for HeldCancelRpc {
    async fn wake_waiter(
        &self,
        waiter: &golem_worker_executor::services::rpc_waiters::RpcWaiter,
    ) -> Result<(), WorkerExecutorError> {
        self.inner.wake_waiter(waiter).await
    }

    async fn relay_awaited_rpc(
        &self,
        request: golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
    ) -> Result<
        golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result,
        WorkerExecutorError,
    > {
        let reservation = matches!(
            request.operation,
            Some(
                golem_api_grpc::proto::golem::worker::awaited_rpc_relay_request::Operation::Reserve(
                    _
                )
            )
        );
        if reservation && self.hold_reservation.swap(false, Ordering::SeqCst) {
            self.reservation_held.store(true, Ordering::SeqCst);
            std::future::pending::<()>().await;
        }
        let cancellation = matches!(
            request.operation,
            Some(
                golem_api_grpc::proto::golem::worker::awaited_rpc_relay_request::Operation::Cancel(
                    _
                )
            )
        );
        if cancellation {
            self.cancels.fetch_add(1, Ordering::SeqCst);
            let mut released = self.released.subscribe();
            let _ = released.wait_for(|released| *released).await;
        }
        let result = self.inner.relay_awaited_rpc(request).await;
        if reservation && result.is_ok() {
            self.accepted_reservations.fetch_add(1, Ordering::SeqCst);
        }
        if cancellation
            && result.is_ok()
            && self
                .lost_replies
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
        {
            Err(WorkerExecutorError::runtime(
                "Cancellation reply lost after target commit",
            ))
        } else {
            result
        }
    }

    async fn invocation_handle(
        &self,
        invocation_id: &golem_common::model::OwnedInvocationId,
        caller: &golem_common::model::caller::Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        operation: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation,
        auth: &AuthCtx,
        known_contracts: &[[u8; 32]],
    ) -> Result<
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess,
        WorkerExecutorError,
    > {
        if operation
            == golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleOperation::Cancel
        {
            self.cancels.fetch_add(1, Ordering::SeqCst);
            let mut released = self.released.subscribe();
            let _ = released.wait_for(|released| *released).await;
        }
        self.inner
            .invocation_handle(
                invocation_id,
                caller,
                ancestors,
                operation,
                auth,
                known_contracts,
            )
            .await
    }

    async fn create_and_initialize(
        &self,
        target: ResolvedTarget,
        exclusive: bool,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: IdempotencyKey,
    ) -> Result<Box<dyn RpcDemand>, WorkerExecutorError> {
        self.inner
            .create_and_initialize(
                target,
                exclusive,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                idempotency_key,
            )
            .await
    }

    async fn schedule_invocation(
        &self,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: golem_common::model::AgentFingerprint,
        request_key: golem_common::model::InvocationRequestKey,
        invocation: golem_common::model::AgentInvocation,
        scheduled_at: jiff::Timestamp,
        self_agent_id: &golem_common::model::AgentId,
        auth_ctx: &AuthCtx,
    ) -> Result<(), ServiceRpcError> {
        self.inner
            .schedule_invocation(
                owned_agent_id,
                expected_fingerprint,
                request_key,
                invocation,
                scheduled_at,
                self_agent_id,
                auth_ctx,
            )
            .await
    }

    async fn create_demand(
        &self,
        target: ResolvedTarget,
        method_name: &str,
        invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: golem_common::model::agent::InvocationFreshnessDisposition,
    ) -> Result<Box<dyn RpcDemand>, ServiceRpcError> {
        self.inner
            .create_demand(
                target,
                method_name,
                invocation,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                idempotency_key,
                freshness_disposition,
            )
            .await
    }

    async fn invoke_and_await(
        &self,
        target: ResolvedTarget,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: golem_common::model::agent::InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<golem_common::model::AgentFingerprint>,
        method_name: String,
        method_parameters: SchemaValue,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<golem_common::model::agent::AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        scope_card: Option<golem_common::model::card::ScopeCard>,
        awaited_rpc_proof: Option<golem_common::model::oplog::AwaitedRpcProof>,
    ) -> Result<SchemaValue, ServiceRpcError> {
        if awaited_rpc_proof.is_some() && self.delay_dispatch.swap(false, Ordering::SeqCst) {
            let inner = self.inner.clone();
            let self_agent_id = *self_agent_id;
            let self_env = self_env.to_vec();
            let caller = caller.clone();
            let ancestors = ancestors.clone();
            let parent_invocation = parent_invocation.clone();
            let auth_ctx = auth_ctx.clone();
            *self.delayed_dispatch.lock().unwrap() = Some(Box::pin(async move {
                inner
                    .invoke_and_await(
                        target,
                        idempotency_key,
                        freshness_disposition,
                        expected_callee_fingerprint,
                        method_name,
                        method_parameters,
                        self_created_by,
                        &self_agent_id,
                        &self_env,
                        self_stack,
                        &caller,
                        &ancestors,
                        &parent_invocation,
                        config,
                        &auth_ctx,
                        scope_card,
                        awaited_rpc_proof,
                    )
                    .await
            }));
            return std::future::pending().await;
        }
        self.inner
            .invoke_and_await(
                target,
                idempotency_key,
                freshness_disposition,
                expected_callee_fingerprint,
                method_name,
                method_parameters,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
                scope_card,
                awaited_rpc_proof,
            )
            .await
    }

    async fn invoke(
        &self,
        target: ResolvedTarget,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: golem_common::model::agent::InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<golem_common::model::AgentFingerprint>,
        method_name: String,
        method_parameters: SchemaValue,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        parent_invocation: &golem_common::base_model::ParentInvocation,
        config: Vec<golem_common::model::agent::AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
    ) -> Result<(), ServiceRpcError> {
        self.inner
            .invoke(
                target,
                idempotency_key,
                freshness_disposition,
                expected_callee_fingerprint,
                method_name,
                method_parameters,
                self_created_by,
                self_agent_id,
                self_env,
                self_stack,
                caller,
                ancestors,
                parent_invocation,
                config,
                auth_ctx,
            )
            .await
    }
}

pub const TEST_CARD_ID: CardId = CardId(uuid!("b7f515b3-eabb-4a39-8d94-fe6078ed441e"));

pub fn registry_test_card() -> StoredCard {
    StoredCard::Concrete(Card {
        card_id: TEST_CARD_ID,
        parent_ids: Vec::new(),
        lower_positive: vec![parse_permission_fields("card", "*", "*", "inspect", "*").unwrap()],
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::UNIX_EPOCH,
        expires_at: None,
        system_card: false,
        managed_by: None,
    })
}

/// The initial permission card of `agent_type` in a stored component, as the `StoredCard` that a
/// card service or registry knows.
pub fn initial_card(
    component: &golem_common::model::component::ComponentDto,
    agent_type: &str,
) -> anyhow::Result<StoredCard> {
    component
        .metadata
        .agent_type_provision_configs
        .get(&AgentTypeName(agent_type.to_string()))
        .map(|config| StoredCard::Polymorphic(config.initial_permissions.clone()))
        .ok_or_else(|| anyhow!("the component has no initial card for {agent_type}"))
}

pub struct TestCardService;

static TEST_RUNTIME_CARDS: LazyLock<RwLock<HashMap<CardId, StoredCard>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

fn default_test_host_permissions_card(card_id: CardId) -> StoredCard {
    let mut card =
        default_test_agent_initial_permissions(RecipientPattern::Any).to_polymorphic_card();
    card.card_id = card_id;
    StoredCard::Polymorphic(card)
}

#[async_trait]
impl CardService for TestCardService {
    async fn record_revoked_cards(&self, _card_ids: &[CardId]) {}

    async fn create_runtime_card(
        &self,
        card: StoredCard,
        _provenance: CardManagedByRuntimeDerived,
    ) -> Result<RuntimeCardCreation, WorkerExecutorError> {
        let mut cards = TEST_RUNTIME_CARDS.write().unwrap();
        match cards.get(&card.card_id()) {
            Some(existing) if existing != &card => Err(WorkerExecutorError::runtime(format!(
                "conflicting test runtime permission card {}",
                card.card_id()
            ))),
            Some(existing) => Ok(RuntimeCardCreation::Created(Box::new(existing.clone()))),
            None => {
                cards.insert(card.card_id(), card.clone());
                Ok(RuntimeCardCreation::Created(Box::new(card)))
            }
        }
    }

    async fn check_cards(
        &self,
        card_ids: Vec<CardId>,
    ) -> Result<HashMap<CardId, CardState>, WorkerExecutorError> {
        let mut result = HashMap::new();
        let runtime_cards = TEST_RUNTIME_CARDS.read().unwrap();

        for card_id in card_ids {
            let card_state = if let Some(card) = runtime_cards.get(&card_id) {
                CardState::Live(Box::new(card.clone()))
            } else if card_id == TEST_CARD_ID {
                CardState::Live(Box::new(registry_test_card()))
            } else {
                CardState::Live(Box::new(default_test_host_permissions_card(card_id)))
            };
            result.insert(card_id, card_state);
        }

        Ok(result)
    }
}

#[path = "platform/common.rs"]
mod common;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "platform/native.rs"]
mod native;
#[cfg(target_os = "linux")]
#[path = "platform/linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "platform/macos.rs"]
mod platform;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    pub use super::common::start_with_agent_storage_quota;
}

pub use platform::*;

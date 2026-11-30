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

#![recursion_limit = "256"]

pub mod bootstrap;
pub mod config;
pub mod durable_host;
pub(crate) mod filesystem;
pub(crate) mod filesystem_pressure;
pub(crate) mod filesystem_snapshot;
#[cfg(any(test, feature = "test-utils"))]
pub mod filesystem_snapshot_testing;
pub(crate) mod golem_started;
pub mod grpc;
pub mod identity;
pub mod metrics;
pub mod model;
pub mod native_tool;
pub mod preview2;
pub mod services;
pub mod storage;
pub(crate) mod wasi_filesystem;
pub mod wasi_host;
pub mod worker;
pub mod workerctx;

#[cfg(test)]
pub mod span_test_support;

#[cfg(test)]
pub(crate) mod test_callers;

#[cfg(test)]
use span_test_support::Tracing;
#[cfg(test)]
use test_r::test_dep;

#[cfg(test)]
#[test_dep(scope = PerWorker)]
fn tracing() -> Tracing {
    Tracing::init()
}

#[cfg(test)]
test_r::enable!();

/// A test agent ID with type tag 7 whose H is the FNV-1a hash of `name`, so distinct names
/// give distinct agents of one type.
#[cfg(test)]
pub(crate) fn test_agent_id(name: &str) -> golem_common::model::AgentId {
    let h = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, byte| {
        (h ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    golem_common::model::AgentId::from_parts(7, u128::from(h))
}

use self::durable_host::{DurableWorkerCtx, DurableWorkerCtxView};
use self::services::HasAgentFilesystemSnapshots;
use self::services::HasQuotaService;
use self::services::agent_webhooks::AgentWebhooksService;
use self::services::direct_invocation_auth::{
    DefaultDirectInvocationAuthService, DirectInvocationAuthService,
};
use self::services::environment_state::EnvironmentStateService;
use self::services::golem_config::{EnvironmentStateServiceConfig, QuotaServiceConfig};
use self::services::promise::LazyPromiseService;
use self::services::quota::LazyQuotaService;
use self::services::rdbms::RdbmsService;
use self::services::resource_limits::ResourceLimits;
use self::services::rpc::{DirectWorkerInvocationRpc, RemoteInvocationRpc};
use self::services::worker_fork::DefaultWorkerFork;
use self::wasi_host::create_linker;
use crate::bootstrap::epoch_ticker::EpochTicker;
use crate::grpc::WorkerExecutorImpl;
use crate::services::active_agents::{ActiveAgents, InvocationLoops};
use crate::services::agent_filesystem_snapshots::{
    AgentFilesystemSnapshots, StoreSource, VolumeRoom,
};
use crate::services::agent_types::AgentTypesService;
use crate::services::blob_store::{BlobStoreService, DefaultBlobStoreService};
use crate::services::card::{CardService, CardServiceDefault};
use crate::services::component::ComponentService;
use crate::services::events::Events;
use crate::services::golem_config::{
    GolemConfig, HttpClientConfig, IndexedStorageConfig, KeyValueStorageConfig,
    KeyValueStorageInnerConfig, SchedulerStorageConfig,
};
use crate::services::key_value::{DefaultKeyValueService, KeyValueService};
use crate::services::oplog::plugin::{
    ForwardingOplogService, OplogProcessorPlugin, PerExecutorOplogProcessorPlugin,
};
use crate::services::oplog::rate_limited::RateLimitedOplogService;
use crate::services::oplog::{
    BlobOplogArchiveService, CompressedOplogArchiveService, MultiLayerOplogService,
    OplogArchiveService, OplogService, PrimaryOplogService,
};
use crate::services::oplog_sweep::OplogSweeper;
use crate::services::promise::{DefaultPromiseService, DefaultPromiseWorkerAccess, PromiseService};
use crate::services::quota::QuotaService;
use crate::services::registry_event_subscriber::WorkerExecutorRegistryInvalidationHandler;
use crate::services::scheduler::{SchedulerService, SchedulerServiceDefault};
use crate::services::shard::{ShardService, ShardServiceDefault};
use crate::services::shard_manager::ShardManagerService;
use crate::services::shutdown::SHUTDOWN_GRACE;
use crate::services::worker::{DefaultWorkerService, WorkerService};
use crate::services::worker_activator::{LazyWorkerActivator, WorkerActivator};
use crate::services::worker_enumeration::{
    DefaultWorkerEnumerationService, RunningWorkerEnumerationService,
    RunningWorkerEnumerationServiceDefault, WorkerEnumerationService,
};
use crate::services::worker_proxy::{RemoteWorkerProxy, WorkerProxy};
use crate::services::{
    All, HasActiveAgents, HasAgentTypesService, HasCardService, HasComponentService, HasConfig,
    HasEnvironmentStateService, HasOplogService, HasWorkerActivator, HasWorkerService, rdbms,
};
use crate::storage::indexed::IndexedStorage;
use crate::storage::indexed::multi_sqlite::MultiSqliteIndexedStorage;
use crate::storage::indexed::postgres::PostgresIndexedStorage;
use crate::storage::indexed::redis::RedisIndexedStorage;
use crate::storage::indexed::sqlite::SqliteIndexedStorage;
use crate::storage::keyvalue::KeyValueStorage;
use crate::storage::keyvalue::memory::InMemoryKeyValueStorage;
use crate::storage::keyvalue::multi_sqlite::MultiSqliteKeyValueStorage;
use crate::storage::keyvalue::namespace_routed::NamespaceRoutedKeyValueStorage;
use crate::storage::keyvalue::postgres::PostgresKeyValueStorage;
use crate::storage::keyvalue::redis::RedisKeyValueStorage;
use crate::storage::keyvalue::retrying::RetryingKeyValueStorage;
use crate::storage::scheduler::SchedulerStorage;
use crate::storage::scheduler::memory::InMemorySchedulerStorage;
use crate::storage::scheduler::postgres::PostgresSchedulerStorage;
use crate::storage::scheduler::sqlite::SqliteSchedulerStorage;
use crate::workerctx::WorkerCtx;
use anyhow::anyhow;
use async_trait::async_trait;
use futures::TryFutureExt;
use golem_api_grpc::proto;
use golem_api_grpc::proto::golem::workerexecutor::v1::worker_executor_server::WorkerExecutorServer;
use golem_common::config::DbSqliteConfig;
use golem_common::model::golem_issuer::GolemIssuer;
use golem_common::redis::RedisPool;
use golem_service_base::clients::registry::{GrpcRegistryService, RegistryService};
use golem_service_base::clients::shard_manager::ExecutorEndpoint;
use golem_service_base::config::BlobStorageConfig;
use golem_service_base::db::sqlite::SqlitePool;
use golem_service_base::service::initial_agent_files::InitialAgentFilesService;
use golem_service_base::storage::blob::BlobStorage;
use golem_service_base::storage::blob::s3::S3BlobStorage;
use golem_service_base::storage::blob::sqlite::SqliteBlobStorage;
use golem_service_base::tls::server::GrpcServerTls;
use humansize::{BINARY, ISizeFormatter};
use log::debug;
use nonempty_collections::NEVec;
use prometheus::Registry;
use services::file_loader::FileLoader;
use std::sync::{Arc, OnceLock};
use storage::keyvalue::sqlite::SqliteKeyValueStorage;
use tokio::runtime::Handle;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tonic::codec::CompressionEncoding;
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;
use tonic_tracing_opentelemetry::middleware;
use tonic_tracing_opentelemetry::middleware::filters;
use tracing::{Instrument, info};
use wasmtime::Engine;
use wasmtime::component::{HasSelf, Linker};

pub struct RunDetails {
    pub http_port: u16,
    pub grpc_port: u16,
    _epoch: EpochTicker,
    /// Graph-wide shutdown signal. Cancelled in `Drop` before stopping the
    /// epoch thread so that all service background tasks exit promptly.
    pub shutdown: services::shutdown::Shutdown,
    /// Weak reference to a sentinel inside `All`. When `All` is properly
    /// deallocated, `upgrade()` returns `None`. Used by tests to detect leaks.
    pub leak_detector: std::sync::Weak<()>,
    /// The worker and entity tasks of this executor, plus the owner actors they can submit writes
    /// to. An in-process restart over the same storage must wait for this boundary to drain before
    /// reopening workers' oplogs.
    pub invocation_loops: InvocationLoops,
}

impl Drop for RunDetails {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// Binds the service of the filesystem snapshots to the configuration, with the store `given`
/// when a bootstrap gives one, and otherwise the configured store on `blob_storage`. The service
/// stops its jobs and its store when the executor shuts down.
fn bind_agent_filesystem_snapshots<Ctx: WorkerCtx>(
    golem_config: &GolemConfig,
    given: Option<StoreSource>,
    blob_storage: Arc<dyn BlobStorage>,
    active_agents: &Arc<ActiveAgents<Ctx>>,
    shutdown: &services::shutdown::Shutdown,
) -> anyhow::Result<Arc<AgentFilesystemSnapshots>> {
    let filesystems = active_agents.agent_filesystems();
    let source = given.unwrap_or_else(|| {
        StoreSource::configured(
            blob_storage,
            VolumeRoom::Pressure {
                volume: filesystems.volume().clone(),
                pressure: filesystems.pressure_policy().clone(),
            },
        )
    });
    AgentFilesystemSnapshots::bind(
        &golem_config.filesystem_snapshots,
        source,
        filesystems.volume().copies_on_write(),
        shutdown,
    )
    .map_err(|error| anyhow!(error))
}

/// Clears the owner write bit of the file mode creation mask of the process, and then starts the
/// active agents of the executor, with the agent filesystem service in them.
///
/// On a Unix platform it clears bit 0o200 of the mask and keeps the other bits, so each file that
/// an agent creates has write permission for its owner. Other platforms have no such mask, and
/// there the function only starts the active agents. On Windows a file is read-only only when its
/// read-only attribute is set, and an agent cannot set that attribute.
async fn start_active_agents<
    Ctx: WorkerCtx,
    BootstrapImpl: Bootstrap<Ctx> + ?Sized + Send + Sync,
>(
    bootstrap: &BootstrapImpl,
    golem_config: &GolemConfig,
    initial_files_service: Arc<InitialAgentFilesService>,
    shutdown_token: tokio_util::sync::CancellationToken,
) -> anyhow::Result<Arc<ActiveAgents<Ctx>>> {
    services::agent_filesystem::keep_owner_write_permission();
    bootstrap
        .create_active_agents(golem_config, initial_files_service, shutdown_token)
        .await
}

/// The Bootstrap trait should be implemented by all Worker Executors to customize the initialization
/// of its services.
/// With a valid `Bootstrap` implementation, the service can be started with the `run` method.
#[async_trait]
#[allow(clippy::too_many_arguments)]
pub trait Bootstrap<Ctx: WorkerCtx> {
    /// Called after the complete service graph has been assembled and before it is moved into the
    /// servers. In-process harnesses can retain a clone to exercise internal admission paths.
    fn capture_services(&self, _services: &All<Ctx>) {}

    fn create_native_tool_catalog(
        &self,
    ) -> anyhow::Result<Arc<crate::native_tool::NativeToolCatalog<Ctx>>> {
        Ok(Arc::new(crate::native_tool::NativeToolCatalog::default()))
    }

    /// Creates the [`ActiveAgents`] service, including the measured-headroom
    /// admission gate. The default builds the memory probe from the config
    /// (cgroup/process/override). The in-process test harness overrides this to
    /// inject a probe with a pinned limit and usage so the gate is deterministic
    /// and isolated from the shared test process's RSS.
    ///
    /// The file loader of the agent filesystems keeps the downloads of initial files from
    /// `initial_files_service`. On a Unix platform, the owner write bit of the file mode creation
    /// mask of the process is already clear when this method runs.
    async fn create_active_agents(
        &self,
        golem_config: &GolemConfig,
        initial_files_service: Arc<InitialAgentFilesService>,
        shutdown_token: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<Arc<ActiveAgents<Ctx>>> {
        Ok(Arc::new(
            ActiveAgents::<Ctx>::new(
                &golem_config.active_agents,
                &golem_config.memory,
                &golem_config.filesystem_storage,
                initial_files_service,
                &golem_config.agent_status_flush,
                shutdown_token,
            )
            .await?,
        ))
    }

    /// Takes the whole [`services::shutdown::Shutdown`] rather than just its
    /// token: the lease renewal loop has work to finish after the token trips
    /// (it deregisters), so it spawns through the tracker that `main` waits on.
    fn create_shard_manager_service(
        &self,
        shard_manager_client: Arc<dyn golem_service_base::clients::shard_manager::ShardManager>,
        shard_service: Arc<dyn ShardService>,
        shutdown: services::shutdown::Shutdown,
        golem_issuer: Arc<OnceLock<GolemIssuer>>,
    ) -> Arc<dyn ShardManagerService> {
        crate::services::shard_manager::GrpcShardManagerService::new(
            shard_manager_client,
            shard_service,
            shutdown,
            golem_issuer,
        )
    }

    /// Overridable so a test can watch or fake shard ownership. Everything that
    /// gates on ownership goes through this one service, including the periodic
    /// re-check a caller parked in `Worker::wait_for_invocation_result` runs.
    fn create_shard_service(&self) -> Arc<dyn ShardService> {
        Arc::new(ShardServiceDefault::new())
    }

    fn create_quota_service(
        &self,
        shard_manager_client: Arc<dyn golem_service_base::clients::shard_manager::ShardManager>,
        config: &QuotaServiceConfig,
        shutdown_token: tokio_util::sync::CancellationToken,
    ) -> Arc<dyn QuotaService> {
        let config = config.clone();
        Arc::new(LazyQuotaService::new(async move |endpoint| {
            let service: Arc<dyn QuotaService> = crate::services::quota::GrpcQuotaService::new(
                shard_manager_client,
                endpoint,
                config,
                shutdown_token,
            );
            service
        }))
    }

    fn create_environment_state_service(
        &self,
        config: &EnvironmentStateServiceConfig,
        registry_service: Arc<dyn RegistryService>,
    ) -> Arc<dyn EnvironmentStateService> {
        Arc::new(
            crate::services::environment_state::GrpcEnvironmentStateService::new(
                registry_service,
                config.cache_capacity,
                config.cache_ttl,
                config.cache_eviction_interval,
            ),
        )
    }

    fn create_component_service(
        &self,
        golem_config: &GolemConfig,
        registry_service: Arc<dyn RegistryService>,
        blob_storage: Arc<dyn BlobStorage>,
    ) -> Arc<dyn ComponentService> {
        crate::services::component::configured(
            &golem_config.component_cache,
            &golem_config.compiled_component_service,
            registry_service.clone(),
            blob_storage,
        )
    }

    fn create_card_service(
        &self,
        registry_service: Arc<dyn RegistryService>,
    ) -> Arc<dyn CardService> {
        Arc::new(CardServiceDefault::new(registry_service))
    }

    fn create_resource_limits(
        &self,
        golem_config: &GolemConfig,
        registry_service: Arc<dyn RegistryService>,
        shutdown_token: CancellationToken,
    ) -> Arc<dyn ResourceLimits> {
        crate::services::resource_limits::configured(
            &golem_config.resource_limits,
            golem_config.effective_resource_usage_metering(),
            registry_service.clone(),
            shutdown_token.clone(),
        )
    }

    fn create_worker_proxy(&self, golem_config: &GolemConfig) -> Arc<dyn WorkerProxy> {
        Arc::new(RemoteWorkerProxy::new(&golem_config.public_worker_api))
    }

    /// Wraps the key-value storage every service is built on, after the retry decorator has been
    /// applied. The default is the identity. The in-process test harness uses it to inject
    /// storage failures above the retry budget, standing in for an outage that outlived it.
    fn wrap_key_value_storage(
        &self,
        key_value_storage: Arc<dyn KeyValueStorage + Send + Sync>,
    ) -> Arc<dyn KeyValueStorage + Send + Sync> {
        key_value_storage
    }

    /// Wraps scheduler persistence after the configured backend has been constructed. The default
    /// is the identity; deterministic integration tests use this boundary to pause a real insert.
    fn wrap_scheduler_storage(
        &self,
        scheduler_storage: Arc<dyn SchedulerStorage + Send + Sync>,
    ) -> Arc<dyn SchedulerStorage + Send + Sync> {
        scheduler_storage
    }

    fn create_key_value_service(
        &self,
        key_value_storage: &Arc<dyn KeyValueStorage + Send + Sync>,
    ) -> Arc<dyn KeyValueService> {
        Arc::new(DefaultKeyValueService::new(key_value_storage.clone()))
    }

    /// Wraps the blob storage every service is built on. The default is the identity. The
    /// in-process test harness uses it to inject blob storage failures above the retry budget of
    /// the backend, standing in for an outage that outlived it.
    fn wrap_blob_storage(&self, blob_storage: Arc<dyn BlobStorage>) -> Arc<dyn BlobStorage> {
        blob_storage
    }

    /// Decorates the final oplog service before dependent services retain it. Worker metadata,
    /// enumeration, scheduling and executing workers must share the same service instance.
    fn wrap_oplog_service(&self, oplog_service: Arc<dyn OplogService>) -> Arc<dyn OplogService> {
        oplog_service
    }

    fn create_blob_store_service(
        &self,
        blob_storage: &Arc<dyn BlobStorage>,
    ) -> Arc<dyn BlobStoreService> {
        Arc::new(DefaultBlobStoreService::new(blob_storage.clone()))
    }

    fn create_additional_deps(&self, registry_service: Arc<dyn RegistryService>) -> Ctx::ExtraDeps;

    fn create_direct_invocation_auth_service(
        &self,
        registry_service: Arc<dyn RegistryService>,
        golem_config: &GolemConfig,
    ) -> Arc<dyn DirectInvocationAuthService> {
        Arc::new(DefaultDirectInvocationAuthService::new(
            registry_service,
            &golem_config.direct_invocation_auth_cache,
        ))
    }

    fn create_rdbms_service(
        &self,
        golem_config: &GolemConfig,
        _additional_deps: &Ctx::ExtraDeps,
    ) -> Arc<dyn RdbmsService> {
        Arc::new(rdbms::RdbmsServiceDefault::new(golem_config.rdbms))
    }

    fn wrap_rpc(
        &self,
        rpc: Arc<dyn crate::services::rpc::Rpc>,
    ) -> Arc<dyn crate::services::rpc::Rpc> {
        rpc
    }

    /// Gives a store of the filesystem snapshots that replaces the store that the configuration
    /// names. The default gives none.
    fn filesystem_snapshot_store(&self) -> Option<StoreSource> {
        None
    }

    fn wrap_worker_enumeration_service(
        &self,
        service: Arc<dyn WorkerEnumerationService>,
    ) -> Arc<dyn WorkerEnumerationService> {
        service
    }

    async fn create_services(
        &self,
        direct_invocation_auth_service: Arc<dyn DirectInvocationAuthService>,
        active_agents: Arc<ActiveAgents<Ctx>>,
        engine: Arc<Engine>,
        linker: Arc<Linker<Ctx>>,
        runtime: Handle,
        card_service: Arc<dyn CardService>,
        component_service: Arc<dyn ComponentService>,
        shard_manager_service: Arc<dyn ShardManagerService>,
        worker_service: Arc<dyn WorkerService>,
        worker_enumeration_service: Arc<dyn WorkerEnumerationService>,
        running_worker_enumeration_service: Arc<dyn RunningWorkerEnumerationService>,
        promise_service: Arc<dyn PromiseService>,
        golem_config: Arc<GolemConfig>,
        shard_service: Arc<dyn ShardService>,
        key_value_service: Arc<dyn KeyValueService>,
        blob_store_service: Arc<dyn BlobStoreService>,
        rdbms_service: Arc<dyn rdbms::RdbmsService>,
        worker_activator: Arc<dyn WorkerActivator<Ctx>>,
        oplog_service: Arc<dyn OplogService>,
        scheduler_service: Arc<dyn SchedulerService>,
        worker_proxy: Arc<dyn WorkerProxy>,
        events: Arc<Events>,
        file_loader: Arc<FileLoader>,
        oplog_processor_plugin: Arc<dyn OplogProcessorPlugin>,
        agent_types_service: Arc<dyn AgentTypesService>,
        environment_state_service: Arc<dyn EnvironmentStateService>,
        agent_filesystem_snapshots: Arc<AgentFilesystemSnapshots>,
        agent_webhooks_service: Arc<AgentWebhooksService>,
        resource_limits: Arc<dyn ResourceLimits>,
        quota_service: Arc<dyn QuotaService>,
        additional_deps: Ctx::ExtraDeps,
        shutdown_token: tokio_util::sync::CancellationToken,
        http_connection_pool: Option<wasmtime_wasi_http::HttpConnectionPool>,
        websocket_connection_pool: crate::durable_host::websocket::WebSocketConnectionPool,
        mcp_transport: Arc<services::mcp::McpTransport>,
        leak_sentinel: Arc<()>,
    ) -> anyhow::Result<All<Ctx>> {
        let native_tool_catalog = self.create_native_tool_catalog()?;
        let external_durable_streams = Arc::new(
            services::external_durable_stream::DefaultExternalDurableStreamService::new()?,
        );
        let worker_fork = Arc::new(DefaultWorkerFork::new(
            Arc::new(RemoteInvocationRpc::new(
                worker_proxy.clone(),
                shard_service.clone(),
            )),
            active_agents.clone(),
            engine.clone(),
            linker.clone(),
            runtime.clone(),
            card_service.clone(),
            component_service.clone(),
            shard_manager_service.clone(),
            quota_service.clone(),
            worker_service.clone(),
            worker_proxy.clone(),
            worker_enumeration_service.clone(),
            running_worker_enumeration_service.clone(),
            promise_service.clone(),
            golem_config.clone(),
            shard_service.clone(),
            key_value_service.clone(),
            blob_store_service.clone(),
            rdbms_service.clone(),
            oplog_service.clone(),
            scheduler_service.clone(),
            worker_activator.clone(),
            events.clone(),
            file_loader.clone(),
            oplog_processor_plugin.clone(),
            resource_limits.clone(),
            environment_state_service.clone(),
            agent_filesystem_snapshots.clone(),
            native_tool_catalog.clone(),
            agent_types_service.clone(),
            agent_webhooks_service.clone(),
            external_durable_streams.clone(),
            shutdown_token.clone(),
            http_connection_pool.clone(),
            websocket_connection_pool.clone(),
            mcp_transport.clone(),
            additional_deps.clone(),
            leak_sentinel.clone(),
        ));

        let rpc = Arc::new(DirectWorkerInvocationRpc::new(
            Arc::new(RemoteInvocationRpc::new(
                worker_proxy.clone(),
                shard_service.clone(),
            )),
            direct_invocation_auth_service,
            active_agents.clone(),
            engine.clone(),
            linker.clone(),
            runtime.clone(),
            card_service.clone(),
            component_service.clone(),
            worker_fork.clone(),
            worker_service.clone(),
            worker_enumeration_service.clone(),
            running_worker_enumeration_service.clone(),
            promise_service.clone(),
            golem_config.clone(),
            shard_service.clone(),
            shard_manager_service.clone(),
            quota_service.clone(),
            key_value_service.clone(),
            blob_store_service.clone(),
            rdbms_service.clone(),
            oplog_service.clone(),
            scheduler_service.clone(),
            worker_activator.clone(),
            events.clone(),
            file_loader.clone(),
            oplog_processor_plugin.clone(),
            resource_limits.clone(),
            shutdown_token.clone(),
            environment_state_service.clone(),
            agent_filesystem_snapshots.clone(),
            native_tool_catalog.clone(),
            agent_types_service.clone(),
            agent_webhooks_service.clone(),
            external_durable_streams.clone(),
            http_connection_pool.clone(),
            websocket_connection_pool.clone(),
            mcp_transport.clone(),
            additional_deps.clone(),
            leak_sentinel.clone(),
        ));
        let rpc = self.wrap_rpc(rpc);

        Ok(All::new(
            active_agents,
            agent_types_service,
            agent_webhooks_service,
            external_durable_streams,
            card_service,
            engine,
            linker,
            runtime.clone(),
            component_service,
            shard_manager_service,
            quota_service,
            worker_fork,
            worker_service,
            worker_enumeration_service,
            running_worker_enumeration_service,
            promise_service.clone(),
            golem_config.clone(),
            shard_service,
            key_value_service,
            blob_store_service,
            rdbms_service.clone(),
            oplog_service,
            rpc,
            scheduler_service,
            worker_activator.clone(),
            worker_proxy.clone(),
            events.clone(),
            file_loader.clone(),
            oplog_processor_plugin.clone(),
            resource_limits,
            shutdown_token,
            http_connection_pool,
            websocket_connection_pool.clone(),
            mcp_transport,
            environment_state_service.clone(),
            agent_filesystem_snapshots.clone(),
            native_tool_catalog,
            additional_deps,
            leak_sentinel,
        ))
    }

    /// This method is responsible for linking all the host function implementations the worker
    /// executor supports.
    fn create_wasmtime_linker(&self, engine: &Engine) -> anyhow::Result<Linker<Ctx>> {
        let mut linker = create_linker(engine, DurableWorkerCtxView::durable_ctx_mut)?;
        crate::preview2::golem_api_1_x::host::add_to_linker::<_, HasSelf<DurableWorkerCtx<Ctx>>>(
            &mut linker,
            DurableWorkerCtxView::durable_ctx_mut,
        )?;
        crate::preview2::golem_api_1_x::retry::add_to_linker::<_, HasSelf<DurableWorkerCtx<Ctx>>>(
            &mut linker,
            DurableWorkerCtxView::durable_ctx_mut,
        )?;
        crate::preview2::golem_api_1_x::retry_scope::add_to_linker::<
            _,
            HasSelf<DurableWorkerCtx<Ctx>>,
        >(&mut linker, DurableWorkerCtxView::durable_ctx_mut)?;
        crate::preview2::golem_api_1_x::oplog::add_to_linker::<_, HasSelf<DurableWorkerCtx<Ctx>>>(
            &mut linker,
            DurableWorkerCtxView::durable_ctx_mut,
        )?;
        crate::preview2::golem_api_1_x::context::add_to_linker::<_, HasSelf<DurableWorkerCtx<Ctx>>>(
            &mut linker,
            DurableWorkerCtxView::durable_ctx_mut,
        )?;
        crate::preview2::golem_durability::durability::add_to_linker::<
            _,
            HasSelf<DurableWorkerCtx<Ctx>>,
        >(&mut linker, DurableWorkerCtxView::durable_ctx_mut)?;
        crate::preview2::golem::agent::host::add_to_linker::<_, HasSelf<DurableWorkerCtx<Ctx>>>(
            &mut linker,
            DurableWorkerCtxView::durable_ctx_mut,
        )?;
        crate::preview2::golem::agent::durable_streams::add_to_linker::<
            _,
            HasSelf<DurableWorkerCtx<Ctx>>,
        >(&mut linker, DurableWorkerCtxView::durable_ctx_mut)?;
        crate::preview2::golem::agent::invocation_context::add_to_linker::<
            _,
            HasSelf<DurableWorkerCtx<Ctx>>,
        >(&mut linker, DurableWorkerCtxView::durable_ctx_mut)?;
        crate::preview2::golem::tool::host::add_to_linker::<_, HasSelf<DurableWorkerCtx<Ctx>>>(
            &mut linker,
            DurableWorkerCtxView::durable_ctx_mut,
        )?;
        crate::durable_host::tool::add_common_to_linker(
            &mut linker,
            DurableWorkerCtxView::durable_ctx_mut,
        )?;
        crate::preview2::golem::permissions::types::add_to_linker::<
            _,
            HasSelf<DurableWorkerCtx<Ctx>>,
        >(&mut linker, DurableWorkerCtxView::durable_ctx_mut)?;
        crate::preview2::golem::permissions::inspect::add_to_linker::<
            _,
            HasSelf<DurableWorkerCtx<Ctx>>,
        >(&mut linker, DurableWorkerCtxView::durable_ctx_mut)?;
        crate::preview2::golem::permissions::derive::add_to_linker::<
            _,
            HasSelf<DurableWorkerCtx<Ctx>>,
        >(&mut linker, DurableWorkerCtxView::durable_ctx_mut)?;
        crate::preview2::golem::permissions::revoke::add_to_linker::<
            _,
            HasSelf<DurableWorkerCtx<Ctx>>,
        >(&mut linker, DurableWorkerCtxView::durable_ctx_mut)?;
        crate::preview2::golem::permissions::wallet::add_to_linker::<
            _,
            HasSelf<DurableWorkerCtx<Ctx>>,
        >(&mut linker, DurableWorkerCtxView::durable_ctx_mut)?;
        crate::preview2::golem::permissions::kernel_introspection::add_to_linker::<
            _,
            HasSelf<DurableWorkerCtx<Ctx>>,
        >(&mut linker, DurableWorkerCtxView::durable_ctx_mut)?;
        golem_schema::schema::wit::wire::add_to_linker::<
            _,
            durable_host::schema_value_stream::CoreTypesHost<Ctx>,
        >(&mut linker, DurableWorkerCtxView::durable_ctx_mut)?;
        Ok(linker)
    }
}

async fn create_worker_executor_impl<
    Ctx: WorkerCtx,
    BootstrapImpl: Bootstrap<Ctx> + ?Sized + Send + Sync,
>(
    golem_config: GolemConfig,
    bootstrap: &BootstrapImpl,
    runtime: Handle,
    lazy_worker_activator: &Arc<LazyWorkerActivator<Ctx>>,
    shutdown: services::shutdown::Shutdown,
    join_set: &mut JoinSet<Result<(), anyhow::Error>>,
) -> Result<(All<Ctx>, EpochTicker, Arc<dyn RegistryService>), anyhow::Error> {
    let shutdown_token = shutdown.token();
    let (redis, sqlite, key_value_storage): (
        Option<RedisPool>,
        Option<SqlitePool>,
        Arc<dyn KeyValueStorage + Send + Sync>,
    ) = match &golem_config.key_value_storage {
        KeyValueStorageConfig::Redis(redis) => {
            let pool = RedisPool::configured(redis)
                .await
                .map_err(|err| anyhow!(err))?;
            let key_value_storage: Arc<dyn KeyValueStorage + Send + Sync> =
                Arc::new(RedisKeyValueStorage::new(pool.clone()));
            (Some(pool), None, key_value_storage)
        }
        KeyValueStorageConfig::Postgres(postgres) => {
            let kv = PostgresKeyValueStorage::configured(postgres)
                .await
                .map_err(|err| anyhow!(err))?;
            let kv_metrics = kv.clone();
            join_set.spawn(async move { kv_metrics.run_metrics_loop("key_value_storage").await });
            let key_value_storage: Arc<dyn KeyValueStorage + Send + Sync> = Arc::new(kv);
            (None, None, key_value_storage)
        }
        KeyValueStorageConfig::NamespaceRouted(namespace_routed) => {
            let (cache_redis, cache_sqlite, cache_storage) = build_inner_key_value_storage(
                &namespace_routed.cache,
                "key_value_storage_cache",
                join_set,
            )
            .await?;
            let (persistent_redis, persistent_sqlite, persistent_storage) =
                build_inner_key_value_storage(
                    &namespace_routed.persistent,
                    "key_value_storage_persistent",
                    join_set,
                )
                .await?;

            let key_value_storage: Arc<dyn KeyValueStorage + Send + Sync> = Arc::new(
                NamespaceRoutedKeyValueStorage::new(cache_storage, persistent_storage),
            );

            (
                cache_redis.or(persistent_redis),
                cache_sqlite.or(persistent_sqlite),
                key_value_storage,
            )
        }
        KeyValueStorageConfig::InMemory(_) => {
            (None, None, Arc::new(InMemoryKeyValueStorage::new()))
        }
        KeyValueStorageConfig::Sqlite(sqlite) => {
            let storage = SqliteKeyValueStorage::configured(sqlite)
                .await
                .map_err(|err| anyhow!(err))?;
            let pool = storage.pool();
            let key_value_storage: Arc<dyn KeyValueStorage + Send + Sync> = Arc::new(storage);
            (None, Some(pool), key_value_storage)
        }
        KeyValueStorageConfig::MultiSqlite(multi_sqlite) => {
            let key_value_storage: Arc<dyn KeyValueStorage + Send + Sync> =
                Arc::new(MultiSqliteKeyValueStorage::new(
                    &multi_sqlite.root_dir,
                    multi_sqlite.max_connections,
                    multi_sqlite.foreign_keys,
                ));
            (None, None, key_value_storage)
        }
    };

    // Applied outermost, above the namespace router, so every backend - and every namespace - gets
    // the identical retry policy for transient failures.
    let key_value_storage: Arc<dyn KeyValueStorage + Send + Sync> = bootstrap
        .wrap_key_value_storage(Arc::new(RetryingKeyValueStorage::new(
            key_value_storage,
            golem_config.key_value_storage_retry.clone(),
        )));

    let scheduler_storage = bootstrap
        .wrap_scheduler_storage(build_scheduler_storage(&golem_config.scheduler_storage).await?);

    let indexed_storage: Arc<dyn IndexedStorage + Send + Sync> = match &golem_config.indexed_storage
    {
        IndexedStorageConfig::KVStoreRedis(_) => {
            let redis = redis
                .expect("Redis must be configured as key-value storage when using KVStoreRedis");
            Arc::new(RedisIndexedStorage::new(redis.clone()))
        }
        IndexedStorageConfig::Redis(redis) => {
            let pool = RedisPool::configured(redis).await?;
            Arc::new(RedisIndexedStorage::new(pool.clone()))
        }
        IndexedStorageConfig::Postgres(postgres) => {
            let is = PostgresIndexedStorage::configured(postgres)
                .await
                .map_err(|err| anyhow!(err))?;
            let is_metrics = is.clone();
            join_set.spawn(async move { is_metrics.run_metrics_loop().await });
            Arc::new(is)
        }
        IndexedStorageConfig::KVStoreSqlite(_) => {
            let kv_sqlite_config = match &golem_config.key_value_storage {
                KeyValueStorageConfig::Sqlite(sqlite_config) => sqlite_config,
                _ => panic!(
                    "Invalid configuration: sqlite must be used as key-value storage when using KVStoreSqlite"
                ),
            };
            // The indexed storage uses its own SQLite DB file, disjoint from the
            // key-value storage's one, so each module has an independent
            // `_sqlx_migrations` table.
            let indexed_sqlite_config = derive_disjoint_sqlite_config(kv_sqlite_config, "indexed");
            Arc::new(
                SqliteIndexedStorage::configured(&indexed_sqlite_config)
                    .await
                    .map_err(|err| anyhow!(err))?,
            )
        }
        IndexedStorageConfig::KVStoreMultiSqlite(_) => match &golem_config.key_value_storage {
            KeyValueStorageConfig::MultiSqlite(multi_sqlite) => {
                Arc::new(MultiSqliteIndexedStorage::new(
                    &multi_sqlite.root_dir,
                    multi_sqlite.max_connections,
                    multi_sqlite.foreign_keys,
                ))
            }
            _ => panic!(
                "Invalid configuration: multi-sqlite must be used as key-value storage when using KVStoreMultiSqlite"
            ),
        },
        IndexedStorageConfig::Sqlite(sqlite) => Arc::new(
            SqliteIndexedStorage::configured(sqlite)
                .await
                .map_err(|err| anyhow!(err))?,
        ),
        IndexedStorageConfig::MultiSqlite(multi_sqlite) => {
            Arc::new(MultiSqliteIndexedStorage::new(
                &multi_sqlite.root_dir,
                multi_sqlite.max_connections,
                multi_sqlite.foreign_keys,
            ))
        }
        IndexedStorageConfig::InMemory(_) => {
            Arc::new(storage::indexed::memory::InMemoryIndexedStorage::new())
        }
    };

    let blob_storage: Arc<dyn BlobStorage> = match &golem_config.blob_storage {
        BlobStorageConfig::S3(config) => Arc::new(S3BlobStorage::new(config.clone()).await),
        BlobStorageConfig::LocalFileSystem(config) => Arc::new(
            golem_service_base::storage::blob::fs::FileSystemBlobStorage::new(&config.root)
                .await
                .map_err(|err| anyhow!(err))?,
        ),
        BlobStorageConfig::KVStoreSqlite(_) => {
            let sqlite = sqlite
                .expect("Sqlite must be configured as key-value storage when using KVStoreSqlite");
            Arc::new(
                SqliteBlobStorage::new(sqlite.clone())
                    .await
                    .map_err(|err| anyhow!(err))?,
            )
        }
        BlobStorageConfig::Sqlite(sqlite) => {
            let pool = SqlitePool::configured(sqlite)
                .await
                .map_err(|err| anyhow!(err))?;
            Arc::new(
                SqliteBlobStorage::new(pool.clone())
                    .await
                    .map_err(|err| anyhow!(err))?,
            )
        }
        BlobStorageConfig::InMemory(_) => {
            Arc::new(golem_service_base::storage::blob::memory::InMemoryBlobStorage::new())
        }
    };
    let blob_storage = bootstrap.wrap_blob_storage(blob_storage);

    let initial_files_service = Arc::new(InitialAgentFilesService::new(blob_storage.clone()));

    let registry_service = Arc::new(GrpcRegistryService::new(&golem_config.registry_service));

    let component_service = bootstrap.create_component_service(
        &golem_config,
        registry_service.clone(),
        blob_storage.clone(),
    );
    let card_service = bootstrap.create_card_service(registry_service.clone());

    let environment_state_service = bootstrap.create_environment_state_service(
        &golem_config.environment_state_service,
        registry_service.clone(),
    );

    let agent_webhooks_service = Arc::new(AgentWebhooksService::new(
        environment_state_service.clone(),
        golem_config
            .agent_webhooks_service
            .use_https_for_webhook_url,
        golem_config.agent_webhooks_service.hmac_key.0.clone(),
    ));

    let agent_type_service = services::agent_types::configured(
        &golem_config.agent_types_service,
        component_service.clone(),
        registry_service.clone(),
    );

    let http_connection_pool = match &golem_config.http_client {
        HttpClientConfig::Enabled(config) => Some(wasmtime_wasi_http::HttpConnectionPool::new(
            wasmtime_wasi_http::HttpConnectionPoolConfig {
                max_idle_per_host: config.max_idle_per_host,
                idle_timeout: config.idle_timeout,
                connect_timeout: config.connect_timeout,
                max_connections_per_host: config.max_connections_per_host,
                max_total_connections: config.max_total_connections,
                max_host_entries: config.max_host_entries,
            },
        )),
        HttpClientConfig::Disabled(_) => None,
    };
    let websocket_connection_pool = crate::durable_host::websocket::WebSocketConnectionPool::new(
        golem_config.max_websocket_connections,
    );
    let mcp_transport = Arc::new(services::mcp::McpTransport::new(
        golem_config.mcp_transport,
    )?);
    let golem_config = Arc::new(golem_config);

    let shard_service = bootstrap.create_shard_service();

    let mut oplog_archives: Vec<Arc<dyn OplogArchiveService>> = Vec::new();
    for idx in 1..golem_config.oplog.indexed_storage_layers {
        let svc: Arc<dyn OplogArchiveService> = Arc::new(CompressedOplogArchiveService::new(
            indexed_storage.clone(),
            idx,
            golem_config.indexed_storage_retry.clone(),
        ));
        oplog_archives.push(svc);
    }
    for idx in 0..golem_config.oplog.blob_storage_layers {
        let svc: Arc<dyn OplogArchiveService> = Arc::new(BlobOplogArchiveService::new(
            blob_storage.clone(),
            indexed_storage.clone(),
            idx,
            golem_config.indexed_storage_retry.clone(),
        ));
        oplog_archives.push(svc);
    }
    // The sweeper is built further down, once the worker activator exists.
    let sweep_archives = oplog_archives.clone();
    let oplog_archives = NEVec::try_from_vec(oplog_archives);

    // Built once for both shapes, so neither can be left without the observer: without it a
    // refused write never reaches the shard manager, and a manager whose state lost history goes
    // on minting below the oplog rows that refuse it.
    let primary_oplog_service = PrimaryOplogService::new(
        indexed_storage.clone(),
        blob_storage.clone(),
        golem_config.oplog.max_operations_before_commit,
        golem_config.oplog.max_operations_before_commit_ephemeral,
        golem_config.oplog.max_payload_size,
        golem_config.oplog.max_retained_auto_commit_batches,
        golem_config.indexed_storage_retry.clone(),
    )
    .await;

    let base_oplog_service: Arc<dyn OplogService> = match oplog_archives {
        None => Arc::new(primary_oplog_service),
        Some(oplog_archives) => {
            let primary = Arc::new(primary_oplog_service);

            Arc::new(MultiLayerOplogService::new(
                primary,
                oplog_archives,
                golem_config.oplog.entry_count_limit,
                golem_config.oplog.max_operations_before_commit_ephemeral,
            ))
        }
    };

    let active_agents = start_active_agents(
        bootstrap,
        &golem_config,
        initial_files_service.clone(),
        shutdown_token.clone(),
    )
    .await?;

    services::resource_usage_metering::check_filesystem_metering(
        golem_config.resource_usage_metering,
        active_agents.agent_filesystems().agent_accounting(),
    )
    .map_err(|error| anyhow!(error))?;

    let file_loader = active_agents.agent_filesystems().file_loader();

    let running_worker_enumeration_service = Arc::new(RunningWorkerEnumerationServiceDefault::new(
        active_agents.clone(),
    ));

    let shard_manager_client: Arc<dyn golem_service_base::clients::shard_manager::ShardManager> =
        Arc::new(
            golem_service_base::clients::shard_manager::GrpcShardManager::new(
                &golem_config.shard_manager,
            ),
        );

    let shard_manager_service = bootstrap.create_shard_manager_service(
        shard_manager_client.clone(),
        shard_service.clone(),
        shutdown.clone(),
        golem_config.golem_issuer.clone(),
    );
    join_set.spawn({
        let service = shard_manager_service.clone();
        let shutdown = shutdown.clone();
        async move {
            let token = shutdown.token();
            tokio::select! {
                biased;
                error = service.registration_failure() => {
                    shutdown.cancel_and_wait_for_tracked(SHUTDOWN_GRACE).await;
                    Err(anyhow!(error))
                }
                _ = token.cancelled() => Ok(()),
            }
        }
    });

    let quota_service = bootstrap.create_quota_service(
        shard_manager_client,
        &golem_config.quota_service,
        shutdown_token.clone(),
    );

    let config =
        golem_common::wasmtime_config::create_wasmtime_config(golem_config.engine.enable_fs_cache);
    let engine = Arc::new(Engine::new(&config)?);
    let linker = bootstrap.create_wasmtime_linker(&engine)?;

    let engine_ref: Arc<Engine> = engine.clone();

    let epoch = EpochTicker::start(golem_config.limits.epoch_interval, move || {
        engine_ref.increment_epoch()
    });

    let linker = Arc::new(linker);

    let key_value_service = bootstrap.create_key_value_service(&key_value_storage);

    let blob_store_service = bootstrap.create_blob_store_service(&blob_storage);

    let worker_proxy = bootstrap.create_worker_proxy(&golem_config);

    let events = Arc::new(Events::new(
        golem_config.limits.invocation_result_broadcast_capacity,
    ));

    let oplog_processor_plugin = Arc::new(PerExecutorOplogProcessorPlugin::new(
        component_service.clone(),
        shard_service.clone(),
        lazy_worker_activator.clone(),
        worker_proxy.clone(),
        golem_config.golem_issuer.clone(),
    ));

    let resource_limits = bootstrap.create_resource_limits(
        &golem_config,
        registry_service.clone(),
        shutdown_token.clone(),
    );

    let forwarding_oplog_service: Arc<dyn OplogService> = Arc::new(ForwardingOplogService::new(
        base_oplog_service,
        oplog_processor_plugin.clone(),
        component_service.clone(),
        golem_config.oplog.plugin_max_commit_count,
        golem_config.oplog.plugin_max_elapsed_time,
    ));

    let oplog_service: Arc<dyn OplogService> = if golem_config.oplog.oplog_rate_limit_enabled {
        Arc::new(RateLimitedOplogService::new(
            forwarding_oplog_service,
            resource_limits.clone(),
        ))
    } else {
        forwarding_oplog_service
    };
    let oplog_service = bootstrap.wrap_oplog_service(oplog_service);

    let worker_service = Arc::new(DefaultWorkerService::new(
        key_value_storage.clone(),
        shard_service.clone(),
        oplog_service.clone(),
        component_service.clone(),
        golem_config.clone(),
    ));
    let worker_enumeration_service =
        bootstrap.wrap_worker_enumeration_service(Arc::new(DefaultWorkerEnumerationService::new(
            worker_service.clone(),
            oplog_service.clone(),
            component_service.clone(),
            golem_config.clone(),
        )));

    let promise_service = Arc::new(LazyPromiseService::new());

    let scheduler_service = SchedulerServiceDefault::new(
        scheduler_storage,
        shard_service.clone(),
        Arc::new(lazy_worker_activator.clone() as Arc<dyn WorkerActivator<Ctx>>),
        oplog_service.clone(),
        golem_config.scheduler.refresh_interval,
        golem_config.scheduler.claim_batch_size,
        golem_config.scheduler.lease_ttl,
        golem_config.scheduler.max_batches_per_tick,
        golem_config.scheduler_storage_retry.clone(),
        golem_config.scheduler.max_concurrent_action_processing,
        shutdown_token.clone(),
    );

    // Tracked by `shutdown` rather than the join set, so on termination the sweeper gets
    // `SHUTDOWN_GRACE` to finish the archive step it is in before the join set is aborted.
    let oplog_sweeper = OplogSweeper::over_layers(
        golem_config.oplog.sweep.clone(),
        indexed_storage.clone(),
        &sweep_archives,
        shard_service.clone(),
        Arc::new(lazy_worker_activator.clone() as Arc<dyn WorkerActivator<Ctx>>),
    );
    shutdown.spawn({
        let shutdown_token = shutdown_token.clone();
        async move {
            oplog_sweeper.run(shutdown_token).await;
        }
    });

    let additional_deps = bootstrap.create_additional_deps(registry_service.clone());

    let agent_filesystem_snapshots = bind_agent_filesystem_snapshots(
        &golem_config,
        bootstrap.filesystem_snapshot_store(),
        blob_storage.clone(),
        &active_agents,
        &shutdown,
    )?;

    let direct_invocation_auth_service =
        bootstrap.create_direct_invocation_auth_service(registry_service.clone(), &golem_config);

    let rdbms_service = bootstrap.create_rdbms_service(&golem_config, &additional_deps);

    let leak_sentinel = Arc::new(());

    let all = bootstrap
        .create_services(
            direct_invocation_auth_service,
            active_agents,
            engine,
            linker,
            runtime.clone(),
            card_service,
            component_service,
            shard_manager_service,
            worker_service,
            worker_enumeration_service,
            running_worker_enumeration_service,
            promise_service.clone(),
            golem_config.clone(),
            shard_service,
            key_value_service,
            blob_store_service,
            rdbms_service,
            lazy_worker_activator.clone(),
            oplog_service,
            scheduler_service,
            worker_proxy,
            events,
            file_loader,
            oplog_processor_plugin,
            agent_type_service,
            environment_state_service,
            agent_filesystem_snapshots,
            agent_webhooks_service,
            resource_limits,
            quota_service,
            additional_deps,
            shutdown_token,
            http_connection_pool,
            websocket_connection_pool,
            mcp_transport,
            leak_sentinel,
        )
        .await?;

    let promise_worker_access = Arc::new(DefaultPromiseWorkerAccess::new(
        all.component_service(),
        all.worker_service(),
        all.active_agents(),
        all.oplog_service(),
        all.config(),
        all.worker_activator(),
    ));

    promise_service
        .set_implementation(DefaultPromiseService::new(
            key_value_storage.clone(),
            promise_worker_access,
        ))
        .await;

    Ok((all, epoch, registry_service))
}

/// Derives a `DbSqliteConfig` for a module that should live in a separate
/// SQLite DB file next to a base one (used by `KVStoreSqlite` to give the
/// indexed storage its own DB and migration table).
///
/// Public so test utilities can open the same file an executor uses without copying the naming
/// rule.
#[doc(hidden)]
pub fn derive_disjoint_sqlite_config(base: &DbSqliteConfig, suffix: &str) -> DbSqliteConfig {
    let database = match base.database.strip_suffix(".db") {
        Some(stem) => format!("{stem}-{suffix}.db"),
        None => format!("{}-{suffix}", base.database),
    };
    DbSqliteConfig {
        database,
        max_connections: base.max_connections,
        foreign_keys: base.foreign_keys,
    }
}

async fn build_scheduler_storage(
    config: &SchedulerStorageConfig,
) -> Result<Arc<dyn SchedulerStorage + Send + Sync>, anyhow::Error> {
    match config {
        SchedulerStorageConfig::Postgres(postgres) => Ok(Arc::new(
            PostgresSchedulerStorage::configured(postgres)
                .await
                .map_err(|err| anyhow!(err))?,
        )),
        SchedulerStorageConfig::Sqlite(sqlite) => Ok(Arc::new(
            SqliteSchedulerStorage::configured(sqlite)
                .await
                .map_err(|err| anyhow!(err))?,
        )),
        SchedulerStorageConfig::InMemory(_) => Ok(Arc::new(InMemorySchedulerStorage::new())),
    }
}

/// Runs the worker executor
pub async fn bootstrap_and_run_worker_executor<
    Ctx: WorkerCtx,
    BootstrapImpl: Bootstrap<Ctx> + ?Sized + Send + Sync,
>(
    bootstrap: &BootstrapImpl,
    mut golem_config: GolemConfig,
    prometheus_registry: Registry,
    runtime: Handle,
    join_set: &mut JoinSet<Result<(), anyhow::Error>>,
    start_registry_invalidation_handler: bool,
) -> anyhow::Result<RunDetails> {
    debug!("Initializing worker executor");
    golem_config.validate()?;
    // The agent socket policy refuses connects to these ports. They are bound before any agent
    // runs, so the configuration carries the bound ports also when it asks for port 0.
    let grpc_listener = golem_service_base::net::bind_tcp_listener(golem_config.grpc_addr())?;
    golem_config.grpc.port = grpc_listener.local_addr()?.port();
    let http_listener = golem_service_base::net::bind_tcp_listener(golem_config.http_addr())?;
    golem_config.http_port = http_listener.local_addr()?.port();

    let memory_snapshot = crate::services::active_agents::memory_probe::default_probe(
        golem_config.memory.system_memory_override,
    )
    .snapshot();
    let total_system_memory = memory_snapshot.limit_bytes;
    let used_system_memory = memory_snapshot.current_bytes;
    let worker_memory =
        (total_system_memory as f64 * golem_config.memory.worker_memory_ratio) as u64;
    info!(
        "Measured memory limit: {}, Currently used: {}, Usable for workers: {}",
        ISizeFormatter::new(total_system_memory, BINARY),
        ISizeFormatter::new(used_system_memory, BINARY),
        ISizeFormatter::new(worker_memory, BINARY)
    );

    let lazy_worker_activator = Arc::new(LazyWorkerActivator::new());
    let shutdown = services::shutdown::Shutdown::new();
    // The guard handles cancellation of this future. Error paths must signal before awaiting cleanup.
    let cancel_failed_bootstrap = shutdown.token().drop_guard();

    let created = create_worker_executor_impl::<Ctx, BootstrapImpl>(
        golem_config.clone(),
        bootstrap,
        runtime.clone(),
        &lazy_worker_activator,
        shutdown.clone(),
        join_set,
    )
    .await;
    let (worker_executor_impl, epoch, registry_service) = match created {
        Ok(created) => created,
        Err(error) => {
            shutdown.cancel_and_wait_for_tracked(SHUTDOWN_GRACE).await;
            return Err(error);
        }
    };

    if start_registry_invalidation_handler {
        let registry_service = registry_service.clone();
        let active_agents = worker_executor_impl.active_agents();
        let card_service = worker_executor_impl.card_service();
        let component_service = worker_executor_impl.component_service();
        let environment_state_service = worker_executor_impl.environment_state_service();
        let agent_types_service = worker_executor_impl.agent_types();
        let shutdown_token = shutdown.token();
        join_set.spawn(async move {
            WorkerExecutorRegistryInvalidationHandler::run(
                registry_service,
                active_agents,
                card_service,
                component_service,
                environment_state_service,
                agent_types_service,
                shutdown_token,
            )
            .await;
            Ok(())
        });
    };

    let leak_detector = worker_executor_impl.leak_detector();
    let invocation_loops = worker_executor_impl.active_agents().invocation_loops();
    let mut run_details = RunDetails {
        http_port: 0,
        grpc_port: 0,
        _epoch: epoch,
        shutdown,
        leak_detector,
        invocation_loops,
    };
    worker_executor_impl
        .active_agents()
        .agent_filesystems()
        .track_shutdown(
            &run_details.shutdown,
            run_details.invocation_loops.clone(),
            worker_executor_impl.agent_filesystem_snapshots(),
        );
    bootstrap.capture_services(&worker_executor_impl);

    crate::metrics::runtime::install_runtime_metrics(
        runtime.clone(),
        golem_config.runtime_metrics_sampling_interval,
        join_set,
    );

    let started: Result<(), anyhow::Error> = async {
        run_details.grpc_port = run_grpc_server(
            worker_executor_impl,
            lazy_worker_activator,
            grpc_listener,
            join_set,
        )
        .await?;

        run_details.http_port =
            golem_service_base::observability::start_health_and_metrics_server_on(
                http_listener,
                prometheus_registry,
                "Worker executor is running",
                join_set,
            )?;
        Ok(())
    }
    .await;
    if let Err(error) = started {
        run_details
            .shutdown
            .cancel_and_wait_for_tracked(SHUTDOWN_GRACE)
            .await;
        return Err(error);
    }

    cancel_failed_bootstrap.disarm();
    Ok(run_details)
}

pub async fn run_grpc_server<Ctx: WorkerCtx>(
    service_dependencies: All<Ctx>,
    lazy_worker_activator: Arc<LazyWorkerActivator<Ctx>>,
    listener: tokio::net::TcpListener,
    join_set: &mut JoinSet<Result<(), anyhow::Error>>,
) -> anyhow::Result<u16> {
    let golem_config = service_dependencies.config();
    let (health_reporter, health_service) = tonic_health::server::health_reporter();
    health_reporter
        .set_serving::<WorkerExecutorServer<WorkerExecutorImpl<Ctx, All<Ctx>>>>()
        .await;

    let reflection_service = tonic_reflection::server::Builder::configure()
        .register_encoded_file_descriptor_set(proto::FILE_DESCRIPTOR_SET)
        .build_v1()?;

    let grpc_port = listener.local_addr()?.port();
    let endpoint = ExecutorEndpoint {
        port: grpc_port,
        advertised_ip: golem_config.grpc.advertised_ip,
    };

    service_dependencies
        .quota_service()
        .initialize(endpoint)
        .await;

    // The start of the service recovers the agents, and its future is large. It lives on the
    // heap, so the stack of the caller stays small.
    let worker_impl = Box::pin(WorkerExecutorImpl::<Ctx, All<Ctx>>::new(
        service_dependencies,
        lazy_worker_activator,
        endpoint,
    ))
    .await?;

    let service = WorkerExecutorServer::new(worker_impl)
        .accept_compressed(CompressionEncoding::Gzip)
        .send_compressed(CompressionEncoding::Gzip)
        .max_decoding_message_size(golem_config.grpc.max_message_size)
        .max_encoding_message_size(golem_config.grpc.max_message_size);

    join_set.spawn({
        let tls = GrpcServerTls::from_config(&golem_config.grpc.tls, "grpc server")?;
        let server = Server::builder();

        server
            .layer(middleware::server::OtelGrpcLayer::default().filter(filters::reject_healthcheck))
            .max_concurrent_streams(Some(golem_config.limits.max_concurrent_streams))
            .add_service(reflection_service)
            .add_service(service)
            .add_service(health_service)
            // Custom incoming streams bypass Server's TCP_NODELAY default. Streaming replies
            // must not wait for a delayed ACK between the acceptance and the invocation result.
            .serve_with_incoming(GrpcServerTls::incoming(
                tls.as_ref(),
                TcpIncoming::from(listener).with_nodelay(Some(true)),
            ))
            .map_err(anyhow::Error::from)
            .in_current_span()
    });

    info!("Started worker service on ports: grpc: {grpc_port}");

    Ok(grpc_port)
}

async fn build_inner_key_value_storage(
    config: &KeyValueStorageInnerConfig,
    svc_name: &'static str,
    join_set: &mut JoinSet<Result<(), anyhow::Error>>,
) -> Result<
    (
        Option<RedisPool>,
        Option<SqlitePool>,
        Arc<dyn KeyValueStorage + Send + Sync>,
    ),
    anyhow::Error,
> {
    match config {
        KeyValueStorageInnerConfig::Redis(redis) => {
            let pool = RedisPool::configured(redis)
                .await
                .map_err(|err| anyhow!(err))?;
            let key_value_storage: Arc<dyn KeyValueStorage + Send + Sync> =
                Arc::new(RedisKeyValueStorage::new(pool.clone()));
            Ok((Some(pool), None, key_value_storage))
        }
        KeyValueStorageInnerConfig::Postgres(postgres) => {
            let kv = PostgresKeyValueStorage::configured(postgres)
                .await
                .map_err(|err| anyhow!(err))?;
            let kv_metrics = kv.clone();
            join_set.spawn(async move { kv_metrics.run_metrics_loop(svc_name).await });
            let key_value_storage: Arc<dyn KeyValueStorage + Send + Sync> = Arc::new(kv);
            Ok((None, None, key_value_storage))
        }
        KeyValueStorageInnerConfig::InMemory(_) => {
            let key_value_storage: Arc<dyn KeyValueStorage + Send + Sync> =
                Arc::new(InMemoryKeyValueStorage::new());
            Ok((None, None, key_value_storage))
        }
        KeyValueStorageInnerConfig::Sqlite(sqlite) => {
            let storage = SqliteKeyValueStorage::configured(sqlite)
                .await
                .map_err(|err| anyhow!(err))?;
            let pool = storage.pool();
            let key_value_storage: Arc<dyn KeyValueStorage + Send + Sync> = Arc::new(storage);
            Ok((None, Some(pool), key_value_storage))
        }
        KeyValueStorageInnerConfig::MultiSqlite(multi_sqlite) => {
            let key_value_storage: Arc<dyn KeyValueStorage + Send + Sync> =
                Arc::new(MultiSqliteKeyValueStorage::new(
                    &multi_sqlite.root_dir,
                    multi_sqlite.max_connections,
                    multi_sqlite.foreign_keys,
                ));
            Ok((None, None, key_value_storage))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::golem_config::{
        FilesystemStorageMode, IndexedStorageInMemoryConfig, KeyValueStorageInMemoryConfig,
        SchedulerStorageInMemoryConfig,
    };
    use crate::services::shard_manager::ShardManagerServiceSingleShard;
    use crate::services::{HasShardManagerService, NoAdditionalDeps};
    use crate::workerctx::default::Context;
    use golem_api_grpc::proto::golem::shardmanager::v1 as shard_proto;
    use prost::Message;
    use std::sync::Mutex;
    use std::time::Duration;
    use test_r::test;

    #[derive(Default)]
    struct RegistrationBootstrap {
        single_shard: bool,
        services: Mutex<Option<All<Context>>>,
    }

    #[async_trait]
    impl Bootstrap<Context> for RegistrationBootstrap {
        fn create_additional_deps(
            &self,
            _registry_service: Arc<dyn RegistryService>,
        ) -> NoAdditionalDeps {
            NoAdditionalDeps::new()
        }

        fn create_shard_manager_service(
            &self,
            client: Arc<dyn golem_service_base::clients::shard_manager::ShardManager>,
            shards: Arc<dyn ShardService>,
            shutdown: services::shutdown::Shutdown,
            issuer: Arc<OnceLock<GolemIssuer>>,
        ) -> Arc<dyn ShardManagerService> {
            if self.single_shard {
                Arc::new(ShardManagerServiceSingleShard)
            } else {
                services::shard_manager::GrpcShardManagerService::new(
                    client, shards, shutdown, issuer,
                )
            }
        }

        fn capture_services(&self, services: &All<Context>) {
            *self.services.lock().unwrap() = Some(services.clone());
        }
    }

    fn registration_test_config() -> GolemConfig {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut config = GolemConfig {
            key_value_storage: KeyValueStorageConfig::InMemory(KeyValueStorageInMemoryConfig {}),
            indexed_storage: IndexedStorageConfig::InMemory(IndexedStorageInMemoryConfig {}),
            scheduler_storage: SchedulerStorageConfig::InMemory(SchedulerStorageInMemoryConfig {}),
            blob_storage: BlobStorageConfig::InMemory(
                golem_service_base::config::InMemoryBlobStorageConfig {},
            ),
            http_port: 0,
            ..GolemConfig::default()
        };
        config.grpc.port = 0;
        config.memory.enable_measured_admission = false;
        config.engine.enable_fs_cache = false;
        config
    }

    fn unary_response(message: impl Message) -> http::Response<axum::body::Body> {
        let encoded = message.encode_to_vec();
        let mut body = vec![0];
        body.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
        body.extend_from_slice(&encoded);
        http::Response::builder()
            .header("content-type", "application/grpc")
            .header("grpc-status", "0")
            .body(axum::body::Body::from(body))
            .unwrap()
    }

    #[test]
    #[test_r::timeout("60s")]
    async fn registration_supplies_the_issuer_and_a_mismatch_stops_the_executor() {
        let issuer = Arc::new(Mutex::new("https://issuer.golem-test.example".to_string()));
        let registry_calls = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().fallback({
            let issuer = issuer.clone();
            let registry_calls = registry_calls.clone();
            move |uri: http::Uri| {
                let issuer = issuer.clone();
                let registry_calls = registry_calls.clone();
                async move {
                    match uri.path().rsplit('/').next().unwrap() {
                        "Register" => unary_response(shard_proto::RegisterResponse {
                            result: Some(shard_proto::register_response::Result::Success(
                                shard_proto::RegisterSuccess {
                                    number_of_shards: 8,
                                    lease_ttl: Some(prost_types::Duration {
                                        seconds: 300,
                                        nanos: 0,
                                    }),
                                    executor_count: 1,
                                    incarnation_id: uuid::Uuid::from_u128(42).to_string(),
                                    golem_issuer: issuer.lock().unwrap().clone(),
                                    ..Default::default()
                                },
                            )),
                        }),
                        "RenewShardLease" => unary_response(shard_proto::RenewShardLeaseResponse {
                            result: Some(shard_proto::renew_shard_lease_response::Result::Failure(
                                shard_proto::ShardLeaseError {
                                    error: Some(
                                        shard_proto::shard_lease_error::Error::LeaseNotFound(
                                            proto::golem::common::ErrorBody {
                                                error: "lost".to_string(),
                                                ..Default::default()
                                            },
                                        ),
                                    ),
                                },
                            )),
                        }),
                        "Deregister" => unary_response(shard_proto::DeregisterResponse {
                            result: Some(shard_proto::deregister_response::Result::Success(
                                golem_schema::proto::golem::common::Empty {},
                            )),
                        }),
                        _ => {
                            registry_calls.lock().unwrap().push(uri.path().to_string());
                            http::Response::builder()
                                .header("content-type", "application/grpc")
                                .header("grpc-status", "12")
                                .body(axum::body::Body::empty())
                                .unwrap()
                        }
                    }
                }
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut config = registration_test_config();
        config.shard_manager.host = "127.0.0.1".to_string();
        config.shard_manager.port = port;
        config.registry_service.host = "127.0.0.1".to_string();
        config.registry_service.port = port;
        let bootstrap = RegistrationBootstrap::default();
        let mut tasks = JoinSet::new();

        let running = bootstrap_and_run_worker_executor(
            &bootstrap,
            config.clone(),
            Registry::new(),
            Handle::current(),
            &mut tasks,
            false,
        )
        .await
        .unwrap();

        assert_eq!(
            config.resolved_golem_issuer().as_str(),
            "https://issuer.golem-test.example"
        );
        assert!(registry_calls.lock().unwrap().is_empty());
        let services = bootstrap.services.lock().unwrap().take().unwrap();
        *issuer.lock().unwrap() = "https://issuer.golem-test.example/".to_string();
        services.shard_manager_service().renew_shard_lease().await;

        assert_eq!(
            config.resolved_golem_issuer().as_str(),
            "https://issuer.golem-test.example"
        );
        assert!(running.shutdown.token().is_cancelled());
        let mut client = proto::golem::workerexecutor::v1::worker_executor_client::WorkerExecutorClient::connect(
            format!("http://127.0.0.1:{}", running.grpc_port),
        )
        .await
        .unwrap();
        let response = client
            .assign_shards(proto::golem::workerexecutor::v1::AssignShardsRequest {
                number_of_shards: 8,
                revision: 1,
                incarnation_id: uuid::Uuid::from_u128(42).to_string(),
                executor_count: 1,
                ..Default::default()
            })
            .await
            .unwrap()
            .into_inner();
        assert!(matches!(
            response.result,
            Some(proto::golem::workerexecutor::v1::assign_shards_response::Result::Failure(_))
        ));
        let response = client
            .delete_worker(proto::golem::workerexecutor::v1::DeleteWorkerRequest {
                agent_id: Some(proto::golem::worker::AgentId {
                    value: Some(uuid::Uuid::from_u128(7).into()),
                }),
                environment_id: Some(proto::golem::common::EnvironmentId {
                    value: Some(uuid::Uuid::from_u128(8).into()),
                }),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_inner();
        let failure = match response.result {
            Some(proto::golem::workerexecutor::v1::delete_worker_response::Result::Failure(
                failure,
            )) => failure,
            other => panic!("an agent call after the mismatch must fail: {other:?}"),
        };
        assert!(matches!(
            failure.error,
            Some(proto::golem::worker::v1::worker_execution_error::Error::ShardingNotReady(_))
        ));
        let failure = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Err(error) = tasks.join_next().await.unwrap().unwrap() {
                    break error;
                }
            }
        })
        .await
        .unwrap();
        assert!(failure.to_string().contains("Golem issuer"));
        tasks.shutdown().await;
        server.abort();
    }

    #[test]
    #[test_r::timeout("60s")]
    async fn single_shard_startup_requires_an_issuer_from_the_embedder() {
        for supplied in [false, true] {
            let bootstrap = RegistrationBootstrap {
                single_shard: true,
                ..Default::default()
            };
            let mut config = registration_test_config();
            if supplied {
                config.set_golem_issuer("https://issuer.golem-test.example".parse().unwrap());
            }
            let mut tasks = JoinSet::new();

            let result = bootstrap_and_run_worker_executor(
                &bootstrap,
                config,
                Registry::new(),
                Handle::current(),
                &mut tasks,
                false,
            )
            .await;

            match result {
                Ok(running) => {
                    assert!(supplied);
                    running
                        .shutdown
                        .cancel_and_wait_for_tracked(SHUTDOWN_GRACE)
                        .await;
                }
                Err(error) => {
                    assert!(!supplied);
                    assert!(error.to_string().contains("requires an issuer"));
                }
            }
            tasks.shutdown().await;
        }
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn failed_bootstrap_cleanup_is_bounded_and_leaves_caller_tasks_running() {
        let mut caller_tasks = JoinSet::<Result<(), anyhow::Error>>::new();
        let (started, running) = tokio::sync::oneshot::channel();
        let (release_caller, released_caller) = tokio::sync::oneshot::channel();
        let caller_task = caller_tasks.spawn(async move {
            started.send(()).unwrap();
            released_caller.await.unwrap();
            Ok(())
        });
        running.await.unwrap();

        let shutdown = services::shutdown::Shutdown::new();
        let (release_cleanup, released_cleanup) = tokio::sync::oneshot::channel();
        let token = shutdown.token();
        let cleanup = shutdown.spawn(async move {
            token.cancelled().await;
            released_cleanup.await.unwrap();
        });
        let completed = tokio::time::timeout(
            Duration::from_secs(1),
            shutdown.cancel_and_wait_for_tracked(Duration::from_millis(10)),
        )
        .await
        .expect("failed-bootstrap cleanup must return after its grace");
        assert!(!completed);
        assert!(shutdown.token().is_cancelled());
        assert!(
            !cleanup.is_finished(),
            "a timeout must not abandon owned cleanup"
        );
        assert!(
            !caller_task.is_finished(),
            "executor failure must not abort caller tasks"
        );

        release_cleanup.send(()).unwrap();
        shutdown.join_tracked().await;
        cleanup.await.unwrap();
        release_caller.send(()).unwrap();
        caller_tasks.join_next().await.unwrap().unwrap().unwrap();
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use super::*;
        use crate::services::NoAdditionalDeps;
        use crate::services::agent_filesystem::file_creation_mask_for_test::{
            thread_file_creation_mask, with_private_file_creation_mask,
        };
        use test_r::test;

        /// Records the file mode creation mask of the thread when bootstrap starts the active agents,
        /// and starts none.
        #[derive(Default)]
        struct MaskRecordingBootstrap {
            mask: std::sync::Mutex<Option<libc::mode_t>>,
        }

        #[async_trait]
        #[golem_async_trait::region_simple]
        impl Bootstrap<Context> for MaskRecordingBootstrap {
            fn create_additional_deps(
                &self,
                _registry_service: Arc<dyn RegistryService>,
            ) -> NoAdditionalDeps {
                NoAdditionalDeps {}
            }

            async fn create_active_agents(
                &self,
                _golem_config: &GolemConfig,
                _initial_files_service: Arc<InitialAgentFilesService>,
                _shutdown_token: tokio_util::sync::CancellationToken,
            ) -> anyhow::Result<Arc<ActiveAgents<Context>>> {
                *self.mask.lock().unwrap() = Some(thread_file_creation_mask());
                Err(anyhow!("the test starts no active agents"))
            }
        }

        /// Bootstrap runs on a thread with its own filesystem attributes and the mask 0o227. The mask
        /// must be 0o027 when the active agents start, and stay 0o027 after.
        #[test]
        fn executor_bootstrap_clears_only_bit_0o200_before_the_agent_filesystems_start() {
            let (started, recorded, after) = with_private_file_creation_mask(0o227, || {
                let bootstrap = MaskRecordingBootstrap::default();
                let started = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(start_active_agents(
                        &bootstrap,
                        &GolemConfig::default(),
                        in_memory_initial_files_service(),
                        tokio_util::sync::CancellationToken::new(),
                    ))
                    .is_ok();
                let recorded = *bootstrap.mask.lock().unwrap();
                (started, recorded, thread_file_creation_mask())
            });

            assert!(!started, "the recording bootstrap starts no active agents");
            assert_eq!(
                recorded,
                Some(0o027),
                "the mask 227 must be 27 when the agent filesystems start"
            );
            assert_eq!(after, 0o027, "the mask must stay 27, and it is {after:o}");
        }
    }

    fn in_memory_initial_files_service() -> Arc<InitialAgentFilesService> {
        Arc::new(InitialAgentFilesService::new(Arc::new(
            golem_service_base::storage::blob::memory::InMemoryBlobStorage::new(),
        )))
    }

    async fn directory_cleanup_services(
        root: &std::path::Path,
        shutdown: &services::shutdown::Shutdown,
    ) -> (
        Arc<services::agent_filesystem::AgentFilesystems>,
        Arc<AgentFilesystemSnapshots>,
    ) {
        let settings = services::golem_config::FilesystemStorageConfig {
            mode: FilesystemStorageMode::Directory { root: root.into() },
            ..Default::default()
        };
        let filesystems = Arc::new(
            services::agent_filesystem::AgentFilesystems::new(
                &settings,
                in_memory_initial_files_service(),
            )
            .await
            .unwrap(),
        );
        let snapshots = AgentFilesystemSnapshots::bind(
            &services::golem_config::FilesystemSnapshotsConfig::default(),
            StoreSource::configured(
                Arc::new(golem_service_base::storage::blob::memory::InMemoryBlobStorage::new()),
                VolumeRoom::Pressure {
                    volume: filesystems.volume().clone(),
                    pressure: filesystems.pressure_policy().clone(),
                },
            ),
            filesystems.volume().copies_on_write(),
            shutdown,
        )
        .unwrap();
        (filesystems, snapshots)
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn executor_directory_cleanup_waits_for_invocation_drain_and_is_joined_by_shutdown() {
        let root = tempfile::tempdir().unwrap();
        let shutdown = services::shutdown::Shutdown::new();
        let (filesystems, snapshots) = directory_cleanup_services(root.path(), &shutdown).await;
        let loops = InvocationLoops::new(shutdown.token());
        let (entered, started) = tokio::sync::oneshot::channel();
        let (draining, drain_started) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        loops.spawn(
            async move {
                let _ = entered.send(());
                std::future::pending::<()>().await;
            },
            move || {
                Box::pin(async move {
                    let _ = draining.send(());
                    let _ = released.await;
                })
            },
        );
        started.await.unwrap();
        filesystems.track_shutdown(&shutdown, loops, snapshots);
        shutdown.cancel();
        drain_started.await.unwrap();
        let waiting = shutdown.wait_for_tracked(std::time::Duration::from_secs(10));
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        assert!(root.path().join(".scratch").is_dir());
        assert!(root.path().join(".initial-files").is_dir());
        release.send(()).unwrap();
        assert!(waiting.await);
        assert!(!root.path().join(".scratch").exists());
        assert!(!root.path().join(".initial-files").exists());
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn failed_bootstrap_drops_run_details_and_releases_cleanup_owners() {
        let root = tempfile::tempdir().unwrap();
        let shutdown = services::shutdown::Shutdown::new();
        let (filesystems, snapshots) = directory_cleanup_services(root.path(), &shutdown).await;
        let released = Arc::downgrade(&filesystems);
        let loops = InvocationLoops::new(shutdown.token());
        let failed: anyhow::Result<RunDetails> = {
            let _run_details = RunDetails {
                http_port: 0,
                grpc_port: 0,
                _epoch: EpochTicker::start(std::time::Duration::from_secs(60), || {}),
                shutdown: shutdown.clone(),
                leak_detector: std::sync::Weak::new(),
                invocation_loops: loops.clone(),
            };
            filesystems.track_shutdown(&shutdown, loops, snapshots);
            drop(filesystems);
            Err(anyhow!("server bind failed"))
        };
        assert!(failed.is_err());
        assert!(shutdown.token().is_cancelled());
        shutdown.join_tracked().await;
        assert!(released.upgrade().is_none());
        assert!(!root.path().join(".scratch").exists());
        assert!(!root.path().join(".initial-files").exists());
    }

    /// The snapshot service gets the storage mode of the agent filesystems: on storage without
    /// copy-on-write copies it refuses enabled snapshots.
    #[test]
    async fn the_snapshot_service_refuses_enabled_snapshots_on_storage_without_copy_on_write() {
        let root = tempfile::tempdir().unwrap();
        let key: Box<str> = "00".repeat(64).into_boxed_str();
        let mut golem_config = GolemConfig::default();
        golem_config.filesystem_storage.mode = FilesystemStorageMode::Directory {
            root: root.path().into(),
        };
        golem_config.filesystem_snapshots =
            services::golem_config::FilesystemSnapshotsConfig::Enabled(Box::new(
                services::golem_config::FilesystemSnapshotStoreConfig::new(
                    &key,
                    std::time::Duration::from_secs(60),
                    1,
                    1,
                )
                .unwrap(),
            ));
        let shutdown = services::shutdown::Shutdown::new();
        let active_agents = Arc::new(
            ActiveAgents::<Context>::new(
                &golem_config.active_agents,
                &golem_config.memory,
                &golem_config.filesystem_storage,
                in_memory_initial_files_service(),
                &golem_config.agent_status_flush,
                shutdown.token(),
            )
            .await
            .unwrap(),
        );

        let bound = bind_agent_filesystem_snapshots(
            &golem_config,
            None,
            Arc::new(golem_service_base::storage::blob::memory::InMemoryBlobStorage::new()),
            &active_agents,
            &shutdown,
        );

        let error = bound
            .err()
            .expect("enabled snapshots on storage without copy-on-write must be refused");
        assert!(
            format!("{error:#}").contains(
                "filesystem snapshots require storage with copy-on-write copies (XFS with reflink, or Apfs for local development)"
            ),
            "{error:#}"
        );
        shutdown.token().cancel();
    }
}

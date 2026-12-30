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

pub mod default;

use crate::durable_host::websocket::WebSocketConnectionPool;
use crate::durable_host::{DurableWorkerCtxView, SnapshotBoundaryBlocker};
use crate::model::{AgentConfig, ExecutionStatus, HydratedUpdate, LastError, TrapType};
use crate::resource_runtime::ResourceStore;
use crate::services::active_agents::ActiveAgents;
use crate::services::agent_filesystem::{FilesystemGenerationHandle, OpenNode};
use crate::services::agent_types::AgentTypesService;
use crate::services::agent_webhooks::AgentWebhooksService;
use crate::services::blob_store::BlobStoreService;
use crate::services::card::CardService;
use crate::services::card_interest::CardInterestIndex;
use crate::services::component::ComponentService;
use crate::services::environment_state::EnvironmentStateService;
use crate::services::file_loader::FileLoader;
use crate::services::golem_config::GolemConfig;
use crate::services::key_value::KeyValueService;
use crate::services::oplog::{Oplog, OplogService};
use crate::services::promise::PromiseService;
use crate::services::quota::QuotaService;
use crate::services::rdbms::RdbmsService;
use crate::services::resource_limits::ResourceLimits;
use crate::services::rpc::Rpc;
use crate::services::scheduler::SchedulerService;
use crate::services::shard::ShardService;
use crate::services::worker::WorkerService;
use crate::services::worker_event::WorkerEventService;
use crate::services::worker_fork::WorkerForkService;
use crate::services::worker_proxy::WorkerProxy;
use crate::services::{HasAll, HasOplog, HasWorker, worker_enumeration};
use crate::worker::instance::{OwnerExecution, OwnerRuntimeResources};
use crate::worker::{InvocationFailureDecision, RetryDecision, Worker, WorkerDeletionHook};
use async_trait::async_trait;
use golem_common::base_model::InvocationCreationRecord;
use golem_common::base_model::component::PluginInstallationId;
use golem_common::base_model::component_metadata::AgentTypeProvisionConfig;
use golem_common::model::InterruptKind;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::{AgentMode, ParsedAgentKey, ResolvedOwnerContext};
use golem_common::model::caller::Caller;
use golem_common::model::component::ComponentRevision;
use golem_common::model::entity::{
    EntityInvocationScope, FilesystemCapability, InvocationExecutionMode, OwnerRuntime,
};
use golem_common::model::invocation_context::{InvocationContextStack, SpanId};
use golem_common::model::oplog::{
    AgentError, HostResponseEntityInvocation, OplogEntry, SnapshotAssistedUpdateDetails,
};
use golem_common::model::regions::OplogRegion;
use golem_common::model::tool::CompiledToolBinding;
use golem_common::model::{
    AgentId, AgentInvocationOutput, AgentStatusRecord, InvocationId, OplogIndex, OwnedAgentId,
};
use golem_common::schema::SchemaValue;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::component::Component;
use std::collections::HashSet;
use std::sync::{Arc, Weak};
use wasmtime::ResourceLimiterAsync;
use wasmtime_wasi::WasiView;
use wasmtime_wasi_http::WasiHttpView;

/// Executable identity used to construct a worker context.
///
/// Native contexts deliberately carry no component metadata or Wasm executable.
#[derive(Clone)]
pub enum WorkerCtxExecutable {
    Component(Box<Component>),
    Native {
        host_tool_id: golem_common::model::tool::HostToolId,
        implementation_version: String,
    },
}

pub struct WorkerFilesystemContext {
    pub(crate) generation_handle: FilesystemGenerationHandle,
    pub(crate) preopen: OpenNode,
}

impl WorkerFilesystemContext {
    pub(crate) fn new(generation_handle: FilesystemGenerationHandle, preopen: OpenNode) -> Self {
        Self {
            generation_handle,
            preopen,
        }
    }
}

/// Test-harness coordination for a P3 HTTP body reply that is ready before a
/// guest cancels the matching stream read.
#[doc(hidden)]
pub trait P3HttpBodyProducerHook: Send + Sync {
    fn should_defer_ready_reply(&self) -> bool;

    fn ready_reply_deferred(&self);
}

/// Test-harness coordination after an entity body returns but before its completion is published.
#[doc(hidden)]
#[async_trait]
pub trait EntityInvocationBodyHook: Send + Sync {
    async fn before_invocation(&self, _execution_mode: InvocationExecutionMode) {}

    async fn before_completion(&self, execution_mode: InvocationExecutionMode);

    fn mutate_completed_reconstruction_response(
        &self,
        _response: &mut HostResponseEntityInvocation,
    ) {
    }
}

/// Test-harness coordination immediately after a historical entity `Start` is claimed.
#[doc(hidden)]
#[async_trait]
pub trait EntityReconstructionClaimHook: Send + Sync {
    async fn after_claim(&self, start_index: OplogIndex);
}

/// When an invocation records its result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResultRecordedAt {
    /// At the export's return, before the background work of the invocation drains. The end of
    /// the drain then disposes the producers, checks the custom durable scopes and releases the
    /// retained `Start`s.
    ExportReturn,
    /// After the work of the invocation settled, on the settled path.
    Settlement,
}

/// Where a replaying accessor durable call is paused relative to its scope admission.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplayAdmissionStage {
    /// Before the call opens its durable scope (when it has one) and before it claims its `Start`.
    BeforeScope,
    /// After the scope `Start` is claimed but before the call's own `Start` is claimed.
    AfterScope,
    /// After the call claimed its own `Start`, before it resolves the recorded result.
    AfterStart,
    /// After an owned tool observer takes its replay claim, before it resolves history.
    BeforeToolObserverReplayResolution,
    /// After observer history is incomplete, before its cancellable repair readiness wait.
    BeforeToolObserverRepairReadiness,
    /// After a live call built its request, before it appends its `Start`.
    BeforeLiveStart,
    /// Before a deferred call is prepared, on both live execution and replay.
    BeforeDeferredStart,
    /// After the deferred call owns its `Start`, before resolution or live execution.
    AfterDeferredStart,
    /// After a live host-internal End, before its owning host continuation resumes.
    AfterHostInternalTerminal,
    /// After a tool output write accepts its bytes, before returning to the guest.
    AfterToolOutputAccepted,
    /// After a failed attachment receipt, before its retained continuation elects an owner failure.
    BeforeToolAttachmentFailureElection,
}

/// Test-harness coordination at the host-scheduling boundaries of durable call replay: where a
/// replaying accessor call is admitted to claim its recorded `Start`, and where a replayed
/// durable call begins waiting for its recorded terminal. Production installs no hook.
#[doc(hidden)]
#[async_trait]
pub trait ReplayAdmissionHook: Send + Sync {
    /// Runs on the accessor future, outside every cursor lock, at the selected admission or
    /// recovery stage. Deferred-call stages also run on live execution.
    async fn before_replay_access_start(&self, function: &'static str, stage: ReplayAdmissionStage);

    /// Runs synchronously right before a replayed durable call waits for its recorded terminal,
    /// on the Store-holding direct path and on the deferred path of accessor and context calls.
    fn before_replay_wait(&self, function: &'static str, start_index: OplogIndex);

    /// Runs after normal card replay advancement, before consuming the owner's audit receipt.
    async fn before_runtime_card_audit_lookup(&self, start_index: OplogIndex);

    /// Runs synchronously on the Store-holding direct path right before a positional replay
    /// read expecting the `expected` marker entry.
    fn before_positional_replay_read(&self, expected: &str);

    /// Runs synchronously while the Store queues an intercepted HTTP write acknowledgement.
    fn http_request_write_ready(&self, _function: &'static str) {}
}

/// WorkerCtx is the primary customization and extension point of worker executor. It is the context
/// associated with each running worker, and it is responsible for initializing the WASM linker as
/// well as providing hooks for the general worker executor logic.
pub trait WorkerCtx:
    FuelManagement
    + CallCountManagement
    + InvocationManagement
    + StatusManagement
    + InvocationHooks
    + ExternalOperations<Self>
    + ResourceStore
    + UpdateManagement
    + InvocationContextManagement
    + EntityInvocationManagement
    + DurableWorkerCtxView<Self>
    + WasiView
    + WasiHttpView
    + Send
    + Sync
    + Sized
    + 'static
{
    /// PublicState is a subset of the worker context that is accessible outside the worker
    /// execution. This is useful to publish queues and similar objects to communicate with the
    /// executing worker from things like a request handler.
    type PublicState: PublicWorkerIo + HasWorker<Self> + HasOplog + Clone + Send + Sync;

    /// Static log event behaviour configuration for workers
    const LOG_EVENT_EMIT_BEHAVIOUR: LogEventEmitBehaviour;

    /// Wraps per-agent oplog handles used by worker internals, their context, and fork source reads.
    fn wrap_oplog(
        _owned_agent_id: OwnedAgentId,
        oplog: Arc<dyn Oplog>,
        _extra_deps: Self::ExtraDeps,
    ) -> Arc<dyn Oplog> {
        oplog
    }

    /// Supplies optional test-harness coordination for P3 HTTP body delivery.
    #[doc(hidden)]
    fn p3_http_body_producer_hook(&self) -> Option<Arc<dyn P3HttpBodyProducerHook>> {
        None
    }

    /// Supplies optional test-harness coordination for entity body execution.
    #[doc(hidden)]
    fn entity_invocation_body_hook(&self) -> Option<Arc<dyn EntityInvocationBodyHook>> {
        None
    }

    /// Supplies optional test-harness coordination for worker deletion stages.
    #[doc(hidden)]
    fn worker_deletion_hook(_extra_deps: &Self::ExtraDeps) -> Option<Arc<dyn WorkerDeletionHook>> {
        None
    }

    /// Creates a new worker context
    ///
    /// Arguments:
    /// - `owned_agent_id`: The worker ID (consists of the component id and worker name as well as the worker's owner account)
    /// - `component_metadata`: Metadata associated with the worker's component
    /// - `initial_component_metadata`: Metadata associated with the worker's component at the start of replay. Might be same or earlier than component_metadata
    /// - `promise_service`: The service for managing promises
    /// - `worker_service`: The service for managing workers
    /// - `key_value_service`: The service for storing key-value pairs
    /// - `blob_store_service`: The service for storing arbitrary blobs
    /// - `event_service`: The service for publishing worker events
    /// - `active_agents`: The service for managing active agents
    /// - `oplog_service`: The service for reading and writing the oplog
    /// - `scheduler_service`: The scheduler implementation responsible for waking up suspended workers
    /// - `recovery_management`: The service for deciding if a worker should be recovered
    /// - `rpc`: The RPC implementation used for worker to worker communication
    /// - `worker_proxy`: Access to the worker proxy above the worker executor cluster
    /// - `extra_deps`: Extra dependencies that are required by this specific worker context
    /// - `config`: The shared worker configuration
    /// - `worker_config`: Configuration for this specific worker
    /// - `execution_status`: Lock created to store the execution status
    /// - `file_loader`: The service for loading files and making them available to workers
    #[allow(clippy::too_many_arguments)]
    fn create(
        account_id: AccountId,
        owned_agent_id: OwnedAgentId,
        owner_context: ResolvedOwnerContext,
        promise_service: Arc<dyn PromiseService>,
        worker_service: Arc<dyn WorkerService>,
        worker_enumeration_service: Arc<dyn worker_enumeration::WorkerEnumerationService>,
        key_value_service: Arc<dyn KeyValueService>,
        blob_store_service: Arc<dyn BlobStoreService>,
        rdbms_service: Arc<dyn RdbmsService>,
        quota_service: Arc<dyn QuotaService>,
        event_service: Arc<dyn WorkerEventService>,
        active_agents: Arc<ActiveAgents<Self>>,
        oplog_service: Arc<dyn OplogService>,
        oplog: Arc<dyn Oplog>,
        invocation_queue: Weak<Worker<Self>>,
        scheduler_service: Arc<dyn SchedulerService>,
        rpc: Arc<dyn Rpc>,
        worker_proxy: Arc<dyn WorkerProxy>,
        card_service: Arc<dyn CardService>,
        card_interest_index: Arc<CardInterestIndex>,
        component_service: Arc<dyn ComponentService>,
        native_tool_catalog: Arc<crate::native_tool::NativeToolCatalog<Self>>,
        extra_deps: Self::ExtraDeps,
        config: Arc<GolemConfig>,
        filesystem: WorkerFilesystemContext,
        linear_memory: crate::services::linear_memory::LinearMemoryTracker,
        worker_config: AgentConfig,
        execution_status: Arc<std::sync::RwLock<ExecutionStatus>>,
        file_loader: Arc<FileLoader>,
        worker_fork: Arc<dyn WorkerForkService>,
        resource_limits: Arc<dyn ResourceLimits>,
        agent_types_service: Arc<dyn AgentTypesService>,
        environment_state_service: Arc<dyn EnvironmentStateService>,
        agent_webhooks_service: Arc<AgentWebhooksService>,
        shard_service: Arc<dyn ShardService>,
        http_connection_pool: Option<wasmtime_wasi_http::HttpConnectionPool>,
        websocket_connection_pool: WebSocketConnectionPool,
        pending_update: Option<HydratedUpdate>,
        runtime: OwnerRuntime,
        entity_execution_mode: Option<InvocationExecutionMode>,
        owner_execution: Arc<OwnerExecution>,
        owner_resources: Arc<OwnerRuntimeResources>,
        filesystem_capability: FilesystemCapability,
        executable: WorkerCtxExecutable,
        entity_activation: Option<Arc<golem_common::model::entity::EntityActivation>>,
    ) -> impl Future<Output = Result<Self, WorkerExecutorError>> + Send;

    fn as_wasi_view(&mut self) -> impl WasiView;

    /// Get the public part of the worker context
    fn get_public_state(&self) -> &Self::PublicState;

    /// Get a wasmtime resource limiter implementation for this worker context.
    ///
    /// The `ResourceLimiterAsync` trait can be used to limit the amount of WASM memory
    /// and table reservations.
    fn resource_limiter(&mut self) -> &mut dyn ResourceLimiterAsync;

    /// Get the worker ID associated with this worker context
    fn agent_id(&self) -> &AgentId;

    /// Get the owned worker ID associated with this worker context
    fn owned_agent_id(&self) -> &OwnedAgentId;

    /// Get the agent-id resolved from the worker name
    fn parsed_agent_id(&self) -> Option<ParsedAgentKey>;

    /// Authoritative persisted execution-owner identity. Authorization and component-scoped
    /// runtime selection must use this instead of interpreting `parsed_agent_id() == None`.
    fn owner_context(&self) -> &ResolvedOwnerContext;

    fn agent_mode(&self) -> AgentMode;

    /// Gets the account created this worker
    fn created_by(&self) -> AccountId;

    /// Gets the email of the account that created this worker
    fn created_by_email(&self) -> &AccountEmail;

    /// Metadata for the executable component. Native entity contexts have none.
    fn executable_component_metadata(&self) -> Option<&Component>;

    /// Metadata for the owning component.
    fn component_metadata(&self) -> Option<&Component>;

    fn require_component_metadata(&self) -> Result<&Component, WorkerExecutorError> {
        self.component_metadata().ok_or_else(|| {
            WorkerExecutorError::invalid_request("operation requires a component executable")
        })
    }

    fn component_revision(&self) -> ComponentRevision {
        self.component_metadata()
            .map(|component| component.revision)
            .unwrap_or(ComponentRevision::INITIAL)
    }

    fn agent_type_provision_config(&self) -> Option<&AgentTypeProvisionConfig>;

    /// The WASI exit API can use a special error to exit from the WASM execution. As this depends
    /// on the actual WASI implementation installed by the worker context, this function is used to
    ///determine if an error is an exit error and if so, what the exit code is.
    fn is_exit(error: &anyhow::Error) -> Option<i32>;

    /// Gets the worker-executor's WASM RPC implementation
    fn rpc(&self) -> Arc<dyn Rpc>;

    /// Gets an interface to the worker-proxy which can direct calls to other worker executors
    /// in the cluster
    fn worker_proxy(&self) -> Arc<dyn WorkerProxy>;

    fn card_service(&self) -> Arc<dyn CardService>;

    fn component_service(&self) -> Arc<dyn ComponentService>;

    fn worker_fork(&self) -> Arc<dyn WorkerForkService>;

    /// Returns the per-plan storage limit (bytes) for this worker.
    /// Used by write-time quota enforcement to check plan caps before acquiring
    /// semaphore permits.
    fn max_disk_space(&self) -> u64;
}

/// The identity of a call into an entity Store: the caller of the call, and the tool that the
/// entity wraps when it is a middleware layer. The Store installs both with the invocation, before
/// it starts the component, and removes both with it.
#[derive(Clone, Debug)]
pub struct EntityCallIdentity {
    /// The caller that the code of the invocation reads.
    pub caller: Caller,
    /// The tool that a middleware layer wraps. The layer's own calls carry its identity.
    pub middleware_wrapped_tool: Option<CompiledToolBinding>,
}

impl EntityCallIdentity {
    /// The identity of a call into an entity that is not a middleware layer.
    pub fn new(caller: Caller) -> Self {
        Self {
            caller,
            middleware_wrapped_tool: None,
        }
    }
}

/// Installs the per-call identity used while a transient entity Store executes.
pub trait EntityInvocationManagement {
    /// Installs the entity invocation that the Store runs, with the identity of its call, before
    /// the Store starts the component; or removes the invocation with that identity.
    fn set_entity_invocation_scope(
        &mut self,
        scope: Option<(EntityInvocationScope, EntityCallIdentity)>,
    ) -> Result<(), WorkerExecutorError>;

    fn entity_invocation_scope(&self) -> Option<&EntityInvocationScope>;
}

/// The fuel management interface of a worker context is responsible for borrowing and returning
/// fuel required for executing a worker. The implementation can decide to ignore fuel management
/// and allow unconstrained execution of the worker, or it can communicate with some external store
/// to synchronize the available fuel with other workers.
///
/// Golem worker executors are not using wasmtime's fuel support directly to suspend workers when
/// reaching a zero amount - they initialize the fuel level to a large value and then periodically
/// call functions of this trait to check if the worker is out of fuel. If it is, it tries to borrow
/// more, and once the invocation is finished, returns the remaining amount. The implementation is
/// supposed to track the amount of borrowed fuel and compare that with the actual fuel levels
///passed to these functions.
pub trait FuelManagement {
    /// Whether this deployment measures compute usage. Disabled metering is explicitly unlimited.
    fn fuel_metering_enabled(&self) -> bool;

    /// Samples the physical gauge at a Wasm/host boundary. Returns whether billable guest
    /// execution has just begun, so the caller can rearm its existing capacity check.
    fn observe_fuel_execution(&mut self, current_level: u64, entering_wasm: bool) -> bool;

    /// Ensures fuel is available for continued execution, borrowing a new batch
    /// from the account pool if the current pre-paid batch is exhausted.
    /// Returns an error if the account has no remaining fuel.
    fn ensure_fuel(&mut self, current_level: u64) -> Result<(), AgentError>;

    /// Returns the amount of fuel consumed since the last call to return_fuel.
    fn return_fuel(&mut self, current_level: u64) -> u64;

    /// Refunds any unused prepaid fuel before a Store is dropped or handed off without advancing
    /// the invocation-consumption baseline.
    fn settle_fuel(&mut self, current_level: u64);
}

/// Manages per-invocation and monthly account-level HTTP and RPC call counts.
///
/// Per-invocation counters are reset at the start of each exported function call.
/// Monthly counters are tracked optimistically and batch-synced to the registry service.
pub trait CallCountManagement {
    /// Resets the per-invocation HTTP and RPC call counters to zero.
    ///
    /// Called at the start of each exported function invocation.
    fn reset_invocation_call_counts(&mut self);

    /// Records one outgoing HTTP call against the monthly account quota. Only fresh live work is
    /// charged; a replayed call or one that may adopt a retained recorded HTTP-charged `Start` is
    /// not.
    ///
    /// Returns `Err` with `WorkerMonthlyHttpCallBudgetExhausted` if budget is exhausted.
    fn record_monthly_http_call(&mut self) -> anyhow::Result<()>;

    /// Records one outgoing RPC call against the monthly account quota, under the same rule as
    /// [`Self::record_monthly_http_call`].
    ///
    /// Returns `Err` with `WorkerMonthlyRpcCallBudgetExhausted` if budget is exhausted.
    fn record_monthly_rpc_call(&mut self) -> anyhow::Result<()>;
}

/// The invocation management interface of a worker context is responsible for connecting
/// an invocation key with a worker, and storing its result.
///
/// The invocation key is a unique identifier representing one invocation, generated separately
/// from the invocation itself. It guarantees that the invocation is executed only once, even if
/// the actual request is retried and reaches the worker executor twice.
///
/// A worker can be invoked multiple times during its lifetime, and each invocation has its own
/// invocation key, but only one invocation can be active at a time.
pub trait InvocationManagement {
    /// Sets the invocation key associated with the current invocation of the worker.
    fn set_current_idempotency_key(&mut self, key: InvocationId)
    -> impl Future<Output = ()> + Send;

    /// Gets the invocation key associated with the current invocation of the worker.
    fn get_current_idempotency_key(&self) -> impl Future<Output = Option<InvocationId>> + Send;

    /// Sets (overwrites) the current invocation context stack
    fn set_current_invocation_context(
        &mut self,
        invocation_context: InvocationContextStack,
    ) -> impl Future<Output = Result<(), WorkerExecutorError>> + Send;

    /// Gets the current invocation context stack
    fn get_current_invocation_context(&self)
    -> impl Future<Output = InvocationContextStack> + Send;

    /// Returns whether we are in live mode where we are executing new calls.
    fn is_live(&self) -> bool;

    /// Returns whether we are in replay mode where we are replaying old calls.
    fn is_replay(&self) -> bool;
}

/// The status management interface of a worker context is responsible for querying and storing
/// the worker's status.
///
/// See `AgentStatus` for the possible states of a worker.
pub trait StatusManagement {
    /// Checks if the worker is being interrupted, or has been interrupted. If not, the result
    /// is None. Otherwise, it is the kind of interrupt that happened.
    fn check_interrupt(&self) -> Option<InterruptKind>;

    /// Sets the worker status to suspended
    fn set_suspended(&self);

    /// Sets the worker status to running
    fn set_running(&self);
}

/// Whether the end of an invocation's guest call is the invocation's final outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestCallEnd {
    /// The call ended with the invocation's result, or with a failure or an interrupt after which
    /// the invocation never continues.
    FinalOutcome,
    /// The invocation has no outcome yet: the call did not start, was suspended, interrupted or
    /// stopped with its Store, or trapped. [`InvocationHooks::on_invocation_failure`] decides
    /// whether a trap or an interrupt is the outcome.
    Undecided,
}

/// The invocation hooks interface of a worker context has some functions called around
/// worker invocation. These hooks can be used observe the beginning and the end (either
/// successful or failed) of invocations.
pub trait InvocationHooks {
    /// Called when a worker is about to be invoked. Returns false if the pending invocation
    /// was removed before it could start; the caller must skip execution and result persistence.
    /// `input` is the lowered initializer, method or tool input for execution. The hydrated
    /// invocation retains the original persisted request independently of this value.
    fn on_agent_invocation_started(
        &mut self,
        invocation: crate::worker::HydratedInvocation,
        input: Option<&SchemaValue>,
    ) -> impl Future<Output = Result<bool, WorkerExecutorError>> + Send;

    /// Clears invocation-scoped runtime state after the guest call of the loop's invocation ended.
    fn on_agent_invocation_finished(
        &mut self,
        end: GuestCallEnd,
    ) -> impl Future<Output = ()> + Send;

    /// Called when a worker invocation fails.
    fn on_invocation_failure(
        &mut self,
        full_function_name: &str,
        trap_type: &TrapType,
        streaming_session: Option<(&InvocationId, String)>,
    ) -> impl Future<Output = InvocationFailureDecision> + Send;

    /// Validates a replayed method failure or commits its live terminal without failing the agent.
    /// Returns the error the live terminal records, which can differ from `error`.
    fn record_agent_method_failure(
        &mut self,
        full_function_name: &str,
        error: AgentError,
        recorded_at: ResultRecordedAt,
    ) -> impl Future<Output = Result<AgentError, WorkerExecutorError>> + Send;

    /// Called when an agent invocation succeeds, with the typed result directly.
    ///
    /// The implementation may populate fields on `output` that are only known
    /// after the success has been persisted to the oplog — for example
    /// `oplog_index` and `agent_fingerprint` derived from the committed
    /// `AgentInvocationFinished` entry. It must not change `output.result`: the invocation
    /// returns that value.
    fn on_agent_invocation_success(
        &mut self,
        full_function_name: &str,
        consumed_fuel: u64,
        output: &mut AgentInvocationOutput,
        recorded_at: ResultRecordedAt,
    ) -> impl Future<Output = Result<(), WorkerExecutorError>> + Send;

    /// Gets the retry point that should be associated with a current error. Errors are grouped
    /// by this information. The current oplog index is a good default.
    fn get_current_retry_point(&self) -> impl Future<Output = OplogIndex> + Send;

    /// Switches the invocation strictness mode to `ReadOnly` for the duration of a single agent
    /// method invocation. Under read-only strictness, outgoing HTTP and RPC host calls trap
    /// with `AgentError::ReadOnlyViolation` before any oplog entry is written.
    ///
    /// `method_name` is captured for diagnostic purposes and surfaced in the trap payload.
    /// Each call must be paired with [`InvocationHooks::exit_read_only_mode`].
    fn enter_read_only_mode(&mut self, method_name: String);

    /// Restores the invocation strictness mode to `Normal` after a previous
    /// [`InvocationHooks::enter_read_only_mode`] call. Calling this without a matching enter is
    /// a no-op other than a `warn!` trace.
    fn exit_read_only_mode(&mut self);
}

pub trait UpdateManagement {
    /// The first condition currently blocking a snapshot from being taken and committed, or
    /// `None` when the worker is at a safe snapshot boundary.
    ///
    /// A committed snapshot is a replay cut point: snapshot-based recovery and snapshot-based
    /// update skip every oplog entry before the snapshot. No durable construct may span that
    /// cut, so this is `Some` while any durable host call is in flight or any durable scope is
    /// open. The returned blocker names the specific condition for diagnostics.
    fn snapshot_boundary_blocker(&self) -> Option<SnapshotBoundaryBlocker>;

    /// Marks the beginning of a snapshot function call. This can be used to disabled persistence
    fn begin_call_snapshotting_function(&mut self);

    /// Marks the end of a snapshot function call. This can be used to re-enable persistence
    fn end_call_snapshotting_function(&mut self);

    /// Called when an update attempt has failed, with its `FailedUpdate` entry. Fails when the
    /// oplog refused to record the failure: the agent has been given up, and must not be rebuilt
    /// on its old revision here.
    fn on_worker_update_failed(
        &self,
        failed_update: OplogEntry,
    ) -> impl Future<Output = Result<(), WorkerExecutorError>> + Send;

    /// Called when an update attempt succeeded. `bootstrap` is the bootstrap range of the target
    /// revision's core initializer that the update recorded. Fails when the oplog refused to
    /// record the update: the agent has been given up, and the update must not be reported as
    /// applied.
    fn on_worker_update_succeeded(
        &self,
        target_revision: ComponentRevision,
        new_component_size: u64,
        new_active_plugins: HashSet<PluginInstallationId>,
        snapshot_assisted_details: Option<SnapshotAssistedUpdateDetails>,
        bootstrap: Option<OplogRegion>,
    ) -> impl Future<Output = Result<(), WorkerExecutorError>> + Send;
}

/// Operations not requiring an active worker context, but still depending on the
/// worker context implementation.
pub trait ExternalOperations<Ctx: WorkerCtx> {
    /// Extra dependencies required by this specific worker context. A value of this type is
    /// passed to the created worker context in the 'extra_deps' parameter of 'WorkerCtx::create'.
    type ExtraDeps: Clone + Send + Sync + 'static;

    /// Gets how many times the worker has been retried to recover from an error, and what
    /// error was stored in the last entry. A read of the oplog that fails gives its read error,
    /// never a made-up last error or the absence of one.
    fn get_last_error_and_retry_count<T: HasAll<Ctx> + Send + Sync>(
        this: &T,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        latest_worker_status: &AgentStatusRecord,
    ) -> impl Future<Output = Result<Option<LastError>, crate::services::oplog::UnreadableOplog>> + Send;

    /// Supplies the creation record of a new invocation, which its acceptance entry stores.
    ///
    /// Called once per accepted invocation, right before the durable write that accepts it. A
    /// retry that finds the invocation already accepted does not reach it, and neither does a
    /// request that an admission check or the preparation of its streams refuses. An error refuses
    /// the invocation: nothing is stored, and the uploaded request is deleted. The call runs in
    /// the writer of the agent's oplog, so it must not block.
    ///
    /// The record is durable before the invocation runs. A crash before that write loses the
    /// acceptance with its record, so a request or a replay that accepts the invocation again
    /// calls this again.
    fn on_invocation_accepted<T: HasAll<Ctx> + Send + Sync>(
        _this: &T,
        _acceptance: &crate::worker::InvocationAcceptance<'_>,
    ) -> Result<Option<InvocationCreationRecord>, WorkerExecutorError> {
        Ok(None)
    }

    /// Prepares a primary runtime after it has been created, but before it can be invoked.
    /// This can be used to restore the previous state of the worker, but by general it can be no-op.
    ///
    /// If the result is:
    /// - Err() - a fatal error happened during preparation that cannot be retried
    /// - Ok(PreparedInstance::Ready(..)) - the preparation succeeded and the instance is ready to be used
    /// - Ok(PreparedInstance::Retry(RetryDecision::Immediate)) - the preparation has been interrupted by an error but should be retried immediately
    /// - Ok(PreparedInstance::Retry(RetryDecision::Delayed())) - the preparation has been interrupted by an error and should be retried after a delay
    /// - Ok(PreparedInstance::Retry(RetryDecision::ReacquirePermits)) - the preparation has been interrupted by an error, but should be retried immediately after dropping and reacquiring te permits
    /// - Ok(PreparedInstance::Retry(RetryDecision::None)) - the preparation has been interrupted and should not be retried, but it is not an error (example: suspend after resuming a previously interrupted invocation)
    fn prepare_instance(
        agent_id: &AgentId,
        runtime: &mut crate::worker::instance::PrimaryRuntime<Ctx>,
    ) -> impl Future<Output = Result<PreparedInstance, WorkerExecutorError>> + Send;

    /// Callback called when the executor's shard assignment has been changed
    fn on_shard_assignment_changed<T: HasAll<Ctx> + Send + Sync + 'static>(
        this: &T,
    ) -> impl Future<Output = Result<(), anyhow::Error>> + Send;
}

/// How the preparation of an instance ended ([`ExternalOperations::prepare_instance`]).
pub enum PreparedInstance {
    /// The instance is ready for the invocation loop. On a durable agent that is not serial,
    /// the invocations that replay left in flight continue in the loop's busy period; the
    /// Store keeps running them meanwhile.
    Ready(Vec<crate::worker::RecoveredInvocation>),
    /// The preparation stopped, and the start goes on as the decision says.
    Retry(RetryDecision),
}

impl PreparedInstance {
    /// The preparation that ended with `decision`, which is `None` when the instance is ready
    /// with no invocation in flight.
    pub fn from_decision(decision: Option<RetryDecision>) -> Self {
        match decision {
            None => Self::Ready(Vec::new()),
            Some(decision) => Self::Retry(decision),
        }
    }

    /// The retry decision of a preparation that stopped.
    pub fn retry_decision(&self) -> Option<RetryDecision> {
        match self {
            Self::Ready(_) => None,
            Self::Retry(decision) => Some(decision.clone()),
        }
    }
}

/// A required interface to be implemented by the worker context's public state.
///
/// It is used to "connect" to a worker's event stream
pub trait PublicWorkerIo {
    /// Gets the event service created for the worker, which can be used to
    /// subscribe to worker events.
    fn event_service(&self) -> Arc<dyn WorkerEventService + Send + Sync>;
}

/// Functions to manipulate and query the current invocation context
pub trait InvocationContextManagement {
    /// Removes an inherited span without finishing it
    fn remove_span(&mut self, span_id: &SpanId) -> Result<(), WorkerExecutorError>;

    /// Clones every element of the stack belonging to the given current span id, and sets
    /// the inherited flag to true on them, without changing the spans in this invocation context.
    fn clone_as_inherited_stack(&self, current_span_id: &SpanId) -> InvocationContextStack;
}

pub enum LogEventEmitBehaviour {
    /// Always emit all log event
    Always,
    /// Emit log events only during live mode
    LiveOnly,
}

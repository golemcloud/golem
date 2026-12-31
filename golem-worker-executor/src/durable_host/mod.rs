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

// WASI Host implementation for Golem, delegating to the core WASI implementation (wasmtime_wasi)
// implementing the Golem specific instrumentation on top of it.

mod attribution;
pub(crate) mod authorization;
pub mod blobstore;
mod call_coordinator;
mod calls;
pub(crate) mod cancel_delivery;
mod construction;
mod entity_context;
mod error_history;
pub use error_history::StderrRead;
mod execution_state;
mod file_lock;
mod filesystem;
mod invocation;
pub mod invocation_lifecycle;
pub(crate) mod never_live;
mod recovery;
mod replay_to_live;
mod resources;
pub(crate) mod snapshots;
mod wasi;
pub(crate) use attribution::{InvocationAttribution, InvocationKey, with_import_access};
pub(crate) use authorization::context::{
    add_wallet_card, adopt_recorded_wallet_generation,
    agent_effective_surface_from_component_metadata, agent_initial_card_from_component_metadata,
    agent_monomorphization_context, apply_invocation_wallet_pin, authority_snapshot_is_current_at,
    authorize_effective_surface, card_holder_is_agent, next_drainable_card_events,
    owner_effective_surface, owner_effective_surface_from_component_metadata,
    owner_monomorphization_context, owner_revoked_card_ids, record_permission_decisions,
    remove_wallet_card, remove_wallet_cards, replace_wallet_cards,
    standalone_effective_surface_from_wallet, standalone_initial_card,
    transfer_started_removes_source_membership,
};
#[cfg(test)]
use authorization::context::{
    assert_live_authorization, derive_permission_uuid, derive_permission_uuid_for_sequence,
    expired_wallet_card_ids_at,
};
use authorization::context::{
    component_baseline_effective_surface_from_wallet, live_scope_root_cards_from_states,
};
pub(crate) use error_history::{last_error, recover_stderr_logs};
#[cfg(test)]
use filesystem::component_file_node;
pub use filesystem::{EffectHistory, EffectRelease, FilesystemDelivery, FilesystemOrder};
pub(crate) use filesystem::{filesystem_gone, get_file_system_node};
pub(crate) use invocation::SettlementWalk;
pub use invocation::{DeferredPrimaryCause, DeferredPrimaryFailure};
#[cfg(test)]
use invocation::{
    FailureAttribution, drain_give_up_retry_state, ephemeral_terminal_decision,
    ephemeral_terminal_trap, failure_attribution,
};
#[cfg(test)]
pub(crate) use invocation::{ephemeral_suspend_trap, terminal_entry_refusal};
pub(crate) use recovery::selected_recovery_error;
#[cfg(test)]
use recovery::{
    prepare_failure, recovered_restart, recovered_status, should_replay_invocation,
    should_restart_after_shard_assignment_change,
};
use replay_to_live::{
    LiveFinalization, StoreReplayState, begin_local_live_continuation, begin_replay_to_live,
};
pub(crate) use replay_to_live::{
    is_tool_attachment_live_admission_rejection, never_live_ended_error,
    tool_attachment_live_admission_cancelled_error, tool_attachment_live_admission_rejected_error,
};
#[cfg(test)]
use resources::validate_unshared_memory_growth;
pub(crate) use snapshots::perform_at_update_point;
#[cfg(test)]
use snapshots::{payload_download_failure, snapshot_entry_read_failure};
mod cli;
mod clocks;
pub(crate) mod concurrent;
mod config;
mod deferred_bytes;
pub mod durability;
pub mod durable_session;
pub mod durable_stream;
pub mod entity;
pub mod external_durable_stream;
pub mod golem;
pub mod http;
mod input_observation;
pub mod io;
pub mod keyvalue;
mod logging;
pub(crate) mod outgoing_caller;
pub mod p3;
pub(crate) mod permissions;
pub mod quota;
mod random;
pub mod rdbms;
pub(crate) mod replay_application;
pub(crate) mod replay_state;
#[cfg(any(test, feature = "test-utils"))]
pub struct TestEntityBoundaryClaim(pub(crate) concurrent::ReplayCallHandle);
#[cfg(any(test, feature = "test-utils"))]
impl TestEntityBoundaryClaim {
    pub fn start_idx(&self) -> OplogIndex {
        self.0.start_idx()
    }
}
#[cfg(any(test, feature = "test-utils"))]
pub use replay_state::ReplayEvent as TestReplayEvent;
pub(crate) mod revision_update;
pub mod runtime_image;
pub mod schema_value_stream;
mod secrets;
pub use schema_value_stream::CoreTypesHost;
pub use secrets::resolver::{
    ResolvedSecretRevision, SecretEgressOperation, SecretEgressResolution, SecretEgressSource,
    resolve_secret,
};
pub mod rpc;
pub(crate) mod sockets;
pub mod stream_bus;
pub(crate) mod stream_outcome;
pub mod stream_transport;
mod suspendable_wait;
pub mod tail_work;
pub mod tool;
pub mod websocket;

tokio::task_local! {
    static ENTITY_CANCELLATION_MASKED: ();
}

/// The per-call quota an outbound durable call is charged against: the per-invocation call
/// limits and the monthly account budgets exist for outgoing HTTP and for agent RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaClass {
    Http,
    Rpc,
}

impl QuotaClass {
    /// The quota class a recorded durable call is charged against, or `None` when calls of this
    /// kind are not quota-charged. This is the single mapping from recorded call kind to quota:
    /// the charging sites name their class directly, and the replay cursor uses this to report
    /// which classes still have an unclaimed retained `Start` waiting for its owner (see
    /// `WorkerState::durable_call_is_fresh`), so the two must agree on the recorded kinds.
    ///
    pub(crate) fn of_recorded_call(function_name: &HostFunctionName) -> Option<Self> {
        match function_name {
            HostFunctionName::P3HttpClientSend
            | HostFunctionName::McpToolCall
            | HostFunctionName::GolemAgentDurableStreamReaderRead
            | HostFunctionName::GolemAgentDurableStreamWriterAppend => Some(Self::Http),
            HostFunctionName::GolemRpcWasmRpcTrigger
            | HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult => Some(Self::Rpc),
            _ => None,
        }
    }
}

pub(crate) async fn without_entity_cancellation<F: Future>(future: F) -> F::Output {
    ENTITY_CANCELLATION_MASKED.scope((), future).await
}

/// How a refused write of the failure of an invocation, or of the status after it, ends that
/// invocation. A refusal of the agent's own oplog takes the classification of its agent error:
/// `OplogFailed` is terminal, and `RecoveryRequired` is an infrastructure recovery.
#[derive(Debug)]
pub(crate) enum TerminalEntryRefusal {
    /// The oplog failed for good: an archive layer did not store it, or it does not read. The
    /// invocation fails with its trap, and the agent stops with this error.
    OplogFailed(WorkerExecutorError),
    /// The oplog storage did not answer. The agent recovers with this error, and the invocation
    /// stays pending.
    RecoveryRequired(WorkerExecutorError),
    /// A fence, or a refusal that says nothing of the oplog. Nothing is published: after a fence,
    /// the new owner of the shard runs the invocation.
    Unpublished,
}

use crate::durable_host::durability::collect_named_retry_policies;
use crate::durable_host::io::{ManagedStdErr, ManagedStdIn, ManagedStdOut};
use crate::durable_host::replay_state::{
    ReplayStartClaimOutcome, ReplayState, ReplayToLiveOutcome, ReplayToLiveRole, StartClaim,
};
use crate::metrics::ephemeral::record_non_suspending_failure;
use crate::metrics::wasm::{record_number_of_replayed_functions, record_resume_worker};
use crate::model::event::InternalWorkerEvent;
use crate::model::{
    AgentConfig, ExecutionStatus, FailureProvenance, HydratedUpdate, InvocationContext, LastError,
    SnapshotReplayPurpose, TrapType,
};
use crate::services::active_agents::MemoryGrant;
use crate::services::agent_filesystem::FilesystemGenerationHandle;
use crate::services::agent_types::AgentTypesService;
use crate::services::agent_webhooks::AgentWebhooksService;
use crate::services::blob_store::BlobStoreService;
use crate::services::card::{CardService, CardState};
use crate::services::card_interest::CardInterestIndex;
use crate::services::component::ComponentService;
use crate::services::environment_state::EnvironmentStateService;
use crate::services::file_loader::FileLoader;
use crate::services::golem_config::GolemConfig;
use crate::services::key_value::KeyValueService;
use crate::services::linear_memory::{
    LinearMemoryTracker, SHARED_LINEAR_MEMORY_ERROR, UnsharedMemoryGrowth,
};
use crate::services::oplog::{
    CommitLevel, Oplog, OplogError, OplogOps, OplogPayloadDownloadError, OplogService,
    UnreadableOplog,
};
use crate::services::promise::PromiseService;
use crate::services::quota::QuotaService;
use crate::services::rdbms::RdbmsService;
use crate::services::resource_limits::AtomicResourceEntry;
use crate::services::rpc::Rpc;
use crate::services::scheduler::SchedulerService;
use crate::services::shard::ShardService;
use crate::services::worker::WorkerService;
use crate::services::worker_event::WorkerEventService;
use crate::services::worker_fork::WorkerForkService;
use crate::services::worker_proxy::WorkerProxy;
use crate::services::{
    HasActiveAgents, HasAll, HasConfig, HasOplog, HasWorker, worker_enumeration,
};
use crate::services::{HasComponentService, HasOplogService, HasWorkerService};
use crate::wasi_filesystem::AgentDescriptor;
use crate::wasi_filesystem::p2::types::{FileInputStream, FileOutputStream};
use crate::wasi_host;
use crate::worker::agent_config::effective_agent_config;
use crate::worker::instance::{OwnerExecution, OwnerRuntimeResources};
use crate::worker::invocation::{
    AgentExportFuncs, InvokeResult, ReturnRecorder, invocation_uses_streams,
    invoke_observed_and_traced, load_load_snapshot_guest, lower_invocation,
};
use crate::worker::owner_lane::OwnerInvocationId;
use crate::worker::owner_wallet::{
    AuthorityScopeInputs, CardEventBoundary, OwnerAuthoritySnapshot, WalletCards, WalletSnapshot,
};
use crate::worker::start_outcome::{self, BaselineRole, SnapshotRecoveryResult};
use crate::worker::status::{StatusError, calculate_last_known_status_with_checkpoint};
use crate::worker::{InvocationFailureDecision, RetryDecision, Worker};
use crate::workerctx::{
    ExternalOperations, GuestCallEnd, InvocationContextManagement, InvocationHooks,
    InvocationManagement, PreparedInstance, PublicWorkerIo, ResultRecordedAt, StatusManagement,
    UpdateManagement, WorkerCtx,
};
use anyhow::anyhow;
use async_trait::async_trait;

use crate::resource_runtime::{ResourceStore, Uri};
pub(crate) use concurrent::{CallReplayOutcome, DurableCallSession, NotCancellable};
pub use durability::*;
use golem_common::base_model::oplog::QueuedCardEvent;
use golem_common::model::InterruptKind;
use golem_common::model::TransactionId;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::TypedAgentConfigEntry;
use golem_common::model::agent::{AgentMode, ParsedAgentKey, ResolvedOwnerContext};
use golem_common::model::card::{
    AgentCardHolder, CardHolder, CardId, InvocationWalletPin, PermissionTarget, ScopeCard,
    StoredCard, WalletVersionToken,
};
use golem_common::model::component::{CanonicalFilePath, ComponentRevision};
use golem_common::model::entity::{
    AgentEntity, EntityInvocationScope, FilesystemCapability, InvocationExecutionMode, OwnerRuntime,
};
#[cfg(test)]
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::{
    InvocationContextSpan, InvocationContextStack, SpanId,
};
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::payload::types::{
    SerializableToolAdmissionRefusal, SerializableToolPositionalRequest,
};
use golem_common::model::oplog::{
    AgentError, AgentResourceId, DurableFunctionType, DurableInvocationId,
    EphemeralCannotSuspendError, LogLevel, OplogEntry, OplogErrorKind, OplogIndex, RawSnapshotData,
    SnapshotAssistedUpdateDetails, UpdateDescription,
};
use golem_common::model::regions::OplogRegion;
use golem_common::model::retry_policy::NamedRetryPolicy;
use golem_common::model::{
    AgentId, AgentInvocation, AgentInvocationOutput, AgentInvocationResult, AgentStatus,
    AgentStatusRecord, IdempotencyKey, OwnedAgentId, PendingCardEventRef, PendingUpdateRef,
    RetryContext, RetryVerdict, ScheduledAction, Timestamp,
};
use golem_common::model::{PredicateValue, RetryPolicyState, RetryProperties};
use golem_common::resource_runtime::ResourceTypeId;
use golem_service_base::error::worker_executor::{GolemSpecificWasmTrap, WorkerExecutorError};
use golem_service_base::model::component::Component;
use golem_service_base::model::{
    ComponentFileSystemNode, ComponentFileSystemNodeDetails, GetFileSystemNodeResult,
};
use http_body_util::BodyExt;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fmt::{Debug, Display, Formatter};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime};
use std::vec;

use golem_common::base_model::component_metadata::AgentTypeProvisionConfig;
use golem_service_base::model::auth::{AuthCtx, AuthorizationError};
use tracing::{Instrument, Level, debug, error, info, span, warn};
use try_match::try_match;
use uuid::Uuid;
use wasmtime::component::{Instance, Resource, ResourceAny};
use wasmtime::{AsContext, AsContextMut, MemoryKind};
use wasmtime_wasi::{
    I32Exit, IoCtx, IoData, IoView, ResourceTable, WasiCtx, WasiCtxView, WasiView,
};
use wasmtime_wasi_http::{HttpConnectionPool, RequestOptions, WasiHttpCtx};

/// Hooks providing the custom HTTP request handling needed for durable
/// execution. Stored on `DurableWorkerCtx` and exposed via `WasiHttpCtxView`
/// for `wasmtime-wasi-http`.
#[derive(Clone)]
pub struct DurableHttpHooks {
    /// Connection pool used for outgoing HTTP requests.
    pub connection_pool: Option<HttpConnectionPool>,
    /// Shared replay flag that durable execution toggles when transitioning
    /// between live and replay modes. When `true`, outgoing HTTP requests are
    /// deferred so that they can be replayed from the oplog instead.
    pub is_replay: Arc<AtomicBool>,
}

/// Controls how strictly the host filters side-effects performed by user code during an
/// agent invocation.
///
/// `Normal` is the default and applies to every invocation that is not explicitly marked
/// read-only. `ReadOnly` is set automatically by the worker-executor around the invocation
/// of any agent method whose [`AgentMethod::read_only`] metadata is `Some(_)`. While
/// `ReadOnly` is active, outgoing HTTP and RPC host calls are trapped before they are
/// performed and before any oplog entry is written, surfacing a typed
/// [`AgentError::ReadOnlyViolation`] to the SDK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvocationStrictness {
    /// No additional restrictions beyond the normal durability/persistence machinery.
    Normal,
    /// The invocation is restricted to read-only host calls. Outgoing HTTP and RPC calls
    /// trap immediately with [`AgentError::ReadOnlyViolation`].
    ReadOnly,
}

/// Proof that one stable live authority snapshot admitted a semantic host operation.
/// It deliberately carries no authority state and does not retain the boundary lock.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LiveAuthorizationPermit {
    pub(crate) _private: (),
}

/// The inputs from which [`Self::derive`] derives the idempotency key of one durable call once its
/// `Start` index is known: the invocation the call belongs to, and the logical position that an entity
/// Store assigns to the call. Without a logical position the key derives from the `Start` index,
/// which live execution and replay agree on. The call site takes these inputs from the begun call
/// before the `Start` is appended, because the request is built without access to the context.
#[derive(Debug, Clone)]
pub struct IdempotencyKeyPosition {
    parent: golem_common::model::InvocationId,
    logical: Option<OplogIndex>,
}

impl IdempotencyKeyPosition {
    pub(crate) fn derive(&self, start_index: OplogIndex) -> IdempotencyKey {
        IdempotencyKey::derived(
            &IdempotencyKey::from_uuid(self.parent.0),
            self.index(start_index),
        )
    }

    /// The oplog index the key derives from: the logical position, or else the `Start` index.
    pub(crate) fn index(&self, start_index: OplogIndex) -> OplogIndex {
        self.logical.unwrap_or(start_index)
    }
}

/// Partial implementation of the WorkerCtx interfaces for adding durable execution to workers.
pub struct DurableWorkerCtx<Ctx: WorkerCtx> {
    table: Arc<Mutex<ResourceTable>>, // Required because of the dropped Sync constraints in https://github.com/bytecodealliance/wasmtime/pull/7802
    wasi: Arc<Mutex<WasiCtx>>, // Required because of the dropped Sync constraints in https://github.com/bytecodealliance/wasmtime/pull/7802
    io_ctx: Arc<Mutex<IoCtx>>,
    stdin: ManagedStdIn,
    wasi_http: WasiHttpCtx,
    http_hooks: DurableHttpHooks,
    pub owned_agent_id: OwnedAgentId,
    runtime: OwnerRuntime,
    executable: crate::workerctx::WorkerCtxExecutable,
    filesystem: FilesystemCapability,
    entity_invocation_scope: Option<EntityInvocationScope>,
    entity_tool_operation: Option<tool::operation::OwnerToolOperation>,
    entity_cancellation: Option<tokio_util::sync::CancellationToken>,
    pub(crate) entity_body_finalization: crate::worker::entity_invocation::EntityBodyFinalization,
    pub(crate) tool_trap_disposal: Arc<AtomicBool>,
    producer_disposal_tasks: Option<crate::worker::tasks::NativeReconstructionTasks>,
    pub(crate) tool_frontends: Option<Arc<stream_transport::ToolFrontendScope>>,
    pub(crate) host_initiations: Option<Arc<concurrent::initiation_owner::InitiationOwner<Ctx>>>,
    schema_producers: stream_outcome::ProducerOutcomeScope,
    /// The owners of the invocations' schema output tasks; teardown takes and stops them.
    schema_output_tasks: Mutex<Option<Vec<Arc<crate::worker::tasks::NativeReconstructionTasks>>>>,
    owner_execution: Arc<OwnerExecution>,
    pub(crate) runtime_suspension: Option<Arc<crate::worker::suspension::RuntimeStore>>,
    pub(crate) guest_imports: Arc<durability::GuestImportNumbering>,
    /// Which invocation each task group of this Store belongs to; see [`attribution`].
    pub(crate) attribution: attribution::InvocationAttribution,
    _owner_resources: Arc<OwnerRuntimeResources>,
    entity_reconstruction_claim_hook:
        Option<Arc<dyn crate::workerctx::EntityReconstructionClaimHook>>,
    replay_admission_hook: Option<Arc<dyn crate::workerctx::ReplayAdmissionHook>>,
    pub public_state: PublicDurableWorkerState<Ctx>,
    state: PrivateDurableWorkerState,
    filesystem_generation_handle: FilesystemGenerationHandle,
    filesystem_preopen: Option<AgentDescriptor>,
    execution_status: Arc<RwLock<ExecutionStatus>>,
    stream_runtime_teardown: Arc<AtomicBool>,
    pub websocket_connection_pool: websocket::WebSocketConnectionPool,
    resource_limits: Arc<AtomicResourceEntry>,
    linear_memory: LinearMemoryTracker,
    /// Per-instance cache of resolved typed guest export handles, populated
    /// lazily on first use during invocation dispatch.
    agent_export_funcs: AgentExportFuncs,
    /// The Store's file locks; dropping the context releases them.
    file_locks: Option<crate::worker::file_locks::FileLockHolder>,
    /// The bases of the runtime images of an agent whose snapshots are runtime images: the
    /// memories after the core initializer, and the last image written or restored.
    pub(crate) runtime_images: Option<runtime_image::agent::AgentImages>,
    _store_alive_guard: StoreAliveGuard,
}

pub(crate) struct PrimaryInvocationBody {
    registration: crate::worker::owner_lane::OwnerInvocationRegistration,
}

/// Golem accounts every Wasmtime memory the same way: guest linear memories and the GC heaps
/// that Wasmtime grows for the GC proposal through the same limiter callbacks
/// (`MemoryKind::GcHeap`). GC heap growth takes an admission grant, counts toward the agent's
/// memory limit and plan quotas. Refusing growth of an existing GC heap allows Wasmtime to
/// collect before reporting allocation failure; linear memory and initial GC allocation
/// retain immediate typed failures.
///
/// GC heap growth depends on collector timing, so replay can grow differently than the live run
/// did. Reconstruction reuses prepaid startup bytes and records an absolute
/// `MemorySizeReconciled` hint at the accounting cutover. Subsequent committed growth records
/// `GrowMemory` deltas once allocation reconciliation and accounting activation are complete,
/// even if replay settlement still prevents live effects. Growth is not a checked replay fact.
pub trait DurableResourceLimiter<Ctx: WorkerCtx> {
    fn durable_worker_ctx(&mut self) -> &mut DurableWorkerCtx<Ctx>;

    fn durable_memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
        kind: MemoryKind,
    ) -> impl Future<Output = wasmtime::Result<bool>> + Send {
        let ctx = self.durable_worker_ctx();
        async move {
            ctx.admit_unshared_memory_growth(current, desired, maximum, kind)
                .await
        }
    }

    fn durable_memory_grown(&mut self, current: usize, desired: usize) -> bool {
        let delta = desired.saturating_sub(current) as u64;
        if delta > 0 {
            self.durable_worker_ctx().increase_memory(delta);
            true
        } else {
            false
        }
    }

    fn durable_memory_grow_failed(&mut self) -> wasmtime::Result<()> {
        self.durable_worker_ctx().unshared_memory_growth_failed();
        Ok(())
    }
}

/// Increments the live-`Store` gauge on construction and decrements it on drop.
/// Held as a field of [`DurableWorkerCtx`], which is the data of the wasmtime
/// `Store`, so the gauge follows the `Store`'s true lifetime regardless of which
/// reference keeps it alive. A persistent gap above the resident-worker count
/// indicates `Store`s retained after their worker was deleted.
struct StoreAliveGuard {
    entity_kind: Option<&'static str>,
}

impl StoreAliveGuard {
    fn new(runtime: &OwnerRuntime) -> Self {
        crate::metrics::workers::inc_worker_store_alive();
        let entity_kind = match runtime {
            OwnerRuntime::Agent => {
                crate::metrics::workers::inc_primary_store_alive();
                None
            }
            OwnerRuntime::Entity(entity) => {
                let entity_kind = entity.kind_label();
                crate::metrics::workers::inc_entity_store_alive(entity_kind);
                Some(entity_kind)
            }
        };
        StoreAliveGuard { entity_kind }
    }
}

impl Drop for StoreAliveGuard {
    fn drop(&mut self) {
        crate::metrics::workers::dec_worker_store_alive();
        match self.entity_kind {
            Some(entity_kind) => crate::metrics::workers::dec_entity_store_alive(entity_kind),
            None => crate::metrics::workers::dec_primary_store_alive(),
        }
    }
}

const DERIVED_CARD_ID_CONTEXT: &str = "golem:permissions:derived-card-id:v1";
const TRANSFER_ID_CONTEXT: &str = "golem:permissions:transfer-id:v1";
const INSTALLED_CHILD_CARD_ID_CONTEXT: &str = "golem:permissions:installed-child-card-id:v1";
const SCOPE_CARD_ID_CONTEXT: &str = "golem:permissions:scope-card-id:v1";
const UUID_V7_MAX_TIMESTAMP: u64 = (1_u64 << 48) - 1;

/// Guard for the per-invocation wall-clock deadline of one invocation; see
/// [`DurableWorkerCtx::arm_invocation_deadline`]. Holds the deadline's state and the timer
/// task; dropping it aborts the timer and withdraws a fired deadline from the Store's count of
/// exceeded deadlines, so the deadline never outlives its invocation.
pub struct InvocationDeadline {
    state: Arc<std::sync::Mutex<InvocationDeadlineState>>,
    exceeded: Arc<AtomicUsize>,
    duration: Option<Duration>,
    timer: Option<tokio::task::JoinHandle<()>>,
}

/// The state of one invocation deadline. The timer moves `Armed` to `Fired`, and
/// [`InvocationDeadline::disarm`] moves `Armed` to `Disarmed`; whichever comes first wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InvocationDeadlineState {
    Armed,
    Fired,
    Disarmed,
}

/// Guard for the post-completion tail-work deadline. When the deadline fires it cooperatively
/// interrupts store tasks; dropping the guard aborts the timer and clears the latch before the
/// next guest call.
pub(crate) struct TailWorkDeadline {
    latch: Arc<AtomicBool>,
    duration: Duration,
    timer: Option<tokio::task::JoinHandle<()>>,
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    #[cfg(any(test, feature = "test-utils"))]
    pub fn test_stage_replay_applications(
        &mut self,
        events: Vec<TestReplayEvent>,
    ) -> Result<(), WorkerExecutorError> {
        self.state.replay_state.test_stage_replay_events(events);
        replay_application::reserve(self)
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn test_replay_application_state(&self) -> (Vec<(usize, bool)>, u64, u64, bool) {
        use futures::FutureExt;
        (
            self.state
                .replay_applications
                .iter()
                .map(|application| {
                    (
                        Arc::as_ptr(application) as usize,
                        application.result.clone().now_or_never().is_some(),
                    )
                })
                .collect(),
            self.state.wallet_generation,
            self.state.owner_wallet.snapshot().generation,
            self.state.owner_wallet.validate_current().is_ok(),
        )
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn test_set_historical_wallet_generation(&mut self, generation: u64) {
        assert!(self.state.replay_applications.is_empty());
        self.state.wallet_generation = generation;
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn test_refuse_next_metadata_admission(&self) {
        self.public_state
            .worker()
            .tasks
            .test_refuse_next_metadata_admission();
    }

    pub(crate) fn suspension_policy(
        &self,
    ) -> Option<(
        WakeupScheduler,
        crate::services::golem_config::SuspendConfig,
    )> {
        // A never-live owner never suspends: its wakeup would create a promise and schedule its
        // completion in the shared scheduler.
        (self.agent_mode() == AgentMode::Durable && !self.state.never_live).then(|| {
            (
                self.state.wakeup_scheduler(
                    self.public_state
                        .worker()
                        .get_initial_worker_metadata()
                        .fingerprint,
                ),
                self.state.config.suspend.clone(),
            )
        })
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn test_install_entity_tool_operation(
        &mut self,
        parent: OwnerInvocationId,
        call_mode: crate::worker::owner_lane::EntityCallMode,
    ) -> Result<(), WorkerExecutorError> {
        let scope = self.entity_invocation_scope().cloned().ok_or_else(|| {
            WorkerExecutorError::runtime("Entity invocation scope is not installed")
        })?;
        let operation = self.owner_execution.tool_operations().create(
            tool::operation::OwnerToolOperationContext {
                parent,
                call_mode,
                activation: scope.activation().clone(),
                caller: self
                    .invocation_caller()
                    .map_err(|error| WorkerExecutorError::runtime(format!("{error:#}")))?,
                descriptor: golem_common::model::entity::EntityInvocationDescriptor::Tool(
                    golem_common::model::entity::ToolInvocationDescriptor {
                        attempt_ordinal: 0,
                        command_path: Vec::new(),
                        args: Vec::new(),
                        has_stdin: false,
                        has_stdout: false,
                        declares_stdout: false,
                        has_stderr: false,
                        declares_stderr: false,
                        output_contract: golem_common::model::entity::ToolOutputContract {
                            result: None,
                            errors: Vec::new(),
                        },
                    },
                ),
                input: golem_common::schema::TypedSchemaValue::new(
                    golem_common::schema::SchemaGraph::anonymous(
                        golem_common::schema::SchemaType::tuple(Vec::new()),
                    ),
                    golem_common::schema::SchemaValue::Tuple {
                        elements: Vec::new(),
                    },
                ),
                caching: Arc::default(),
            },
        );
        let operation = operation
            .accept(scope.invocation_id().clone())
            .ok_or_else(|| WorkerExecutorError::runtime("Tool operation registration failed"))?;
        self.set_entity_tool_operation(operation)
    }

    pub(crate) fn entity_reconstruction_claim_hook(
        &self,
    ) -> Option<Arc<dyn crate::workerctx::EntityReconstructionClaimHook>> {
        self.entity_reconstruction_claim_hook.clone()
    }

    pub(crate) fn replay_admission_hook(
        &self,
    ) -> Option<Arc<dyn crate::workerctx::ReplayAdmissionHook>> {
        self.replay_admission_hook.clone()
    }

    pub(crate) fn is_live(&self) -> bool {
        self.state.is_live()
    }

    pub(crate) fn filesystem_generation_handle(&self) -> FilesystemGenerationHandle {
        match self
            .public_state
            .worker()
            .owner_runtime_resources()
            .filesystem_generation_handle()
        {
            Ok(published) => self
                .filesystem_generation_handle
                .with_published_phase(&published),
            Err(_) => self.filesystem_generation_handle.clone(),
        }
    }

    pub(crate) fn activate_resident_generation_handle(
        &mut self,
        generation_handle: FilesystemGenerationHandle,
    ) {
        self.filesystem_generation_handle = generation_handle;
    }

    /// Whether the code of this Store has a filesystem: that of the agent, or, for a tool without
    /// access to the files of the agent, its private directories.
    pub(crate) fn has_filesystem(&self) -> bool {
        self.filesystem == FilesystemCapability::Capable
            || self.filesystem_generation_handle.tool_view().is_some()
    }

    pub(crate) fn filesystem_preopen(&self) -> AgentDescriptor {
        self.filesystem_preopen
            .as_ref()
            .expect("filesystem preopen requested after guest resource disposal")
            .clone()
    }

    pub(crate) fn dispose_trapped_guest_resources(&mut self) {
        *self.table.lock().unwrap() = ResourceTable::new();
        drop(self.filesystem_preopen.take());
        self.state.open_filesystem_input_streams.clear();
        self.state.open_filesystem_output_streams.clear();
        self.state.pollable_origins.clear();
        drop(self.file_locks.take());
    }

    /// The idempotency key of an accessor call. It takes the next entity logical position, so an
    /// accessor call must derive its key exactly once, in live execution and in replay alike.
    /// A Store-holding call takes its position when it begins; see
    /// [`concurrent::DurableCallSession::idempotency_key_position`].
    pub(crate) fn derive_idempotency_key(&mut self, oplog_index: OplogIndex) -> IdempotencyKey {
        let logical = self.state.take_logical_key_position();
        self.idempotency_key_position(logical).derive(oplog_index)
    }

    pub fn idempotency_key_position(&self, logical: Option<OplogIndex>) -> IdempotencyKeyPosition {
        IdempotencyKeyPosition {
            parent: self
                .state
                .get_current_idempotency_key()
                .unwrap_or_else(|| Uuid::new_v4().into()),
            logical,
        }
    }

    /// Returns the per-instance cache of resolved typed guest export handles.
    pub(crate) fn agent_export_funcs(&self) -> &AgentExportFuncs {
        &self.agent_export_funcs
    }

    /// Returns a mutable reference to the per-instance cache of resolved typed
    /// guest export handles.
    pub(crate) fn agent_export_funcs_mut(&mut self) -> &mut AgentExportFuncs {
        &mut self.agent_export_funcs
    }

    pub(crate) fn table(&mut self) -> &mut ResourceTable {
        Arc::get_mut(&mut self.table)
            .expect("ResourceTable is shared and cannot be borrowed mutably")
            .get_mut()
            .expect("ResourceTable mutex must never fail")
    }

    pub fn register_filesystem_input_stream(&mut self, rep: u32, stream: FileInputStream) {
        self.state.open_filesystem_input_streams.insert(rep, stream);
    }

    /// What each P2 directory entry stream still holds, keyed by its resource rep.
    pub(crate) fn directory_entry_streams(
        &mut self,
    ) -> &mut HashMap<u32, crate::wasi_filesystem::recipe::DirectoryEntryStreamSize> {
        &mut self.state.directory_entry_streams
    }

    pub(crate) fn registered_file_input_stream(&self, rep: u32) -> Option<&FileInputStream> {
        self.state.open_filesystem_input_streams.get(&rep)
    }

    pub(crate) fn registered_file_output_stream(&self, rep: u32) -> Option<&FileOutputStream> {
        self.state.open_filesystem_output_streams.get(&rep)
    }

    pub fn register_filesystem_output_stream(&mut self, rep: u32, stream: FileOutputStream) {
        self.state
            .open_filesystem_output_streams
            .insert(rep, stream);
    }

    /// Returns whether the given direction of a TCP socket's one-shot stream has
    /// already been acquired (taken). Used by the durable P3 socket wrappers to
    /// gate `send`/`receive` so a second call returns `InvalidState`.
    pub(crate) fn is_tcp_stream_taken(
        &self,
        socket_rep: u32,
        direction: TcpSocketStreamDirection,
    ) -> bool {
        self.state
            .socket_entries
            .get(&socket_rep)
            .map(|taken| match direction {
                TcpSocketStreamDirection::Send => taken.send_taken,
                TcpSocketStreamDirection::Receive => taken.receive_taken,
            })
            .unwrap_or(false)
    }

    /// Marks the given direction of a TCP socket's one-shot stream as acquired.
    pub(crate) fn mark_tcp_stream_taken(
        &mut self,
        socket_rep: u32,
        direction: TcpSocketStreamDirection,
    ) {
        let taken = self
            .state
            .socket_entries
            .get_mut(&socket_rep)
            .expect("TCP socket entry");
        match direction {
            TcpSocketStreamDirection::Send => taken.send_taken = true,
            TcpSocketStreamDirection::Receive => taken.receive_taken = true,
        }
    }

    fn io_ctx(&mut self) -> &mut IoCtx {
        Arc::get_mut(&mut self.io_ctx)
            .expect("WasiCtx is shared and cannot be borrowed mutably")
            .get_mut()
            .expect("WasiCtx mutex must never fail")
    }

    pub fn agent_id(&self) -> &AgentId {
        &self.owned_agent_id.agent_id
    }

    pub fn owned_agent_id(&self) -> &OwnedAgentId {
        &self.owned_agent_id
    }

    pub fn runtime(&self) -> &OwnerRuntime {
        &self.runtime
    }

    pub fn filesystem_capability(&self) -> FilesystemCapability {
        self.filesystem
    }

    pub fn created_by(&self) -> AccountId {
        self.state.created_by
    }

    pub(crate) fn account_resource_limits(&self) -> Arc<AtomicResourceEntry> {
        self.resource_limits.clone()
    }

    pub fn created_by_email(&self) -> &AccountEmail {
        &self.state.created_by_email
    }

    pub fn parsed_agent_id(&self) -> Option<ParsedAgentKey> {
        self.state.owner_context.agent().cloned()
    }

    pub fn owner_context(&self) -> &ResolvedOwnerContext {
        &self.state.owner_context
    }

    pub fn agent_mode(&self) -> AgentMode {
        self.execution_status.read().unwrap().agent_mode()
    }

    pub fn component_metadata(&self) -> Option<&Component> {
        self.state.component_metadata.as_ref()
    }

    pub fn require_component_metadata(&self) -> Result<&Component, WorkerExecutorError> {
        self.component_metadata().ok_or_else(|| {
            WorkerExecutorError::invalid_request("operation requires a component executable")
        })
    }

    pub fn component_revision(&self) -> golem_common::model::component::ComponentRevision {
        self.component_metadata()
            .map(|component| component.revision)
            .unwrap_or(golem_common::model::component::ComponentRevision::INITIAL)
    }

    pub fn owner_environment_identity(
        &self,
    ) -> &golem_common::model::environment::EnvironmentIdentity {
        &self.state.environment_identity
    }

    pub fn executable_component_metadata(&self) -> Option<&Component> {
        match &self.executable {
            crate::workerctx::WorkerCtxExecutable::Component(component) => Some(component),
            crate::workerctx::WorkerCtxExecutable::Native { .. } => None,
        }
    }

    pub fn owner_component_metadata(&self) -> Option<&Component> {
        if matches!(
            self.owner_context(),
            ResolvedOwnerContext::StandaloneTool(_)
        ) {
            return None;
        }
        match &self.runtime {
            OwnerRuntime::Agent => self.state.component_metadata.as_ref(),
            OwnerRuntime::Entity(_) => self.state.owner_component_metadata.as_deref(),
        }
    }

    pub fn require_owner_component_metadata(&self) -> Result<&Component, WorkerExecutorError> {
        self.owner_component_metadata().ok_or_else(|| {
            WorkerExecutorError::invalid_request("operation requires a component owner")
        })
    }

    pub(crate) fn selected_tool_owner_failure(
        &self,
    ) -> Option<crate::durable_host::tool::operation::OwnerFailureWinner> {
        self.owner_execution
            .tool_operations()
            .selected_owner_failure()
    }

    pub fn agent_type_provision_config(&self) -> Option<&AgentTypeProvisionConfig> {
        self.state.owner_context.agent().and_then(|agent_id| {
            self.owner_component_metadata()?
                .metadata
                .agent_type_provision_config(&agent_id.agent_type)
        })
    }

    pub fn is_exit(error: &anyhow::Error) -> Option<i32> {
        error
            .root_cause()
            .downcast_ref::<I32Exit>()
            .map(|exit| exit.0)
    }

    pub fn rpc(&self) -> Arc<dyn Rpc> {
        self.state.rpc.clone()
    }

    pub fn worker_proxy(&self) -> Arc<dyn WorkerProxy> {
        self.state.worker_proxy.clone()
    }

    pub fn component_service(&self) -> Arc<dyn ComponentService> {
        self.state.component_service.clone()
    }

    pub fn card_service(&self) -> Arc<dyn CardService> {
        self.state.card_service.clone()
    }

    pub fn agent_types_service(&self) -> Arc<dyn AgentTypesService> {
        self.state.agent_types_service.clone()
    }

    pub fn worker_fork(&self) -> Arc<dyn WorkerForkService> {
        self.state.worker_fork.clone()
    }

    pub fn scheduler_service(&self) -> Arc<dyn SchedulerService> {
        self.state.scheduler_service.clone()
    }

    pub fn total_linear_memory_size(&self) -> u64 {
        self.linear_memory.current_bytes()
    }

    pub fn max_linear_memory_size(&self) -> u64 {
        self.resource_limits.max_memory_limit() as u64
    }

    pub fn linear_memory_tracker(&self) -> LinearMemoryTracker {
        self.linear_memory.clone()
    }

    pub(crate) fn begin_guest_resource_usage(
        &self,
    ) -> crate::services::linear_memory::GuestResourceUsageGuard {
        self.linear_memory.begin_guest_body()
    }

    pub(crate) fn activate_live_resource_usage(&self) {
        if self.is_live() {
            self.linear_memory.activate_live_usage_if_guest_body();
        }
    }

    async fn emit_log_event(&self, event: InternalWorkerEvent) {
        let trace_context = self
            .state
            .invocation_state()
            .invocation_context
            .span_origin(&self.state.invocation_state().current_span_id)
            .map(
                |(trace_id, _)| golem_common::model::oplog::LogTraceContext {
                    trace_id,
                    span_id: self.state.invocation_state().current_span_id.clone(),
                },
            );
        logging::policy::emit_log_event_with_state::<Ctx>(
            event,
            match self.owner_context() {
                ResolvedOwnerContext::StandaloneTool(accepted) => {
                    accepted.activation.processor_plugins().next().is_some()
                }
                _ => self
                    .owner_component_metadata()
                    .is_some_and(|component| component.metadata.has_oplog_processor()),
            },
            &self.owned_agent_id,
            &self.public_state,
            &self.state.replay_state,
            &self.state.oplog,
            self.state.is_live(),
            self.entity_parent_start_index(),
            self.log_invocation_anchor(),
            trace_context,
        )
        .await;
    }
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    /// The index of the `AgentInvocationFinished` entry of the last invocation of this Store that
    /// completed, replayed or live, and can change the state of the agent.
    pub(crate) fn last_state_change(&self) -> Option<OplogIndex> {
        self.state.last_state_change
    }

    pub(crate) fn live_stream_event_capacity(&self) -> usize {
        self.state
            .config
            .limits
            .live_stream_event_broadcast_capacity
            .get()
    }

    /// Whether the worker is currently being interrupted through the Golem API
    /// (`ExecutionStatus::Interrupting`), independent of the invocation-deadline latch.
    /// The index of the oplog entry that replay consumed last.
    pub fn last_replayed_index(&self) -> OplogIndex {
        self.state.replay_state.last_replayed_index()
    }

    pub fn is_interrupting(&self) -> bool {
        matches!(
            &*self.execution_status.read().unwrap(),
            ExecutionStatus::Interrupting { .. }
        )
    }
}

pub trait DurableWorkerCtxView<Ctx: WorkerCtx> {
    fn durable_ctx(&self) -> &DurableWorkerCtx<Ctx>;
    fn durable_ctx_mut(&mut self) -> &mut DurableWorkerCtx<Ctx>;
}

/// Invocation scope an entity Store inherits from the Store that started its invocation. Tool and
/// middleware code acts as if it were inlined in the owner agent, so the inherited scope follows
/// the primary Store's rules: it applies as soon as it is installed, its roots are checked at the
/// entity Store's first live authority boundary, and a revoked or expired root removes the scope.
#[derive(Clone, Debug)]
struct InheritedInvocationScope {
    card: ScopeCard,
    /// The live root cards, once checked at a live authority boundary.
    roots: Option<BTreeMap<CardId, StoredCard>>,
}

pub(crate) enum BeginReplayToLive {
    ReplayResumed,
    Pending(PendingReplayToLive),
}

// Callers immediately destructure this transient result; avoid allocating each oplog entry.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub(crate) enum PositionalRead {
    Entry(OplogIndex, OplogEntry),
    ReplayEnded,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FinishReplayToLive {
    Live,
    AttachmentAdmissionRejected,
    Cancelled,
    /// The never-live owner's replay ended. The primary processes its replay events; no
    /// consumer goes live.
    Ended,
}

#[must_use = "replay cleanup must finish before live attachment admission is finalized"]
pub(crate) struct PendingReplayToLive {
    #[allow(dead_code)] // The fixed transition target remains available for diagnostics.
    replay_target: OplogIndex,
    finalization: LiveFinalization,
    linear_memory: LinearMemoryTracker,
    /// The replay of a never-live owner ended: `finish_at` gives `Ended` and admits nothing.
    ended: bool,
}

const TOOL_ATTACHMENT_LIVE_ADMISSION_REJECTED: &str =
    "Tool attachment live-memory admission was exhausted";

/// A failed replay of the recorded invocations of a start.
struct ReplayFailure {
    error: WorkerExecutorError,
    /// Whether the replay after an application snapshot diverged from the oplog with a typed
    /// divergence while the start still replayed it.
    diverged: bool,
    /// Where the failure of the replayed invocation came from, when an invocation failed.
    provenance: Option<FailureProvenance>,
}

/// Why a pending automatic update did not reach the end of its replay.
enum AttemptFailure {
    /// The application snapshot of the baseline did not load.
    Load(SnapshotRecoveryResult),
    /// The replay failed.
    Replay(ReplayFailure),
}

#[cfg(test)]
mod tests;

/// Resident ownership of a transaction protocol's terminal and checkpoint blocker.
struct TransactionProtocol {
    _invocation_id: Option<DurableInvocationId>,
    replay_end: Option<concurrent::ReplayCallHandle>,
    _live_call_permit: concurrent::LiveCallPermit,
}

/// Direction of a P3 TCP one-shot stream acquisition (`send` vs `receive`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TcpSocketStreamDirection {
    Send,
    Receive,
}

struct PrivateDurableWorkerState {
    // IMPORTANT: commits to the oplog must go via self.public_state.worker().commit_oplog_and_update_state
    oplog_service: Arc<dyn OplogService>,
    oplog: Arc<dyn Oplog>,
    promise_service: Arc<dyn PromiseService>,
    scheduler_service: Arc<dyn SchedulerService>,
    worker_service: Arc<dyn WorkerService>,
    worker_enumeration_service: Arc<dyn worker_enumeration::WorkerEnumerationService>,
    key_value_service: Arc<dyn KeyValueService>,
    blob_store_service: Arc<dyn BlobStoreService>,
    rdbms_service: Arc<dyn RdbmsService>,
    quota_service: Arc<dyn QuotaService>,
    card_service: Arc<dyn CardService>,
    card_interest_index: Arc<CardInterestIndex>,
    component_service: Arc<dyn ComponentService>,
    agent_types_service: Arc<dyn AgentTypesService>,
    agent_webhooks_service: Arc<AgentWebhooksService>,
    environment_state_service: Arc<dyn EnvironmentStateService>,
    config: Arc<GolemConfig>,
    owned_agent_id: OwnedAgentId,
    created_by: AccountId,
    owner_context: ResolvedOwnerContext,
    created_by_email: AccountEmail,
    /// The same attribution as [`DurableWorkerCtx::attribution`], so the state's own readers
    /// resolve their invocation.
    attribution: attribution::InvocationAttribution,
    /// The execution state of each invocation of this Store; see [`execution_state`].
    invocations: execution_state::Invocations,
    /// Store-local child positions under an entity seed.
    entity_logical_key_position: Option<OplogIndex>,
    rpc: Arc<dyn Rpc>,
    worker_proxy: Arc<dyn WorkerProxy>,
    resources: HashMap<AgentResourceId, (ResourceTypeId, ResourceAny)>,
    last_resource_id: AgentResourceId,
    replay_state: ReplayState,
    store_replay_state: StoreReplayState,

    /// Custom durable invocations whose committed logical `Start` is currently executing live.
    active_custom_invocations: HashMap<OplogIndex, ActiveCustomInvocation>,
    /// Live custom invocation ownership scopes, keyed by their process-local resource identity.
    custom_invocation_scopes: HashMap<u64, OpenCustomInvocationScope>,
    next_custom_invocation_scope_id: u64,

    /// State of open p3 HTTP responses created by the durable `client::send`, keyed by the p3
    /// response resource rep. Carries the `outgoing-http-request` invocation span (started by
    /// `client::send`, finished when the response body completes or the response resource is
    /// dropped unconsumed — mirroring the P2 `end_http_request` span lifecycle), the request
    /// method/URI for retry properties of body-transfer failures, and — for responses replayed
    /// from recorded headers — the information needed to re-issue the recorded request when the
    /// durable consume-body scope turns out to be incomplete after a restart.
    pub(crate) open_p3_http_responses:
        HashMap<u32, crate::durable_host::p3::http::OpenP3HttpResponseState>,

    /// What each P2 directory entry stream still holds, keyed by its resource rep, so that a
    /// runtime image bounds its record without reading the stream.
    pub(crate) directory_entry_streams:
        HashMap<u32, crate::wasi_filesystem::recipe::DirectoryEntryStreamSize>,

    /// Transmission wiring and future identities for P3 HTTP bodies. Host transfers preserve
    /// their recorded result while the recipient owns any later guest delivery boundary.
    pub(crate) p3_http_transmissions: crate::durable_host::p3::http::HttpTransmissionRegistry,

    /// The file streams of `write-via-stream` and `append-via-stream`, by the rep of their
    /// resource. The durable host runs their operations.
    open_filesystem_output_streams: HashMap<u32, FileOutputStream>,

    /// The file streams of `read-via-stream`, by the rep of their resource. The durable host runs
    /// their operations.
    open_filesystem_input_streams: HashMap<u32, FileInputStream>,

    /// The hostnames that this Store's completed address lookups linked to addresses, for the
    /// grant check of socket connects and datagrams.
    resolved_names: sockets::resolved_names::SharedResolvedNames,
    secret_stand_ins: secrets::disguise::StandIns,
    /// The resolver of the Store's `golem:network/dns` lookups, built at the first lookup.
    dns_resolver: Option<hickory_resolver::TokioResolver>,
    /// The P2 TCP streams, by the rep of their resource.
    open_tcp_input_streams: HashMap<u32, sockets::tcp::OpenTcpStream>,
    open_tcp_output_streams: HashMap<u32, sockets::tcp::OpenTcpStream>,
    /// What each P2 pollable the guest holds subscribes to, by the rep of its resource.
    pollable_origins: HashMap<u32, io::recipe::PollableOrigin>,
    /// Deadlines of executor-owned P2 timer pollables, removed only after resource deletion.
    p2_timer_deadlines: HashMap<u32, std::time::Instant>,

    socket_entries: sockets::SocketEntries,

    /// Whether the owner is a never-live sandbox fork. Fixed for the Store's life.
    never_live: bool,
    snapshotting_mode: bool,
    recovery_snapshot_load: bool,

    /// The index of the `AgentInvocationFinished` entry of the last invocation of this Store that
    /// completed and can change the state of the agent, replayed or live. A `read_only` agent
    /// method cannot. Replay sets it from the history after the baseline of the start, so after a
    /// restart it still points at a change that no later automatic snapshot record holds.
    last_state_change: Option<OplogIndex>,

    component_metadata: Option<Component>,
    environment_identity: golem_common::model::environment::EnvironmentIdentity,
    owner_component_metadata: Option<Arc<Component>>,
    owner_wallet: Arc<crate::worker::owner_wallet::OwnerWallet>,
    entity_replay_wallet: Option<Arc<crate::worker::owner_wallet::EntityReplayWallet>>,
    authority_wallet: Arc<WalletSnapshot>,
    card_boundary: Weak<CardEventBoundary>,
    replay_applications: VecDeque<Arc<replay_application::ReplayApplication>>,
    agent_wallet_cards: WalletCards,
    /// Invocation scope an entity Store inherits from the Store that started its current entity
    /// invocation. It bounds the entity's effective surface but is not exposed as a wallet handle.
    inherited_invocation_scope: Option<InheritedInvocationScope>,
    /// Cards the owner worker has revoked. Revocation events are drained by whichever of the
    /// owner's Stores reaches a boundary first, so every Store excludes these cards from its
    /// surfaces instead of relying on draining every event itself.
    owner_revoked_card_ids: HashSet<CardId>,
    wallet_id_hash: [u8; 32],
    wallet_generation: u64,
    published_authority_generation: Arc<AtomicU64>,

    set_outgoing_http_idempotency_key: bool,

    worker_fork: Arc<dyn WorkerForkService>,

    file_loader: Arc<FileLoader>,

    shard_service: Arc<dyn ShardService>,

    // The initial local agent config that the worker was configured with
    initial_agent_config: Vec<TypedAgentConfigEntry>,
    /// The current local agent config of the worker, taking the component revision into account
    agent_config: HashMap<Vec<String>, golem_common::schema::TypedSchemaValue>,

    /// Cached named retry policies derived from `agent_config` only. Lazily populated and
    /// invalidated whenever `agent_config` is reassigned.
    cached_agent_config_retry_policies: Option<Vec<NamedRetryPolicy>>,

    /// Runtime overlay of named retry policy mutations applied via oplog entries.
    /// `Some(policy)` = set/overwrite, `None` = tombstone (removed).
    /// Applied on top of base policies from agent_config during `named_retry_policies()`.
    runtime_retry_policy_mutations: BTreeMap<String, Option<NamedRetryPolicy>>,
    /// The identity of the next retry policy scope a task opens in this Store.
    next_retry_policy_scope_id: u64,

    /// Transaction-owned protocol terminals. Each entry holds a host-call permit until closed.
    transaction_protocols: HashMap<OplogIndex, TransactionProtocol>,

    /// Number of live durable host calls currently in flight, including marker persistence.
    live_host_calls: Arc<AtomicUsize>,

    /// Activity tracking for Golem-spawned store background tasks. The invocation completion
    /// path drains the store's event loop until no spawned task is active (see
    /// [`tail_work::TailWorkTracker`]) before `AgentInvocationFinished` is written.
    tail_work: tail_work::TailWorkTracker,

    /// The number of invocation deadlines (`limits.max_invocation_duration`) that fired and
    /// whose guards live. Each running invocation arms its own deadline (see
    /// [`DurableWorkerCtx::arm_invocation_deadline`]); a fired one stops the agent like a trap.
    /// Read by `check_interrupt` (epoch callback) and `create_interrupt_signal` so both executing
    /// wasm and newly created cooperative parks observe a fired deadline. A guard that drops at
    /// its invocation's boundary withdraws its deadline.
    invocation_deadlines_exceeded: Arc<AtomicUsize>,

    /// Latched when post-completion tail work exceeds its settlement deadline. Cooperative park
    /// points and the epoch callback observe this just like the invocation deadline, but the
    /// guest-call wrapper reports the dedicated tail-work timeout after the event loop unwinds.
    tail_work_deadline_exceeded: Arc<AtomicBool>,

    dropped_call_events: (
        tokio::sync::mpsc::UnboundedSender<concurrent::DropEvent>,
        tokio::sync::mpsc::UnboundedReceiver<concurrent::DropEvent>,
    ),
    dropped_call_event_backlog: VecDeque<concurrent::DropEvent>,
    completion_marker_recorder: concurrent::CompletionMarkerRecorder,

    // Update that is pending and should be applied at the end of replay.
    // Other parts of the worker configuration already reflect the worker state implied by the update (component version, env vars, ifs, etc.)
    pending_update: tokio::sync::Mutex<Option<HydratedUpdate>>,

    /// Remains set after finalization takes `pending_update`, until success is committed. Fresh
    /// wallet-independent calls must not extend target-only history while that outcome is pending.
    automatic_update_unsettled: bool,

    last_snapshot_index: Option<OplogIndex>,
    /// The baseline of the start: the column of the start outcome table.
    baseline_role: BaselineRole,
    /// The purpose of the speculative replay of this start: the replay after a periodic record,
    /// the replay after the record of a snapshot-assisted update, or the full replay of a pending
    /// automatic update, or `None` when the replay is not speculative. A periodic recovery can
    /// reject a divergent record; an update replay fails the update or retries it, as the outcome
    /// table decides, and records no application failure.
    snapshot_replay_purpose: SnapshotReplayPurpose,

    /// A protocol refusal ended replay without granting live authority.
    authoritative_replay_failure: Arc<AtomicBool>,

    /// The bootstrap phase of the primary Store while its core initializer runs.
    bootstrap: Option<BootstrapPhase>,
    /// The bootstrap range of this generation: the first `Start` to the last entry of the
    /// durable calls that the core initializer appended or claimed. `None` when it made none.
    bootstrap_range: Option<OplogRegion>,

    /// Per-invocation HTTP call limit from the account's Plan.
    per_invocation_http_call_limit: u64,

    /// Per-invocation RPC call limit from the account's Plan.
    per_invocation_rpc_call_limit: u64,

    /// Shared per-account resource limit entry. Used to record monthly HTTP/RPC call consumption
    /// and to check remaining budgets from the epoch callback.
    resource_limit_entry: Arc<AtomicResourceEntry>,
}

/// The observation of the durable calls that a core initializer makes inside `instantiate`.
struct BootstrapPhase {
    /// The main cursor, while a bootstrap cursor stands in its place in `replay_state`.
    main: Option<ReplayState>,
    /// The lowest `Start` index that the initializer appended or claimed.
    first_start: Option<OplogIndex>,
    /// The last replayed non-hint index of the active cursor when the phase began.
    replayed_before: OplogIndex,
    /// The last appended non-hint index of the oplog when the phase began.
    appended_before: Option<OplogIndex>,
}

#[derive(Clone)]
pub(crate) struct WakeupScheduler {
    promise_service: Arc<dyn PromiseService>,
    scheduler_service: Arc<dyn SchedulerService>,
    oplog: Arc<dyn Oplog>,
    owned_agent_id: OwnedAgentId,
    created_by: AccountId,
    target_worker_fingerprint: golem_common::model::AgentFingerprint,
}

impl WakeupScheduler {
    pub(crate) async fn sleep_until(
        &self,
        when: jiff::Timestamp,
    ) -> Result<(), WorkerExecutorError> {
        let promise_id = self
            .promise_service
            .create(
                &self.owned_agent_id,
                self.target_worker_fingerprint,
                self.oplog.current_oplog_index().await,
            )
            .await?;

        let schedule_id = self
            .scheduler_service
            .schedule(
                when,
                ScheduledAction::CompletePromise {
                    account_id: self.created_by,
                    environment_id: self.owned_agent_id.environment_id(),
                    promise_id,
                    target_worker_fingerprint: self.target_worker_fingerprint,
                },
            )
            .await;
        debug!(
            "Schedule added to awake suspended worker at {} with id {}",
            when.to_string(),
            schedule_id
        );

        Ok(())
    }
}

fn overlay_retry_policy_scopes(
    mutations: &mut BTreeMap<String, Option<NamedRetryPolicy>>,
    scopes: &[durability::RetryPolicyScope],
) {
    for scope in scopes {
        mutations.insert(scope.policy.name.clone(), Some(scope.policy.clone()));
    }
}

impl PrivateDurableWorkerState {
    /// Returns the agent-config-derived retry policies (cached, cheap).
    pub fn agent_config_retry_policies(&mut self) -> Vec<NamedRetryPolicy> {
        if let Some(ref cached) = self.cached_agent_config_retry_policies {
            cached.clone()
        } else {
            let policies = collect_named_retry_policies(&self.agent_config);
            self.cached_agent_config_retry_policies = Some(policies.clone());
            policies
        }
    }

    /// Returns the named retry policies derived from the default config-based catch-all,
    /// agent config, environment-level policies (fetched dynamically via EnvironmentStateService),
    /// and runtime overlay.
    pub async fn named_retry_policies(&mut self) -> Vec<NamedRetryPolicy> {
        let mutations = self.retry_policy_mutations();
        self.named_retry_policies_with(&mutations).await
    }

    async fn named_retry_policies_with(
        &mut self,
        mutations: &BTreeMap<String, Option<NamedRetryPolicy>>,
    ) -> Vec<NamedRetryPolicy> {
        // Tier 0: default catch-all policy from GolemConfig (priority 0, Predicate::True)
        let default_policy = NamedRetryPolicy::default_from_config(&self.config.retry);

        // Tier 1: agent_config policies (cached; invalidated on component update)
        let agent_config_policies = self.agent_config_retry_policies();

        // Tier 2: environment-level policies (fetched dynamically)
        let environment_policies = self
            .environment_state_service
            .get_retry_policies(self.owned_agent_id.environment_id)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!("Failed to fetch environment retry policies: {e}");
                vec![]
            });

        // Tier 3: runtime overlay (highest precedence)
        merge_named_retry_policy_tiers(
            default_policy,
            agent_config_policies,
            environment_policies,
            mutations,
        )
    }

    /// The agent-wide runtime retry policy mutations, overlaid with the retry policy scopes open
    /// in the task the running host code belongs to. The innermost scope with a name wins.
    pub fn retry_policy_mutations(&self) -> BTreeMap<String, Option<NamedRetryPolicy>> {
        let mut mutations = self.runtime_retry_policy_mutations.clone();
        if let Some(context) = self.attribution.guest_task_context() {
            overlay_retry_policy_scopes(&mut mutations, &context.retry_scopes);
        }
        mutations
    }

    /// Apply a set-retry-policy mutation (from oplog replay or live execution).
    pub fn apply_set_retry_policy(&mut self, policy: NamedRetryPolicy) {
        self.runtime_retry_policy_mutations
            .insert(policy.name.clone(), Some(policy));
    }

    /// Apply a remove-retry-policy mutation (from oplog replay or live execution).
    pub fn apply_remove_retry_policy(&mut self, name: &str) {
        self.runtime_retry_policy_mutations
            .insert(name.to_string(), None);
    }

    fn dropped_call_event_sender(
        &self,
    ) -> Option<tokio::sync::mpsc::UnboundedSender<concurrent::DropEvent>> {
        Some(self.dropped_call_events.0.clone())
    }

    fn completion_marker_recorder(&self) -> concurrent::CompletionMarkerRecorder {
        self.completion_marker_recorder.clone()
    }

    fn live_host_call_counter(&self) -> Arc<AtomicUsize> {
        self.live_host_calls.clone()
    }

    /// Whether any live durable host call is currently in flight (its `Start` may already be
    /// appended while its `End`/`Cancelled` is still pending). Used to guard operations that
    /// establish positional oplog boundaries which no durable call's `Start`/`End` pair may
    /// straddle.
    pub fn has_in_flight_live_host_calls(&self) -> bool {
        self.live_host_calls.load(Ordering::Acquire) > 0
    }

    /// The per-worker activity tracker of Golem-spawned store tasks, which delays invocation
    /// completion until every spawned task is finished or parked in a recognized safe wait. It also
    /// counts on the invocation the running host code belongs to.
    pub fn tail_work_tracker(&self) -> tail_work::TailWorkTracker {
        self.tail_work
            .counting_on(&self.invocation_state().tail_work)
    }

    fn wakeup_scheduler(
        &self,
        target_worker_fingerprint: golem_common::model::AgentFingerprint,
    ) -> WakeupScheduler {
        WakeupScheduler {
            promise_service: self.promise_service.clone(),
            scheduler_service: self.scheduler_service.clone(),
            oplog: self.oplog.clone(),
            owned_agent_id: self.owned_agent_id.clone(),
            created_by: self.created_by,
            target_worker_fingerprint,
        }
    }

    fn take_dropped_call_events(&mut self) -> Vec<concurrent::DropEvent> {
        let mut events: Vec<_> = self.dropped_call_event_backlog.drain(..).collect();
        while let Ok(event) = self.dropped_call_events.1.try_recv() {
            events.push(event);
        }
        events
    }

    fn take_next_dropped_call_event(&mut self) -> Option<concurrent::DropEvent> {
        self.dropped_call_event_backlog
            .pop_front()
            .or_else(|| self.dropped_call_events.1.try_recv().ok())
    }

    /// The retry point to associate with an error. The durable-call machinery keeps it at the
    /// enclosing scope `Start` (or the call's own `Start` when unscoped). Durable scopes do **not**
    /// add a tier here: with overlapping sibling scopes there is no meaningful "innermost" scope, so
    /// grouping is driven by the explicitly-maintained `current_retry_point` instead.
    fn effective_retry_point(&self) -> OplogIndex {
        self.invocations.retry_point(self.attribution.resolve())
    }

    pub fn current_idempotency_key_oplog_index(&mut self, oplog_index: OplogIndex) -> OplogIndex {
        self.take_logical_key_position().unwrap_or(oplog_index)
    }

    pub(crate) fn take_logical_key_position(&mut self) -> Option<OplogIndex> {
        self.entity_logical_key_position.as_mut().map(|position| {
            let result = *position;
            *position = position.next();
            result
        })
    }

    /// Enriches retry properties with the worker's `agent-type`.
    /// Should be called on all executor-constructed retry property bags before policy resolution.
    pub fn enrich_retry_properties(&self, props: &mut RetryProperties) {
        if let Some(agent_id) = self.owner_context.agent() {
            props.set(
                "agent-type",
                PredicateValue::Text(agent_id.agent_type.to_string()),
            );
        }
    }

    /// In live mode it returns the last oplog index (index of the entry last added).
    /// In replay mode it returns the current replay index (index of the entry last read).
    pub async fn current_oplog_index(&self) -> OplogIndex {
        if self.is_live() {
            self.oplog.current_oplog_index().await
        } else {
            self.replay_state.last_replayed_index()
        }
    }

    /// Returns whether we are in live mode where we are executing new calls.
    pub fn is_live(&self) -> bool {
        self.store_replay_state
            .is_live(self.replay_state.is_live_published())
    }

    /// Whether a durable call that would claim a recorded `Start` may skip replay and record a new
    /// `Start` directly.
    ///
    /// This is stricter than [`Self::is_live`]: while the cursor has retained `Start`s (recorded
    /// `Start`s that a positional reader stepped over without consuming and that no owner has
    /// claimed yet), a call arriving after the live transition may still be the replayed owner of
    /// one of them. Such calls must go through the replay claim path so they can adopt their
    /// retained `Start` instead of duplicating it. Entity Stores in `Live` mode never replay, so
    /// they always answer `true` once live.
    ///
    /// Positional readers, authorization and snapshot decisions keep using [`Self::is_live`],
    /// which describes the Store's position, not a call's admission. Per-call quotas use
    /// [`Self::durable_call_is_fresh`], which narrows the retained-`Start` exception to the
    /// call's own quota class.
    pub fn durable_call_is_live(&self) -> bool {
        self.is_live()
            && (self.store_replay_state.initial_entity_mode()
                == Some(InvocationExecutionMode::Live)
                || !self.replay_state.has_unclaimed_retained_starts())
    }

    /// Whether a durable call charged to `quota` that this Store is about to issue is known to
    /// create fresh work: the Store is live and no unclaimed retained `Start` charged to the same
    /// quota remains for a late owner to adopt. Per-call quotas are charged before a call is
    /// admitted (so that a refused call leaves no oplog entry), and use this predicate: a call
    /// that may still adopt a retained recorded `Start` is not charged again, while retained
    /// `Start`s charged to other quotas (or to none) never suppress a charge. Retained `Start`s
    /// of the same quota class but a different owner (another Store of this agent, or a different
    /// call kind sharing the quota) also suppress the charge; that residual under-charge is
    /// bounded by the recorded prefix of one recovered invocation.
    pub fn durable_call_is_fresh(&self, quota: QuotaClass) -> bool {
        self.is_live()
            && (self.store_replay_state.initial_entity_mode()
                == Some(InvocationExecutionMode::Live)
                || !self.replay_state.retains_unclaimed_start_charged_to(quota))
    }

    /// Records that the core initializer appended or claimed the `Start` at `start_index`, while
    /// a bootstrap phase observes it.
    fn observe_bootstrap_start(&mut self, start_index: OplogIndex) {
        if let Some(phase) = &mut self.bootstrap {
            phase.first_start = Some(
                phase
                    .first_start
                    .map_or(start_index, |first| first.min(start_index)),
            );
        }
    }

    /// Refuses `call` with a divergence while the core initializer runs on a bootstrap cursor,
    /// which replays its bootstrap block or records the block of an update target. Every later
    /// start from the restore point that names the block replays it on a strict cursor, which
    /// holds no invocation and no owner wallet and can only return recorded results.
    fn refuse_on_bootstrap_cursor(
        &self,
        call: impl std::fmt::Display,
    ) -> Result<(), WorkerExecutorError> {
        if self
            .bootstrap
            .as_ref()
            .is_some_and(|phase| phase.main.is_some())
        {
            Err(WorkerExecutorError::unexpected_oplog_entry(
                self.replay_state.last_replayed_index().next(),
                "a direct read call of the core initializer",
                format!(
                    "the core initializer may make only direct reads outside the permission-card and fork families, because recovery replays its bootstrap block before it loads a snapshot, but it called {call}"
                ),
            ))
        } else {
            Ok(())
        }
    }

    /// Refuses a durable call of `host_function` with `function_type` for a never-live owner when
    /// the call executes now instead of returning its recorded result, unless it is `ReadLocal`
    /// ([`never_live::admits`]). A call executes now when the Store is live for it, which a
    /// never-live Store never is, or when durability is suppressed for a snapshot hook. A call
    /// that can only return its recorded result is admitted, so recorded replay does not change.
    /// Unmarked owners are admitted.
    ///
    /// The admission functions run this check before the read-only strictness check, so that a
    /// load hook's refused call is not replayable instead of a read-only violation.
    pub(crate) fn check_never_live_admission(
        &self,
        function_type: &DurableFunctionType,
        host_function: &HostFunctionName,
    ) -> Result<(), WorkerExecutorError> {
        if never_live::admits(
            self.never_live,
            self.never_live_call_executes_now(),
            function_type,
            host_function,
        ) {
            Ok(())
        } else {
            Err(never_live::refusal(&host_function.to_string()))
        }
    }

    /// Refuses the call at `boundary` for a never-live owner when it executes now, whatever its
    /// type: a call without a typed durable call of its own, such as an RPC entry point, a
    /// transaction scope or a positional read.
    pub(crate) fn check_never_live_execution(
        &self,
        boundary: &str,
    ) -> Result<(), WorkerExecutorError> {
        if self.never_live && self.never_live_call_executes_now() {
            Err(never_live::refusal(boundary))
        } else {
            Ok(())
        }
    }

    fn never_live_call_executes_now(&self) -> bool {
        self.durable_call_is_live() || self.durability_is_suppressed()
    }

    /// Whether the owner is a never-live sandbox fork.
    pub(crate) fn never_live(&self) -> bool {
        self.never_live
    }

    /// Refuses a native operation that would reach a peer, such as a TCP connect or a name
    /// lookup, for a never-live owner. The caller decides when the operation executes: a TCP
    /// connect, a name lookup and an HTTP send call this only when the operation executes now,
    /// after their recorded result replays. Quota throttle checks before suspending or
    /// scheduling a `Resume`; a durable throttle leaves the reserve incomplete, so its
    /// never-live replay stops before it reaches this check.
    pub(crate) fn refuse_native_peer_effect(
        &self,
        boundary: &str,
    ) -> Result<(), WorkerExecutorError> {
        if self.never_live {
            Err(never_live::refusal(boundary))
        } else {
            Ok(())
        }
    }

    /// Admits a direct durable call of the core initializer while a bootstrap cursor replays its
    /// bootstrap block: only a read outside the permission-card and fork families, whose replay
    /// depends on nothing but the block.
    fn check_bootstrap_admission(
        &self,
        function_type: &DurableFunctionType,
        host_function: &HostFunctionName,
    ) -> Result<(), WorkerExecutorError> {
        let read = matches!(
            function_type,
            DurableFunctionType::ReadLocal | DurableFunctionType::ReadRemote
        );
        let excluded_family = matches!(
            host_function,
            HostFunctionName::GolemApiDeriveCard
                | HostFunctionName::GolemApiInstallCard
                | HostFunctionName::GolemPermissionsDerivePersist
                | HostFunctionName::GolemPermissionsRevokePersist
                | HostFunctionName::GolemPermissionsInstallTransfer
                | HostFunctionName::GolemPermissionsInspectDecision
                | HostFunctionName::GolemPermissionsDeriveDecision
                | HostFunctionName::GolemPermissionsDeriveFromWalletDecision
                | HostFunctionName::GolemPermissionsDeriveScopeDecision
                | HostFunctionName::GolemPermissionsInstallDecision
                | HostFunctionName::GolemApiFork
                | HostFunctionName::GolemApiForkWorker
        );
        if read && !excluded_family {
            Ok(())
        } else {
            self.refuse_on_bootstrap_cursor(format_args!("{host_function} as {function_type:?}"))
        }
    }

    /// Whether this Store is an incomplete entity that already continued live locally while the
    /// shared cursor may still replay other owners' records. See
    /// [`ReplayState::claim_start_for_store`].
    pub(crate) fn store_continued_live(&self) -> bool {
        self.store_replay_state.continued_live()
    }

    fn durability_is_suppressed(&self) -> bool {
        self.snapshotting_mode
    }

    pub(crate) fn is_recovery_snapshot_load(&self) -> bool {
        self.durability_is_suppressed() && (self.recovery_snapshot_load || !self.is_live())
    }

    /// Returns whether we are in replay mode where we are replaying old calls.
    pub fn is_replay(&self) -> bool {
        !self.is_live()
    }

    /// The invocation that the running host code belongs to, for the state it uses, the identities
    /// it builds and the ownership it checks. The work of a closed invocation still belongs to that
    /// invocation, so the answer does not depend on the invocation the loop runs. Unattributed
    /// work, which is the loop's own, counts as the loop's invocation, and agent-level work as none.
    pub fn get_current_idempotency_key(&self) -> Option<golem_common::model::InvocationId> {
        self.attributed_key().invocation_id()
    }

    /// The invocation that the running host code belongs to; see [`Invocations::key`].
    pub fn attributed_key(&self) -> attribution::InvocationKey {
        self.invocations.key(self.attribution.resolve())
    }

    /// The invocation that owns what the running host code opens; see
    /// [`execution_state::Invocations::owner_key`].
    pub fn attributed_owner_key(&self) -> attribution::InvocationKey {
        self.invocations.owner_key(self.attribution.resolve())
    }

    /// Whether the running host code is attributed to `invocation_key` and that invocation's
    /// entry is still open, so that [`Self::authority_mut`] is its authority.
    pub fn attributed_to_open_invocation(
        &self,
        invocation_key: golem_common::model::InvocationId,
    ) -> bool {
        let key = attribution::InvocationKey::Invocation(invocation_key);
        self.attributed_key() == key && self.invocations.is_open(key)
    }

    /// Begins the invocation the invocation loop runs next. Returns whether work that an earlier
    /// invocation left, and that could change what tools read, ended since the last one began.
    pub fn set_current_idempotency_key(
        &mut self,
        invocation_key: golem_common::model::InvocationId,
    ) -> bool {
        let key = attribution::InvocationKey::Invocation(invocation_key);
        self.invocations.begin(key);
        let late_writer_ended = self.retain_open_export_returns();
        self.invocations.loop_entry_mut().result_recorded_at_return = false;
        self.tail_work.end_invocation();
        late_writer_ended
    }

    /// Makes the open invocation `invocation_key` the one the invocation loop acts on, and
    /// returns whether the loop's entry holds its state; see
    /// [`execution_state::Invocations::focus`].
    fn focus_invocation(&mut self, invocation_key: attribution::InvocationKey) -> bool {
        self.invocations.focus(invocation_key)
    }

    /// Makes the agent-level entry the one the invocation loop acts on; see
    /// [`execution_state::Invocations::focus_agent_level`].
    fn focus_agent_level(&mut self) {
        self.invocations.focus_agent_level();
    }

    /// Marks whether the export call of the open invocation `invocation_key` is in flight; see
    /// [`execution_state::Invocations::begin`].
    fn set_invocation_in_flight(
        &mut self,
        invocation_key: attribution::InvocationKey,
        in_flight: bool,
    ) {
        self.invocations.set_in_flight(invocation_key, in_flight);
    }

    /// Forgets the export return signals of the invocations whose entries closed: their late work
    /// has the agent's own authority, which no return cuts off. Forgets the records of the closed
    /// invocations once their work all ended, and returns whether such work could change what tools
    /// read.
    fn retain_open_export_returns(&mut self) -> bool {
        let invocations = &self.invocations;
        self.attribution.retain_export_returned(|key| {
            key == invocations.loop_key() || invocations.is_open(key)
        });
        let working = self.attribution.working_invocations();
        self.invocations.retain_closed(|key| working.contains(&key))
    }

    /// Sets the `AgentInvocationStarted` index of the invocation the loop runs.
    pub fn set_loop_invocation_start_index(&mut self, start_index: OplogIndex) {
        self.invocations.loop_entry_mut().start_index = Some(start_index);
        self.tail_work.begin_invocation(start_index);
    }

    /// Records that the invocation the loop runs closed at its `AgentInvocationSettled`. The live
    /// work of a parked store task that needs an invocation then waits for the next one
    /// ([`tail_work::TailActivity::park_until_invocation`]).
    pub(crate) fn close_loop_invocation(&mut self) {
        let start_index = self.invocations.get(None).start_index;
        if start_index.is_some() && self.tail_work.current_invocation() == start_index {
            self.tail_work.end_invocation();
        }
        let key = self.invocations.loop_key();
        self.invocations.close(key);
        if self.attribution.working_invocations().contains(&key) {
            self.invocations.mark_late_writer(key);
        }
    }

    /// Ends the loop's invocation without beginning another, as an entity Store does when its
    /// entity invocation scope is removed.
    pub fn clear_current_idempotency_key(&mut self) {
        self.invocations
            .begin(attribution::InvocationKey::AgentLevel);
        self.retain_open_export_returns();
        self.invocations.loop_entry_mut().result_recorded_at_return = false;
        self.tail_work.end_invocation();
    }

    /// The execution state of the invocation the running host code belongs to.
    pub fn invocation_state(&self) -> &execution_state::InvocationExecutionState {
        self.invocations.get(self.attribution.resolve())
    }

    pub fn invocation_state_mut(&mut self) -> &mut execution_state::InvocationExecutionState {
        let attributed = self.attribution.resolve();
        self.invocations.get_mut(attributed)
    }

    /// The execution state of exactly the invocation that the calling code is attributed to,
    /// while that invocation's entry lives.
    pub fn own_invocation_state_mut(
        &mut self,
    ) -> Option<&mut execution_state::InvocationExecutionState> {
        let attributed = self.attribution.resolve();
        self.invocations.own_mut(attributed)
    }

    /// The authority of the invocation the calling code is attributed to, as that code sees it:
    /// code of a call made before the invocation's final outcome keeps the scope card that the
    /// final outcome hides (see [`execution_state::AuthorityView`]).
    pub fn authority(&self) -> execution_state::AuthorityView<'_> {
        let attributed = self.attribution.resolve();
        execution_state::AuthorityView::new(
            self.invocations.authority(attributed),
            attributed.is_some() && self.attribution.issued_before_cut_off(),
        )
    }

    pub fn authority_mut(&mut self) -> &mut execution_state::InvocationAuthority {
        let attributed = self.attribution.resolve();
        self.invocations.authority_mut(attributed)
    }

    /// The delivery of the cancel request of the invocation the calling code is attributed to.
    /// Closing an invocation closes its delivery, so the work of a closed one has none.
    pub fn cancel_delivery(&self) -> Option<&Arc<cancel_delivery::CancelDelivery>> {
        self.invocation_state().cancel_delivery()
    }

    /// The schema streams of the running host code; see [`execution_state::Invocations::streams`].
    pub fn streams(&self) -> &stream_outcome::InvocationStreams {
        self.invocations.streams(self.attribution.resolve())
    }

    pub fn streams_mut(&mut self) -> &mut stream_outcome::InvocationStreams {
        let attributed = self.attribution.resolve();
        self.invocations.streams_mut(attributed)
    }

    /// Keeps the span that a new guest resource owns, for its use by other invocations.
    fn keep_resource_span(&mut self, span_id: &SpanId) {
        let attributed = self.attribution.resolve();
        self.invocations.keep_resource_span(attributed, span_id);
    }

    /// The span `span_id` for the calling code; see [`execution_state::Invocations::span`].
    fn span(&self, span_id: &SpanId) -> Result<Arc<InvocationContextSpan>, String> {
        self.invocations.span(self.attribution.resolve(), span_id)
    }

    /// The trace of the span `span_id`; see [`execution_state::Invocations::span_origin`].
    fn span_origin(
        &self,
        span_id: &SpanId,
    ) -> Option<(
        golem_common::model::invocation_context::TraceId,
        Vec<String>,
    )> {
        self.invocations
            .span_origin(self.attribution.resolve(), span_id)
    }

    /// Ends a span whose owner, a guest resource or a host operation, ended it. The invocation
    /// that ends it can be another one than its creator.
    fn end_owned_span(&mut self, span_id: &SpanId) {
        self.invocations.end_span(span_id);
    }

    /// Takes the mint ordinal of the next scope card that the calling code derives; see
    /// [`execution_state::Invocations::take_scope_card_mint_ordinal`].
    pub fn take_scope_card_mint_ordinal(&mut self) -> Option<u64> {
        let attributed = self.attribution.resolve();
        self.invocations.take_scope_card_mint_ordinal(attributed)
    }

    /// Forgets a scope-card handle that the guest dropped or the host took back. The calling code
    /// can belong to another invocation than the one that holds the handle.
    pub fn forget_scope_handle(&mut self, rep: u32) {
        for authority in self.invocations.authorities_mut() {
            authority.forget_scope_handle(rep);
        }
    }

    /// Marks the authority of every invocation as not synchronized, after a change to the
    /// agent's wallet.
    pub fn invalidate_authority(&mut self) {
        for authority in self.invocations.authorities_mut() {
            authority.invalidate();
        }
    }

    /// The execution state of the invocation the invocation loop runs, or of the one it ran
    /// last once that closed.
    pub fn loop_invocation_state(&self) -> &execution_state::InvocationExecutionState {
        self.invocations.get(None)
    }

    /// The execution state of the invocation the invocation loop runs.
    pub fn loop_invocation_state_mut(&mut self) -> &mut execution_state::InvocationExecutionState {
        self.invocations.loop_entry_mut()
    }
}

/// The snapshot admission conditions sampled from the store state, in diagnostic form.
///
/// Each field is a *blocking* condition (`true` blocks the snapshot); with all fields `false`
/// the worker is at a safe snapshot boundary. This exists solely so snapshot rejections can
/// name the specific condition instead of a generic "not at a safe boundary" message — it is
/// not a general boundary policy: checkpoint, suspend and settlement keep their own predicates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SnapshotBoundaryConditions {
    /// The worker is still replaying its oplog (snapshots are only taken in live mode).
    replaying: bool,
    /// A snapshotting function (save/load) call is already in progress.
    snapshotting: bool,
    /// A live durable host call is in flight: its `Start` may precede the cut while its
    /// terminal entry lands after it.
    in_flight_host_call: bool,
    /// Attachment endpoints or pending regeneration need history that the snapshot would skip.
    open_tool_attachment: bool,
    /// The Store holds a file lock: a recovery from the snapshot would restore a guest that
    /// believes it holds the lock while no Store holds it.
    held_file_lock: bool,
}

/// A single condition that blocks taking a snapshot, used in snapshot rejection diagnostics.
/// See [`SnapshotBoundaryConditions`] for what each condition means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotBoundaryBlocker {
    Replaying,
    Snapshotting,
    InFlightHostCall,
    OpenToolAttachment,
    HeldFileLock,
}

impl Display for SnapshotBoundaryBlocker {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Replaying => write!(f, "the worker is still replaying its oplog"),
            Self::Snapshotting => write!(f, "a snapshot function call is already in progress"),
            Self::InFlightHostCall => write!(f, "a durable host call is still in flight"),
            Self::OpenToolAttachment => {
                write!(f, "a tool attachment still requires replay history")
            }
            Self::HeldFileLock => write!(f, "the agent holds a file lock"),
        }
    }
}

impl HasOplogService for PrivateDurableWorkerState {
    fn oplog_service(&self) -> Arc<dyn OplogService> {
        self.oplog_service.clone()
    }
}

impl HasOplog for PrivateDurableWorkerState {
    fn oplog(&self) -> Arc<dyn Oplog> {
        self.oplog.clone()
    }
}

impl HasConfig for PrivateDurableWorkerState {
    fn config(&self) -> Arc<GolemConfig> {
        self.config.clone()
    }
}

impl HasComponentService for PrivateDurableWorkerState {
    fn component_service(&self) -> Arc<dyn ComponentService> {
        self.component_service.clone()
    }
}

impl HasWorkerService for PrivateDurableWorkerState {
    fn worker_service(&self) -> Arc<dyn WorkerService> {
        self.worker_service.clone()
    }
}

pub struct PublicDurableWorkerState<Ctx: WorkerCtx> {
    promise_service: Arc<dyn PromiseService>,
    event_service: Arc<dyn WorkerEventService>,
    invocation_queue: Weak<Worker<Ctx>>,
    // IMPORTANT: commits to the oplog must go via self.public_state.worker().commit_oplog_and_update_state
    oplog: Arc<dyn Oplog>,
}

impl<Ctx: WorkerCtx> Clone for PublicDurableWorkerState<Ctx> {
    fn clone(&self) -> Self {
        Self {
            promise_service: self.promise_service.clone(),
            event_service: self.event_service.clone(),
            invocation_queue: self.invocation_queue.clone(),
            oplog: self.oplog.clone(),
        }
    }
}

impl<Ctx: WorkerCtx> PublicWorkerIo for PublicDurableWorkerState<Ctx> {
    fn event_service(&self) -> Arc<dyn WorkerEventService + Send + Sync> {
        self.event_service.clone()
    }
}

impl<Ctx: WorkerCtx> HasWorker<Ctx> for PublicDurableWorkerState<Ctx> {
    fn worker(&self) -> Arc<Worker<Ctx>> {
        // NOTE: We store the back-reference as a weak reference here to avoid a reference cycle,
        // but this should always work as the wasmtime store holding the DurableWorkerCtx is owned
        // by the InvocationQueue's run loop.
        self.invocation_queue
            .upgrade()
            .expect("InvocationQueue dropped")
    }
}

impl<Ctx: WorkerCtx> HasOplog for PublicDurableWorkerState<Ctx> {
    fn oplog(&self) -> Arc<dyn Oplog> {
        self.oplog.clone()
    }
}

pub struct DurableWorkerCtxWasiView<'a, Ctx: WorkerCtx>(&'a mut DurableWorkerCtx<Ctx>);

#[derive(Debug, Clone, PartialOrd, PartialEq, Eq, Hash)]
pub struct SuspendForSleep(Duration);

impl Display for SuspendForSleep {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "Suspended for sleep {} ms", self.0.as_millis())
    }
}

impl Error for SuspendForSleep {}

/// Helper macro for expecting a given type of OplogEntry as the next entry in the oplog during
/// replay, while skipping hint entries. The reader is the `DurableWorkerCtx` performing the
/// positional read: its entity attribution decides which interleaved entries it may consume.
/// The macro expression's type is `Result<(OplogIndex, OplogEntry), WorkerExecutorError>` and it fails if the next non-hint
/// entry was not the expected one.
#[macro_export]
macro_rules! get_oplog_entry {
    (@reader $reader:expr; $($cases:path),+) => {
        loop {
            let (oplog_index, oplog_entry) = $reader.await?;
            match oplog_entry {
                $($cases { .. } => {
                    break Ok((oplog_index, oplog_entry));
                })+
                _ => {
                    tracing::error!("Unexpected oplog entry - expected {}, got {:?}", stringify!($($cases |)+), oplog_entry);
                    break Err(golem_service_base::error::worker_executor::WorkerExecutorError::unexpected_oplog_entry(oplog_index, format!("{:?}", oplog_entry), stringify!($($cases |)+),
                    ));
                }
            }
        }
    };
    ($ctx:expr, $($cases:path),+) => {
        $crate::get_oplog_entry!(@reader ($ctx).state.replay_state.get_oplog_entry(($ctx).entity_parent_start_index()); $($cases),+)
    };
}

#[async_trait]
pub trait RemoteTransactionHandler<Tx, Err>
where
    Err: From<WorkerExecutorError>,
{
    async fn create_new(&self) -> Result<(TransactionId, Tx), Err>;

    async fn create_replay(
        &self,
        transaction_id: &TransactionId,
    ) -> Result<(TransactionId, Tx), Err>;

    async fn is_committed(&self, transaction_id: &TransactionId) -> Result<bool, Err>;

    async fn is_rolled_back(&self, transaction_id: &TransactionId) -> Result<bool, Err>;
}

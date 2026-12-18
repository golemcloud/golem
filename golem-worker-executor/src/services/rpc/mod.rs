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

use super::agent_webhooks::AgentWebhooksService;
use super::direct_invocation_auth::{DirectInvocationAuthService, EnvironmentOwnerAccountId};
use super::environment_state::EnvironmentStateService;
use super::external_durable_stream::ExternalDurableStreamService;
use super::file_loader::FileLoader;
use super::{
    HasAgentWebhooksService, HasEnvironmentStateService, HasExternalDurableStreamService,
    HasMcpTransport, HasWebSocketConnectionPool,
};
use crate::durable_host::durable_session::durable_stream_mapping_to_proto;
use crate::durable_host::websocket::WebSocketConnectionPool;
use crate::services::agent_filesystem_snapshots::AgentFilesystemSnapshots;
use crate::services::events::Events;
use crate::services::oplog::plugin::OplogProcessorPlugin;
use crate::services::resource_limits::ResourceLimits;
use crate::services::shard::ShardService;
use crate::services::worker_proxy::{InvocationResponseStream, WorkerProxy, WorkerProxyError};
use crate::services::{
    HasActiveAgents, HasAgentFilesystemSnapshots, HasAgentTypesService, HasBlobStoreService,
    HasCardService, HasComponentService, HasConfig, HasEvents, HasExtraDeps, HasFileLoader,
    HasHttpConnectionPool, HasKeyValueService, HasLeakSentinel, HasNativeToolCatalog,
    HasOplogProcessorPlugin, HasOplogService, HasPromiseService, HasQuotaService, HasRdbmsService,
    HasResourceLimits, HasRpc, HasRunningWorkerEnumerationService, HasSchedulerService,
    HasShardManagerService, HasShardService, HasShutdownToken, HasWasmtimeEngine,
    HasWorkerActivator, HasWorkerEnumerationService, HasWorkerForkService, HasWorkerProxy,
    HasWorkerService, active_agents, agent_types, blob_store, card, component, golem_config,
    key_value, oplog, promise, rdbms, scheduler, shard_manager, worker, worker_activator,
    worker_enumeration, worker_fork,
};
use crate::worker::invocation::validate_agent_method_invocation;
use crate::worker::target::ResolvedTarget;
use crate::worker::{CreateIntent, Worker};
use crate::workerctx::WorkerCtx;
use async_trait::async_trait;
use futures::StreamExt;
use golem_api_grpc::invocation_session_protocol::InvocationSessionState;
use golem_api_grpc::proto::golem::worker::{
    DurableStreamMapping, InvocationAccepted, InvocationFailure, InvocationFailureKind,
    InvocationRejected, InvocationRejectionReason, InvocationRequest, InvocationStart,
    ResumeAttach, ResumeOperation, StreamInvocationIdentity, invocation_request,
    invocation_response, invocation_session_completion, invocation_session_result,
};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    InvocationHandleOperation, InvocationHandleSuccess,
};
use golem_common::base_model::durable_stream::{
    DurableStreamReadRequest, StreamAttachmentControlRequest,
};
use golem_common::base_model::{InvocationAncestors, ParentInvocation};
use golem_common::model::account::AccountId;
use golem_common::model::agent::AgentConfigEntryDto;
use golem_common::model::agent::{
    AgentError as ModelAgentError, AgentInvocationMode, InvocationFreshnessDisposition,
};
use golem_common::model::caller::{Caller, Principal};
use golem_common::model::card::{AgentMethodName, AgentResourcePattern, AgentVerb, ScopeCard};
use golem_common::model::component::ComponentRevision;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::OplogIndex;
use golem_common::model::oplog::types::SerializableRpcError;
use golem_common::model::{
    AgentFingerprint, AgentId, AgentInvocation, AgentInvocationResult, IdempotencyKey,
    InvocationRequestKey, OwnedAgentId,
};
use golem_common::schema::SchemaValue;
use golem_schema::proto::golem::schema::SchemaValue as ProtoSchemaValue;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::future::Future;
use std::sync::Arc;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::debug;
use wasmtime_wasi_http::HttpConnectionPool;

/// Selects the component revision an invocation's method is validated against: `None` for the
/// deployed revision, `Some` for the revision an existing agent is pinned to.
///
/// `KnownFresh` has already been proven to name no existing agent, so the deployed revision is
/// selected without a lookup. Otherwise the existing agent's revision is loaded, and a lookup
/// that *fails* is propagated rather than folded into `None`. `None` is not a safe default here:
/// an existing agent pinned to an older revision, validated against the deployed one, can have a
/// method it does have rejected before execution is even attempted, and a storage outage would
/// then surface as a protocol error.
async fn method_validation_revision<F, Fut>(
    freshness_disposition: InvocationFreshnessDisposition,
    load_existing_revision: F,
) -> Result<Option<ComponentRevision>, WorkerExecutorError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Option<ComponentRevision>, WorkerExecutorError>>,
{
    if freshness_disposition == InvocationFreshnessDisposition::KnownFresh {
        Ok(None)
    } else {
        load_existing_revision().await
    }
}

/// The environment an invocation handle resolves its invocation in: the calling agent's or tool's.
pub fn invocation_handle_environment(
    caller: &Principal,
) -> Result<golem_common::model::environment::EnvironmentId, WorkerExecutorError> {
    match caller {
        Principal::Agent(agent) => Ok(agent.environment_id),
        Principal::Tool(tool) => Ok(tool.environment_id),
        _ => Err(WorkerExecutorError::invalid_request(
            "invocation handles require a calling agent or tool",
        )),
    }
}

const TOOL_HANDLE_DENIED: &str = "authority over the tool invocation could not be established";

/// Resolves only the stable address of an accepted invocation, without resolving an activation
/// or creating its owner. Absence of a symbolic mapping establishes no authority to disclose it.
async fn invocation_handle_owner(
    invocation_id: &golem_common::model::OwnedInvocationId,
    environment_id: golem_common::model::environment::EnvironmentId,
    environments: &dyn EnvironmentStateService,
) -> Result<AgentId, WorkerExecutorError> {
    match invocation_id.owner() {
        golem_common::model::InvocationOwner::Agent(agent) => Ok(*agent),
        golem_common::model::InvocationOwner::Tool(tool) => {
            let type_id = environments
                .resolve_tool_type_id(environment_id, tool)
                .await
                .map_err(|_| invocation_handle::unestablished())?
                .ok_or_else(|| WorkerExecutorError::permission_denied(TOOL_HANDLE_DENIED))?;
            Ok(AgentId::standalone_tool_invocation(
                environment_id,
                type_id,
                invocation_id.id(),
            ))
        }
    }
}

/// Symbolic handles must not distinguish an absent mapping from an unauthorized owner, nor
/// expose its derived internal address in a denial.
fn tool_handle_error(
    invocation_id: &golem_common::model::OwnedInvocationId,
    error: WorkerExecutorError,
) -> WorkerExecutorError {
    if matches!(
        invocation_id.owner(),
        golem_common::model::InvocationOwner::Tool(_)
    ) && matches!(error, WorkerExecutorError::PermissionDenied { .. })
    {
        WorkerExecutorError::permission_denied(TOOL_HANDLE_DENIED)
    } else {
        error
    }
}

#[async_trait]
pub trait Rpc: Send + Sync {
    /// Commits a top-level tool invocation and its startup handoff, without awaiting its result.
    async fn admit_external_tool(
        &self,
        _request: InvocationStart,
    ) -> Result<InvocationAccepted, RpcError> {
        Err(RpcError::ProtocolError {
            details: "tool admission is not supported by this RPC implementation".into(),
        })
    }

    /// Relays a proof of a committed source binding or cancellation to its exact existing target.
    /// The receiver verifies retained source evidence independently of the routing envelope.
    async fn relay_awaited_rpc(
        &self,
        request: golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
    ) -> Result<
        golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result,
        WorkerExecutorError,
    >;

    /// Observes or cancels an existing accepted invocation in the environment of the caller's
    /// immediate principal. The target answers only its recorded starter, or a caller with the
    /// applicable management permission; any other caller is denied before anything about the
    /// owner or invocation is answered. Never creates, starts or resumes the owner and never
    /// admits work.
    ///
    /// `known_contracts` holds the digests of tool result contracts that the oplog of the awaiting
    /// owner has. An await answers with a contract unless its digest is one of them. The hint
    /// grants no authority.
    async fn invocation_handle(
        &self,
        invocation_id: &golem_common::model::OwnedInvocationId,
        caller: &Caller,
        ancestors: &golem_common::base_model::InvocationAncestors,
        operation: InvocationHandleOperation,
        auth: &AuthCtx,
        known_contracts: &[[u8; 32]],
    ) -> Result<InvocationHandleSuccess, WorkerExecutorError>;

    /// Wakes `waiter`, which registered to wait on an invocation whose completion was just
    /// published. A hint only: the executor that owns the waiter activates it when it is
    /// suspended or on its way to a suspension, and leaves every other agent alone. Never creates
    /// an agent and never reaches another incarnation. A waiter that no longer exists is not an
    /// error.
    async fn wake_waiter(
        &self,
        waiter: &crate::services::rpc_waiters::RpcWaiter,
    ) -> Result<(), WorkerExecutorError>;

    /// Routes acceptance to the target executor, which commits the invocation and deadline in
    /// the expected incarnation's oplog without running guest code, then registers its wake.
    /// The scheduler stores only the wake, not a second invocation payload. `self_agent_id` is
    /// the scheduling agent, the parent of the call, also when one of its tools scheduled it.
    async fn schedule_invocation(
        &self,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: AgentFingerprint,
        request_key: InvocationRequestKey,
        invocation: AgentInvocation,
        scheduled_at: jiff::Timestamp,
        self_agent_id: &AgentId,
        auth_ctx: &AuthCtx,
    ) -> Result<(), RpcError>;

    /// Explicit creation observes the constructor outcome; preparation never starts execution.
    /// An `exclusive` creation fails when the agent already exists, unless it is a retry of
    /// the creation under the same `idempotency_key`; otherwise it joins the existing agent.
    async fn create_and_initialize(
        &self,
        target: ResolvedTarget,
        exclusive: bool,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: IdempotencyKey,
    ) -> Result<Box<dyn RpcDemand>, WorkerExecutorError>;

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
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
    ) -> Result<Box<dyn RpcDemand>, RpcError>;

    /// `expected_callee_fingerprint` pins the call to one incarnation of the target: when that
    /// incarnation no longer exists, the call fails with [`RpcError::NotFound`] and the method
    /// never runs on another incarnation. Durable targets always pass the fingerprint of their
    /// activation; ephemeral targets pass none.
    async fn invoke_and_await(
        &self,
        target: ResolvedTarget,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        method_name: String,
        method_parameters: SchemaValue,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
        scope_card: Option<ScopeCard>,
        awaited_rpc_proof: Option<golem_common::model::oplog::AwaitedRpcProof>,
    ) -> Result<SchemaValue, RpcError>;

    #[allow(clippy::too_many_arguments)]
    async fn invoke_and_await_streaming(
        &self,
        _target: ResolvedTarget,
        _idempotency_key: IdempotencyKey,
        _method_name: String,
        _method_parameters: ProtoSchemaValue,
        _input_mappings: Vec<DurableStreamMapping>,
        _expected_callee_fingerprint: AgentFingerprint,
        _attempt_id: uuid::Uuid,
        _origin_invocation: StreamInvocationIdentity,
        _accepted_inputs: tokio::sync::oneshot::Sender<InvocationAccepted>,
        _self_created_by: AccountId,
        _self_agent_id: &AgentId,
        _self_env: &[(String, String)],
        _self_stack: InvocationContextStack,
        _caller: &Caller,
        _ancestors: &InvocationAncestors,
        _parent_invocation: &ParentInvocation,
        _config: Vec<AgentConfigEntryDto>,
        _auth_ctx: &AuthCtx,
        _scope_card: Option<ScopeCard>,
        _awaited_rpc_proof: Option<golem_common::model::oplog::AwaitedRpcProof>,
    ) -> Result<DurableRpcInvocationResult, RpcError> {
        Err(RpcError::ProtocolError {
            details: "durable streaming invocation is not supported by this RPC implementation"
                .to_string(),
        })
    }

    async fn control_durable_stream_attachment(
        &self,
        _request: StreamAttachmentControlRequest,
        _auth_ctx: &AuthCtx,
    ) -> Result<bool, DurableStreamRemoteError<RpcError>> {
        Err(RpcError::ProtocolError {
            details:
                "durable stream attachment control is not supported by this RPC implementation"
                    .to_string(),
        }
        .into())
    }

    async fn read_durable_stream_segment(
        &self,
        _request: DurableStreamReadRequest,
        _auth_ctx: &AuthCtx,
    ) -> Result<Vec<u8>, DurableStreamRemoteError<RpcError>> {
        Err(RpcError::ProtocolError {
            details: "durable stream segment reads are not supported by this RPC implementation"
                .to_string(),
        }
        .into())
    }

    /// Admits the invocation with its own durable record on the target, skipping a read-only
    /// cache hit, and returns once the target accepted it. An invocation with the same key that
    /// already ended, also with an error, counts as accepted.
    /// `expected_callee_fingerprint` has the same meaning as for [`Rpc::invoke_and_await`].
    async fn invoke(
        &self,
        target: ResolvedTarget,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        method_name: String,
        method_parameters: SchemaValue,
        self_created_by: AccountId,
        self_agent_id: &AgentId,
        self_env: &[(String, String)],
        self_stack: InvocationContextStack,
        caller: &Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        config: Vec<AgentConfigEntryDto>,
        auth_ctx: &AuthCtx,
    ) -> Result<(), RpcError>;
}

pub struct DurableRpcInvocationResult {
    pub value: ProtoSchemaValue,
    pub output_mappings: Vec<DurableStreamMapping>,
}

/// Transport-level failure of a read or control sent to a remote durable stream producer, kept
/// separate from durable invocation errors. `Unavailable` means the producer is temporarily
/// unreachable (recovering, fenced, being deleted or migrating) and the operation may be retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DurableStreamRemoteError<E> {
    Unavailable,
    Other(E),
}

impl<E> From<E> for DurableStreamRemoteError<E> {
    fn from(error: E) -> Self {
        Self::Other(error)
    }
}

impl<E> DurableStreamRemoteError<E> {
    pub fn map_other<F>(self, map: impl FnOnce(E) -> F) -> DurableStreamRemoteError<F> {
        match self {
            Self::Unavailable => DurableStreamRemoteError::Unavailable,
            Self::Other(error) => DurableStreamRemoteError::Other(map(error)),
        }
    }

    /// Runs `operation` until it succeeds or fails with anything but `Unavailable`, backing off
    /// from 100ms up to 1s between attempts. Callers bound the wait if the target may never
    /// come back.
    pub(crate) async fn retry_while_unavailable<T, Fut>(
        mut operation: impl FnMut() -> Fut,
    ) -> Result<T, E>
    where
        Fut: Future<Output = Result<T, Self>>,
    {
        let mut delay = std::time::Duration::from_millis(100);
        loop {
            match operation().await {
                Ok(value) => return Ok(value),
                Err(Self::Other(error)) => return Err(error),
                Err(Self::Unavailable) => {
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(std::time::Duration::from_secs(1));
                }
            }
        }
    }

    /// The error of a producer request that failed with `error`. An expired read reaches the
    /// caller as `OplogFailed` with the retained start. Apart from an unavailable store, `map`
    /// gives the other errors from their text.
    pub(crate) fn from_producer(
        error: crate::durable_host::durable_stream::StreamStoreError,
        map: impl FnOnce(String) -> E,
    ) -> Self
    where
        E: From<WorkerExecutorError>,
    {
        match error {
            // A fenced store is as unavailable here as one awaiting recovery: the stream lives on
            // with the shard's new owner.
            crate::durable_host::durable_stream::StreamStoreError::RecoveryRequired
            | crate::durable_host::durable_stream::StreamStoreError::Fenced(_) => Self::Unavailable,
            crate::durable_host::durable_stream::StreamStoreError::Unreadable(
                oplog::UnreadableOplog {
                    agent_id,
                    error: oplog::OplogReadError::Expired { retained_start },
                },
            ) => Self::Other(WorkerExecutorError::oplog_expired(agent_id, retained_start).into()),
            error => Self::Other(map(error.to_string())),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RpcError {
    ProtocolError {
        details: String,
    },
    Denied {
        details: String,
    },
    NotFound {
        details: String,
    },
    RemoteInternalError {
        details: String,
    },
    RemoteAgentError {
        error: Box<ModelAgentError>,
    },
    RemoteToolError {
        error: Box<golem_common::model::tool::SerializableToolError>,
    },
    ResourceExhausted {
        details: String,
    },
    /// A keyed create found an agent that already has the key, or the agent at the ID that a
    /// key derives has another key.
    Conflict {
        details: String,
    },
    /// The awaited invocation was cancelled before it started.
    Cancelled {
        details: String,
    },
    /// The call would wait for an invocation of its target that it descends from.
    ReentrantCall {
        details: String,
    },
    /// The target holds as many pending invocations as it allows. Transient: the caller sends
    /// the call again with the same key, no sooner than `retry_after`. Guests and recorded
    /// results see it as a remote internal error.
    PendingBoundFull {
        details: String,
        retry_after: std::time::Duration,
    },
    /// The target lost the reservation of the call to a revert before it accepted the call.
    /// Transient: the caller reserves and sends the call again with the same key. Guests and
    /// recorded results see it as a remote internal error.
    ReservationLost {
        details: String,
    },
}

impl From<SerializableRpcError> for RpcError {
    fn from(value: SerializableRpcError) -> Self {
        match value {
            SerializableRpcError::ProtocolError { details } => Self::ProtocolError { details },
            SerializableRpcError::Denied { details } => Self::Denied { details },
            SerializableRpcError::NotFound { details } => Self::NotFound { details },
            SerializableRpcError::RemoteInternalError { details } => {
                Self::RemoteInternalError { details }
            }
            SerializableRpcError::RemoteAgentError { error } => Self::RemoteAgentError { error },
            SerializableRpcError::RemoteToolError { error } => Self::RemoteToolError { error },
            SerializableRpcError::ResourceExhausted { details } => {
                Self::ResourceExhausted { details }
            }
            SerializableRpcError::Conflict { details } => Self::Conflict { details },
            SerializableRpcError::Cancelled { details } => Self::Cancelled { details },
            SerializableRpcError::ReentrantCall { details } => Self::ReentrantCall { details },
        }
    }
}

impl From<RpcError> for SerializableRpcError {
    fn from(value: RpcError) -> Self {
        match value {
            RpcError::ProtocolError { details } => SerializableRpcError::ProtocolError { details },
            RpcError::Denied { details } => SerializableRpcError::Denied { details },
            RpcError::NotFound { details } => SerializableRpcError::NotFound { details },
            RpcError::RemoteInternalError { details }
            | RpcError::PendingBoundFull { details, .. }
            | RpcError::ReservationLost { details } => {
                SerializableRpcError::RemoteInternalError { details }
            }
            RpcError::RemoteAgentError { error } => {
                SerializableRpcError::RemoteAgentError { error }
            }
            RpcError::RemoteToolError { error } => SerializableRpcError::RemoteToolError { error },
            RpcError::ResourceExhausted { details } => {
                SerializableRpcError::ResourceExhausted { details }
            }
            RpcError::Conflict { details } => SerializableRpcError::Conflict { details },
            RpcError::Cancelled { details } => SerializableRpcError::Cancelled { details },
            RpcError::ReentrantCall { details } => SerializableRpcError::ReentrantCall { details },
        }
    }
}

impl Display for RpcError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            RpcError::ProtocolError { details } => write!(f, "Protocol error: {details}"),
            RpcError::Denied { details } => write!(f, "Denied: {details}"),
            RpcError::NotFound { details } => write!(f, "Not found: {details}"),
            RpcError::RemoteInternalError { details }
            | RpcError::PendingBoundFull { details, .. }
            | RpcError::ReservationLost { details } => {
                write!(f, "Remote internal error: {details}")
            }
            RpcError::RemoteAgentError { error } => write!(f, "Remote agent error: {error}"),
            RpcError::RemoteToolError { error } => write!(f, "Remote tool error: {error:?}"),
            RpcError::ResourceExhausted { details } => write!(f, "Resource exhausted: {details}"),
            RpcError::Conflict { details } => write!(f, "Conflict: {details}"),
            RpcError::Cancelled { details } => write!(f, "Cancelled: {details}"),
            RpcError::ReentrantCall { details } => write!(f, "Reentrant call: {details}"),
        }
    }
}

impl std::error::Error for RpcError {}

impl From<tonic::transport::Error> for RpcError {
    fn from(value: tonic::transport::Error) -> Self {
        Self::ProtocolError {
            details: format!("gRPC Transport error: {value}"),
        }
    }
}

impl From<tonic::Status> for RpcError {
    fn from(value: tonic::Status) -> Self {
        Self::ProtocolError {
            details: format!("gRPC error: {value}"),
        }
    }
}

impl From<WorkerExecutorError> for RpcError {
    fn from(value: WorkerExecutorError) -> Self {
        match value {
            WorkerExecutorError::AgentAlreadyExists { agent_id } => RpcError::Conflict {
                details: format!("Agent {agent_id} already exists"),
            },
            error @ WorkerExecutorError::AgentKeyCollision { .. } => RpcError::Conflict {
                details: error.to_string(),
            },
            error @ WorkerExecutorError::CreateIdempotencyKeyConflict { .. } => RpcError::Denied {
                details: error.to_string(),
            },
            WorkerExecutorError::AgentNotFound { agent_id } => RpcError::NotFound {
                details: format!("Worker {agent_id} not found"),
            },
            WorkerExecutorError::ComponentNotFound { component_id } => RpcError::NotFound {
                details: format!("Component {component_id} not found"),
            },
            error @ WorkerExecutorError::AgentNeverLive { .. } => RpcError::Denied {
                details: error.to_string(),
            },
            WorkerExecutorError::InvalidAccount => RpcError::Denied {
                details: "Invalid account".to_string(),
            },
            WorkerExecutorError::PermissionDenied { details } => RpcError::Denied { details },
            // Permanent: every retry under the same key is cancelled again.
            error @ WorkerExecutorError::InvocationCancelled => RpcError::Cancelled {
                details: error.to_string(),
            },
            WorkerExecutorError::ReentrantCall { details } => RpcError::ReentrantCall { details },
            error @ WorkerExecutorError::AwaitedRpcReservationLost { .. } => {
                RpcError::ReservationLost {
                    details: error.to_string(),
                }
            }
            error @ WorkerExecutorError::PendingBoundFull {
                retry_after_seconds,
                ..
            } => RpcError::PendingBoundFull {
                details: error.to_string(),
                retry_after: std::time::Duration::from_secs(retry_after_seconds),
            },
            WorkerExecutorError::InvalidRequest { details } => RpcError::RemoteAgentError {
                error: Box::new(ModelAgentError::InvalidInput(details)),
            },
            _ => RpcError::RemoteInternalError {
                details: value.to_string(),
            },
        }
    }
}

impl From<WorkerProxyError> for RpcError {
    fn from(value: WorkerProxyError) -> Self {
        match value {
            WorkerProxyError::BadRequest(errors) => RpcError::RemoteAgentError {
                error: Box::new(ModelAgentError::InvalidInput(errors.join(", "))),
            },
            WorkerProxyError::Unauthorized(error) => RpcError::Denied { details: error },
            WorkerProxyError::LimitExceeded(error) => RpcError::Denied { details: error },
            WorkerProxyError::NotFound(error) => RpcError::NotFound { details: error },
            WorkerProxyError::AlreadyExists(error) => RpcError::Conflict { details: error },
            WorkerProxyError::InternalError(error) => error.into(),
        }
    }
}

impl From<golem_common::model::tool::SerializableToolRpcError> for RpcError {
    fn from(value: golem_common::model::tool::SerializableToolRpcError) -> Self {
        use golem_common::model::tool::SerializableToolRpcError;
        match value {
            SerializableToolRpcError::ProtocolError(details) => Self::ProtocolError { details },
            SerializableToolRpcError::Denied(details) => Self::Denied { details },
            SerializableToolRpcError::NotFound(details) => Self::NotFound { details },
            SerializableToolRpcError::RemoteInternalError(details) => {
                Self::RemoteInternalError { details }
            }
            SerializableToolRpcError::RemoteToolError(error) => Self::RemoteToolError { error },
            SerializableToolRpcError::Cancelled => Self::Cancelled {
                details: "tool invocation was cancelled".to_string(),
            },
            SerializableToolRpcError::ResourceExhausted(details) => {
                Self::ResourceExhausted { details }
            }
        }
    }
}

impl RpcError {
    pub fn into_wit<Ctx: WorkerCtx>(
        self,
        ctx: &mut crate::durable_host::DurableWorkerCtx<Ctx>,
    ) -> crate::preview2::golem::core::types::RpcError {
        self.into_wit_for_reply(ctx, None)
    }

    /// Projects the error of the RPC reply that the call at `call_start` observes. A custom tool
    /// error takes the quota tokens it carries under that reply's identity, as a successful value
    /// does, so each observation of one reply gets its own tokens.
    pub fn into_wit_for_reply<Ctx: WorkerCtx>(
        self,
        ctx: &mut crate::durable_host::DurableWorkerCtx<Ctx>,
        call_start: Option<OplogIndex>,
    ) -> crate::preview2::golem::core::types::RpcError {
        use crate::preview2::golem::core::types::RpcError as WitRpcError;
        match self {
            RpcError::ProtocolError { details } => WitRpcError::ProtocolError(details),
            RpcError::Denied { details } => WitRpcError::Denied(details),
            RpcError::NotFound { details } => WitRpcError::NotFound(details),
            RpcError::RemoteInternalError { details }
            | RpcError::PendingBoundFull { details, .. }
            | RpcError::ReservationLost { details } => WitRpcError::RemoteInternalError(details),
            RpcError::Conflict { details } => WitRpcError::Conflict(details),
            RpcError::Cancelled { details } => WitRpcError::Cancelled(details),
            RpcError::ReentrantCall { details } => WitRpcError::ReentrantCall(details),
            RpcError::ResourceExhausted { details } => WitRpcError::ResourceExhausted(details),
            RpcError::RemoteToolError { error } => crate::durable_host::tool::project_tool_error(
                *error,
                &mut crate::durable_host::schema_value_stream::StoreValueResolver::for_rpc_reply(
                    ctx, call_start,
                ),
            ),
            RpcError::RemoteAgentError { error } => {
                match golem_component_host::agent::encode_agent_error(&error) {
                    Ok(error) => WitRpcError::RemoteAgentError(error),
                    Err(err) => WitRpcError::RemoteInternalError(format!(
                        "Failed to encode remote agent error: {err}"
                    )),
                }
            }
        }
    }
}

pub trait RpcDemand: Send + Sync {
    /// The fingerprint of the target worker this demand was established for.
    fn fingerprint(&self) -> AgentFingerprint;
}

pub struct RemoteInvocationRpc {
    worker_proxy: Arc<dyn WorkerProxy>,
    _shard_service: Arc<dyn ShardService>,
    environment_state_service: Arc<dyn EnvironmentStateService>,
}

struct LoggingDemand {
    agent_id: AgentId,
    fingerprint: AgentFingerprint,
}

pub struct ReplayedDemand {
    fingerprint: AgentFingerprint,
}

impl ReplayedDemand {
    pub fn new(fingerprint: AgentFingerprint) -> Self {
        Self { fingerprint }
    }
}

impl RpcDemand for ReplayedDemand {
    fn fingerprint(&self) -> AgentFingerprint {
        self.fingerprint
    }
}

impl LoggingDemand {
    pub fn new(agent_id: AgentId, fingerprint: AgentFingerprint) -> Self {
        log::debug!("Initializing RPC connection for worker {agent_id}");
        Self {
            agent_id,
            fingerprint,
        }
    }
}

impl RpcDemand for LoggingDemand {
    fn fingerprint(&self) -> AgentFingerprint {
        self.fingerprint
    }
}

impl Drop for LoggingDemand {
    fn drop(&mut self) {
        log::debug!("Dropping RPC connection for worker {}", self.agent_id);
    }
}

fn rpc_error_from_failure(failure: InvocationFailure) -> RpcError {
    if let Some(worker_error) = failure.worker_error {
        return WorkerExecutorError::try_from(worker_error)
            .map(Into::into)
            .unwrap_or_else(|error| RpcError::RemoteInternalError {
                details: format!("failed to decode worker execution error: {error}"),
            });
    }
    match InvocationFailureKind::try_from(failure.kind).unwrap_or(InvocationFailureKind::Internal) {
        InvocationFailureKind::Protocol | InvocationFailureKind::Transport => {
            RpcError::ProtocolError {
                details: failure.message,
            }
        }
        InvocationFailureKind::Execution | InvocationFailureKind::Internal => {
            RpcError::RemoteInternalError {
                details: failure.message,
            }
        }
        InvocationFailureKind::Unspecified => RpcError::ProtocolError {
            details: failure.message,
        },
    }
}

pub struct DirectWorkerInvocationRpc<Ctx: WorkerCtx> {
    remote_rpc: Arc<RemoteInvocationRpc>,
    direct_invocation_auth: Arc<dyn DirectInvocationAuthService>,
    active_agents: Arc<active_agents::ActiveAgents<Ctx>>,
    engine: Arc<wasmtime::Engine>,
    linker: Arc<wasmtime::component::Linker<Ctx>>,
    runtime: Handle,
    card_service: Arc<dyn card::CardService>,
    component_service: Arc<dyn component::ComponentService>,
    shard_manager_service: Arc<dyn shard_manager::ShardManagerService>,
    quota_service: Arc<dyn crate::services::quota::QuotaService>,
    worker_fork: Arc<dyn worker_fork::WorkerForkService>,
    worker_service: Arc<dyn worker::WorkerService>,
    worker_enumeration_service: Arc<dyn worker_enumeration::WorkerEnumerationService>,
    running_worker_enumeration_service:
        Arc<dyn worker_enumeration::RunningWorkerEnumerationService>,
    promise_service: Arc<dyn promise::PromiseService>,
    golem_config: Arc<golem_config::GolemConfig>,
    shard_service: Arc<dyn ShardService>,
    key_value_service: Arc<dyn key_value::KeyValueService>,
    blob_store_service: Arc<dyn blob_store::BlobStoreService>,
    rdbms_service: Arc<dyn rdbms::RdbmsService>,
    oplog_service: Arc<dyn oplog::OplogService>,
    scheduler_service: Arc<dyn scheduler::SchedulerService>,
    worker_activator: Arc<dyn worker_activator::WorkerActivator<Ctx>>,
    events: Arc<Events>,
    file_loader: Arc<FileLoader>,
    oplog_processor_plugin: Arc<dyn OplogProcessorPlugin>,
    resource_limits: Arc<dyn ResourceLimits>,
    shutdown_token: tokio_util::sync::CancellationToken,
    environment_state_service: Arc<dyn EnvironmentStateService>,
    agent_filesystem_snapshots: Arc<AgentFilesystemSnapshots>,
    native_tool_catalog: Arc<crate::native_tool::NativeToolCatalog<Ctx>>,
    agent_types_service: Arc<dyn agent_types::AgentTypesService>,
    agent_webhooks_service: Arc<AgentWebhooksService>,
    external_durable_streams: Arc<dyn ExternalDurableStreamService>,
    http_connection_pool: Option<HttpConnectionPool>,
    websocket_connection_pool: WebSocketConnectionPool,
    mcp_transport: Arc<super::mcp::McpTransport>,
    extra_deps: Ctx::ExtraDeps,
    leak_sentinel: Arc<()>,
}

pub mod awaited_rpc;
pub mod denials;
mod dependencies;
mod direct;
mod invocation_handle;
mod remote;

#[cfg(test)]
#[path = "tests.rs"]
pub(crate) mod protocol_tests;

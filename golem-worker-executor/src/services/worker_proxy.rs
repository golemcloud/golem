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

use super::golem_config::WorkerServiceGrpcConfig;
use super::rpc::DurableStreamRemoteError;
use crate::worker::target::ResolvedTarget;
use async_trait::async_trait;

use desert_rust::BinaryCodec;
use futures::Stream;
use golem_api_grpc::proto::golem::worker::v1::worker_service_client::WorkerServiceClient;
use golem_api_grpc::proto::golem::worker::v1::{
    AgentError, CancelInvocationRequest, CancelInvocationResponse, CompletePromiseRequest,
    CompletePromiseResponse, DeliverCardTransferRequest, DeliverCardTransferResponse,
    DurableStreamAttachmentControlRequest, DurableStreamAttachmentControlResponse,
    DurableStreamSegmentReadRequest, DurableStreamSegmentReadResponse, ForkWorkerRequest,
    InvokeAgentRequest, InvokeAgentResponse, LaunchNewWorkerRequest, LaunchNewWorkerResponse,
    ProcessOplogEntriesRequest, ProcessOplogEntriesResponse, ResumeWorkerRequest,
    ResumeWorkerResponse, RevertWorkerRequest, RevertWorkerResponse, UpdateWorkerRequest,
    UpdateWorkerResponse, agent_error, cancel_invocation_response, complete_promise_response,
    deliver_card_transfer_response, durable_stream_attachment_control_response,
    durable_stream_segment_read_response, fork_worker_response, invoke_agent_response,
    launch_new_worker_response, process_oplog_entries_response, resume_worker_response,
    revert_worker_response, update_worker_response,
};
use golem_api_grpc::proto::golem::worker::{
    CompleteParameters, InvocationRequest, InvocationResponse, UpdateMode,
};
use golem_common::base_model::durable_stream::{
    DurableStreamReadRequest, StreamAttachmentControlRequest,
};
use golem_common::base_model::{InvocationAncestors, ParentInvocation};
use golem_common::model::account::AccountId;
use golem_common::model::agent::{AgentConfigEntryDto, ResolvedRevert, RevertWorkerTarget};
use golem_common::model::agent::{AgentInvocationMode, InvocationFreshnessDisposition};
use golem_common::model::caller::Caller;
use golem_common::model::card::{CardId, ScopeCard, StoredCard};
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::OplogIndex;
use golem_common::model::{
    AgentFingerprint, AgentId, AgentInvocationOutput, AgentInvocationResult, IdempotencyKey,
    InvocationId, InvocationRequestKey, InvocationStatus, OwnedAgentId, PromiseId,
};
use golem_common::schema::SchemaValue;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::grpc::client::GrpcClient;
use golem_service_base::model::auth::AuthCtx;
use std::collections::HashMap;
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tonic::Status;
use tonic::codec::CompressionEncoding;
use tonic::transport::Channel;
use tonic_tracing_opentelemetry::middleware::client::OtelGrpcService;
use tracing::debug;

pub type InvocationRequestStream = Pin<Box<dyn Stream<Item = InvocationRequest> + Send + 'static>>;
pub type InvocationResponseStream =
    Pin<Box<dyn Stream<Item = Result<InvocationResponse, Status>> + Send + 'static>>;
type InvocationSessionCall<'a> = Pin<
    Box<
        dyn Future<Output = Result<tonic::Response<tonic::Streaming<InvocationResponse>>, Status>>
            + Send
            + 'a,
    >,
>;

fn invoke_agent_session_once<'a>(
    client: &'a mut WorkerServiceClient<OtelGrpcService<Channel>>,
    request: Option<InvocationRequestStream>,
) -> InvocationSessionCall<'a> {
    match request {
        Some(request) => Box::pin(client.invoke_agent_session(request)),
        None => Box::pin(std::future::ready(Err(Status::aborted(
            "invocation session request was already consumed",
        )))),
    }
}

/// The component, constructor and pre-allocated ID with which the worker service creates the
/// owner of `target`.
fn launch_target(
    target: &ResolvedTarget,
) -> Result<
    (
        ComponentId,
        golem_api_grpc::proto::golem::worker::AgentKey,
        Option<golem_api_grpc::proto::golem::worker::AgentId>,
    ),
    WorkerProxyError,
> {
    let missing = || {
        WorkerProxyError::InternalError(WorkerExecutorError::invalid_request(format!(
            "agent {} cannot be created without a constructor",
            target.owned_agent_id
        )))
    };
    let owner = target.new_owner.as_ref().ok_or_else(missing)?;
    let constructor = target.to_proto().map_err(WorkerProxyError::InternalError)?;
    let (constructor, unkeyed_id) = match (constructor.target.target, constructor.constructor) {
        (Some(golem_api_grpc::proto::golem::worker::agent_target::Target::Key(key)), _) => {
            (key, None)
        }
        (Some(golem_api_grpc::proto::golem::worker::agent_target::Target::Id(id)), Some(key)) => {
            (key, Some(id))
        }
        _ => return Err(missing()),
    };
    let component_id = owner.component_id.ok_or_else(missing)?;
    Ok((component_id, constructor, unkeyed_id))
}

#[async_trait]
pub trait WorkerProxy: Send + Sync {
    async fn relay_awaited_rpc(
        &self,
        request: golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
    ) -> Result<
        golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result,
        WorkerProxyError,
    >;

    async fn invocation_handle(
        &self,
        request: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleRequest,
    ) -> Result<
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess,
        WorkerProxyError,
    >;

    async fn prepare(
        &self,
        target: &ResolvedTarget,
        method_name: &str,
        invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
        caller_agent_id: &AgentId,
        caller_env: HashMap<String, String>,
        caller_stack: InvocationContextStack,
        config: Vec<AgentConfigEntryDto>,
        caller: Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        auth_ctx: &AuthCtx,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
    ) -> Result<AgentFingerprint, WorkerProxyError>;

    async fn create(
        &self,
        target: &ResolvedTarget,
        exclusive: bool,
        caller_agent_id: &AgentId,
        caller_env: HashMap<String, String>,
        caller_stack: InvocationContextStack,
        config: Vec<AgentConfigEntryDto>,
        caller: Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        auth_ctx: &AuthCtx,
        idempotency_key: Option<IdempotencyKey>,
    ) -> Result<AgentFingerprint, WorkerProxyError>;

    async fn invoke_agent(
        &self,
        target: &ResolvedTarget,
        method_name: String,
        method_parameters: SchemaValue,
        mode: AgentInvocationMode,
        schedule_at: Option<jiff::Timestamp>,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        caller_agent_id: AgentId,
        caller_env: HashMap<String, String>,
        caller_stack: InvocationContextStack,
        config: Vec<AgentConfigEntryDto>,
        caller: Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        environment_id: EnvironmentId,
        auth_ctx: &AuthCtx,
        scope_card: Option<ScopeCard>,
        requires_own_record: bool,
    ) -> Result<AgentInvocationOutput, WorkerProxyError>;

    async fn invoke_agent_session(
        &self,
        _request: InvocationRequestStream,
    ) -> Result<InvocationResponseStream, WorkerProxyError> {
        Err(WorkerProxyError::InternalError(
            WorkerExecutorError::invalid_request(
                "invocation sessions are not supported by this worker proxy",
            ),
        ))
    }

    async fn control_durable_stream_attachment(
        &self,
        _request: StreamAttachmentControlRequest,
        _auth_ctx: &AuthCtx,
    ) -> Result<bool, DurableStreamRemoteError<WorkerProxyError>> {
        Err(
            WorkerProxyError::InternalError(WorkerExecutorError::invalid_request(
                "durable stream attachment control is not supported by this worker proxy",
            ))
            .into(),
        )
    }

    async fn read_durable_stream_segment(
        &self,
        _request: DurableStreamReadRequest,
        _auth_ctx: &AuthCtx,
    ) -> Result<Vec<u8>, DurableStreamRemoteError<WorkerProxyError>> {
        Err(
            WorkerProxyError::InternalError(WorkerExecutorError::invalid_request(
                "durable stream segment reads are not supported by this worker proxy",
            ))
            .into(),
        )
    }

    async fn deliver_card_transfer(
        &self,
        target_agent_id: &AgentId,
        environment_id: EnvironmentId,
        transfer_id: uuid::Uuid,
        source_card_id: CardId,
        card: &StoredCard,
    ) -> Result<(), WorkerProxyError>;

    /// Asks the worker service to update an agent. `requester` is who asked for the update; the
    /// target records it in the update's `PendingUpdate` entries.
    async fn update(
        &self,
        owned_agent_id: &OwnedAgentId,
        target_revision: ComponentRevision,
        mode: UpdateMode,
        disable_wakeup: bool,
        requester: Caller,
        auth_ctx: &AuthCtx,
    ) -> Result<(), WorkerProxyError>;

    /// Asks the worker service to resume an agent. `caller` is who asked for the resume; the
    /// target records it.
    async fn resume(
        &self,
        owned_agent_id: &OwnedAgentId,
        force: bool,
        caller: Caller,
        auth_ctx: &AuthCtx,
    ) -> Result<(), WorkerProxyError>;

    /// Wakes a suspended RPC waiter on the executor that owns it, as `system`: activates the
    /// incarnation `fingerprint` only when it is suspended or on its way to a suspension.
    async fn wake_rpc_waiter(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> Result<(), WorkerProxyError>;

    async fn fork_worker(
        &self,
        source_agent_id: &OwnedAgentId,
        target_agent_id: &AgentId,
        oplog_index_cutoff: &OplogIndex,
        caller: Caller,
        auth_ctx: &AuthCtx,
    ) -> Result<(), WorkerProxyError>;

    /// Asks the worker service to revert an agent. `caller` is who asked for the revert; the
    /// target records it.
    async fn revert(
        &self,
        owned_agent_id: &OwnedAgentId,
        target: RevertWorkerTarget,
        resolved_revert: Option<ResolvedRevert>,
        caller: Caller,
        auth_ctx: &AuthCtx,
    ) -> Result<(), WorkerProxyError>;

    async fn complete_promise(
        &self,
        environment_id: EnvironmentId,
        promise_id: PromiseId,
        data: Vec<u8>,
        auth_ctx: &AuthCtx,
    ) -> Result<bool, WorkerProxyError>;

    /// Asks the worker service to cancel a pending invocation. `caller` is who asked for the
    /// cancel; the target records it.
    async fn cancel_invocation(
        &self,
        owned_agent_id: &OwnedAgentId,
        idempotency_key: InvocationId,
        caller: Caller,
        auth_ctx: &AuthCtx,
    ) -> Result<bool, WorkerProxyError>;

    async fn lookup_invocation_status(
        &self,
        agent_id: &AgentId,
        idempotency_key: InvocationId,
        environment_id: Option<EnvironmentId>,
        auth_ctx: &AuthCtx,
    ) -> Result<InvocationStatus, WorkerProxyError>;

    async fn process_oplog_entries(
        &self,
        target_agent_id: &AgentId,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        idempotency_key: InvocationId,
        account_id: AccountId,
        config: Vec<golem_api_grpc::proto::golem::worker::TypedAgentConfigEntry>,
        metadata: golem_api_grpc::proto::golem::worker::AgentMetadata,
        first_entry_index: OplogIndex,
        entries: Vec<golem_api_grpc::proto::golem::worker::RawOplogEntry>,
        auth_ctx: &AuthCtx,
        caller: &Caller,
    ) -> Result<(), WorkerProxyError>;
}

#[derive(Debug, Clone, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub enum WorkerProxyError {
    BadRequest(Vec<String>),
    Unauthorized(String),
    LimitExceeded(String),
    NotFound(String),
    AlreadyExists(String),
    InternalError(WorkerExecutorError),
}

impl From<WorkerProxyError> for WorkerExecutorError {
    fn from(value: WorkerProxyError) -> Self {
        match value {
            WorkerProxyError::BadRequest(errors) => {
                WorkerExecutorError::invalid_request(errors.join(", "))
            }
            WorkerProxyError::Unauthorized(error) => WorkerExecutorError::unknown(error),
            WorkerProxyError::LimitExceeded(error) => WorkerExecutorError::unknown(error),
            WorkerProxyError::NotFound(error) => WorkerExecutorError::unknown(error),
            WorkerProxyError::AlreadyExists(error) => WorkerExecutorError::unknown(error),
            WorkerProxyError::InternalError(error) => error,
        }
    }
}

impl Error for WorkerProxyError {}

impl Display for WorkerProxyError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            WorkerProxyError::BadRequest(errors) => write!(f, "Bad request: {}", errors.join(", ")),
            WorkerProxyError::Unauthorized(error) => write!(f, "Unauthorized: {error}"),
            WorkerProxyError::LimitExceeded(error) => write!(f, "Limit exceeded: {error}"),
            WorkerProxyError::NotFound(error) => write!(f, "Not found: {error}"),
            WorkerProxyError::AlreadyExists(error) => write!(f, "Already exists: {error}"),
            WorkerProxyError::InternalError(error) => write!(f, "Internal error: {error}"),
        }
    }
}

impl From<tonic::transport::Error> for WorkerProxyError {
    fn from(value: tonic::transport::Error) -> Self {
        Self::InternalError(WorkerExecutorError::unknown(format!(
            "gRPC Transport error: {value}"
        )))
    }
}

impl From<tonic::Status> for WorkerProxyError {
    fn from(value: tonic::Status) -> Self {
        Self::InternalError(WorkerExecutorError::unknown(format!("gRPC error: {value}")))
    }
}

impl From<AgentError> for WorkerProxyError {
    fn from(value: AgentError) -> Self {
        match value.error {
            Some(agent_error::Error::BadRequest(body)) => WorkerProxyError::BadRequest(body.errors),
            Some(agent_error::Error::Unauthorized(body)) => {
                WorkerProxyError::Unauthorized(body.error)
            }
            Some(agent_error::Error::LimitExceeded(body)) => {
                WorkerProxyError::LimitExceeded(body.error)
            }
            Some(agent_error::Error::NotFound(body)) => WorkerProxyError::NotFound(body.error),
            Some(agent_error::Error::AlreadyExists(body)) => {
                WorkerProxyError::AlreadyExists(body.error)
            }
            Some(agent_error::Error::InternalError(worker_executor_error)) => {
                WorkerProxyError::InternalError(worker_executor_error.try_into().unwrap_or(
                    WorkerExecutorError::unknown(
                        "Unknown error from the worker executor".to_string(),
                    ),
                ))
            }
            None => WorkerProxyError::InternalError(WorkerExecutorError::unknown(
                "Empty error response from the worker API".to_string(),
            )),
        }
    }
}

impl From<WorkerExecutorError> for WorkerProxyError {
    fn from(value: WorkerExecutorError) -> Self {
        WorkerProxyError::InternalError(value)
    }
}

pub struct RemoteWorkerProxy {
    worker_service_client: GrpcClient<WorkerServiceClient<OtelGrpcService<Channel>>>,
}

impl RemoteWorkerProxy {
    pub fn new(config: &WorkerServiceGrpcConfig) -> Self {
        Self {
            worker_service_client: GrpcClient::new(
                "worker_service",
                |channel, max_message_size| {
                    WorkerServiceClient::new(channel)
                        .send_compressed(CompressionEncoding::Gzip)
                        .accept_compressed(CompressionEncoding::Gzip)
                        .max_decoding_message_size(max_message_size)
                        .max_encoding_message_size(max_message_size)
                },
                config.uri(),
                config.client_config.clone(),
            ),
        }
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl WorkerProxy for RemoteWorkerProxy {
    async fn relay_awaited_rpc(
        &self,
        request: golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
    ) -> Result<
        golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result,
        WorkerProxyError,
    > {
        use golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result as RelayResult;
        let response = self
            .worker_service_client
            .call("relay_awaited_rpc", move |client| {
                Box::pin(client.relay_awaited_rpc(request.clone()))
            })
            .await?
            .into_inner();
        match response.result {
            Some(RelayResult::Failure(error)) => Err(WorkerProxyError::InternalError(
                error
                    .try_into()
                    .unwrap_or_else(WorkerExecutorError::unknown),
            )),
            Some(result) => Ok(result),
            None => Err(WorkerProxyError::InternalError(
                WorkerExecutorError::unknown("Empty awaited RPC relay response"),
            )),
        }
    }

    async fn invocation_handle(
        &self,
        request: golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleRequest,
    ) -> Result<
        golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleSuccess,
        WorkerProxyError,
    > {
        use golem_api_grpc::proto::golem::workerexecutor::v1::invocation_handle_response;
        let response = self
            .worker_service_client
            .call_without_retry("invocation_handle", move |client| {
                Box::pin(client.invocation_handle(request.clone()))
            })
            .await?
            .into_inner();
        match response.result {
            Some(invocation_handle_response::Result::Success(success)) => Ok(success),
            Some(invocation_handle_response::Result::Failure(error)) => {
                Err(WorkerProxyError::InternalError(error.try_into().unwrap_or(
                    WorkerExecutorError::unknown(
                        "Unknown error from the worker executor".to_string(),
                    ),
                )))
            }
            None => Err(WorkerProxyError::InternalError(
                WorkerExecutorError::unknown("Empty invocation handle response".to_string()),
            )),
        }
    }

    async fn prepare(
        &self,
        target: &ResolvedTarget,
        method_name: &str,
        invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
        caller_agent_id: &AgentId,
        caller_env: HashMap<String, String>,
        caller_stack: InvocationContextStack,
        config: Vec<AgentConfigEntryDto>,
        caller: Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        auth_ctx: &AuthCtx,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
    ) -> Result<AgentFingerprint, WorkerProxyError> {
        debug!(owned_agent_id=%target.owned_agent_id, "Preparing remote worker");
        let (component_id, constructor, unkeyed_id) = launch_target(target)?;
        let ancestors = golem_api_grpc::proto::golem::worker::InvocationAncestors::from(ancestors);
        let parent_invocation =
            golem_api_grpc::proto::golem::worker::ParentInvocation::from(parent_invocation);

        let first_dispatch = AtomicBool::new(true);
        let response: LaunchNewWorkerResponse = self
            .worker_service_client
            .call("prepare_worker", move |client| {
                let caller_env = caller_env.clone();
                let freshness_disposition = if first_dispatch.swap(false, Ordering::Relaxed) {
                    freshness_disposition
                } else {
                    InvocationFreshnessDisposition::MayExist
                };
                Box::pin(client.prepare_worker(LaunchNewWorkerRequest {
                    component_id: Some(component_id.into()),
                    constructor: Some(constructor.clone()),
                    unkeyed_id,
                    env: caller_env.clone(),
                    config: config.clone().into_iter().map(Into::into).collect(),
                    ignore_already_existing: true,
                    auth_ctx: Some(auth_ctx.clone().into()),
                    context: Some(golem_api_grpc::proto::golem::worker::InvocationContext {
                        parent: Some((*caller_agent_id).into()),
                        env: caller_env,
                        tracing: Some(caller_stack.clone().into()),
                    }),
                    caller: Some(caller.clone().into()),
                    method_name: Some(method_name.to_string()),
                    invocation: invocation.clone(),
                    idempotency_key: idempotency_key.clone().map(Into::into),
                    ancestors: Some(ancestors.clone()),
                    parent_invocation: Some(parent_invocation.clone()),
                    freshness_disposition: match freshness_disposition {
                        InvocationFreshnessDisposition::KnownFresh => golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::KnownFresh as i32,
                        InvocationFreshnessDisposition::MayExist => golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist as i32,
                    },
                }))
            })
            .await?
            .into_inner();

        match response.result {
            Some(launch_new_worker_response::Result::Success(success)) => success
                .instance_id
                .map(|instance_id| AgentFingerprint(instance_id.into()))
                .ok_or_else(|| {
                    WorkerProxyError::InternalError(WorkerExecutorError::unknown(
                        "Missing instance_id in PrepareWorker response",
                    ))
                }),
            Some(launch_new_worker_response::Result::Error(error)) => Err(error.into()),
            None => Err(WorkerProxyError::InternalError(
                WorkerExecutorError::unknown("Empty response through the worker API"),
            )),
        }
    }

    async fn create(
        &self,
        target: &ResolvedTarget,
        exclusive: bool,
        caller_agent_id: &AgentId,
        caller_env: HashMap<String, String>,
        caller_stack: InvocationContextStack,
        config: Vec<AgentConfigEntryDto>,
        caller: Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        auth_ctx: &AuthCtx,
        idempotency_key: Option<IdempotencyKey>,
    ) -> Result<AgentFingerprint, WorkerProxyError> {
        debug!(owned_agent_id=%target.owned_agent_id, "Creating remote worker");
        let (component_id, constructor, unkeyed_id) = launch_target(target)?;
        let ancestors = golem_api_grpc::proto::golem::worker::InvocationAncestors::from(ancestors);
        let parent_invocation =
            golem_api_grpc::proto::golem::worker::ParentInvocation::from(parent_invocation);

        let response: LaunchNewWorkerResponse = self
            .worker_service_client
            .call("launch_new_worker", move |client| {
                let caller_env = caller_env.clone();
                Box::pin(client.launch_new_worker(LaunchNewWorkerRequest {
                    component_id: Some(component_id.into()),
                    constructor: Some(constructor.clone()),
                    unkeyed_id,
                    env: caller_env.clone(),
                    config: config.clone().into_iter().map(Into::into).collect(),
                    ignore_already_existing: !exclusive,
                    auth_ctx: Some(auth_ctx.clone().into()),
                    context: Some(golem_api_grpc::proto::golem::worker::InvocationContext {
                        parent: Some((*caller_agent_id).into()),
                        env: caller_env,
                        tracing: Some(caller_stack.clone().into()),
                    }),
                    caller: Some(caller.clone().into()),
                    method_name: None,
                    invocation: None,
                    idempotency_key: idempotency_key.clone().map(Into::into),
                    ancestors: Some(ancestors.clone()),
                    parent_invocation: Some(parent_invocation.clone()),
                    freshness_disposition: 0,
                }))
            })
            .await?
            .into_inner();

        match response.result {
            Some(launch_new_worker_response::Result::Success(success)) => {
                let instance_id = success.instance_id.ok_or_else(|| {
                    WorkerProxyError::InternalError(WorkerExecutorError::unknown(
                        "Missing instance_id in LaunchNewWorker response",
                    ))
                })?;
                Ok(AgentFingerprint(instance_id.into()))
            }
            Some(launch_new_worker_response::Result::Error(error)) => Err(error.into()),
            None => Err(WorkerProxyError::InternalError(
                WorkerExecutorError::unknown("Empty response through the worker API".to_string()),
            )),
        }
    }

    async fn invoke_agent(
        &self,
        target: &ResolvedTarget,
        method_name: String,
        method_parameters: SchemaValue,
        mode: AgentInvocationMode,
        schedule_at: Option<jiff::Timestamp>,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        expected_callee_fingerprint: Option<AgentFingerprint>,
        caller_agent_id: AgentId,
        caller_env: HashMap<String, String>,
        caller_stack: InvocationContextStack,
        config: Vec<AgentConfigEntryDto>,
        caller: Caller,
        ancestors: &InvocationAncestors,
        parent_invocation: &ParentInvocation,
        environment_id: EnvironmentId,
        auth_ctx: &AuthCtx,
        scope_card: Option<ScopeCard>,
        requires_own_record: bool,
    ) -> Result<AgentInvocationOutput, WorkerProxyError> {
        let agent_id = &target.owned_agent_id.agent_id;
        debug!("Invoking remote agent method {method_name} on worker {agent_id}");
        let proto_target = target.to_proto().map_err(WorkerProxyError::InternalError)?;

        let proto_mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode = mode.into();
        let proto_mode = proto_mode as i32;

        let proto_schedule_at = schedule_at.map(|dt| prost_types::Timestamp {
            seconds: dt.as_nanosecond().div_euclid(1_000_000_000) as i64,
            nanos: dt.as_nanosecond().rem_euclid(1_000_000_000) as i32,
        });

        let proto_method_parameters: golem_schema::proto::golem::schema::SchemaValue =
            method_parameters.try_into().map_err(|error| {
                WorkerProxyError::BadRequest(vec![format!(
                    "method parameters cannot cross the remote worker boundary: {error}"
                )])
            })?;
        let proto_scope_card = scope_card
            .as_ref()
            .map(TryInto::try_into)
            .transpose()
            .map_err(|error: String| {
                WorkerProxyError::InternalError(WorkerExecutorError::invalid_request(error))
            })?;
        let request_key = idempotency_key
            .clone()
            .map(InvocationRequestKey::Internal)
            .unwrap_or_else(|| InvocationRequestKey::external(None, None));
        let ancestors = golem_api_grpc::proto::golem::worker::InvocationAncestors::from(ancestors);
        let parent_invocation =
            golem_api_grpc::proto::golem::worker::ParentInvocation::from(parent_invocation);
        let first_dispatch = AtomicBool::new(true);

        let response: InvokeAgentResponse = self
            .worker_service_client
            .call("invoke_agent", move |client| {
                let dispatch_freshness = if first_dispatch.swap(false, Ordering::Relaxed) {
                    freshness_disposition
                } else {
                    InvocationFreshnessDisposition::MayExist
                };
                let proto_freshness_disposition = match dispatch_freshness {
                    InvocationFreshnessDisposition::MayExist => {
                        golem_api_grpc::proto::golem::worker::v1::InvocationFreshnessDisposition::MayExist
                            as i32
                    }
                    InvocationFreshnessDisposition::KnownFresh => {
                        golem_api_grpc::proto::golem::worker::v1::InvocationFreshnessDisposition::KnownFresh
                            as i32
                    }
                };
                Box::pin(client.invoke_agent(InvokeAgentRequest {
                    requires_own_record,
                    target: Some(proto_target.target.clone()),
                    constructor: proto_target.constructor.clone(),
                    component_id: proto_target.component_id,
                    method_name: Some(method_name.clone()),
                    method_parameters: Some(proto_method_parameters.clone()),
                    mode: proto_mode,
                    schedule_at: proto_schedule_at,
                    idempotency_key: idempotency_key.clone().map(|k| k.into()),
                    request_key: Some(request_key.clone().into()),
                    context: Some(golem_api_grpc::proto::golem::worker::InvocationContext {
                        parent: Some(caller_agent_id.into()),
                        env: caller_env.clone(),
                        tracing: Some(caller_stack.clone().into()),
                    }),
                    auth_ctx: Some(auth_ctx.clone().into()),
                    caller: Some(caller.clone().into()),
                    environment_id: Some(environment_id.into()),
                    freshness_disposition: proto_freshness_disposition,
                    config: config.clone().into_iter().map(Into::into).collect(),
                    scope_card: proto_scope_card.clone(),
                    expected_callee_fingerprint: expected_callee_fingerprint
                        .map(|fingerprint| fingerprint.0.into()),
                    ancestors: Some(ancestors.clone()),
                    parent_invocation: Some(parent_invocation.clone()),
                }))
            })
            .await?
            .into_inner();

        match response.result {
            Some(invoke_agent_response::Result::Success(success)) => {
                let result = success
                    .result
                    .map(|proto_val| {
                        SchemaValue::try_from(proto_val).map_err(|e| {
                            WorkerProxyError::InternalError(WorkerExecutorError::unknown(format!(
                                "Failed to parse agent invocation result: {e}"
                            )))
                        })
                    })
                    .transpose()?;
                let component_revision = success
                    .component_revision
                    .map(ComponentRevision::new)
                    .transpose()
                    .map_err(|e| {
                        WorkerProxyError::InternalError(WorkerExecutorError::unknown(format!(
                            "Failed to parse component revision: {e}"
                        )))
                    })?;
                let invocation_status = success.status.and_then(|s| {
                    golem_api_grpc::proto::golem::worker::InvocationStatus::try_from(s)
                        .ok()
                        .map(InvocationStatus::from)
                });
                let oplog_index = success.oplog_index.map(OplogIndex::from_u64);
                let agent_fingerprint = success
                    .agent_fingerprint
                    .map(|uuid| AgentFingerprint(uuid.into()));
                let agent_id = success
                    .agent_id
                    .map(TryInto::try_into)
                    .transpose()
                    .map_err(|err: String| {
                        WorkerProxyError::InternalError(WorkerExecutorError::unknown(err))
                    })?;
                let idempotency_key = success.idempotency_key.map(Into::into);
                let output = match result {
                    Some(output) => AgentInvocationOutput {
                        result: AgentInvocationResult::AgentMethod { output },
                        consumed_fuel: success.fuel_consumed,
                        invocation_status,
                        component_revision,
                        agent_id,
                        idempotency_key,
                        oplog_index,
                        agent_fingerprint,
                        background_failure: None,
                    },
                    None => AgentInvocationOutput {
                        result: AgentInvocationResult::AgentInitialization,
                        consumed_fuel: success.fuel_consumed,
                        invocation_status,
                        component_revision,
                        agent_id,
                        idempotency_key,
                        oplog_index,
                        agent_fingerprint,
                        background_failure: None,
                    },
                };
                Ok(output)
            }
            Some(invoke_agent_response::Result::Error(error)) => Err(error.into()),
            None => Err(WorkerProxyError::InternalError(
                WorkerExecutorError::unknown("Empty response through the worker API".to_string()),
            )),
        }
    }

    async fn invoke_agent_session(
        &self,
        request: InvocationRequestStream,
    ) -> Result<InvocationResponseStream, WorkerProxyError> {
        let request = Arc::new(std::sync::Mutex::new(Some(request)));
        let response = self
            .worker_service_client
            .call_without_retry("invoke_agent_session", move |client| {
                let request = request
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .take();
                invoke_agent_session_once(client, request)
            })
            .await?;
        Ok(Box::pin(response.into_inner()))
    }

    async fn control_durable_stream_attachment(
        &self,
        request: StreamAttachmentControlRequest,
        auth_ctx: &AuthCtx,
    ) -> Result<bool, DurableStreamRemoteError<WorkerProxyError>> {
        let key = request.operation.key();
        let (target_agent_id, target_environment_id) = if request.operation.targets_consumer() {
            (key.consumer, key.consumer_environment_id)
        } else {
            (key.producer, key.producer_environment_id)
        };
        let consumer_agent_id = key.consumer;
        let consumer_environment_id = key.consumer_environment_id;
        let expected_consumer_fingerprint = key.expected_consumer_fingerprint;
        let payload = golem_common::serialization::serialize(&request).map_err(|error| {
            WorkerProxyError::InternalError(WorkerExecutorError::runtime(error))
        })?;
        let response: DurableStreamAttachmentControlResponse = self
            .worker_service_client
            .call("control_durable_stream_attachment", move |client| {
                Box::pin(client.control_durable_stream_attachment(
                    DurableStreamAttachmentControlRequest {
                        producer_agent_id: Some(target_agent_id.into()),
                        producer_environment_id: Some(target_environment_id.into()),
                        payload: payload.clone(),
                        auth_ctx: Some(auth_ctx.clone().into()),
                        consumer_agent_id: Some(consumer_agent_id.into()),
                        consumer_environment_id: Some(consumer_environment_id.into()),
                        expected_consumer_fingerprint: Some(expected_consumer_fingerprint.0.into()),
                    },
                ))
            })
            .await
            .map_err(|status| {
                if status.code() == tonic::Code::Unavailable {
                    DurableStreamRemoteError::Unavailable
                } else {
                    DurableStreamRemoteError::Other(WorkerProxyError::from(status))
                }
            })?
            .into_inner();
        match response.result {
            Some(durable_stream_attachment_control_response::Result::Replayed(replayed)) => {
                Ok(replayed)
            }
            Some(durable_stream_attachment_control_response::Result::Error(error)) => {
                Err(WorkerProxyError::from(error).into())
            }
            None => Err(
                WorkerProxyError::InternalError(WorkerExecutorError::unknown(
                    "Empty durable stream attachment control response".to_string(),
                ))
                .into(),
            ),
        }
    }

    async fn read_durable_stream_segment(
        &self,
        request: DurableStreamReadRequest,
        auth_ctx: &AuthCtx,
    ) -> Result<Vec<u8>, DurableStreamRemoteError<WorkerProxyError>> {
        let (producer_agent_id, producer_environment_id, consumer) = match &request {
            DurableStreamReadRequest::AttachedConsumer(request) => {
                let key = &request.attachment;
                (
                    key.producer,
                    key.producer_environment_id,
                    Some((
                        key.consumer,
                        key.consumer_environment_id,
                        key.expected_consumer_fingerprint,
                    )),
                )
            }
            DurableStreamReadRequest::AuthorizedExport(request) => (
                request.handle.producer,
                request.handle.producer_environment_id,
                None,
            ),
        };
        let (consumer_agent_id, consumer_environment_id, expected_consumer_fingerprint) = consumer
            .map_or((None, None, None), |(agent, environment, fingerprint)| {
                (
                    Some(agent.into()),
                    Some(environment.into()),
                    Some(fingerprint.0.into()),
                )
            });
        let payload = golem_common::serialization::serialize(&request).map_err(|error| {
            WorkerProxyError::InternalError(WorkerExecutorError::runtime(error))
        })?;
        let response: DurableStreamSegmentReadResponse = self
            .worker_service_client
            .call("read_durable_stream_segment", move |client| {
                Box::pin(
                    client.read_durable_stream_segment(DurableStreamSegmentReadRequest {
                        producer_agent_id: Some(producer_agent_id.into()),
                        producer_environment_id: Some(producer_environment_id.into()),
                        payload: payload.clone(),
                        auth_ctx: Some(auth_ctx.clone().into()),
                        consumer_agent_id,
                        consumer_environment_id,
                        expected_consumer_fingerprint,
                    }),
                )
            })
            .await
            .map_err(|status| {
                if status.code() == tonic::Code::Unavailable {
                    DurableStreamRemoteError::Unavailable
                } else {
                    DurableStreamRemoteError::Other(WorkerProxyError::from(status))
                }
            })?
            .into_inner();
        match response.result {
            Some(durable_stream_segment_read_response::Result::Payload(payload)) => Ok(payload),
            Some(durable_stream_segment_read_response::Result::Error(error)) => {
                Err(WorkerProxyError::from(error).into())
            }
            None => Err(
                WorkerProxyError::InternalError(WorkerExecutorError::unknown(
                    "empty durable stream segment response".to_string(),
                ))
                .into(),
            ),
        }
    }

    async fn deliver_card_transfer(
        &self,
        target_agent_id: &AgentId,
        environment_id: EnvironmentId,
        transfer_id: uuid::Uuid,
        source_card_id: CardId,
        card: &StoredCard,
    ) -> Result<(), WorkerProxyError> {
        debug!(%target_agent_id, %transfer_id, "Delivering permission card to remote agent");

        let card = desert_rust::serialize_to_byte_vec(card).map_err(|error| {
            WorkerProxyError::InternalError(WorkerExecutorError::unknown(format!(
                "Failed to serialize permission card transfer: {error}"
            )))
        })?;

        let response: DeliverCardTransferResponse = self
            .worker_service_client
            .call("deliver_card_transfer", move |client| {
                Box::pin(client.deliver_card_transfer(DeliverCardTransferRequest {
                    target_agent_id: Some((*target_agent_id).into()),
                    environment_id: Some(environment_id.into()),
                    transfer_id: Some(transfer_id.into()),
                    card: card.clone(),
                    auth_ctx: Some(AuthCtx::System.into()),
                    source_card_id: Some(source_card_id.0.into()),
                }))
            })
            .await?
            .into_inner();

        match response.result {
            Some(deliver_card_transfer_response::Result::Success(_)) => Ok(()),
            Some(deliver_card_transfer_response::Result::Error(error)) => Err(error.into()),
            None => Err(WorkerProxyError::InternalError(
                WorkerExecutorError::unknown("Empty response through the worker API"),
            )),
        }
    }

    async fn update(
        &self,
        owned_agent_id: &OwnedAgentId,
        target_revision: ComponentRevision,
        mode: UpdateMode,
        disable_wakeup: bool,
        requester: Caller,
        auth_ctx: &AuthCtx,
    ) -> Result<(), WorkerProxyError> {
        debug!("Updating remote worker to revision {target_revision} in {mode:?} mode");

        let response: UpdateWorkerResponse = self
            .worker_service_client
            .call("update_worker", move |client| {
                Box::pin(client.update_worker(UpdateWorkerRequest {
                    agent_id: Some(owned_agent_id.agent_id().into()),
                    target_revision: target_revision.into(),
                    mode: mode as i32,
                    auth_ctx: Some(auth_ctx.clone().into()),
                    disable_wakeup,
                    environment_id: Some(owned_agent_id.environment_id.into()),
                    caller: Some(requester.clone().into()),
                }))
            })
            .await?
            .into_inner();

        match response.result {
            Some(update_worker_response::Result::Success(_)) => Ok(()),
            Some(update_worker_response::Result::Error(error)) => Err(error.into()),
            None => Err(WorkerProxyError::InternalError(
                WorkerExecutorError::unknown("Empty response through the worker API".to_string()),
            )),
        }
    }

    async fn resume(
        &self,
        owned_agent_id: &OwnedAgentId,
        force: bool,
        caller: Caller,
        auth_ctx: &AuthCtx,
    ) -> Result<(), WorkerProxyError> {
        debug!("Resuming remote worker");

        let response: ResumeWorkerResponse = self
            .worker_service_client
            .call("resume_worker", move |client| {
                Box::pin(client.resume_worker(ResumeWorkerRequest {
                    agent_id: Some(owned_agent_id.agent_id().into()),
                    force: Some(force),
                    auth_ctx: Some(auth_ctx.clone().into()),
                    environment_id: Some(owned_agent_id.environment_id.into()),
                    caller: Some(caller.clone().into()),
                    expected_fingerprint: None,
                    wake: false,
                }))
            })
            .await?
            .into_inner();

        match response.result {
            Some(resume_worker_response::Result::Success(_)) => Ok(()),
            Some(resume_worker_response::Result::Error(error)) => Err(error.into()),
            None => Err(WorkerProxyError::InternalError(
                WorkerExecutorError::unknown("Empty response through the worker API".to_string()),
            )),
        }
    }

    async fn wake_rpc_waiter(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> Result<(), WorkerProxyError> {
        let response: ResumeWorkerResponse = self
            .worker_service_client
            .call("wake_rpc_waiter", move |client| {
                Box::pin(client.resume_worker(ResumeWorkerRequest {
                    agent_id: Some(owned_agent_id.agent_id().into()),
                    force: Some(false),
                    auth_ctx: Some(AuthCtx::System.into()),
                    environment_id: Some(owned_agent_id.environment_id.into()),
                    expected_fingerprint: Some(fingerprint.0.into()),
                    wake: true,
                    caller: None,
                }))
            })
            .await?
            .into_inner();

        match response.result {
            Some(resume_worker_response::Result::Success(_)) => Ok(()),
            Some(resume_worker_response::Result::Error(error)) => Err(error.into()),
            None => Err(WorkerProxyError::InternalError(
                WorkerExecutorError::unknown("Empty response through the worker API".to_string()),
            )),
        }
    }

    async fn fork_worker(
        &self,
        source_agent_id: &OwnedAgentId,
        target_agent_id: &AgentId,
        oplog_index_cutoff: &OplogIndex,
        caller: Caller,
        auth_ctx: &AuthCtx,
    ) -> Result<(), WorkerProxyError> {
        debug!("Forking remote worker");

        let response = self
            .worker_service_client
            .call("fork_worker", move |client| {
                Box::pin(client.fork_worker(ForkWorkerRequest {
                    source_agent_id: Some(source_agent_id.agent_id().into()),
                    target_agent_id: Some((*target_agent_id).into()),
                    oplog_index_cutoff: u64::from(*oplog_index_cutoff),
                    auth_ctx: Some(auth_ctx.clone().into()),
                    caller: Some(caller.clone().into()),
                    environment_id: Some(source_agent_id.environment_id.into()),
                }))
            })
            .await?
            .into_inner();

        match response.result {
            Some(fork_worker_response::Result::Success(_)) => Ok(()),
            Some(fork_worker_response::Result::Error(error)) => Err(error.into()),
            None => Err(WorkerProxyError::InternalError(
                WorkerExecutorError::unknown(
                    "Empty response through the worker API during fork".to_string(),
                ),
            )),
        }
    }

    async fn revert(
        &self,
        owned_agent_id: &OwnedAgentId,
        target: RevertWorkerTarget,
        resolved_revert: Option<ResolvedRevert>,
        caller: Caller,
        auth_ctx: &AuthCtx,
    ) -> Result<(), WorkerProxyError> {
        let response: RevertWorkerResponse = self
            .worker_service_client
            .call("revert_worker", move |client| {
                Box::pin(client.revert_worker(RevertWorkerRequest {
                    agent_id: Some(owned_agent_id.agent_id().into()),
                    environment_id: Some(owned_agent_id.environment_id.into()),
                    target: Some(target.clone().into()),
                    auth_ctx: Some(auth_ctx.clone().into()),
                    resolved_revert: resolved_revert.clone().map(|resolved| {
                        golem_api_grpc::proto::golem::common::ResolvedRevert {
                            last_oplog_index: resolved.last_oplog_index.as_u64(),
                        }
                    }),
                    caller: Some(caller.clone().into()),
                }))
            })
            .await?
            .into_inner();

        match response.result {
            Some(revert_worker_response::Result::Success(_)) => Ok(()),
            Some(revert_worker_response::Result::Error(error)) => Err(error.into()),
            None => Err(WorkerProxyError::InternalError(
                WorkerExecutorError::unknown("Empty response through the worker API".to_string()),
            )),
        }
    }

    async fn complete_promise(
        &self,
        environment_id: EnvironmentId,
        promise_id: PromiseId,
        data: Vec<u8>,
        auth_ctx: &AuthCtx,
    ) -> Result<bool, WorkerProxyError> {
        let response: CompletePromiseResponse = self
            .worker_service_client
            .call("complete_promise", move |client| {
                Box::pin(client.complete_promise(CompletePromiseRequest {
                    agent_id: Some(promise_id.agent_id.into()),
                    complete_parameters: Some(CompleteParameters {
                        oplog_idx: promise_id.oplog_idx.into(),
                        fingerprint: Some(promise_id.fingerprint.0.into()),
                        data: data.clone(),
                    }),
                    auth_ctx: Some(auth_ctx.clone().into()),
                    environment_id: Some(environment_id.into()),
                }))
            })
            .await?
            .into_inner();

        match response.result {
            Some(complete_promise_response::Result::Success(success)) => Ok(success),
            Some(complete_promise_response::Result::Error(error)) => Err(error.into()),
            None => Err(WorkerProxyError::InternalError(
                WorkerExecutorError::unknown("Empty response through the worker API".to_string()),
            )),
        }
    }

    async fn cancel_invocation(
        &self,
        owned_agent_id: &OwnedAgentId,
        idempotency_key: InvocationId,
        caller: Caller,
        auth_ctx: &AuthCtx,
    ) -> Result<bool, WorkerProxyError> {
        debug!(agent_id=%owned_agent_id, idempotency_key=%idempotency_key, "Cancelling invocation on remote agent");

        let response: CancelInvocationResponse = self
            .worker_service_client
            .call("cancel_invocation", move |client| {
                Box::pin(client.cancel_invocation(CancelInvocationRequest {
                    agent_id: Some(owned_agent_id.agent_id().into()),
                    idempotency_key: Some(idempotency_key.into()),
                    auth_ctx: Some(auth_ctx.clone().into()),
                    environment_id: Some(owned_agent_id.environment_id.into()),
                    caller: Some(caller.clone().into()),
                }))
            })
            .await?
            .into_inner();

        match response.result {
            Some(cancel_invocation_response::Result::Success(canceled)) => Ok(canceled),
            Some(cancel_invocation_response::Result::Error(error)) => Err(error.into()),
            None => Err(WorkerProxyError::InternalError(
                WorkerExecutorError::unknown("Empty response through the worker API".to_string()),
            )),
        }
    }

    async fn lookup_invocation_status(
        &self,
        agent_id: &AgentId,
        idempotency_key: InvocationId,
        environment_id: Option<EnvironmentId>,
        auth_ctx: &AuthCtx,
    ) -> Result<InvocationStatus, WorkerProxyError> {
        let proto_mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode =
            AgentInvocationMode::Lookup.into();
        let proto_mode = proto_mode as i32;

        let response: InvokeAgentResponse = self
            .worker_service_client
            .call("lookup_invocation_status", move |client| {
                Box::pin(client.invoke_agent(InvokeAgentRequest {
                    requires_own_record: false,
                    target: Some(golem_api_grpc::proto::golem::worker::AgentTarget {
                        target: Some(
                            golem_api_grpc::proto::golem::worker::agent_target::Target::Id(
                                (*agent_id).into(),
                            ),
                        ),
                    }),
                    constructor: None,
                    component_id: None,
                    method_name: None,
                    method_parameters: None,
                    mode: proto_mode,
                    schedule_at: None,
                    idempotency_key: Some(IdempotencyKey::from_uuid(idempotency_key.0).into()),
                    request_key: None,
                    context: None,
                    auth_ctx: Some(auth_ctx.clone().into()),
                    caller: Some(Caller::anonymous().into()),
                    environment_id: environment_id.map(|id| id.into()),
                    freshness_disposition: golem_api_grpc::proto::golem::worker::v1::InvocationFreshnessDisposition::MayExist
                        as i32,
                    config: Vec::new(),
                    scope_card: None,
                    expected_callee_fingerprint: None,
                    ancestors: None,
                    parent_invocation: None,
                }))
            })
            .await?
            .into_inner();

        match response.result {
            Some(invoke_agent_response::Result::Success(success)) => match success.status {
                Some(status) => Ok(
                    golem_api_grpc::proto::golem::worker::InvocationStatus::try_from(status)
                        .map(InvocationStatus::from)
                        .unwrap_or(InvocationStatus::Unknown),
                ),
                None => Ok(InvocationStatus::Unknown),
            },
            Some(invoke_agent_response::Result::Error(error)) => Err(error.into()),
            None => Err(WorkerProxyError::InternalError(
                WorkerExecutorError::unknown("Empty response through the worker API".to_string()),
            )),
        }
    }

    async fn process_oplog_entries(
        &self,
        target_agent_id: &AgentId,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        idempotency_key: InvocationId,
        account_id: AccountId,
        config: Vec<golem_api_grpc::proto::golem::worker::TypedAgentConfigEntry>,
        metadata: golem_api_grpc::proto::golem::worker::AgentMetadata,
        first_entry_index: OplogIndex,
        entries: Vec<golem_api_grpc::proto::golem::worker::RawOplogEntry>,
        auth_ctx: &AuthCtx,
        caller: &Caller,
    ) -> Result<(), WorkerProxyError> {
        debug!(target_agent_id=%target_agent_id, "Processing oplog entries on remote agent");

        let response: ProcessOplogEntriesResponse = self
            .worker_service_client
            .call("process_oplog_entries", move |client| {
                Box::pin(client.process_oplog_entries(ProcessOplogEntriesRequest {
                    agent_id: Some((*target_agent_id).into()),
                    environment_id: Some(environment_id.into()),
                    component_revision: component_revision.into(),
                    idempotency_key: Some(idempotency_key.into()),
                    account_id: Some(account_id.into()),
                    config: config.clone(),
                    metadata: Some(metadata.clone()),
                    first_entry_index: first_entry_index.into(),
                    entries: entries.clone(),
                    auth_ctx: Some(auth_ctx.clone().into()),
                    component_id: Some(component_id.into()),
                    caller: Some(caller.clone().into()),
                }))
            })
            .await?
            .into_inner();

        match response.result {
            Some(process_oplog_entries_response::Result::Success(_)) => Ok(()),
            Some(process_oplog_entries_response::Result::Error(error)) => Err(error.into()),
            None => Err(WorkerProxyError::InternalError(
                WorkerExecutorError::unknown("Empty response through the worker API".to_string()),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::rpc::{RemoteInvocationRpc, Rpc};
    use crate::services::shard::ShardServiceDefault;
    use futures::StreamExt;
    use golem_api_grpc::proto::golem::worker::v1::worker_service_server::{
        WorkerService, WorkerServiceServer,
    };
    use golem_api_grpc::proto::golem::worker::v1::{ForkWorkerResponse, InvokeAgentSuccess};
    use golem_api_grpc::proto::golem::worker::{
        AttachmentRevoked, DurableStreamHandle, DurableStreamMapping, InvocationAccepted,
        InvocationRejected, InvocationRejectionReason, InvocationSessionResult, ResumeOperation,
        StreamInvocationIdentity, StreamMappingRole, invocation_request, invocation_response,
        invocation_session_result,
    };
    use golem_api_grpc::proto::golem::workerexecutor::v1 as handle_proto;
    use golem_common::model::InvocationId;
    use golem_common::model::component::ComponentId;
    use golem_schema::proto::golem::schema::{
        SchemaValue as ProtoSchemaValue, SchemaValueStreamReference, schema_value,
    };
    use prost::Message;
    use std::sync::{Arc, Mutex};
    use test_r::test;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::{Request, Response, Status};
    use uuid::Uuid;

    /// A keyed target reaches another executor as its key, which derives the same ID there; an
    /// unkeyed target as its pre-allocated ID with the constructor; an existing-only target is
    /// never created.
    #[test]
    fn launch_target_carries_the_identity_the_receiver_derives() {
        let environment_id = golem_common::model::environment::EnvironmentId::new();
        let component_id = ComponentId(Uuid::from_u128(3));
        let type_id = golem_common::model::type_id::TypeId::try_from(7u32).unwrap();
        let constructor = golem_common::model::agent::ParsedAgentKey::try_new(
            golem_common::model::agent::AgentTypeName("counter".to_string()),
            golem_common::data_value!("first"),
        )
        .unwrap();

        let keyed = crate::worker::target::keyed_target(
            environment_id,
            type_id,
            component_id,
            constructor.clone(),
        )
        .unwrap();
        let (launched_component, key, unkeyed_id) = launch_target(&keyed).unwrap();
        assert_eq!(launched_component, component_id);
        assert_eq!(unkeyed_id, None);
        let key = golem_common::model::agent::AgentKey::try_from(key).unwrap();
        assert_eq!(
            AgentId::keyed(environment_id, type_id, &key),
            keyed.owned_agent_id.agent_id
        );

        let allocated = AgentId::from_parts(7, 42);
        let unkeyed = crate::worker::target::unkeyed_target(
            environment_id,
            allocated,
            component_id,
            constructor.clone(),
            golem_common::model::agent::AgentMode::Durable,
        );
        let (launched_component, key, unkeyed_id) = launch_target(&unkeyed).unwrap();
        assert_eq!(launched_component, component_id);
        assert_eq!(
            unkeyed_id.map(AgentId::try_from).transpose().unwrap(),
            Some(allocated)
        );
        let key = golem_common::model::agent::AgentKey::try_from(key).unwrap();
        assert_eq!(
            golem_common::model::agent::ParsedAgentKey::from(key),
            constructor
        );

        let existing = ResolvedTarget::existing(OwnedAgentId::new(environment_id, &allocated));
        assert!(launch_target(&existing).is_err());

        for mode in [
            golem_common::model::agent::AgentMode::Durable,
            golem_common::model::agent::AgentMode::Ephemeral,
        ] {
            let constructor = golem_common::model::agent::ParsedAgentKey::try_new(
                golem_common::model::agent::AgentTypeName("counter".into()),
                golem_common::data_value!("é".repeat(520)),
            )
            .unwrap();
            let target = crate::worker::target::unkeyed_target(
                environment_id,
                allocated,
                component_id,
                constructor.clone(),
                mode,
            );
            let (_, encoded, unkeyed_id) = launch_target(&target).unwrap();
            assert_eq!(
                unkeyed_id.map(AgentId::try_from).transpose().unwrap(),
                Some(allocated)
            );
            assert_eq!(
                golem_common::model::agent::ParsedAgentKey::try_from(encoded).unwrap(),
                constructor
            );
        }
    }

    fn accepted_invocation_id() -> InvocationId {
        InvocationId(Uuid::from_u128(18))
    }

    /// A target that creates the keyed agent `owned_agent_id` when it is missing.
    fn creating_target(owned_agent_id: OwnedAgentId) -> ResolvedTarget {
        let constructor = golem_common::model::agent::ParsedAgentKey::try_new(
            golem_common::model::agent::AgentTypeName("counter".to_string()),
            golem_common::data_value!("constructor"),
        )
        .unwrap();
        ResolvedTarget {
            owned_agent_id,
            new_owner: Some(crate::worker::NewOwner::keyed(
                ComponentId(Uuid::from_u128(5)),
                constructor,
            )),
            agent_mode: Some(golem_common::model::agent::AgentMode::Durable),
        }
    }

    /// The agent ID of the ID target of an invocation `Start`.
    fn start_agent_id(
        start: &golem_api_grpc::proto::golem::worker::InvocationStart,
    ) -> Option<golem_api_grpc::proto::golem::worker::AgentId> {
        match start.target.as_ref()?.target.as_ref()? {
            golem_api_grpc::proto::golem::worker::agent_target::Target::Id(id) => Some(*id),
            golem_api_grpc::proto::golem::worker::agent_target::Target::Key(_) => None,
        }
    }

    #[derive(Clone, Default)]
    struct FlakyWorkerService {
        dispositions: Arc<Mutex<Vec<i32>>>,
        expected_callee_fingerprints:
            Arc<Mutex<Vec<Option<golem_schema::proto::golem::common::Uuid>>>>,
        parent_invocations:
            Arc<Mutex<Vec<Option<golem_api_grpc::proto::golem::worker::ParentInvocation>>>>,
        streaming_requests: Arc<Mutex<Vec<InvocationRequest>>>,
        require_takeover: bool,
        reject_takeover: bool,
        detach_before_takeover: bool,
        joined_origin_observer: bool,
        scope_card_payloads: Arc<Mutex<Vec<Vec<u8>>>>,
        segment_requests: Arc<Mutex<Vec<DurableStreamSegmentReadRequest>>>,
        segment_responses: Arc<
            Mutex<std::collections::VecDeque<Result<DurableStreamSegmentReadResponse, Status>>>,
        >,
        control_requests: Arc<Mutex<Vec<DurableStreamAttachmentControlRequest>>>,
        control_responses: Arc<
            Mutex<
                std::collections::VecDeque<Result<DurableStreamAttachmentControlResponse, Status>>,
            >,
        >,
        prepared_workers: Arc<Mutex<Vec<LaunchNewWorkerRequest>>>,
        prepared_fingerprint: AgentFingerprint,
        lose_first_prepare_response: bool,
        created_workers: Arc<Mutex<Vec<LaunchNewWorkerRequest>>>,
        create_responses:
            Arc<Mutex<std::collections::VecDeque<Result<LaunchNewWorkerResponse, Status>>>>,
        handle_requests: Arc<Mutex<Vec<handle_proto::InvocationHandleRequest>>>,
        handle_responses: Arc<
            Mutex<
                std::collections::VecDeque<Result<handle_proto::InvocationHandleResponse, Status>>,
            >,
        >,
    }

    macro_rules! unimplemented_rpc {
        ($name:ident, $request:ty, $response:ty) => {
            fn $name<'life0, 'async_trait>(
                &'life0 self,
                _request: Request<$request>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<Response<$response>, Status>>
                        + Send
                        + 'async_trait,
                >,
            >
            where
                'life0: 'async_trait,
                Self: 'async_trait,
            {
                Box::pin(async { Err(Status::unimplemented(stringify!($name))) })
            }
        };
    }

    #[tonic::async_trait]
    #[golem_async_trait::region_simple]
    impl WorkerService for FlakyWorkerService {
        type InvokeAgentSessionStream =
            Pin<Box<dyn Stream<Item = Result<InvocationResponse, Status>> + Send + 'static>>;

        unimplemented_rpc!(
            relay_awaited_rpc,
            golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
            golem_api_grpc::proto::golem::worker::AwaitedRpcRelayResponse
        );

        async fn launch_new_worker(
            &self,
            request: Request<LaunchNewWorkerRequest>,
        ) -> Result<Response<LaunchNewWorkerResponse>, Status> {
            self.created_workers
                .lock()
                .unwrap()
                .push(request.into_inner());
            self.create_responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(Status::unimplemented("no scripted create response")))
                .map(Response::new)
        }
        async fn prepare_worker(
            &self,
            request: Request<LaunchNewWorkerRequest>,
        ) -> Result<Response<LaunchNewWorkerResponse>, Status> {
            {
                let mut requests = self.prepared_workers.lock().unwrap();
                requests.push(request.into_inner());
                if self.lose_first_prepare_response && requests.len() == 1 {
                    return Err(Status::unavailable("preparation response lost"));
                }
            }
            Ok(Response::new(LaunchNewWorkerResponse {
                result: Some(launch_new_worker_response::Result::Success(
                    golem_api_grpc::proto::golem::worker::v1::LaunchNewWorkerSuccessResponse {
                        agent_id: None,
                        component_version: 0,
                        instance_id: Some(self.prepared_fingerprint.0.into()),
                    },
                )),
            }))
        }
        unimplemented_rpc!(update_worker, UpdateWorkerRequest, UpdateWorkerResponse);
        unimplemented_rpc!(resume_worker, ResumeWorkerRequest, ResumeWorkerResponse);
        async fn invocation_handle(
            &self,
            request: Request<handle_proto::InvocationHandleRequest>,
        ) -> Result<Response<handle_proto::InvocationHandleResponse>, Status> {
            self.handle_requests
                .lock()
                .unwrap()
                .push(request.into_inner());
            self.handle_responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(Status::unimplemented("no scripted handle response")))
                .map(Response::new)
        }
        unimplemented_rpc!(fork_worker, ForkWorkerRequest, ForkWorkerResponse);
        unimplemented_rpc!(revert_worker, RevertWorkerRequest, RevertWorkerResponse);
        unimplemented_rpc!(
            complete_promise,
            CompletePromiseRequest,
            CompletePromiseResponse
        );
        unimplemented_rpc!(
            cancel_invocation,
            CancelInvocationRequest,
            CancelInvocationResponse
        );
        async fn control_durable_stream_attachment(
            &self,
            request: Request<DurableStreamAttachmentControlRequest>,
        ) -> Result<Response<DurableStreamAttachmentControlResponse>, Status> {
            self.control_requests
                .lock()
                .unwrap()
                .push(request.into_inner());
            self.control_responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(Status::unimplemented("no scripted control response")))
                .map(Response::new)
        }
        async fn read_durable_stream_segment(
            &self,
            request: Request<DurableStreamSegmentReadRequest>,
        ) -> Result<Response<DurableStreamSegmentReadResponse>, Status> {
            self.segment_requests
                .lock()
                .unwrap()
                .push(request.into_inner());
            self.segment_responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(Status::unimplemented("no scripted segment response")))
                .map(Response::new)
        }
        unimplemented_rpc!(
            process_oplog_entries,
            ProcessOplogEntriesRequest,
            ProcessOplogEntriesResponse
        );
        unimplemented_rpc!(
            deliver_card_transfer,
            DeliverCardTransferRequest,
            DeliverCardTransferResponse
        );

        async fn invoke_agent_session(
            &self,
            request: Request<tonic::Streaming<InvocationRequest>>,
        ) -> Result<Response<Self::InvokeAgentSessionStream>, Status> {
            let request = request
                .into_inner()
                .next()
                .await
                .transpose()?
                .ok_or_else(|| Status::invalid_argument("missing invocation Start"))?;
            let request_number = {
                let mut requests = self.streaming_requests.lock().unwrap();
                requests.push(request.clone());
                requests.len()
            };
            let responses = match request.request {
                Some(invocation_request::Request::Start(_)) if request_number == 1 => Vec::new(),
                Some(invocation_request::Request::Start(start)) => {
                    let accepted = InvocationResponse {
                        response: Some(invocation_response::Response::Accepted(
                            InvocationAccepted {
                                agent_id: start_agent_id(&start),
                                idempotency_key: Some(accepted_invocation_id().into()),
                                component_revision: Some(0),
                                attachment_id: (start.allow_streams
                                    && !self.joined_origin_observer)
                                    .then(|| uuid::Uuid::from_u128(17).into()),
                                attempt_id: (start.allow_streams && !self.joined_origin_observer)
                                    .then_some(start.attempt_id)
                                    .flatten(),
                                epoch: if !start.allow_streams || self.joined_origin_observer {
                                    0
                                } else {
                                    7
                                },
                                stream_mappings: start.durable_input_mappings.clone(),
                                environment_id: start
                                    .allow_streams
                                    .then_some(start.environment_id)
                                    .flatten(),
                                callee_fingerprint: start
                                    .allow_streams
                                    .then_some(start.expected_callee_fingerprint)
                                    .flatten(),
                                method_name: start.method_name.clone(),
                                joined_origin_observer: self.joined_origin_observer,
                                ..Default::default()
                            },
                        )),
                    };
                    if !start.allow_streams || self.joined_origin_observer {
                        let result = InvocationResponse {
                            response: Some(invocation_response::Response::Result(
                                InvocationSessionResult {
                                    result: Some(invocation_session_result::Result::MethodResult(
                                        ProtoSchemaValue::try_from(SchemaValue::U64(42)).unwrap(),
                                    )),
                                    component_revision: Some(0),
                                    agent_id: start_agent_id(&start),
                                    idempotency_key: Some(accepted_invocation_id().into()),
                                    agent_fingerprint: start.expected_callee_fingerprint,
                                    ..Default::default()
                                },
                            )),
                        };
                        return Ok(Response::new(Box::pin(tokio_stream::iter(vec![
                            Ok(accepted),
                            Ok(result),
                        ]))));
                    }
                    let revoked = InvocationResponse {
                        response: Some(invocation_response::Response::AttachmentRevoked(
                            AttachmentRevoked {
                                details: "replayed Start was fenced".to_string(),
                            },
                        )),
                    };
                    vec![Ok(accepted), Ok(revoked)]
                }
                Some(invocation_request::Request::ResumeAttach(_)) if request_number == 3 => {
                    Vec::new()
                }
                Some(invocation_request::Request::ResumeAttach(resume)) => {
                    let rejection = if (self.require_takeover && request_number == 4)
                        || (self.detach_before_takeover && request_number == 5)
                    {
                        Some(InvocationRejectionReason::InvalidAttachmentState)
                    } else if self.reject_takeover {
                        Some(InvocationRejectionReason::Unauthorized)
                    } else {
                        None
                    };
                    if let Some(reason) = rejection {
                        let response = InvocationResponse {
                            response: Some(invocation_response::Response::Rejected(
                                InvocationRejected {
                                    reason: reason as i32,
                                    error: "scripted attachment rejection".into(),
                                    idempotency_key: resume.idempotency_key,
                                    agent_id: resume.agent_id,
                                    ..Default::default()
                                },
                            )),
                        };
                        return Ok(Response::new(Box::pin(tokio_stream::iter(vec![Ok(
                            response,
                        )]))));
                    }
                    let accepted = InvocationResponse {
                        response: Some(invocation_response::Response::Accepted(
                            InvocationAccepted {
                                agent_id: resume.agent_id,
                                idempotency_key: resume.idempotency_key,
                                component_revision: Some(0),
                                attachment_id: resume.attachment_id,
                                attempt_id: resume.attempt_id,
                                epoch: resume.expected_epoch + 1,
                                stream_mappings: Vec::new(),
                                environment_id: resume.environment_id,
                                callee_fingerprint: resume.expected_callee_fingerprint,
                                method_name: Some("streaming-method".to_string()),
                                joined_origin_observer: false,
                                ..Default::default()
                            },
                        )),
                    };
                    let result = InvocationResponse {
                        response: Some(invocation_response::Response::Result(
                            InvocationSessionResult {
                                result: Some(invocation_session_result::Result::MethodResult(
                                    ProtoSchemaValue::try_from(SchemaValue::U64(42)).unwrap(),
                                )),
                                component_revision: Some(0),
                                agent_id: resume.agent_id,
                                idempotency_key: resume.idempotency_key,
                                agent_fingerprint: resume.expected_callee_fingerprint,
                                ..Default::default()
                            },
                        )),
                    };
                    vec![Ok(accepted), Ok(result)]
                }
                _ => return Err(Status::invalid_argument("expected Start or ResumeAttach")),
            };
            Ok(Response::new(Box::pin(tokio_stream::iter(responses))))
        }

        async fn invoke_agent(
            &self,
            request: Request<InvokeAgentRequest>,
        ) -> Result<Response<InvokeAgentResponse>, Status> {
            let mut dispositions = self.dispositions.lock().unwrap();
            let request = request.into_inner();
            dispositions.push(request.freshness_disposition);
            self.expected_callee_fingerprints
                .lock()
                .unwrap()
                .push(request.expected_callee_fingerprint);
            self.parent_invocations
                .lock()
                .unwrap()
                .push(request.parent_invocation.clone());
            if let Some(scope_card) = request.scope_card {
                self.scope_card_payloads
                    .lock()
                    .unwrap()
                    .push(scope_card.encode_to_vec());
            }
            if dispositions.len() == 1 {
                Err(Status::unavailable("ambiguous transport failure"))
            } else {
                Ok(Response::new(InvokeAgentResponse {
                    result: Some(invoke_agent_response::Result::Success(InvokeAgentSuccess {
                        result: Some(SchemaValue::Tuple { elements: vec![] }.try_into().unwrap()),
                        ..Default::default()
                    })),
                }))
            }
        }
    }

    async fn assert_handle_failure_is_not_replayed(routing_error: bool) {
        use handle_proto::invocation_handle_response::Result as Reply;

        let service = FlakyWorkerService::default();
        let requests = service.handle_requests.clone();
        let responses = service.handle_responses.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(
                    WorkerServiceServer::new(service)
                        .accept_compressed(CompressionEncoding::Gzip)
                        .send_compressed(CompressionEncoding::Gzip),
                )
                .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        let mut config = WorkerServiceGrpcConfig {
            host: "127.0.0.1".to_string(),
            port,
            ..Default::default()
        };
        config.client_config.retries_on_unavailable.max_attempts = 2;
        config.client_config.retries_on_unavailable.min_delay = std::time::Duration::from_millis(1);
        config.client_config.retries_on_unavailable.max_delay = std::time::Duration::from_millis(1);
        let proxy = RemoteWorkerProxy::new(&config);
        for operation in [
            handle_proto::InvocationHandleOperation::Status,
            handle_proto::InvocationHandleOperation::Await,
            handle_proto::InvocationHandleOperation::Cancel,
        ] {
            requests.lock().unwrap().clear();
            let failure = if routing_error {
                Ok(handle_proto::InvocationHandleResponse {
                    result: Some(Reply::Failure(WorkerExecutorError::ShardingNotReady.into())),
                })
            } else {
                Err(Status::unavailable("handle response lost after dispatch"))
            };
            *responses.lock().unwrap() = [
                failure,
                Ok(handle_proto::InvocationHandleResponse {
                    result: Some(Reply::Success(Default::default())),
                }),
            ]
            .into();
            let request = handle_proto::InvocationHandleRequest {
                agent_id: Some(AgentId::from_parts(7, 1).into()),
                environment_id: Some(EnvironmentId::new().into()),
                invocation_id: Some(Uuid::new_v4().into()),
                caller: None,
                auth_ctx: Some(AuthCtx::System.into()),
                operation: operation as i32,
                ancestors: None,
                known_contract_digests: Vec::new(),
            };
            let error = proxy.invocation_handle(request.clone()).await.unwrap_err();
            if routing_error {
                assert_eq!(
                    error,
                    WorkerProxyError::InternalError(WorkerExecutorError::ShardingNotReady)
                );
            } else {
                assert_eq!(
                    error,
                    WorkerProxyError::from(Status::unavailable(
                        "handle response lost after dispatch"
                    ))
                );
            }
            assert_eq!(*requests.lock().unwrap(), vec![request]);
        }
        let _ = shutdown.send(());
        server.await.unwrap();
    }

    #[test]
    #[test_r::timeout("20s")]
    async fn invocation_handle_does_not_replay_target_routing_failure() {
        assert_handle_failure_is_not_replayed(true).await;
    }

    #[test]
    #[test_r::timeout("20s")]
    async fn invocation_handle_does_not_replay_ambiguous_transport_failure() {
        assert_handle_failure_is_not_replayed(false).await;
    }

    #[test]
    #[test_r::timeout("20s")]
    async fn remote_create_preserves_the_key_fingerprint_and_typed_errors() {
        use golem_api_grpc::proto::golem::common::ErrorBody;
        use golem_api_grpc::proto::golem::worker::v1::LaunchNewWorkerSuccessResponse;

        let service = FlakyWorkerService::default();
        let requests = service.created_workers.clone();
        let caller = AgentId::from_parts(7, 1);
        let target = creating_target(OwnedAgentId::new(EnvironmentId::new(), &caller));
        let fingerprint = AgentFingerprint::new();
        let creation_error =
            WorkerExecutorError::worker_creation_failed(caller, "constructor failed");
        service.create_responses.lock().unwrap().extend([
            Err(Status::unavailable("creation response lost")),
            Ok(LaunchNewWorkerResponse {
                result: Some(launch_new_worker_response::Result::Success(
                    LaunchNewWorkerSuccessResponse {
                        instance_id: Some(fingerprint.0.into()),
                        ..Default::default()
                    },
                )),
            }),
            Ok(LaunchNewWorkerResponse {
                result: Some(launch_new_worker_response::Result::Error(AgentError {
                    error: Some(agent_error::Error::AlreadyExists(ErrorBody {
                        error: "creation conflict".to_string(),
                        code: String::new(),
                    })),
                })),
            }),
            Ok(LaunchNewWorkerResponse {
                result: Some(launch_new_worker_response::Result::Error(AgentError {
                    error: Some(agent_error::Error::InternalError(creation_error.into())),
                })),
            }),
            Ok(LaunchNewWorkerResponse {
                result: Some(launch_new_worker_response::Result::Success(
                    LaunchNewWorkerSuccessResponse::default(),
                )),
            }),
            Ok(LaunchNewWorkerResponse { result: None }),
        ]);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(
                    WorkerServiceServer::new(service)
                        .accept_compressed(CompressionEncoding::Gzip)
                        .send_compressed(CompressionEncoding::Gzip),
                )
                .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        let mut config = WorkerServiceGrpcConfig {
            host: "127.0.0.1".to_string(),
            port,
            ..Default::default()
        };
        config.client_config.retries_on_unavailable.max_attempts = 2;
        config.client_config.retries_on_unavailable.min_delay = std::time::Duration::from_millis(1);
        config.client_config.retries_on_unavailable.max_delay = std::time::Duration::from_millis(1);
        let proxy = RemoteWorkerProxy::new(&config);
        let key = IdempotencyKey::fresh();
        for case in 0..5 {
            let result = proxy
                .create(
                    &target,
                    false,
                    &caller,
                    HashMap::new(),
                    InvocationContextStack::fresh(),
                    vec![],
                    Caller::anonymous(),
                    &Default::default(),
                    &golem_common::base_model::ParentInvocation::AgentWork(
                        golem_common::model::AgentId::from_parts(1, 1),
                    ),
                    &AuthCtx::System,
                    Some(key.clone()),
                )
                .await;
            match case {
                0 => assert_eq!(result.unwrap(), fingerprint),
                1 => assert!(
                    matches!(result, Err(WorkerProxyError::AlreadyExists(details))
                    if details == "creation conflict")
                ),
                2 => assert!(matches!(result, Err(WorkerProxyError::InternalError(
                    WorkerExecutorError::AgentCreationFailed { agent_id, details }
                )) if agent_id == caller && details == "constructor failed")),
                _ => assert!(matches!(result, Err(WorkerProxyError::InternalError(_)))),
            }
        }
        let requests = requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 6);
        for request in &requests {
            assert_eq!(request.method_name, None);
            assert_eq!(request.idempotency_key, Some(key.clone().into()));
            assert!(request.ignore_already_existing);
        }
        assert_eq!(requests[0], requests[1]);
        let _ = shutdown.send(());
        server.await.unwrap();
    }

    #[test]
    #[test_r::timeout("20s")]
    async fn remote_preparation_retries_with_may_exist_and_the_same_key() {
        let service = FlakyWorkerService {
            lose_first_prepare_response: true,
            prepared_fingerprint: AgentFingerprint::new(),
            ..Default::default()
        };
        let requests = service.prepared_workers.clone();
        let fingerprint = service.prepared_fingerprint;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(
                    WorkerServiceServer::new(service)
                        .accept_compressed(CompressionEncoding::Gzip)
                        .send_compressed(CompressionEncoding::Gzip),
                )
                .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        let mut config = WorkerServiceGrpcConfig {
            host: "127.0.0.1".to_string(),
            port,
            ..Default::default()
        };
        config.client_config.retries_on_unavailable.max_attempts = 2;
        config.client_config.retries_on_unavailable.min_delay = std::time::Duration::from_millis(1);
        config.client_config.retries_on_unavailable.max_delay = std::time::Duration::from_millis(1);
        let proxy = RemoteWorkerProxy::new(&config);
        let caller = AgentId::from_parts(7, 2);
        let target = creating_target(OwnedAgentId::new(EnvironmentId::new(), &caller));
        let key = IdempotencyKey::fresh();
        assert_eq!(
            proxy
                .prepare(
                    &target,
                    "transform",
                    None,
                    &caller,
                    HashMap::new(),
                    InvocationContextStack::fresh(),
                    vec![],
                    Caller::anonymous(),
                    &Default::default(),
                    &golem_common::base_model::ParentInvocation::AgentWork(
                        golem_common::model::AgentId::from_parts(1, 1)
                    ),
                    &AuthCtx::System,
                    Some(key.clone()),
                    InvocationFreshnessDisposition::KnownFresh,
                )
                .await
                .unwrap(),
            fingerprint
        );
        let requests = requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].freshness_disposition,
            golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::KnownFresh as i32
        );
        assert_eq!(
            requests[1].freshness_disposition,
            golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist as i32
        );
        assert_eq!(requests[0].idempotency_key, Some(key.into()));
        assert_eq!(requests[1].idempotency_key, requests[0].idempotency_key);
        let _ = shutdown.send(());
        server.await.unwrap();
    }

    #[test]
    #[test_r::timeout("20s")]
    async fn remote_segment_reads_preserve_unavailability_and_retry_the_identical_request() {
        use crate::durable_host::durable_stream::tests::{attachment_key, identity};
        use golem_common::base_model::durable_stream::*;

        let service = FlakyWorkerService::default();
        let requests = service.segment_requests.clone();
        let responses = service.segment_responses.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(
                    WorkerServiceServer::new(service)
                        .accept_compressed(CompressionEncoding::Gzip)
                        .send_compressed(CompressionEncoding::Gzip),
                )
                .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        let mut config = WorkerServiceGrpcConfig {
            host: "127.0.0.1".to_string(),
            port,
            ..Default::default()
        };
        config.client_config.retries_on_unavailable.max_attempts = 2;
        config.client_config.retries_on_unavailable.min_delay = std::time::Duration::from_millis(1);
        config.client_config.retries_on_unavailable.max_delay = std::time::Duration::from_millis(1);
        let proxy = Arc::new(RemoteWorkerProxy::new(&config));
        let rpc = RemoteInvocationRpc::new(
            proxy.clone(),
            Arc::new(ShardServiceDefault::new()),
            Arc::new(crate::services::rpc::protocol_tests::HandleEnvironments),
        );
        let identity = identity();
        let handle = DurableStreamHandle {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            stream_id: StreamId(uuid::Uuid::new_v4()),
            producer_environment_id: identity.environment_id,
            producer: identity.agent_id,
            expected_producer_fingerprint: identity.fingerprint,
            producer_generation: OplogIndex::NONE,
            source_invocation: identity.invocation.clone(),
            component_revision: ComponentRevision::INITIAL,
            element_schema_fingerprint: golem_schema::schema::SchemaFingerprintV1([7; 32]),
        };
        let after = Some(StreamOffset::new(OplogIndex::from_u64(41), 3));
        for request in [
            DurableStreamReadRequest::AttachedConsumer(Box::new(AttachedStreamSegmentRequest {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                attachment: attachment_key(&identity, handle.stream_id),
                mapping: StreamSessionMappingRecord {
                    transport_stream_id: 17,
                    handle: handle.clone(),
                    role: SessionStreamRole::Input,
                },
                after,
                through: Some(StreamOffset::new(OplogIndex::from_u64(59), 7)),
                wait_for_events: false,
            })),
            DurableStreamReadRequest::AuthorizedExport(Box::new(StreamHandleReadRequest {
                handle: handle.clone(),
                after,
                max_items: 7,
                max_bytes: 8192,
                wait_millis: 13,
            })),
        ] {
            let unavailable = || Err(Status::unavailable("producer recovery required"));
            responses
                .lock()
                .unwrap()
                .extend((0..10).map(|_| unavailable()));
            assert!(matches!(
                proxy
                    .read_durable_stream_segment(request.clone(), &AuthCtx::System)
                    .await,
                Err(DurableStreamRemoteError::Unavailable)
            ));
            responses.lock().unwrap().clear();
            responses
                .lock()
                .unwrap()
                .extend((0..10).map(|_| unavailable()));
            assert!(matches!(
                rpc.read_durable_stream_segment(request.clone(), &AuthCtx::System)
                    .await,
                Err(DurableStreamRemoteError::Unavailable)
            ));
            responses.lock().unwrap().clear();

            responses
                .lock()
                .unwrap()
                .push_back(Ok(DurableStreamSegmentReadResponse {
                    result: Some(durable_stream_segment_read_response::Result::Error(
                        AgentError {
                            error: Some(agent_error::Error::InternalError(
                                WorkerExecutorError::invalid_request(
                                    "RecoveryRequired is ordinary error text",
                                )
                                .into(),
                            )),
                        },
                    )),
                }));
            assert!(matches!(
                rpc.read_durable_stream_segment(request.clone(), &AuthCtx::System)
                    .await,
                Err(DurableStreamRemoteError::Other(_))
            ));

            responses.lock().unwrap().extend([
                unavailable(),
                Ok(DurableStreamSegmentReadResponse {
                    result: Some(durable_stream_segment_read_response::Result::Payload(vec![
                        3, 9, 27,
                    ])),
                }),
            ]);
            assert_eq!(
                rpc.read_durable_stream_segment(request.clone(), &AuthCtx::System)
                    .await
                    .unwrap(),
                vec![3, 9, 27]
            );
            let recorded = std::mem::take(&mut *requests.lock().unwrap());
            assert!(recorded.len() >= 7);
            for actual in recorded {
                assert_eq!(
                    actual.payload,
                    golem_common::serialization::serialize(&request).unwrap()
                );
                assert_eq!(actual.producer_agent_id, Some(identity.agent_id.into()));
                assert_eq!(
                    actual.consumer_agent_id.is_some(),
                    matches!(request, DurableStreamReadRequest::AttachedConsumer(_))
                );
            }
            assert!(responses.lock().unwrap().is_empty());
        }
        shutdown.send(()).unwrap();
        server.await.unwrap();
    }

    #[test]
    #[test_r::timeout("20s")]
    async fn remote_attachment_controls_retry_unavailable_producers_and_finish_on_missing_ones() {
        use crate::durable_host::durable_stream::tests::{attachment_key, identity};
        use crate::durable_host::durable_stream::{
            RoutedStreamAttachmentControl, StreamStoreError,
        };
        use golem_api_grpc::proto::golem::common::ErrorBody;
        use golem_common::base_model::durable_stream::*;

        let service = FlakyWorkerService::default();
        let requests = service.control_requests.clone();
        let responses = service.control_responses.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(
                    WorkerServiceServer::new(service)
                        .accept_compressed(CompressionEncoding::Gzip)
                        .send_compressed(CompressionEncoding::Gzip),
                )
                .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        let mut config = WorkerServiceGrpcConfig {
            host: "127.0.0.1".to_string(),
            port,
            ..Default::default()
        };
        config.client_config.retries_on_unavailable.max_attempts = 2;
        config.client_config.retries_on_unavailable.min_delay = std::time::Duration::from_millis(1);
        config.client_config.retries_on_unavailable.max_delay = std::time::Duration::from_millis(1);
        let proxy = Arc::new(RemoteWorkerProxy::new(&config));
        let rpc = Arc::new(RemoteInvocationRpc::new(
            proxy.clone(),
            Arc::new(ShardServiceDefault::new()),
            Arc::new(crate::services::rpc::protocol_tests::HandleEnvironments),
        ));
        let identity = identity();
        let stream_id = StreamId(uuid::Uuid::new_v4());
        let key = attachment_key(&identity, stream_id);
        let mapping = StreamSessionMappingRecord {
            transport_stream_id: 17,
            handle: DurableStreamHandle {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                stream_id,
                producer_environment_id: identity.environment_id,
                producer: identity.agent_id,
                expected_producer_fingerprint: identity.fingerprint,
                producer_generation: OplogIndex::NONE,
                source_invocation: identity.invocation.clone(),
                component_revision: ComponentRevision::INITIAL,
                element_schema_fingerprint: golem_schema::schema::SchemaFingerprintV1([7; 32]),
            },
            role: SessionStreamRole::Output,
        };
        let finalize = StreamAttachmentControlRequest {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            mapping: Some(mapping.clone()),
            operation: StreamAttachmentControlOperation::Finalize {
                key: key.clone(),
                reason: StreamAttachmentFinalizationReason::ConsumerDeleted,
                now_millis: 1_000,
            },
        };
        let unavailable = || Err(Status::unavailable("producer is being deleted"));
        let replayed = |value| {
            Ok(DurableStreamAttachmentControlResponse {
                result: Some(durable_stream_attachment_control_response::Result::Replayed(value)),
            })
        };
        let not_found = || {
            Ok(DurableStreamAttachmentControlResponse {
                result: Some(durable_stream_attachment_control_response::Result::Error(
                    AgentError {
                        error: Some(agent_error::Error::NotFound(ErrorBody {
                            error: "producer not found".to_string(),
                            code: String::new(),
                        })),
                    },
                )),
            })
        };
        let invalid = || {
            Ok(DurableStreamAttachmentControlResponse {
                result: Some(durable_stream_attachment_control_response::Result::Error(
                    AgentError {
                        error: Some(agent_error::Error::InternalError(
                            WorkerExecutorError::invalid_request("attachment target mismatch")
                                .into(),
                        )),
                    },
                )),
            })
        };

        // Transport-level unavailability is preserved through the proxy and the remote RPC so the
        // caller can decide to wait for the producer instead of failing.
        responses
            .lock()
            .unwrap()
            .extend((0..10).map(|_| unavailable()));
        assert!(matches!(
            proxy
                .control_durable_stream_attachment(finalize.clone(), &AuthCtx::System)
                .await,
            Err(DurableStreamRemoteError::Unavailable)
        ));
        responses.lock().unwrap().clear();
        responses
            .lock()
            .unwrap()
            .extend((0..10).map(|_| unavailable()));
        assert!(matches!(
            rpc.control_durable_stream_attachment(finalize.clone(), &AuthCtx::System)
                .await,
            Err(DurableStreamRemoteError::Unavailable)
        ));
        responses.lock().unwrap().clear();
        requests.lock().unwrap().clear();

        let control = RoutedStreamAttachmentControl::new(
            rpc.clone() as Arc<dyn Rpc>,
            mapping.clone(),
            Arc::new(AuthCtx::System),
        );

        // A deleting producer answers unavailable until its deletion completes; once it is gone
        // there is nothing left to finalize on the producer side.
        responses.lock().unwrap().extend([
            unavailable(),
            unavailable(),
            unavailable(),
            not_found(),
        ]);
        control
            .finalize_deleted_consumer(key.clone(), 1_000)
            .await
            .unwrap();
        let recorded = std::mem::take(&mut *requests.lock().unwrap());
        assert_eq!(recorded.len(), 4);
        for actual in &recorded {
            assert_eq!(actual.producer_agent_id, Some(identity.agent_id.into()));
            assert_eq!(actual.consumer_agent_id, Some(key.consumer.into()));
            assert_eq!(actual.payload, recorded[0].payload);
        }
        assert!(responses.lock().unwrap().is_empty());

        // A producer that comes back healthy replays the finalization like any other control.
        responses
            .lock()
            .unwrap()
            .extend([unavailable(), replayed(true)]);
        control
            .finalize_deleted_consumer(key.clone(), 1_000)
            .await
            .unwrap();
        assert!(responses.lock().unwrap().is_empty());

        // Any other failure stays terminal for the finalization.
        responses.lock().unwrap().push_back(invalid());
        assert!(matches!(
            control.finalize_deleted_consumer(key.clone(), 1_000).await,
            Err(StreamStoreError::Oplog(_))
        ));

        // Controls other than consumer-deletion finalization keep treating a missing producer as
        // a failure: their caller has a live attachment that cannot be settled by absence.
        responses
            .lock()
            .unwrap()
            .extend([unavailable(), not_found()]);
        assert!(matches!(
            control
                .cancel_stream(
                    key.clone(),
                    StreamCancellationRequest {
                        direction: SessionStreamRole::Output,
                        side: StreamEndpointSide::Consumer,
                        authored_by: StreamTerminalAuthor::Guest,
                        terminal: StreamTerminal::ConsumerCancelled { details: None },
                    },
                )
                .await,
            Err(StreamStoreError::Oplog(_))
        ));
        responses
            .lock()
            .unwrap()
            .extend([unavailable(), replayed(true)]);
        assert!(
            control
                .cancel_stream(
                    key.clone(),
                    StreamCancellationRequest {
                        direction: SessionStreamRole::Output,
                        side: StreamEndpointSide::Consumer,
                        authored_by: StreamTerminalAuthor::Guest,
                        terminal: StreamTerminal::ConsumerCancelled { details: None },
                    },
                )
                .await
                .unwrap()
        );
        assert!(responses.lock().unwrap().is_empty());

        shutdown.send(()).unwrap();
        server.await.unwrap();
    }

    #[test]
    async fn invoke_agent_marks_retry_as_may_exist_after_ambiguous_failure() {
        let service = FlakyWorkerService::default();
        let dispositions = service.dispositions.clone();
        let scope_card_payloads = service.scope_card_payloads.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(
                    WorkerServiceServer::new(service)
                        .accept_compressed(CompressionEncoding::Gzip)
                        .send_compressed(CompressionEncoding::Gzip),
                )
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .unwrap();
        });

        let proxy = RemoteWorkerProxy::new(&WorkerServiceGrpcConfig {
            host: "127.0.0.1".to_string(),
            port,
            ..Default::default()
        });
        let agent_id = AgentId::from_parts(7, 3);
        let environment_id = EnvironmentId::new();

        proxy
            .invoke_agent(
                &ResolvedTarget::existing(OwnedAgentId::new(environment_id, &agent_id)),
                "run".to_string(),
                SchemaValue::Tuple { elements: vec![] },
                AgentInvocationMode::Await,
                None,
                None,
                InvocationFreshnessDisposition::KnownFresh,
                None,
                agent_id,
                HashMap::new(),
                InvocationContextStack::fresh(),
                vec![],
                Caller::anonymous(),
                &Default::default(),
                &golem_common::base_model::ParentInvocation::AgentWork(
                    golem_common::model::AgentId::from_parts(1, 1),
                ),
                environment_id,
                &AuthCtx::System,
                Some(ScopeCard {
                    scope_card_id: CardId::new(),
                    root_card_ids: vec![CardId::new()],
                    lower_positive: Vec::new(),
                    lower_negative: Vec::new(),
                    upper_positive: Vec::new(),
                    upper_negative: Vec::new(),
                    expires_at: None,
                }),
                false,
            )
            .await
            .unwrap();

        assert_eq!(
            *dispositions.lock().unwrap(),
            vec![
                golem_api_grpc::proto::golem::worker::v1::InvocationFreshnessDisposition::KnownFresh
                    as i32,
                golem_api_grpc::proto::golem::worker::v1::InvocationFreshnessDisposition::MayExist
                    as i32,
            ]
        );
        let scope_card_payloads = scope_card_payloads.lock().unwrap();
        assert_eq!(scope_card_payloads.len(), 2);
        assert_eq!(scope_card_payloads[0], scope_card_payloads[1]);
    }

    #[test]
    async fn remote_rpc_sends_the_expected_callee_fingerprint_and_the_parent_on_every_attempt() {
        let service = FlakyWorkerService::default();
        let expected_callee_fingerprints = service.expected_callee_fingerprints.clone();
        let parent_invocations = service.parent_invocations.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(
                    WorkerServiceServer::new(service)
                        .accept_compressed(CompressionEncoding::Gzip)
                        .send_compressed(CompressionEncoding::Gzip),
                )
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .unwrap();
        });

        let proxy = Arc::new(RemoteWorkerProxy::new(&WorkerServiceGrpcConfig {
            host: "127.0.0.1".to_string(),
            port,
            ..Default::default()
        }));
        let rpc = RemoteInvocationRpc::new(
            proxy,
            Arc::new(ShardServiceDefault::new()),
            Arc::new(crate::services::rpc::protocol_tests::HandleEnvironments),
        );
        let callee = AgentId::from_parts(7, 4);
        let caller = AgentId::from_parts(7, 5);
        let fingerprint = AgentFingerprint(uuid::Uuid::new_v4());
        let parent = golem_common::base_model::ParentInvocation::Invocation(
            golem_common::model::OwnedInvocationId::new(
                golem_common::model::InvocationOwner::Agent(caller),
                golem_common::model::InvocationId(uuid::Uuid::new_v4()),
            ),
        );

        // The first attempt fails as unavailable, so the fire-and-forget call is sent twice.
        rpc.invoke(
            ResolvedTarget::existing(OwnedAgentId::new(EnvironmentId::new(), &callee)),
            Some(IdempotencyKey::fresh()),
            InvocationFreshnessDisposition::MayExist,
            Some(fingerprint),
            "run".to_string(),
            SchemaValue::Tuple { elements: vec![] },
            AccountId::new(),
            &caller,
            &[],
            InvocationContextStack::fresh(),
            &golem_common::model::caller::Caller::anonymous(),
            &Default::default(),
            &parent,
            vec![],
            &AuthCtx::System,
        )
        .await
        .unwrap();
        rpc.invoke_and_await(
            ResolvedTarget::existing(OwnedAgentId::new(EnvironmentId::new(), &callee)),
            Some(IdempotencyKey::fresh()),
            InvocationFreshnessDisposition::MayExist,
            Some(fingerprint),
            "run".to_string(),
            SchemaValue::Tuple { elements: vec![] },
            AccountId::new(),
            &caller,
            &[],
            InvocationContextStack::fresh(),
            &golem_common::model::caller::Caller::anonymous(),
            &Default::default(),
            &parent,
            vec![],
            &AuthCtx::System,
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            *expected_callee_fingerprints.lock().unwrap(),
            vec![Some(fingerprint.0.into()); 3]
        );
        assert_eq!(
            *parent_invocations.lock().unwrap(),
            vec![Some((&parent).into()); 3],
            "every attempt names the invocation that made the call"
        );
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn proof_scalar_transport_loss_returns_to_retry_without_losing_the_binding() {
        use golem_common::model::oplog::{
            AwaitedRpcBinding, AwaitedRpcProof, AwaitedRpcSource, OplogIndex,
        };
        let service = FlakyWorkerService::default();
        let requests = service.streaming_requests.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(
                    WorkerServiceServer::new(service)
                        .accept_compressed(CompressionEncoding::Gzip)
                        .send_compressed(CompressionEncoding::Gzip),
                )
                .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        let rpc = RemoteInvocationRpc::new(
            Arc::new(RemoteWorkerProxy::new(&WorkerServiceGrpcConfig {
                host: "127.0.0.1".into(),
                port,
                ..Default::default()
            })),
            Arc::new(ShardServiceDefault::new()),
            Arc::new(crate::services::rpc::protocol_tests::HandleEnvironments),
        );
        let caller = AgentId::from_parts(7, 5);
        let target = OwnedAgentId::new(EnvironmentId::new(), &AgentId::from_parts(7, 6));
        let fingerprint = AgentFingerprint::new();
        let key = IdempotencyKey::fresh();
        let proof = AwaitedRpcProof {
            binding: Box::new(AwaitedRpcBinding {
                source: AwaitedRpcSource {
                    owner: OwnedAgentId::new(target.environment_id, &caller),
                    fingerprint: AgentFingerprint::new(),
                    start_index: OplogIndex::from_u64(12),
                },
                target: target.clone(),
                target_fingerprint: fingerprint,
                request_key: golem_common::model::InvocationRequestKey::Internal(key.clone()),
                method_name: "run".into(),
                payload: golem_common::model::StoredAgentInvocationPayload::SaveSnapshot {
                    caller: Caller::anonymous(),
                },
                source_request_digest: [5; 32],
                logical_streaming_origin: None,
            }),
            binding_index: OplogIndex::from_u64(19),
            source_epoch: golem_common::model::ShardEpoch(0),
        };
        let stack = InvocationContextStack::fresh();
        for attempt in 0..3 {
            let result = rpc
                .invoke_and_await(
                    ResolvedTarget::existing(target.clone()),
                    Some(key.clone()),
                    InvocationFreshnessDisposition::MayExist,
                    (attempt != 2).then_some(fingerprint),
                    "run".into(),
                    SchemaValue::Tuple {
                        elements: vec![SchemaValue::U64(73)],
                    },
                    AccountId::new(),
                    &caller,
                    &[],
                    stack.clone(),
                    &Caller::anonymous(),
                    &Default::default(),
                    &ParentInvocation::AgentWork(caller),
                    vec![],
                    &AuthCtx::System,
                    None,
                    Some(proof.clone()),
                )
                .await;
            match attempt {
                0 => assert!(
                    matches!(
                        result,
                        Err(crate::services::rpc::RpcError::RemoteInternalError { .. })
                    ),
                    "{result:?}"
                ),
                1 => assert_eq!(result.unwrap(), SchemaValue::U64(42)),
                _ => assert!(
                    matches!(
                        result,
                        Err(crate::services::rpc::RpcError::ProtocolError { .. })
                    ),
                    "{result:?}"
                ),
            }
            assert_eq!(requests.lock().unwrap().len(), (attempt + 1).min(2));
        }
        let recorded = requests.lock().unwrap().clone();
        assert_eq!(
            recorded[0], recorded[1],
            "repair retains the complete bound Start"
        );
        let Some(invocation_request::Request::Start(start)) = &recorded[1].request else {
            panic!("expected Start")
        };
        assert_eq!(start.awaited_rpc_proof, Some(proof.into_dispatch_wire()));
        assert_eq!(
            start.expected_callee_fingerprint,
            Some(fingerprint.0.into())
        );
        assert!(!start.allow_streams);
        assert!(
            start.attempt_id.is_none()
                && start.origin_invocation.is_none()
                && start.constructor.is_none()
        );
        let _ = shutdown.send(());
        server.await.unwrap();
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn cross_shard_streaming_rpc_resumes_after_replayed_start_is_revoked() {
        check_streaming_attachment_retry(false, false, false, false).await;
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn cross_shard_streaming_rpc_takes_over_an_attached_session() {
        check_streaming_attachment_retry(true, false, false, false).await;
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn cross_shard_streaming_rpc_stops_after_takeover_is_rejected() {
        check_streaming_attachment_retry(true, true, false, false).await;
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn cross_shard_streaming_rpc_resumes_if_transport_detaches_before_takeover() {
        check_streaming_attachment_retry(true, false, true, false).await;
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn cross_shard_streaming_rpc_preserves_observer_acceptance_without_authority() {
        check_streaming_attachment_retry(false, false, false, true).await;
    }

    async fn check_streaming_attachment_retry(
        require_takeover: bool,
        reject_takeover: bool,
        detach_before_takeover: bool,
        joined_origin_observer: bool,
    ) {
        let service = FlakyWorkerService {
            require_takeover,
            reject_takeover,
            detach_before_takeover,
            joined_origin_observer,
            ..Default::default()
        };
        let streaming_requests = service.streaming_requests.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(
                    WorkerServiceServer::new(service)
                        .accept_compressed(CompressionEncoding::Gzip)
                        .send_compressed(CompressionEncoding::Gzip),
                )
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .unwrap();
        });

        let proxy = Arc::new(RemoteWorkerProxy::new(&WorkerServiceGrpcConfig {
            host: "127.0.0.1".to_string(),
            port,
            ..Default::default()
        }));
        let rpc = RemoteInvocationRpc::new(
            proxy,
            Arc::new(ShardServiceDefault::new()),
            Arc::new(crate::services::rpc::protocol_tests::HandleEnvironments),
        );
        let callee = AgentId::from_parts(7, 6);
        let caller = AgentId::from_parts(7, 7);
        let caller_environment = EnvironmentId::new();
        let caller_fingerprint = AgentFingerprint::new();
        let input = ProtoSchemaValue {
            value: Some(schema_value::Value::StreamReference(
                SchemaValueStreamReference { stream_id: 7 },
            )),
        };
        let input_mapping = DurableStreamMapping {
            transport_stream_id: 7,
            handle: Some(DurableStreamHandle {
                format_version: 1,
                stream_id: Some(uuid::Uuid::new_v4().into()),
                producer_environment_id: Some(caller_environment.into()),
                producer: Some(caller.into()),
                expected_producer_fingerprint: Some(caller_fingerprint.0.into()),
                producer_generation: 0,
                source_invocation: Some(StreamInvocationIdentity {
                    callee_environment_id: Some(caller_environment.into()),
                    callee: Some(caller.into()),
                    callee_fingerprint: Some(caller_fingerprint.0.into()),
                    idempotency_key: Some(InvocationId(Uuid::new_v4()).into()),
                }),
                component_revision: Some(0),
                element_schema_fingerprint: vec![5; 32],
            }),
            high_water: None,
            role: StreamMappingRole::Input as i32,
            tool_byte_stream_role: None,
        };

        let origin = StreamInvocationIdentity {
            callee_environment_id: Some(caller_environment.into()),
            callee: Some(caller.into()),
            callee_fingerprint: Some(caller_fingerprint.0.into()),
            idempotency_key: Some(InvocationId(Uuid::from_u128(1)).into()),
        };
        let (accepted_sender, accepted_receiver) = tokio::sync::oneshot::channel();
        let result = rpc
            .invoke_and_await_streaming(
                ResolvedTarget::existing(OwnedAgentId::new(EnvironmentId::new(), &callee)),
                IdempotencyKey::fresh(),
                "streaming-method".to_string(),
                input,
                vec![input_mapping],
                AgentFingerprint::new(),
                uuid::Uuid::new_v4(),
                origin,
                accepted_sender,
                AccountId::new(),
                &caller,
                &[],
                InvocationContextStack::fresh(),
                &golem_common::model::caller::Caller::anonymous(),
                &Default::default(),
                &golem_common::base_model::ParentInvocation::AgentWork(
                    golem_common::model::AgentId::from_parts(1, 1),
                ),
                Vec::new(),
                &AuthCtx::System,
                None,
                None,
            )
            .await;

        if reject_takeover {
            assert!(
                matches!(result, Err(crate::services::rpc::RpcError::Denied { details })
                if details == "scripted attachment rejection")
            );
        } else {
            assert_eq!(
                result.unwrap().value,
                ProtoSchemaValue::try_from(SchemaValue::U64(42)).unwrap()
            );
        }
        let accepted = accepted_receiver.await.unwrap();
        let requests = streaming_requests.lock().unwrap();
        let Some(invocation_request::Request::Start(first_start)) = &requests[0].request else {
            panic!("first request was not Start");
        };
        let Some(invocation_request::Request::Start(replayed_start)) = &requests[1].request else {
            panic!("second request was not replayed Start");
        };
        assert_eq!(first_start, replayed_start);
        assert_eq!(first_start.origin_invocation, Some(origin));
        assert_eq!(accepted.agent_id, start_agent_id(first_start));
        assert_eq!(
            accepted.idempotency_key,
            Some(accepted_invocation_id().into())
        );
        assert_eq!(accepted.environment_id, first_start.environment_id);
        assert_eq!(
            accepted.callee_fingerprint,
            first_start.expected_callee_fingerprint
        );
        assert_eq!(accepted.stream_mappings, first_start.durable_input_mappings);
        assert_eq!(accepted.method_name, first_start.method_name);
        assert_eq!(accepted.joined_origin_observer, joined_origin_observer);
        if joined_origin_observer {
            assert_eq!(accepted.attachment_id, None);
            assert_eq!(accepted.attempt_id, None);
            assert_eq!(accepted.epoch, 0);
            assert_eq!(requests.len(), 2);
            return;
        }
        assert_eq!(
            accepted.attachment_id,
            Some(uuid::Uuid::from_u128(17).into())
        );
        assert_eq!(accepted.attempt_id, first_start.attempt_id);
        assert_eq!(accepted.epoch, 7);
        assert_eq!(
            requests.len(),
            4 + usize::from(require_takeover) + usize::from(detach_before_takeover)
        );
        let Some(invocation_request::Request::ResumeAttach(resume)) = &requests[2].request else {
            panic!("third request was not ResumeAttach");
        };
        assert_eq!(resume.idempotency_key, accepted.idempotency_key);
        assert_eq!(resume.agent_id, start_agent_id(first_start));
        assert_eq!(resume.environment_id, first_start.environment_id);
        assert_eq!(
            resume.expected_callee_fingerprint,
            first_start.expected_callee_fingerprint
        );
        assert_eq!(resume.attachment_id, Some(uuid::Uuid::from_u128(17).into()));
        assert_eq!(resume.expected_epoch, 7);
        assert_eq!(resume.operation, ResumeOperation::Resume as i32);
        assert!(resume.cursors.is_empty());
        assert_ne!(resume.attempt_id, first_start.attempt_id);
        let Some(invocation_request::Request::ResumeAttach(retried_resume)) = &requests[3].request
        else {
            panic!("fourth request was not retried ResumeAttach");
        };
        assert_eq!(retried_resume, resume);
        if require_takeover {
            let Some(invocation_request::Request::ResumeAttach(takeover)) = &requests[4].request
            else {
                panic!("fifth request was not ResumeAttach");
            };
            assert_eq!(takeover.operation, ResumeOperation::Takeover as i32);
            assert_ne!(takeover.attempt_id, resume.attempt_id);
            let mut expected = resume.clone();
            expected.operation = ResumeOperation::Takeover as i32;
            expected.attempt_id = takeover.attempt_id;
            assert_eq!(*takeover, expected);
            if detach_before_takeover {
                let Some(invocation_request::Request::ResumeAttach(resumed)) = &requests[5].request
                else {
                    panic!("sixth request was not ResumeAttach");
                };
                assert_ne!(resumed.attempt_id, takeover.attempt_id);
                assert_ne!(resumed.attempt_id, resume.attempt_id);
                let mut expected = resume.clone();
                expected.attempt_id = resumed.attempt_id;
                assert_eq!(*resumed, expected);
            }
        }
    }
}

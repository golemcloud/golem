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

use super::error::WorkerTraceErrorKind;
use super::{
    bad_request_error, validate_protobuf_agent_id, validate_protobuf_environment_id,
    validate_protobuf_owned_agent_id,
};
use crate::service::worker::{
    InvocationRequestStream, InvocationResponseStream, RequestOrigin, WorkerService,
    WorkerServiceError,
};
use futures::{FutureExt, Stream, StreamExt, stream};
use golem_api_grpc::invocation_session_protocol::InvocationSessionState;
use golem_api_grpc::proto::golem::worker::v1::worker_service_server::WorkerService as GrpcWorkerService;
use golem_api_grpc::proto::golem::worker::v1::{
    AgentError as GrpcAgentError, CancelInvocationRequest, CancelInvocationResponse,
    CompletePromiseRequest, CompletePromiseResponse, DeliverCardTransferRequest,
    DeliverCardTransferResponse, DurableStreamAttachmentControlRequest,
    DurableStreamAttachmentControlResponse, DurableStreamSegmentReadRequest,
    DurableStreamSegmentReadResponse, ForkWorkerRequest, ForkWorkerResponse, InvokeAgentRequest,
    InvokeAgentResponse, InvokeAgentSuccess, LaunchNewWorkerRequest, LaunchNewWorkerResponse,
    LaunchNewWorkerSuccessResponse, ProcessOplogEntriesRequest, ProcessOplogEntriesResponse,
    ResumeWorkerRequest, ResumeWorkerResponse, RevertWorkerRequest, RevertWorkerResponse,
    UpdateWorkerRequest, UpdateWorkerResponse, cancel_invocation_response,
    complete_promise_response, deliver_card_transfer_response,
    durable_stream_attachment_control_response, durable_stream_segment_read_response,
    fork_worker_response, invoke_agent_response, launch_new_worker_response,
    process_oplog_entries_response, resume_worker_response, revert_worker_response,
    update_worker_response,
};
use golem_api_grpc::proto::golem::worker::{
    InvocationRejected, InvocationRejectionReason, InvocationRequest, InvocationResponse,
    invocation_request, invocation_response,
};
use golem_common::model::agent::AgentConfigEntryDto;
use golem_common::model::agent::AgentTarget;
use golem_common::model::agent::AgentUpdateMode;
use golem_common::model::agent::InvocationFreshnessDisposition;
use golem_common::model::card::{CardId, StoredCard};
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::oplog::OplogIndex;
use golem_common::model::{
    AgentFingerprint, AgentId, IdempotencyKey, IdempotencyScope, InvocationId,
    InvocationRequestKey, OwnedAgentId, PromiseId,
};
use golem_schema::proto::golem::common::Empty;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::grpc::proto_agent_id_string;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::surface::Surface;
use golem_service_support::recorded_grpc_api_request;
use std::sync::Arc;
use tonic::{Request, Response, Status};
use tracing::Instrument;

/// A field that only a trusted internal caller sets: the call-tree ancestry of a request, or the
/// invocation whose code made it. A request from any other client descends from no running call
/// and has no parent invocation.
fn trusted_only<T>(value: Option<T>, trusted_internal_caller: bool) -> Option<T> {
    value.filter(|_| trusted_internal_caller)
}

/// The key of a request. A trusted internal caller keeps the request key that it prepared.
/// Every other request gets its key from `scope`, the caller scope that this service built from
/// the verified authority of the request: nothing that the client sends selects the scope.
fn prepare_request_key(
    scope: Option<IdempotencyScope>,
    raw_key: Option<&golem_api_grpc::proto::golem::worker::IdempotencyKey>,
    prepared: Option<golem_api_grpc::proto::golem::worker::InvocationRequestKey>,
    trusted_internal_caller: bool,
) -> Result<InvocationRequestKey, String> {
    if trusted_internal_caller && let Some(prepared) = prepared {
        return prepared.try_into();
    }
    let raw_key = raw_key.cloned().map(Into::into);
    Ok(InvocationRequestKey::external(scope, raw_key.as_ref()))
}

fn service_failure_stream(
    reason: InvocationRejectionReason,
    error: String,
    idempotency_key: Option<golem_schema::proto::golem::common::Uuid>,
    agent_id: Option<golem_api_grpc::proto::golem::worker::AgentId>,
) -> InvocationResponseStream {
    Box::pin(stream::once(async move {
        Ok(InvocationResponse {
            response: Some(invocation_response::Response::Rejected(
                InvocationRejected {
                    reason: reason as i32,
                    error,
                    idempotency_key,
                    agent_id,
                    component_revision: None,
                    worker_error: None,
                },
            )),
        })
    }))
}

fn request_identity(
    request: &InvocationRequest,
) -> (
    Option<golem_schema::proto::golem::common::Uuid>,
    Option<golem_api_grpc::proto::golem::worker::AgentId>,
) {
    match request.request.as_ref() {
        Some(invocation_request::Request::Start(start)) => (None, start.target_agent_id().cloned()),
        Some(invocation_request::Request::ResumeAttach(resume)) => {
            (resume.idempotency_key, resume.agent_id)
        }
        _ => (None, None),
    }
}

fn validated_response_stream<S>(
    inbound: S,
    state: Arc<tokio::sync::Mutex<InvocationSessionState>>,
    initial_requests_checked: Option<tokio::sync::oneshot::Receiver<()>>,
) -> InvocationResponseStream
where
    S: Stream<Item = Result<InvocationResponse, Status>> + Send + Unpin + 'static,
{
    Box::pin(stream::unfold(
        Some((inbound, state, initial_requests_checked)),
        |state| async move {
            let (mut inbound, response_state, initial_requests_checked) = state?;
            if let Some(initial_requests_checked) = initial_requests_checked {
                let _ = initial_requests_checked.await;
            }
            match inbound.next().await {
                Some(Ok(response)) => {
                    let mut state = response_state.lock().await;
                    match state.validate_response(&response) {
                        Ok(()) if state.is_complete() => {
                            drop(state);
                            match inbound.next().await {
                                None => Some((Ok(response), None)),
                                Some(Ok(response_after_terminal)) => {
                                    let details = response_state
                                        .lock()
                                        .await
                                        .validate_response(&response_after_terminal)
                                        .unwrap_err();
                                    Some((Err(Status::internal(details)), None))
                                }
                                Some(Err(error)) => Some((Err(error), None)),
                            }
                        }
                        Ok(()) => {
                            drop(state);
                            Some((Ok(response), Some((inbound, response_state, None))))
                        }
                        Err(details) => Some((Err(Status::internal(details)), None)),
                    }
                }
                Some(Err(error)) => Some((Err(error), None)),
                None if response_state.lock().await.is_complete() => None,
                None => Some((
                    Err(Status::unavailable(
                        "invocation response transport closed before completion",
                    )),
                    None,
                )),
            }
        },
    ))
}

fn validated_request_tail<S>(
    inbound: S,
    state: Arc<tokio::sync::Mutex<InvocationSessionState>>,
) -> (InvocationRequestStream, tokio::sync::oneshot::Receiver<()>)
where
    S: Stream<Item = Result<InvocationRequest, Status>> + Send + Unpin + 'static,
{
    let (validated_tx, validated_rx) = tokio::sync::mpsc::channel(32);
    let (initial_requests_checked_tx, initial_requests_checked_rx) =
        tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let mut inbound = inbound;
        let mut initial_requests_checked_tx = Some(initial_requests_checked_tx);
        loop {
            let Some(next) = inbound.next().now_or_never() else {
                let _ = initial_requests_checked_tx.take().unwrap().send(());
                break;
            };
            let Some(next) = next else {
                let _ = initial_requests_checked_tx.take().unwrap().send(());
                return;
            };
            let request = match next {
                Ok(request) => request,
                Err(_) => {
                    let _ = initial_requests_checked_tx.take().unwrap().send(());
                    return;
                }
            };
            let invalid = state
                .lock()
                .await
                .validate_received_trusted_request(&request)
                .is_err();
            if validated_tx.send(request).await.is_err() {
                let _ = initial_requests_checked_tx.take().unwrap().send(());
                return;
            }
            if invalid {
                let _ = initial_requests_checked_tx.take().unwrap().send(());
                return;
            }
        }
        while let Some(next) = inbound.next().await {
            let request = match next {
                Ok(request) => request,
                Err(_) => return,
            };
            let invalid = state
                .lock()
                .await
                .validate_received_trusted_request(&request)
                .is_err();
            if validated_tx.send(request).await.is_err() {
                return;
            }
            if invalid {
                return;
            }
        }
    });
    (
        Box::pin(stream::unfold(validated_rx, |mut receiver| async move {
            receiver.recv().await.map(|request| (request, receiver))
        })),
        initial_requests_checked_rx,
    )
}

/// The caller that a request must carry. A request without one, or with one that does not
/// decode, is refused: the worker service never makes up a caller for a trusted request.
fn required_caller(
    caller: Option<golem_api_grpc::proto::golem::component::Caller>,
) -> Result<golem_common::model::caller::Caller, GrpcAgentError> {
    golem_common::model::caller::Caller::try_from(
        caller.ok_or_else(|| bad_request_error("caller is missing"))?,
    )
    .map_err(|e| bad_request_error(format!("failed converting caller: {e}")))
}

/// The only way to turn a wire-level freshness disposition into the internal
/// [`InvocationFreshnessDisposition`]. Decoding and trust-sanitization are
/// deliberately fused into a single function so that no gRPC entry point can
/// accept a `KnownFresh` claim from the wire without going through the
/// trusted-caller check: `KnownFresh` allows the executor to skip the
/// ephemeral existence check, so it must never be honored for external
/// callers.
fn sanitize_invocation_freshness_disposition(
    wire_value: i32,
    trusted_internal_caller: bool,
) -> InvocationFreshnessDisposition {
    let decoded = if wire_value
        == golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::KnownFresh as i32
    {
        InvocationFreshnessDisposition::KnownFresh
    } else {
        InvocationFreshnessDisposition::MayExist
    };
    if trusted_internal_caller {
        decoded
    } else {
        InvocationFreshnessDisposition::MayExist
    }
}

pub struct WorkerGrpcApi {
    worker_service: Arc<WorkerService>,
}

#[async_trait::async_trait]
#[golem_async_trait::region_simple]
impl GrpcWorkerService for WorkerGrpcApi {
    async fn launch_new_worker(
        &self,
        request: Request<LaunchNewWorkerRequest>,
    ) -> Result<Response<LaunchNewWorkerResponse>, Status> {
        let (_, _, request) = request.into_parts();
        let record = recorded_grpc_api_request!(
            "launch_new_worker",
            component_id = ComponentId::render_proto(request.component_id),
        );

        let response = match self
            .launch_new_worker(request, false)
            .instrument(record.span.clone())
            .await
        {
            Ok((agent_id, component_version, fingerprint)) => record.succeed(
                launch_new_worker_response::Result::Success(LaunchNewWorkerSuccessResponse {
                    agent_id: Some(agent_id.into()),
                    component_version: component_version.into(),
                    instance_id: Some(fingerprint.0.into()),
                }),
            ),
            Err(error) => record.fail(
                launch_new_worker_response::Result::Error(error.clone()),
                &mut WorkerTraceErrorKind(&error),
            ),
        };

        Ok(Response::new(LaunchNewWorkerResponse {
            result: Some(response),
        }))
    }

    async fn prepare_worker(
        &self,
        request: Request<LaunchNewWorkerRequest>,
    ) -> Result<Response<LaunchNewWorkerResponse>, Status> {
        let (_, _, request) = request.into_parts();
        let record = recorded_grpc_api_request!(
            "prepare_worker",
            component_id = ComponentId::render_proto(request.component_id),
        );

        let response = match self
            .launch_new_worker(request, true)
            .instrument(record.span.clone())
            .await
        {
            Ok((agent_id, component_version, fingerprint)) => record.succeed(
                launch_new_worker_response::Result::Success(LaunchNewWorkerSuccessResponse {
                    agent_id: Some(agent_id.into()),
                    component_version: component_version.into(),
                    instance_id: Some(fingerprint.0.into()),
                }),
            ),
            Err(error) => record.fail(
                launch_new_worker_response::Result::Error(error.clone()),
                &mut WorkerTraceErrorKind(&error),
            ),
        };

        Ok(Response::new(LaunchNewWorkerResponse {
            result: Some(response),
        }))
    }

    async fn complete_promise(
        &self,
        request: Request<CompletePromiseRequest>,
    ) -> Result<Response<CompletePromiseResponse>, Status> {
        let (_, _, request) = request.into_parts();
        let record = recorded_grpc_api_request!(
            "complete_promise",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        let response = match self
            .complete_promise(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(result) => record.succeed(complete_promise_response::Result::Success(result)),
            Err(error) => record.fail(
                complete_promise_response::Result::Error(error.clone()),
                &mut WorkerTraceErrorKind(&error),
            ),
        };

        Ok(Response::new(CompletePromiseResponse {
            result: Some(response),
        }))
    }

    async fn resume_worker(
        &self,
        request: Request<ResumeWorkerRequest>,
    ) -> Result<Response<ResumeWorkerResponse>, Status> {
        let (_, _, request) = request.into_parts();
        let record = recorded_grpc_api_request!(
            "resume_worker",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        let response = match self
            .resume_worker(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(()) => record.succeed(resume_worker_response::Result::Success(Empty {})),
            Err(error) => record.fail(
                resume_worker_response::Result::Error(error.clone()),
                &mut WorkerTraceErrorKind(&error),
            ),
        };

        Ok(Response::new(ResumeWorkerResponse {
            result: Some(response),
        }))
    }

    async fn update_worker(
        &self,
        request: Request<UpdateWorkerRequest>,
    ) -> Result<Response<UpdateWorkerResponse>, Status> {
        let (_, _, request) = request.into_parts();
        let record = recorded_grpc_api_request!(
            "update_worker",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        let response = match self
            .update_worker(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(update_attempt_index) => record.succeed(update_worker_response::Result::Success(
                update_attempt_index.into(),
            )),
            Err(error) => record.fail(
                update_worker_response::Result::Error(error.clone()),
                &mut WorkerTraceErrorKind(&error),
            ),
        };

        Ok(Response::new(UpdateWorkerResponse {
            result: Some(response),
        }))
    }

    async fn fork_worker(
        &self,
        request: Request<ForkWorkerRequest>,
    ) -> Result<Response<ForkWorkerResponse>, Status> {
        let (_, _, request) = request.into_parts();
        let record = recorded_grpc_api_request!(
            "fork_worker",
            source_agent_id = proto_agent_id_string(&request.source_agent_id),
            target_agent_id = proto_agent_id_string(&request.target_agent_id),
        );

        let response = match self
            .fork_worker(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(_) => record.succeed(fork_worker_response::Result::Success(Empty {})),
            Err(error) => record.fail(
                fork_worker_response::Result::Error(error.clone()),
                &mut WorkerTraceErrorKind(&error),
            ),
        };

        Ok(Response::new(ForkWorkerResponse {
            result: Some(response),
        }))
    }

    async fn revert_worker(
        &self,
        request: Request<RevertWorkerRequest>,
    ) -> Result<Response<RevertWorkerResponse>, Status> {
        let (_, _, request) = request.into_parts();
        let record = recorded_grpc_api_request!(
            "revert_worker",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        let response = match self
            .revert_worker(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(_) => record.succeed(revert_worker_response::Result::Success(Empty {})),
            Err(error) => record.fail(
                revert_worker_response::Result::Error(error.clone()),
                &mut WorkerTraceErrorKind(&error),
            ),
        };

        Ok(Response::new(RevertWorkerResponse {
            result: Some(response),
        }))
    }

    async fn invoke_agent(
        &self,
        request: Request<InvokeAgentRequest>,
    ) -> Result<Response<InvokeAgentResponse>, Status> {
        let (_, _, request) = request.into_parts();
        let record = recorded_grpc_api_request!(
            "invoke_agent",
            agent_id = proto_agent_id_string(
                &request
                    .target
                    .as_ref()
                    .and_then(|target| target.agent_id().cloned())
            ),
            method_name = request.method_name
        );

        let response = match self
            .invoke_agent(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(result) => record.succeed(invoke_agent_response::Result::Success(result)),
            Err(error) => record.fail(
                invoke_agent_response::Result::Error(error.clone()),
                &mut WorkerTraceErrorKind(&error),
            ),
        };

        Ok(Response::new(InvokeAgentResponse {
            result: Some(response),
        }))
    }

    type InvokeAgentSessionStream = InvocationResponseStream;

    async fn invoke_agent_session(
        &self,
        request: Request<tonic::Streaming<InvocationRequest>>,
    ) -> Result<Response<Self::InvokeAgentSessionStream>, Status> {
        let mut inbound = request.into_inner();
        let first = match inbound.message().await {
            Ok(Some(request)) => request,
            Ok(None) => {
                return Ok(Response::new(service_failure_stream(
                    InvocationRejectionReason::Protocol,
                    "invocation request ended before start".to_string(),
                    None,
                    None,
                )));
            }
            Err(error) => {
                return Err(error);
            }
        };
        let (idempotency_key, agent_id) = request_identity(&first);
        let mut state = InvocationSessionState::default();
        if let Err(error) = state.validate_trusted_request(&first) {
            return Ok(Response::new(service_failure_stream(
                InvocationRejectionReason::Protocol,
                error,
                idempotency_key,
                agent_id,
            )));
        }
        let initial = match first
            .request
            .expect("validated invocation request has a payload")
        {
            request @ invocation_request::Request::Start(_)
            | request @ invocation_request::Request::ResumeAttach(_) => request,
            _ => unreachable!("the session validator requires start or resume-attach first"),
        };
        let auth_ctx = match &initial {
            invocation_request::Request::Start(start) => start.auth_ctx.clone(),
            invocation_request::Request::ResumeAttach(resume) => resume.auth_ctx.clone(),
            _ => unreachable!("the session validator requires start or resume-attach first"),
        };
        let auth = match auth_ctx {
            Some(auth) => match auth.try_into() {
                Ok(auth) => auth,
                Err(error) => {
                    return Ok(Response::new(service_failure_stream(
                        InvocationRejectionReason::Validation,
                        format!("failed converting auth_ctx: {error}"),
                        idempotency_key,
                        agent_id,
                    )));
                }
            },
            None => {
                return Ok(Response::new(service_failure_stream(
                    InvocationRejectionReason::Validation,
                    "auth_ctx not found".to_string(),
                    idempotency_key,
                    agent_id,
                )));
            }
        };
        let trusted_internal_caller = matches!(&auth, AuthCtx::System | AuthCtx::Agent(_));
        let state = Arc::new(tokio::sync::Mutex::new(state));
        let (tail, initial_requests_checked) = validated_request_tail(inbound, state.clone());
        let result = match initial {
            invocation_request::Request::Start(mut start) => {
                if !trusted_internal_caller {
                    start.origin_invocation = None;
                    start.awaited_rpc_proof = None;
                }
                start.ancestors = trusted_only(start.ancestors.take(), trusted_internal_caller);
                start.parent_invocation =
                    trusted_only(start.parent_invocation.take(), trusted_internal_caller);
                let request_key = prepare_request_key(
                    self.worker_service.rest_idempotency_scope(&auth),
                    start.idempotency_key.as_ref(),
                    start.request_key.take(),
                    trusted_internal_caller,
                );
                let request_key = match request_key {
                    Ok(key) => key,
                    Err(error) => {
                        return Ok(Response::new(service_failure_stream(
                            InvocationRejectionReason::Validation,
                            error,
                            None,
                            agent_id,
                        )));
                    }
                };
                start.request_key = Some(request_key.into());
                start.freshness_disposition = match sanitize_invocation_freshness_disposition(
                    start.freshness_disposition,
                    trusted_internal_caller,
                ) {
                    InvocationFreshnessDisposition::MayExist => {
                        golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                            as i32
                    }
                    InvocationFreshnessDisposition::KnownFresh => {
                        golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::KnownFresh
                            as i32
                    }
                };
                self.worker_service
                    .invoke_agent_session(
                        start,
                        tail,
                        trusted_internal_caller,
                        auth,
                        Surface::Internal,
                    )
                    .await
            }
            invocation_request::Request::ResumeAttach(resume) => {
                self.worker_service
                    .resume_agent_session(resume, tail, auth, Surface::Internal)
                    .await
            }
            _ => unreachable!("the session validator requires start or resume-attach first"),
        };
        match result {
            Ok(response) => Ok(Response::new(validated_response_stream(
                response,
                state,
                Some(initial_requests_checked),
            ))),
            Err(error) => {
                let reason = match &error {
                    WorkerServiceError::AuthError(_)
                    | WorkerServiceError::AgentAccessDenied { .. }
                    | WorkerServiceError::LimitError(_) => InvocationRejectionReason::Unauthorized,
                    error if error.is_not_found() => InvocationRejectionReason::NotFound,
                    WorkerServiceError::TypeChecker(_)
                    | WorkerServiceError::GolemError(WorkerExecutorError::NotAnAgent { .. }) => {
                        InvocationRejectionReason::Validation
                    }
                    WorkerServiceError::InternalCallError(_) => InvocationRejectionReason::Internal,
                    _ => InvocationRejectionReason::Internal,
                };
                Ok(Response::new(service_failure_stream(
                    reason,
                    error.to_string(),
                    idempotency_key,
                    agent_id,
                )))
            }
        }
    }

    async fn relay_awaited_rpc(
        &self,
        request: Request<golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest>,
    ) -> Result<Response<golem_api_grpc::proto::golem::worker::AwaitedRpcRelayResponse>, Status>
    {
        use golem_api_grpc::proto::golem::worker::{
            AwaitedRpcRelayResponse, awaited_rpc_relay_response::Result as RelayResult,
        };
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "relay_awaited_rpc",
            agent_id = proto_agent_id_string(&request.agent_id),
        );
        let result = self
            .worker_service
            .relay_awaited_rpc(request)
            .instrument(record.span.clone())
            .await;
        match result {
            Ok(result) => record.succeed(Ok(Response::new(AwaitedRpcRelayResponse {
                result: Some(result),
            }))),
            Err(WorkerServiceError::GolemError(mut error)) => record.fail(
                Ok(Response::new(AwaitedRpcRelayResponse {
                    result: Some(RelayResult::Failure(error.clone().into())),
                })),
                &mut error,
            ),
            Err(error) => {
                let error: GrpcAgentError = error.into();
                record.fail(
                    Err(Status::unavailable("Awaited RPC relay routing failed")),
                    &mut WorkerTraceErrorKind(&error),
                )
            }
        }
    }

    async fn cancel_invocation(
        &self,
        request: Request<CancelInvocationRequest>,
    ) -> Result<Response<CancelInvocationResponse>, Status> {
        let (_, _, request) = request.into_parts();
        let record = recorded_grpc_api_request!(
            "cancel_invocation",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        let response = match self
            .cancel_invocation_inner(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(canceled) => record.succeed(cancel_invocation_response::Result::Success(canceled)),
            Err(error) => record.fail(
                cancel_invocation_response::Result::Error(error.clone()),
                &mut WorkerTraceErrorKind(&error),
            ),
        };

        Ok(Response::new(CancelInvocationResponse {
            result: Some(response),
        }))
    }

    async fn invocation_handle(
        &self,
        request: Request<golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleRequest>,
    ) -> Result<
        Response<golem_api_grpc::proto::golem::workerexecutor::v1::InvocationHandleResponse>,
        Status,
    > {
        use golem_api_grpc::proto::golem::workerexecutor::v1::{
            InvocationHandleResponse, invocation_handle_response,
        };
        let request = request.into_inner();
        let record = recorded_grpc_api_request!(
            "invocation_handle",
            agent_id = proto_agent_id_string(&request.agent_id),
        );
        let result = self
            .worker_service
            .invocation_handle(request)
            .instrument(record.span.clone())
            .await;
        match result {
            Ok(success) => record.succeed(Ok(Response::new(InvocationHandleResponse {
                result: Some(invocation_handle_response::Result::Success(success)),
            }))),
            Err(WorkerServiceError::GolemError(mut error)) => record.fail(
                Ok(Response::new(InvocationHandleResponse {
                    result: Some(invocation_handle_response::Result::Failure(
                        error.clone().into(),
                    )),
                })),
                &mut error,
            ),
            Err(error) => {
                let error: GrpcAgentError = error.into();
                record.fail(
                    Err(Status::unavailable("Invocation handle routing failed")),
                    &mut WorkerTraceErrorKind(&error),
                )
            }
        }
    }

    async fn control_durable_stream_attachment(
        &self,
        request: Request<DurableStreamAttachmentControlRequest>,
    ) -> Result<Response<DurableStreamAttachmentControlResponse>, Status> {
        let (_, _, request) = request.into_parts();
        let record = recorded_grpc_api_request!(
            "control_durable_stream_attachment",
            agent_id = proto_agent_id_string(&request.producer_agent_id),
        );
        let response = match self
            .control_durable_stream_attachment_inner(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(replayed) => record
                .succeed(durable_stream_attachment_control_response::Result::Replayed(replayed)),
            Err(error) => record.fail(
                durable_stream_attachment_control_response::Result::Error(error.clone()),
                &mut WorkerTraceErrorKind(&error),
            ),
        };
        Ok(Response::new(DurableStreamAttachmentControlResponse {
            result: Some(response),
        }))
    }

    async fn read_durable_stream_segment(
        &self,
        request: Request<DurableStreamSegmentReadRequest>,
    ) -> Result<Response<DurableStreamSegmentReadResponse>, Status> {
        let (_, _, request) = request.into_parts();
        let record = recorded_grpc_api_request!(
            "read_durable_stream_segment",
            agent_id = proto_agent_id_string(&request.producer_agent_id),
        );
        let response = match self
            .read_durable_stream_segment_inner(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(payload) => record.succeed(durable_stream_segment_read_response::Result::Payload(
                payload,
            )),
            Err(error) => record.fail(
                durable_stream_segment_read_response::Result::Error(error.clone()),
                &mut WorkerTraceErrorKind(&error),
            ),
        };
        Ok(Response::new(DurableStreamSegmentReadResponse {
            result: Some(response),
        }))
    }

    async fn process_oplog_entries(
        &self,
        request: Request<ProcessOplogEntriesRequest>,
    ) -> Result<Response<ProcessOplogEntriesResponse>, Status> {
        let (_, _, request) = request.into_parts();
        let record = recorded_grpc_api_request!(
            "process_oplog_entries",
            agent_id = proto_agent_id_string(&request.agent_id),
        );

        let response = match self
            .process_oplog_entries_inner(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(()) => record.succeed(process_oplog_entries_response::Result::Success(Empty {})),
            Err(error) => record.fail(
                process_oplog_entries_response::Result::Error(error.clone()),
                &mut WorkerTraceErrorKind(&error),
            ),
        };

        Ok(Response::new(ProcessOplogEntriesResponse {
            result: Some(response),
        }))
    }

    async fn deliver_card_transfer(
        &self,
        request: Request<DeliverCardTransferRequest>,
    ) -> Result<Response<DeliverCardTransferResponse>, Status> {
        let (_, _, request) = request.into_parts();
        let record = recorded_grpc_api_request!(
            "deliver_card_transfer",
            agent_id = proto_agent_id_string(&request.target_agent_id),
        );

        let response = match self
            .deliver_card_transfer_inner(request)
            .instrument(record.span.clone())
            .await
        {
            Ok(()) => record.succeed(deliver_card_transfer_response::Result::Success(Empty {})),
            Err(error) => record.fail(
                deliver_card_transfer_response::Result::Error(error.clone()),
                &mut WorkerTraceErrorKind(&error),
            ),
        };

        Ok(Response::new(DeliverCardTransferResponse {
            result: Some(response),
        }))
    }
}

impl WorkerGrpcApi {
    pub fn new(worker_service: Arc<WorkerService>) -> Self {
        Self { worker_service }
    }

    async fn launch_new_worker(
        &self,
        request: LaunchNewWorkerRequest,
        prepare: bool,
    ) -> Result<(AgentId, ComponentRevision, AgentFingerprint), GrpcAgentError> {
        let auth: AuthCtx = request
            .auth_ctx
            .ok_or(bad_request_error("auth_ctx not found"))?
            .try_into()
            .map_err(|e| bad_request_error(format!("failed converting auth_ctx: {e}")))?;

        if request.invocation.is_some() && !matches!(&auth, AuthCtx::System | AuthCtx::Agent(_)) {
            return Err(bad_request_error(
                "invocation is an internal creation context",
            ));
        }

        let component_id: golem_common::model::component::ComponentId = request
            .component_id
            .and_then(|id| id.try_into().ok())
            .ok_or_else(|| bad_request_error("Missing component id"))?;

        let constructor: golem_common::model::agent::ParsedAgentKey = request
            .constructor
            .ok_or_else(|| bad_request_error("Missing constructor"))?
            .try_into()
            .map_err(|e: String| bad_request_error(format!("Invalid constructor: {e}")))?;
        let unkeyed_id = request
            .unkeyed_id
            .map(|id| validate_protobuf_agent_id(Some(id)))
            .transpose()?;

        let config = request
            .config
            .into_iter()
            .map(AgentConfigEntryDto::try_from)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| bad_request_error(format!("failed converting config: {e}")))?;

        let trusted_internal_caller = matches!(&auth, AuthCtx::System | AuthCtx::Agent(_));
        let freshness_disposition = sanitize_invocation_freshness_disposition(
            request.freshness_disposition,
            trusted_internal_caller,
        );
        let (agent_id, latest_component_revision, fingerprint) = self
            .worker_service
            .launch_agent(
                component_id,
                constructor,
                unkeyed_id,
                request.method_name,
                prepare,
                request.env,
                config,
                request.ignore_already_existing,
                auth,
                request.context,
                request
                    .caller
                    .ok_or_else(|| bad_request_error("caller is missing"))?,
                trusted_only(request.ancestors, trusted_internal_caller),
                trusted_only(request.parent_invocation, trusted_internal_caller),
                request.idempotency_key.map(Into::into),
                freshness_disposition,
                request.invocation,
                Surface::Internal,
            )
            .await?;

        Ok((agent_id, latest_component_revision, fingerprint))
    }

    async fn complete_promise(
        &self,
        request: CompletePromiseRequest,
    ) -> Result<bool, GrpcAgentError> {
        let auth: AuthCtx = request
            .auth_ctx
            .ok_or(bad_request_error("auth_ctx not found"))?
            .try_into()
            .map_err(|e| bad_request_error(format!("failed converting auth_ctx: {e}")))?;
        let agent_id = validate_protobuf_agent_id(request.agent_id)?;
        let environment_id = validate_protobuf_environment_id(request.environment_id)?;

        let parameters = request
            .complete_parameters
            .ok_or_else(|| bad_request_error("Missing complete parameters"))?;

        let fingerprint = AgentFingerprint(
            parameters
                .fingerprint
                .ok_or_else(|| bad_request_error("Missing fingerprint"))?
                .into(),
        );
        let promise_id = PromiseId {
            agent_id,
            fingerprint,
            oplog_idx: OplogIndex::from_u64(parameters.oplog_idx),
        };

        let result = self
            .worker_service
            .complete_promise(
                environment_id,
                promise_id,
                parameters.data,
                auth,
                Surface::Internal,
            )
            .await?;

        Ok(result)
    }

    async fn resume_worker(&self, request: ResumeWorkerRequest) -> Result<(), GrpcAgentError> {
        let auth: AuthCtx = request
            .auth_ctx
            .ok_or(bad_request_error("auth_ctx not found"))?
            .try_into()
            .map_err(|e| bad_request_error(format!("failed converting auth_ctx: {e}")))?;
        let agent_id = validate_protobuf_owned_agent_id(request.agent_id, request.environment_id)?;
        // A wake records no requester, so it needs no caller.
        let caller = if request.wake {
            None
        } else {
            Some(required_caller(request.caller)?)
        };

        let expected_fingerprint = request
            .expected_fingerprint
            .map(|fingerprint| AgentFingerprint(fingerprint.into()));
        self.worker_service
            .resume(
                &agent_id,
                request.force.unwrap_or(false),
                request.wake,
                expected_fingerprint,
                caller,
                auth,
                Surface::Internal,
            )
            .await?;

        Ok(())
    }

    async fn update_worker(
        &self,
        request: UpdateWorkerRequest,
    ) -> Result<OplogIndex, GrpcAgentError> {
        let worker_update_mode: AgentUpdateMode = request.mode().into();
        let disable_wakeup = request.disable_wakeup;
        let auth: AuthCtx = request
            .auth_ctx
            .ok_or(bad_request_error("auth_ctx not found"))?
            .try_into()
            .map_err(|e| bad_request_error(format!("failed converting auth_ctx: {e}")))?;
        let agent_id = validate_protobuf_owned_agent_id(request.agent_id, request.environment_id)?;
        let target_revision: ComponentRevision = request
            .target_revision
            .try_into()
            .map_err(|e| bad_request_error(format!("failed converting target_revision: {e}")))?;
        let requester = required_caller(request.caller)?;

        self.worker_service
            .update(
                &agent_id,
                worker_update_mode,
                target_revision,
                disable_wakeup,
                None,
                Some(requester),
                auth,
                Surface::Internal,
            )
            .await
            .map_err(Into::into)
    }

    async fn fork_worker(&self, request: ForkWorkerRequest) -> Result<(), GrpcAgentError> {
        let auth: AuthCtx = request
            .auth_ctx
            .ok_or(bad_request_error("auth_ctx not found"))?
            .try_into()
            .map_err(|e| bad_request_error(format!("failed converting auth_ctx: {e}")))?;
        let source_agent_id =
            validate_protobuf_owned_agent_id(request.source_agent_id, request.environment_id)?;
        let target_agent_id = request
            .target_agent_id
            .map(|id| validate_protobuf_agent_id(Some(id)))
            .transpose()?;
        let oplog_idx = OplogIndex::from_u64(request.oplog_index_cutoff);
        let caller = required_caller(request.caller)?;

        self.worker_service
            .fork_worker(
                &source_agent_id,
                target_agent_id,
                oplog_idx,
                Some(caller),
                None,
                auth,
                Surface::Internal,
            )
            .await?;

        Ok(())
    }

    async fn revert_worker(&self, request: RevertWorkerRequest) -> Result<(), GrpcAgentError> {
        let auth: AuthCtx = request
            .auth_ctx
            .ok_or(bad_request_error("auth_ctx not found"))?
            .try_into()
            .map_err(|e| bad_request_error(format!("failed converting auth_ctx: {e}")))?;

        let agent_id = validate_protobuf_owned_agent_id(request.agent_id, request.environment_id)?;

        let target = request
            .target
            .ok_or_else(|| bad_request_error("Missing target"))?
            .try_into()
            .map_err(|err| bad_request_error(format!("Invalid target {err}")))?;

        let resolved_revert =
            request
                .resolved_revert
                .map(|resolved| golem_common::model::agent::ResolvedRevert {
                    last_oplog_index: OplogIndex::from_u64(resolved.last_oplog_index),
                });
        let caller = required_caller(request.caller)?;

        self.worker_service
            .revert_worker_prepared(
                &agent_id,
                target,
                resolved_revert,
                None,
                Some(caller),
                auth,
                Surface::Internal,
                RequestOrigin::EntryPoint,
            )
            .await?;

        Ok(())
    }

    async fn invoke_agent(
        &self,
        request: InvokeAgentRequest,
    ) -> Result<InvokeAgentSuccess, GrpcAgentError> {
        let config = request
            .config
            .iter()
            .cloned()
            .map(|entry| entry.try_into().map_err(WorkerServiceError::TypeChecker))
            .collect::<Result<Vec<_>, _>>()?;

        let mode = request.mode();
        let is_lookup = mode == golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup;

        let auth: AuthCtx = request
            .auth_ctx
            .ok_or(bad_request_error("auth_ctx not found"))?
            .try_into()
            .map_err(|e| bad_request_error(format!("failed converting auth_ctx: {e}")))?;
        let trusted_internal_caller = matches!(&auth, AuthCtx::System | AuthCtx::Agent(_));
        let request_key = prepare_request_key(
            self.worker_service.rest_idempotency_scope(&auth),
            request.idempotency_key.as_ref(),
            request.request_key,
            trusted_internal_caller,
        )
        .map_err(bad_request_error)?;
        if request.scope_card.is_some() && !trusted_internal_caller {
            return Err(bad_request_error(
                "scope cards are accepted only from trusted internal callers",
            ));
        }
        if request.scope_card.is_some()
            && mode != golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await
        {
            return Err(bad_request_error(
                "scope cards are supported only for invoke-and-await",
            ));
        }
        let freshness_disposition = sanitize_invocation_freshness_disposition(
            request.freshness_disposition,
            trusted_internal_caller,
        );

        let environment_id = validate_protobuf_environment_id(request.environment_id)?;
        let proto_target = request
            .target
            .ok_or_else(|| bad_request_error("Missing target"))?;

        if !is_lookup {
            if request.method_name.is_none() {
                return Err(bad_request_error(
                    "method_name is required for non-lookup invocations",
                ));
            }
            if request.method_parameters.is_none() {
                return Err(bad_request_error(
                    "method_parameters is required for non-lookup invocations",
                ));
            }
        }

        let caller = request
            .caller
            .ok_or_else(|| bad_request_error("caller is missing"))?;

        let output = if is_lookup {
            self.worker_service
                .lookup_agent_invocation(
                    golem_api_grpc::proto::golem::worker::InvocationStart {
                        target: Some(proto_target),
                        idempotency_key: request.idempotency_key,
                        request_key: Some(request_key.into()),
                        context: request.context,
                        caller: Some(caller),
                        environment_id: Some(environment_id.into()),
                        attempt_id: Some(uuid::Uuid::new_v4().into()),
                        expected_callee_fingerprint: request.expected_callee_fingerprint,
                        ..Default::default()
                    },
                    auth,
                    Surface::Internal,
                )
                .await?
        } else {
            let target = AgentTarget::try_from(proto_target)
                .map_err(|e| bad_request_error(format!("Invalid target: {e}")))?;
            let constructor = request
                .constructor
                .map(golem_common::model::agent::ParsedAgentKey::try_from)
                .transpose()
                .map_err(|e| bad_request_error(format!("Invalid constructor: {e}")))?;
            let component_id = request
                .component_id
                .map(ComponentId::try_from)
                .transpose()
                .map_err(|e| bad_request_error(format!("Invalid component_id: {e}")))?;
            self.worker_service
                .invoke_agent(
                    environment_id,
                    target,
                    constructor,
                    component_id,
                    request.method_name,
                    request.method_parameters,
                    request.mode,
                    request.schedule_at,
                    request_key,
                    request.context,
                    trusted_internal_caller,
                    freshness_disposition,
                    config,
                    auth,
                    caller,
                    trusted_only(request.ancestors, trusted_internal_caller),
                    trusted_only(request.parent_invocation, trusted_internal_caller),
                    request.scope_card,
                    request
                        .expected_callee_fingerprint
                        .map(|fingerprint| AgentFingerprint(fingerprint.into())),
                    request.requires_own_record,
                    Surface::Internal,
                )
                .await?
        };

        let result_value = match &output.result {
            golem_common::model::AgentInvocationResult::AgentMethod { output } => {
                Some(output.clone().try_into().map_err(|error| {
                    WorkerServiceError::Internal(format!(
                        "agent output cannot cross the gRPC boundary: {error}"
                    ))
                })?)
            }
            _ => None,
        };
        let proto_status = output
            .invocation_status
            .map(|s| golem_api_grpc::proto::golem::worker::InvocationStatus::from(s) as i32);
        Ok(InvokeAgentSuccess {
            result: result_value,
            fuel_consumed: output.consumed_fuel,
            component_revision: output.component_revision.map(|r| r.get()),
            status: proto_status,
            oplog_index: output.oplog_index.map(u64::from),
            agent_fingerprint: output.agent_fingerprint.map(|fp| fp.0.into()),
            agent_id: output.agent_id.map(Into::into),
            idempotency_key: output.idempotency_key.map(Into::into),
        })
    }

    async fn process_oplog_entries_inner(
        &self,
        request: ProcessOplogEntriesRequest,
    ) -> Result<(), GrpcAgentError> {
        let auth: AuthCtx = request
            .auth_ctx
            .ok_or(bad_request_error("auth_ctx not found"))?
            .try_into()
            .map_err(|e| bad_request_error(format!("failed converting auth_ctx: {e}")))?;
        auth.authorize_system_only("process oplog entries")?;

        let agent_id = validate_protobuf_agent_id(request.agent_id)?;

        let environment_id = request
            .environment_id
            .ok_or_else(|| bad_request_error("Missing environment_id"))?
            .try_into()
            .map_err(|e| bad_request_error(format!("invalid environment_id: {e}")))?;

        let component_revision: ComponentRevision = request
            .component_revision
            .try_into()
            .map_err(|e| bad_request_error(format!("invalid component_revision: {e}")))?;

        let idempotency_key: InvocationId = request
            .idempotency_key
            .ok_or_else(|| bad_request_error("Missing idempotency_key"))?
            .into();

        let account_id = request
            .account_id
            .ok_or_else(|| bad_request_error("Missing account_id"))?
            .try_into()
            .map_err(|e| bad_request_error(format!("invalid account_id: {e}")))?;

        let metadata = request
            .metadata
            .ok_or_else(|| bad_request_error("Missing metadata"))?;
        let caller = request
            .caller
            .ok_or_else(|| bad_request_error("caller is missing"))?;

        let component_id: ComponentId = request
            .component_id
            .ok_or_else(|| bad_request_error("Missing component_id"))?
            .try_into()
            .map_err(|e| bad_request_error(format!("invalid component_id: {e}")))?;

        self.worker_service
            .process_oplog_entries(
                &agent_id,
                environment_id,
                component_id,
                component_revision,
                idempotency_key,
                account_id,
                request.config,
                metadata,
                OplogIndex::from_u64(request.first_entry_index),
                request.entries,
                auth,
                caller,
            )
            .await?;

        Ok(())
    }

    async fn deliver_card_transfer_inner(
        &self,
        request: DeliverCardTransferRequest,
    ) -> Result<(), GrpcAgentError> {
        let auth: AuthCtx = request
            .auth_ctx
            .ok_or(bad_request_error("auth_ctx not found"))?
            .try_into()
            .map_err(|error| bad_request_error(format!("failed converting auth_ctx: {error}")))?;
        auth.authorize_system_only("deliver permission card transfer")?;

        let target_agent_id = validate_protobuf_agent_id(request.target_agent_id)?;
        let environment_id = request
            .environment_id
            .ok_or_else(|| bad_request_error("Missing environment_id"))?
            .try_into()
            .map_err(|error| bad_request_error(format!("invalid environment_id: {error}")))?;
        let transfer_id = request
            .transfer_id
            .ok_or_else(|| bad_request_error("Missing transfer_id"))?
            .into();
        let source_card_id = CardId(
            request
                .source_card_id
                .ok_or_else(|| bad_request_error("Missing source_card_id"))?
                .into(),
        );
        let card: StoredCard = desert_rust::deserialize(&request.card)
            .map_err(|error| bad_request_error(format!("invalid card: {error}")))?;

        self.worker_service
            .deliver_card_transfer(
                &target_agent_id,
                environment_id,
                transfer_id,
                source_card_id,
                card,
                auth,
            )
            .await?;

        Ok(())
    }

    async fn cancel_invocation_inner(
        &self,
        request: CancelInvocationRequest,
    ) -> Result<bool, GrpcAgentError> {
        let auth: AuthCtx = request
            .auth_ctx
            .ok_or(bad_request_error("auth_ctx not found"))?
            .try_into()
            .map_err(|e| bad_request_error(format!("failed converting auth_ctx: {e}")))?;

        let agent_id = validate_protobuf_agent_id(request.agent_id)?;

        let idempotency_key: InvocationId = request
            .idempotency_key
            .ok_or_else(|| bad_request_error("Missing idempotency_key"))?
            .into();
        let caller = required_caller(request.caller)?;

        let environment_id = validate_protobuf_environment_id(request.environment_id)?;
        let canceled = self
            .worker_service
            .cancel_invocation(
                &OwnedAgentId::new(environment_id, &agent_id),
                &IdempotencyKey::new(idempotency_key.to_string()),
                None,
                Some(caller),
                auth,
                Surface::Internal,
            )
            .await?;

        Ok(canceled)
    }

    async fn control_durable_stream_attachment_inner(
        &self,
        request: DurableStreamAttachmentControlRequest,
    ) -> Result<bool, GrpcAgentError> {
        let auth_ctx: AuthCtx = request
            .auth_ctx
            .ok_or_else(|| bad_request_error("auth_ctx not found"))?
            .try_into()
            .map_err(|error| bad_request_error(format!("invalid auth_ctx: {error}")))?;
        if !matches!(&auth_ctx, AuthCtx::System | AuthCtx::Agent(_)) {
            return Err(bad_request_error(
                "durable stream attachment control requires an authenticated internal caller",
            ));
        }
        let producer_agent_id = validate_protobuf_agent_id(request.producer_agent_id)?;
        let producer_environment_id = request
            .producer_environment_id
            .ok_or_else(|| bad_request_error("Missing producer_environment_id"))?
            .try_into()
            .map_err(|error| {
                bad_request_error(format!("invalid producer_environment_id: {error}"))
            })?;
        let consumer_agent_id = validate_protobuf_agent_id(request.consumer_agent_id)?;
        let consumer_environment_id = request
            .consumer_environment_id
            .ok_or_else(|| bad_request_error("Missing consumer_environment_id"))?
            .try_into()
            .map_err(|error| {
                bad_request_error(format!("invalid consumer_environment_id: {error}"))
            })?;
        let expected_consumer_fingerprint = AgentFingerprint(
            request
                .expected_consumer_fingerprint
                .ok_or_else(|| bad_request_error("Missing expected_consumer_fingerprint"))?
                .into(),
        );
        self.worker_service
            .control_durable_stream_attachment(
                &producer_agent_id,
                producer_environment_id,
                &consumer_agent_id,
                consumer_environment_id,
                expected_consumer_fingerprint,
                request.payload,
                auth_ctx,
                Surface::Internal,
            )
            .await
            .map_err(Into::into)
    }

    async fn read_durable_stream_segment_inner(
        &self,
        request: DurableStreamSegmentReadRequest,
    ) -> Result<Vec<u8>, GrpcAgentError> {
        let auth_ctx: AuthCtx = request
            .auth_ctx
            .ok_or_else(|| bad_request_error("auth_ctx not found"))?
            .try_into()
            .map_err(|error| bad_request_error(format!("invalid auth_ctx: {error}")))?;
        if !matches!(&auth_ctx, AuthCtx::System | AuthCtx::Agent(_)) {
            return Err(bad_request_error(
                "durable stream segment reads require an authenticated internal caller",
            ));
        }
        let producer_agent_id = validate_protobuf_agent_id(request.producer_agent_id)?;
        let producer_environment_id = request
            .producer_environment_id
            .ok_or_else(|| bad_request_error("Missing producer_environment_id"))?
            .try_into()
            .map_err(|error| {
                bad_request_error(format!("invalid producer_environment_id: {error}"))
            })?;
        let consumer_agent_id = request
            .consumer_agent_id
            .map(TryInto::try_into)
            .transpose()
            .map_err(|error| bad_request_error(format!("invalid consumer_agent_id: {error}")))?;
        let consumer_environment_id = request
            .consumer_environment_id
            .map(TryInto::try_into)
            .transpose()
            .map_err(|error| {
                bad_request_error(format!("invalid consumer_environment_id: {error}"))
            })?;
        let expected_consumer_fingerprint = request
            .expected_consumer_fingerprint
            .map(|value| AgentFingerprint(value.into()));
        self.worker_service
            .read_durable_stream_segment(
                &producer_agent_id,
                producer_environment_id,
                consumer_agent_id.as_ref(),
                consumer_environment_id,
                expected_consumer_fingerprint,
                request.payload,
                auth_ctx,
                Surface::Internal,
            )
            .await
            .map_err(Into::into)
    }
}

#[cfg(test)]
mod freshness_tests {
    use super::{prepare_request_key, sanitize_invocation_freshness_disposition, trusted_only};
    use golem_common::model::agent::InvocationFreshnessDisposition;
    use golem_common::model::{IdempotencyKey, IdempotencyScope, InvocationRequestKey};
    use test_r::test;

    const KNOWN_FRESH_WIRE: i32 =
        golem_api_grpc::proto::golem::worker::v1::InvocationFreshnessDisposition::KnownFresh as i32;

    #[test]
    fn prepared_provenance_is_preserved_only_with_trusted_capability() {
        let scope = |subject: &str| IdempotencyScope::Pair {
            issuer: "https://issuer.example".to_string(),
            subject: subject.to_string(),
        };
        let raw = IdempotencyKey::from("public-key");
        let wire_raw = raw.clone().into();
        let forged = [
            InvocationRequestKey::Internal(IdempotencyKey::from("internal-key")),
            InvocationRequestKey::RouteSession {
                scope: "route".into(),
                key: raw.clone(),
            },
            InvocationRequestKey::External {
                scope: scope("another-caller"),
                key: raw.clone(),
            },
            InvocationRequestKey::Unkeyed(uuid::Uuid::new_v4()),
        ];
        for prepared in forged {
            assert_eq!(
                prepare_request_key(
                    Some(scope("caller")),
                    Some(&wire_raw),
                    Some(prepared.clone().into()),
                    false
                )
                .unwrap(),
                InvocationRequestKey::external(Some(scope("caller")), Some(&raw))
            );
            assert_eq!(
                prepare_request_key(
                    Some(scope("caller")),
                    Some(&wire_raw),
                    Some(prepared.clone().into()),
                    true
                )
                .unwrap(),
                prepared
            );
        }
        let malformed = golem_api_grpc::proto::golem::worker::InvocationRequestKey::default();
        assert!(
            prepare_request_key(
                Some(scope("caller")),
                Some(&wire_raw),
                Some(malformed.clone()),
                true
            )
            .is_err()
        );
        assert!(
            prepare_request_key(
                Some(scope("caller")),
                Some(&wire_raw),
                Some(malformed),
                false
            )
            .is_ok()
        );
    }

    #[test]
    fn system_without_explicit_provenance_remains_unkeyed() {
        let raw = IdempotencyKey::from("looks-like-an-internal-key").into();
        let first = prepare_request_key(None, Some(&raw), None, true).unwrap();
        let second = prepare_request_key(None, Some(&raw), None, true).unwrap();
        assert!(matches!(first, InvocationRequestKey::Unkeyed(_)));
        assert_ne!(first, second);
        assert_eq!(
            prepare_request_key(None, Some(&raw), Some(first.clone().into()), true).unwrap(),
            first
        );
        assert_ne!(
            prepare_request_key(None, Some(&raw), Some(first.clone().into()), false).unwrap(),
            first
        );
    }

    #[test]
    fn invocation_freshness_defaults_unknown_values_to_may_exist() {
        assert_eq!(
            sanitize_invocation_freshness_disposition(0, true),
            InvocationFreshnessDisposition::MayExist
        );
        assert_eq!(
            sanitize_invocation_freshness_disposition(i32::MAX, true),
            InvocationFreshnessDisposition::MayExist
        );
    }

    #[test]
    fn invocation_freshness_preserves_known_fresh_for_trusted_callers() {
        assert_eq!(
            sanitize_invocation_freshness_disposition(KNOWN_FRESH_WIRE, true),
            InvocationFreshnessDisposition::KnownFresh
        );
    }

    #[test]
    fn only_trusted_callers_carry_ancestry_and_parent_invocation() {
        let agent_id = golem_common::model::AgentId::from_parts(3, 1);
        let ancestors: golem_common::base_model::InvocationAncestors = [(
            agent_id,
            golem_common::base_model::AncestorInvocation::AgentWork,
        )]
        .into_iter()
        .collect();
        let wire = golem_api_grpc::proto::golem::worker::InvocationAncestors::from(&ancestors);
        assert_eq!(trusted_only(Some(wire.clone()), true), Some(wire.clone()));
        assert_eq!(trusted_only(Some(wire), false), None);
        let parent = golem_api_grpc::proto::golem::worker::ParentInvocation::from(
            &golem_common::base_model::ParentInvocation::AgentWork(agent_id),
        );
        assert_eq!(
            trusted_only(Some(parent.clone()), true),
            Some(parent.clone())
        );
        assert_eq!(trusted_only(Some(parent), false), None);
    }

    #[test]
    fn invocation_freshness_is_downgraded_for_untrusted_callers() {
        assert_eq!(
            sanitize_invocation_freshness_disposition(KNOWN_FRESH_WIRE, false),
            InvocationFreshnessDisposition::MayExist
        );
    }
}

#[cfg(test)]
mod caller_tests {
    use super::required_caller;
    use golem_api_grpc::proto::golem::worker::v1::agent_error;
    use golem_common::model::caller::{AccountAuthentication, AccountPrincipal, Caller, Principal};
    use test_r::test;

    #[test]
    fn a_request_without_a_caller_is_refused() {
        let error = required_caller(None).unwrap_err();
        match error.error {
            Some(agent_error::Error::BadRequest(body)) => {
                assert_eq!(body.errors, vec!["caller is missing".to_string()])
            }
            other => panic!("expected a bad request, got {other:?}"),
        }
    }

    #[test]
    fn a_request_keeps_the_caller_it_carries() {
        let caller = Caller::entry(Principal::Account(AccountPrincipal {
            issuer: "https://golem.example".to_string(),
            account_id: golem_common::model::account::AccountId::new(),
            authentication: AccountAuthentication::ApiToken,
        }));
        assert_eq!(
            required_caller(Some(caller.clone().into())).unwrap(),
            caller
        );
    }
}

#[cfg(test)]
mod protocol_tests {
    use super::{validated_request_tail, validated_response_stream};
    use futures::{FutureExt, StreamExt, stream};
    use golem_api_grpc::invocation_session_protocol::InvocationSessionState;
    use golem_api_grpc::proto::golem::common::EnvironmentId;
    use golem_api_grpc::proto::golem::worker::{
        AgentId, DurableStreamHandle, DurableStreamMapping, IdempotencyKey, InvocationAccepted,
        InvocationRequest, InvocationResponse, InvocationSessionCompletion,
        InvocationSessionResult, InvocationStart, OutputStreamItem, ResumeAttach, ResumeOperation,
        StreamCursor, StreamDirection, StreamEnd, StreamInvocationIdentity, StreamMappingRole,
        StreamTerminalAuthor, invocation_request, invocation_response,
        invocation_session_completion, invocation_session_result,
    };
    use golem_schema::proto::golem::common::{Empty, Uuid};
    use golem_schema::proto::golem::schema::{SchemaValue, schema_value};
    use std::sync::Arc;
    use test_r::test;
    use tonic::Status;

    fn key() -> Option<Uuid> {
        Some(Uuid {
            high_bits: 0,
            low_bits: 6,
        })
    }

    fn agent_id() -> Option<AgentId> {
        Some(golem_common::model::AgentId::from_parts(7, 20).into())
    }

    fn start() -> InvocationRequest {
        InvocationRequest {
            request: Some(invocation_request::Request::Start(InvocationStart {
                method_name: Some("run".to_string()),
                input: Some(SchemaValue {
                    value: Some(schema_value::Value::U8Value(1)),
                }),
                idempotency_key: Some(IdempotencyKey {
                    value: "session-key".to_string(),
                }),
                ..Default::default()
            })),
        }
    }

    fn state_after_start() -> Arc<tokio::sync::Mutex<InvocationSessionState>> {
        let mut state = InvocationSessionState::default();
        state.validate_trusted_request(&start()).unwrap();
        Arc::new(tokio::sync::Mutex::new(state))
    }

    fn response(response: invocation_response::Response) -> InvocationResponse {
        InvocationResponse {
            response: Some(response),
        }
    }

    fn accepted() -> InvocationResponse {
        response(invocation_response::Response::Accepted(
            InvocationAccepted {
                agent_id: agent_id(),
                idempotency_key: key(),
                component_revision: Some(1),
                ..Default::default()
            },
        ))
    }

    fn result() -> InvocationResponse {
        response(invocation_response::Response::Result(
            InvocationSessionResult {
                result: Some(invocation_session_result::Result::NoResult(Empty {})),
                component_revision: Some(1),
                agent_id: agent_id(),
                idempotency_key: key(),
                ..Default::default()
            },
        ))
    }

    fn successful_completion() -> InvocationResponse {
        response(invocation_response::Response::Finished(
            InvocationSessionCompletion {
                outcome: Some(invocation_session_completion::Outcome::Success(Empty {})),
            },
        ))
    }

    #[test]
    async fn request_transport_error_closes_the_internal_request_stream() {
        let inbound = stream::iter([Err(Status::unavailable("request transport failed"))]);
        let (mut tail, initial_requests_checked) =
            validated_request_tail(inbound, state_after_start());

        initial_requests_checked.await.unwrap();
        assert!(tail.next().await.is_none());
    }

    #[test]
    async fn malformed_request_tail_is_forwarded_for_semantic_terminalization() {
        let malformed = start();
        let inbound = stream::iter([Ok::<_, Status>(malformed.clone())]);
        let (mut tail, initial_requests_checked) =
            validated_request_tail(inbound, state_after_start());

        initial_requests_checked.await.unwrap();
        assert_eq!(tail.next().await, Some(malformed));
        assert!(tail.next().await.is_none());
    }

    #[test]
    async fn response_transport_error_is_preserved() {
        let inbound = stream::iter([Err(Status::unavailable("response transport failed"))]);
        let mut responses = validated_response_stream(inbound, state_after_start(), None);

        let error = responses.next().await.unwrap().unwrap_err();
        assert_eq!(error.code(), tonic::Code::Unavailable);
        assert!(error.message().contains("response transport failed"));
        assert!(responses.next().await.is_none());
    }

    #[test]
    async fn valid_response_preserves_stream_free_lifecycle() {
        let inbound = stream::iter([
            Ok::<_, Status>(accepted()),
            Ok(result()),
            Ok(successful_completion()),
        ]);
        let mut responses = validated_response_stream(inbound, state_after_start(), None);

        assert!(matches!(
            responses.next().await.unwrap().unwrap().response,
            Some(invocation_response::Response::Accepted(_))
        ));
        assert!(matches!(
            responses.next().await.unwrap().unwrap().response,
            Some(invocation_response::Response::Result(_))
        ));
        assert!(matches!(
            responses.next().await.unwrap().unwrap().response,
            Some(invocation_response::Response::Finished(_))
        ));
        assert!(responses.next().await.is_none());
    }

    #[test]
    async fn takeover_preserves_terminal_roots_and_requires_child_terminals() {
        let uuid = |low_bits| Uuid {
            high_bits: 0,
            low_bits,
        };
        let offset = |index| {
            golem_common::model::durable_stream::StreamOffset::new(
                golem_common::model::oplog::OplogIndex::from_u64(index),
                0,
            )
            .as_bytes()
            .to_vec()
        };
        let environment = Some(EnvironmentId {
            value: Some(uuid(10)),
        });
        let mappings = (1..=4)
            .map(|id| DurableStreamMapping {
                transport_stream_id: id,
                role: StreamMappingRole::Output as i32,
                handle: Some(DurableStreamHandle {
                    format_version: 1,
                    stream_id: Some(uuid(id)),
                    producer_environment_id: environment,
                    producer: agent_id(),
                    expected_producer_fingerprint: Some(uuid(11)),
                    source_invocation: Some(StreamInvocationIdentity {
                        callee_environment_id: environment,
                        callee: agent_id(),
                        callee_fingerprint: Some(uuid(11)),
                        idempotency_key: key(),
                    }),
                    component_revision: Some(1),
                    element_schema_fingerprint: vec![5; 32],
                    ..Default::default()
                }),
                ..Default::default()
            })
            .collect::<Vec<_>>();
        let request = InvocationRequest {
            request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
                agent_id: agent_id(),
                idempotency_key: key(),
                environment_id: environment,
                attachment_id: Some(uuid(12)),
                attempt_id: Some(uuid(13)),
                expected_callee_fingerprint: Some(uuid(11)),
                expected_epoch: 1,
                operation: ResumeOperation::Takeover as i32,
                cursors: (1..=4)
                    .map(|id| StreamCursor {
                        stream_id: Some(uuid(id)),
                        last_observed_offset: Some(offset(1)),
                    })
                    .collect(),
                ..Default::default()
            })),
        };
        let decision = response(invocation_response::Response::Accepted(
            InvocationAccepted {
                agent_id: agent_id(),
                idempotency_key: key(),
                component_revision: Some(1),
                environment_id: environment,
                callee_fingerprint: Some(uuid(11)),
                attachment_id: Some(uuid(12)),
                attempt_id: Some(uuid(13)),
                epoch: 2,
                stream_mappings: mappings,
                terminal_cursor_stream_ids: vec![uuid(1), uuid(2)],
                ..Default::default()
            },
        ));
        for complete_children in [false, true] {
            let mut state = InvocationSessionState::default();
            state.validate_trusted_request(&request).unwrap();
            let state = Arc::new(tokio::sync::Mutex::new(state));
            let mut frames = vec![decision.clone(), result()];
            for id in 3..=4 {
                frames.push(response(invocation_response::Response::OutputItem(
                    OutputStreamItem {
                        transport_stream_id: id,
                        durable_stream_id: Some(uuid(id)),
                        durable_offset: offset(2),
                        epoch: 2,
                        producer_sequence: 1,
                        logical_item_count: 1,
                        value: Some(SchemaValue {
                            value: Some(schema_value::Value::U32Value(id as u32 * 100)),
                        }),
                        ..Default::default()
                    },
                )));
                if complete_children {
                    frames.push(response(invocation_response::Response::StreamEnd(
                        StreamEnd {
                            transport_stream_id: id,
                            durable_stream_id: Some(uuid(id)),
                            durable_offset: offset(3),
                            epoch: 2,
                            producer_sequence: 2,
                            direction: StreamDirection::Output as i32,
                            authored_by: StreamTerminalAuthor::Guest as i32,
                            outcome: Some(
                                golem_common::model::durable_stream::StreamTerminal::Finished
                                    .try_into()
                                    .unwrap(),
                            ),
                        },
                    )));
                }
            }
            frames.push(successful_completion());
            let inbound = stream::iter(frames.clone().into_iter().map(Ok::<_, Status>));
            let actual = validated_response_stream(inbound, state, None)
                .collect::<Vec<_>>()
                .await;
            if complete_children {
                assert_eq!(
                    actual.into_iter().collect::<Result<Vec<_>, _>>().unwrap(),
                    frames
                );
            } else {
                let error = actual.last().unwrap().as_ref().unwrap_err();
                assert_eq!(error.code(), tonic::Code::Internal);
                assert!(error.message().contains("before output streams terminated"));
            }
        }
    }

    #[test]
    async fn terminal_response_is_withheld_until_the_upstream_closes_cleanly() {
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        sender.send(Ok::<_, Status>(accepted())).await.unwrap();
        sender.send(Ok(result())).await.unwrap();
        sender.send(Ok(successful_completion())).await.unwrap();
        let mut responses = validated_response_stream(
            tokio_stream::wrappers::ReceiverStream::new(receiver),
            state_after_start(),
            None,
        );

        assert!(responses.next().await.unwrap().is_ok());
        assert!(responses.next().await.unwrap().is_ok());
        assert!(responses.next().now_or_never().is_none());

        drop(sender);
        assert!(matches!(
            responses.next().await.unwrap().unwrap().response,
            Some(invocation_response::Response::Finished(_))
        ));
        assert!(responses.next().await.is_none());
    }

    #[test]
    async fn response_error_after_terminal_suppresses_the_terminal() {
        let inbound = stream::iter([
            Ok::<_, Status>(accepted()),
            Ok(result()),
            Ok(successful_completion()),
            Err(Status::unavailable(
                "response transport failed after terminal",
            )),
        ]);
        let mut responses = validated_response_stream(inbound, state_after_start(), None);

        assert!(responses.next().await.unwrap().is_ok());
        assert!(responses.next().await.unwrap().is_ok());
        let error = responses.next().await.unwrap().unwrap_err();
        assert_eq!(error.code(), tonic::Code::Unavailable);
        assert!(error.message().contains("after terminal"));
        assert!(responses.next().await.is_none());
    }

    #[test]
    async fn repeated_response_terminal_is_a_protocol_status() {
        let inbound = stream::iter([
            Ok::<_, Status>(accepted()),
            Ok(result()),
            Ok(successful_completion()),
            Ok(successful_completion()),
        ]);
        let mut responses = validated_response_stream(inbound, state_after_start(), None);

        assert!(responses.next().await.unwrap().is_ok());
        assert!(responses.next().await.unwrap().is_ok());
        let error = responses.next().await.unwrap().unwrap_err();
        assert_eq!(error.code(), tonic::Code::Internal);
        assert!(error.message().contains("after completion"));
        assert!(responses.next().await.is_none());
    }
}

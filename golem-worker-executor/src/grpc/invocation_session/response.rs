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

use super::{
    FromSchema, InvocationFailure, InvocationFailureKind, InvocationRejected,
    InvocationRejectionReason, InvocationResponse, InvocationSessionCompletion, InvocationStart,
    OplogError, SchemaValueStream, SessionError, StreamSession, ToolInvocationOutput,
    WorkerExecutionError, WorkerExecutorError, decode_recursive_stream_value, invocation_response,
    invocation_session_completion, invocation_session_result,
};
use crate::model::LookupResult;
use crate::services::HasAll;
use crate::worker::Worker;
use crate::workerctx::WorkerCtx;
use golem_common::model::OwnedAgentId;
use golem_common::model::durable_stream::SessionFailure;

pub(super) async fn persisted_invocation_result(
    streams: &StreamSession,
    native_tool: bool,
) -> Result<
    Option<(
        invocation_session_result::Result,
        Vec<golem_api_grpc::proto::golem::worker::DurableStreamMapping>,
    )>,
    SessionError,
> {
    let Some(result) = streams.persisted_result().await? else {
        return Ok(None);
    };
    let mappings = result.proto_mappings();
    if native_tool {
        let value = decode_recursive_stream_value(result.value, |_, _| {
            Ok(SchemaValueStream::from_host_endpoint(()))
        })?;
        let output = ToolInvocationOutput::from_value(&value).map_err(|error| error.to_string())?;
        let public = match output.outcome {
            Ok(result) => golem_common::model::oplog::PublicExternalToolResult::Success(result),
            Err(error) => golem_common::model::oplog::PublicExternalToolResult::Failure(error),
        };
        Ok(Some((
            invocation_session_result::Result::ToolResult(public.try_into()?),
            Vec::new(),
        )))
    } else {
        Ok(Some((
            invocation_session_result::Result::MethodResult(result.value),
            mappings,
        )))
    }
}

/// Reads the committed invocation result and session terminal together.
///
/// The session commits its result before its successful terminal, so the terminal is read first:
/// a successful terminal seen by the first read guarantees that the second read sees the result.
pub(super) async fn persisted_result_and_finished(
    streams: &StreamSession,
    native_tool: bool,
) -> Result<
    (
        Option<(
            invocation_session_result::Result,
            Vec<golem_api_grpc::proto::golem::worker::DurableStreamMapping>,
        )>,
        Option<Result<(), SessionFailure>>,
    ),
    SessionError,
> {
    let finished = streams.persisted_finished().await?;
    let result = persisted_invocation_result(streams, native_tool).await?;
    Ok((result, finished))
}

pub(super) async fn send_attachment_revocation(
    responses: &super::InvocationSessionSender,
    revocation: Result<(), SessionError>,
) {
    match revocation {
        Ok(()) => {
            let _ = responses
                .send(InvocationResponse {
                    response: Some(invocation_response::Response::AttachmentRevoked(
                        golem_api_grpc::proto::golem::worker::AttachmentRevoked {
                            details: "the durable attachment was fenced by a later epoch"
                                .to_string(),
                        },
                    )),
                })
                .await;
        }
        Err(error) => send_protocol_failure(responses, error).await,
    }
}

async fn lookup_session_invocation_result<
    Ctx: WorkerCtx,
    D: HasAll<Ctx> + Clone + Send + Sync + 'static,
>(
    deps: &D,
    streams: &StreamSession,
) -> Result<LookupResult, WorkerExecutorError> {
    let key = streams.session_key();
    let (worker, _lease) = Worker::<Ctx>::get_exact_existing_suspended_for_response(
        deps,
        &OwnedAgentId::new(key.callee_environment_id, &key.callee),
        Some(key.callee_fingerprint),
    )
    .await?;
    worker.lookup_invocation_result(&key.idempotency_key).await
}

pub(super) async fn session_failure_cause<
    Ctx: WorkerCtx,
    D: HasAll<Ctx> + Clone + Send + Sync + 'static,
>(
    deps: &D,
    streams: &StreamSession,
    error: &WorkerExecutorError,
) -> SessionFailure {
    if let WorkerExecutorError::Interrupted { kind } = error {
        return SessionFailure::Interrupted(*kind);
    }
    match lookup_session_invocation_result::<Ctx, _>(deps, streams).await {
        Ok(LookupResult::Complete(Err(_))) => SessionFailure::Invocation,
        _ => SessionFailure::Protocol(error.to_string()),
    }
}

pub(super) async fn session_failure_error<
    Ctx: WorkerCtx,
    D: HasAll<Ctx> + Clone + Send + Sync + 'static,
>(
    deps: &D,
    streams: &StreamSession,
    failure: SessionFailure,
) -> WorkerExecutorError {
    match failure {
        SessionFailure::Invocation => {
            match lookup_session_invocation_result::<Ctx, _>(deps, streams).await {
                Ok(LookupResult::Complete(Err(error))) | Err(error) => error,
                _ => WorkerExecutorError::runtime(
                    "session failed without a recorded invocation failure",
                ),
            }
        }
        SessionFailure::Interrupted(kind) => kind.into(),
        SessionFailure::Protocol(details) => WorkerExecutorError::runtime(details),
    }
}

pub(super) async fn send_resumed_finished<
    Ctx: WorkerCtx,
    D: HasAll<Ctx> + Clone + Send + Sync + 'static,
>(
    deps: &D,
    responses: &super::InvocationSessionSender,
    streams: &StreamSession,
    result: Result<(), SessionFailure>,
) {
    let outcome = match result {
        Ok(()) => invocation_session_completion::Outcome::Success(
            golem_schema::proto::golem::common::Empty {},
        ),
        Err(SessionFailure::Protocol(message)) => {
            invocation_session_completion::Outcome::Failure(InvocationFailure {
                kind: InvocationFailureKind::Protocol as i32,
                code: "persisted-invocation-failure".to_string(),
                message,
                worker_error: None,
            })
        }
        Err(failure) => invocation_session_completion::Outcome::Failure(InvocationFailure {
            kind: InvocationFailureKind::Execution as i32,
            code: "persisted-invocation-failure".to_string(),
            message: session_failure_error::<Ctx, D>(deps, streams, failure)
                .await
                .to_string(),
            worker_error: None,
        }),
    };
    let _ = responses
        .send(InvocationResponse {
            response: Some(invocation_response::Response::Finished(
                InvocationSessionCompletion {
                    outcome: Some(outcome),
                },
            )),
        })
        .await;
}

pub(super) fn pre_acceptance_rejection_reason(
    error: &WorkerExecutorError,
) -> InvocationRejectionReason {
    match error {
        WorkerExecutorError::CreateIdempotencyKeyConflict { .. } => {
            InvocationRejectionReason::IdempotencyConflict
        }
        WorkerExecutorError::InvalidRequest { details } => {
            if details.starts_with("IdempotencyConflict:") {
                InvocationRejectionReason::IdempotencyConflict
            } else if details.starts_with("AttemptConflict:") {
                InvocationRejectionReason::AttemptConflict
            } else if details.starts_with("ResourceExhausted:") {
                InvocationRejectionReason::ResourceExhausted
            } else if details.starts_with("StaleEpoch:") {
                InvocationRejectionReason::StaleEpoch
            } else if details.starts_with("InvalidEpoch:") {
                InvocationRejectionReason::InvalidEpoch
            } else if details.starts_with("InvalidAttachmentState:") {
                InvocationRejectionReason::InvalidAttachmentState
            } else if details.starts_with("Unauthorized:") {
                InvocationRejectionReason::Unauthorized
            } else if details.starts_with("NotFound:") {
                InvocationRejectionReason::NotFound
            } else {
                InvocationRejectionReason::Validation
            }
        }
        WorkerExecutorError::ParamTypeMismatch { .. }
        | WorkerExecutorError::NoValueInMessage
        | WorkerExecutorError::ValueMismatch { .. }
        | WorkerExecutorError::InvocationCancelled => InvocationRejectionReason::Validation,
        WorkerExecutorError::AgentNotFound { .. }
        | WorkerExecutorError::ComponentNotFound { .. }
        | WorkerExecutorError::PromiseNotFound { .. } => InvocationRejectionReason::NotFound,
        WorkerExecutorError::InvalidAccount => InvocationRejectionReason::Unauthorized,
        WorkerExecutorError::PendingBoundFull { .. } => InvocationRejectionReason::PendingBoundFull,
        WorkerExecutorError::ReentrantCall { .. } => InvocationRejectionReason::ReentrantCall,
        WorkerExecutorError::DeploymentRevisionMismatch { .. } => {
            InvocationRejectionReason::DeploymentRevisionMismatch
        }
        WorkerExecutorError::ToolProvisionsFiles { .. } => {
            InvocationRejectionReason::ToolProvisionsFiles
        }
        _ => InvocationRejectionReason::Internal,
    }
}

pub(super) async fn send_unvalidated_rejection(
    responses: &super::InvocationSessionSender,
    reason: InvocationRejectionReason,
    error: String,
    idempotency_key: Option<golem_schema::proto::golem::common::Uuid>,
    agent_id: Option<golem_api_grpc::proto::golem::worker::AgentId>,
    worker_error: Option<WorkerExecutionError>,
) {
    let _ = responses
        .send(InvocationResponse {
            response: Some(invocation_response::Response::Rejected(
                InvocationRejected {
                    reason: reason as i32,
                    error,
                    idempotency_key,
                    agent_id,
                    component_revision: None,
                    worker_error,
                },
            )),
        })
        .await;
}

pub(super) async fn send_rejection(
    responses: &super::InvocationSessionSender,
    reason: InvocationRejectionReason,
    error: String,
    start: &InvocationStart,
) {
    send_rejection_with_worker_error(responses, reason, error, None, start).await;
}

pub(super) async fn send_rejection_with_worker_error(
    responses: &super::InvocationSessionSender,
    reason: InvocationRejectionReason,
    error: String,
    worker_error: Option<WorkerExecutionError>,
    start: &InvocationStart,
) {
    let _ = responses
        .send(InvocationResponse {
            response: Some(invocation_response::Response::Rejected(start_rejection(
                reason,
                error,
                worker_error,
                start,
            ))),
        })
        .await;
}

/// The rejection of a start. Only a lookup names the final invocation ID, because an ordinary
/// start has not got one yet.
fn start_rejection(
    reason: InvocationRejectionReason,
    error: String,
    worker_error: Option<WorkerExecutionError>,
    start: &InvocationStart,
) -> InvocationRejected {
    InvocationRejected {
        reason: reason as i32,
        error,
        idempotency_key: (start.mode
            == golem_api_grpc::proto::golem::worker::AgentInvocationMode::Lookup as i32)
            .then(|| {
                start
                    .idempotency_key
                    .as_ref()?
                    .value
                    .parse::<golem_common::model::InvocationId>()
                    .ok()
                    .map(Into::into)
            })
            .flatten(),
        agent_id: super::request::start_agent_id(start),
        component_revision: None,
        worker_error,
    }
}

async fn send_failure(
    responses: &super::InvocationSessionSender,
    kind: InvocationFailureKind,
    code: &str,
    message: String,
    worker_error: Option<WorkerExecutionError>,
) {
    tracing::warn!(
        kind = ?kind,
        code,
        message = %message,
        worker_error = ?worker_error,
        "Invocation session finished with failure"
    );
    let _ = responses
        .send(InvocationResponse {
            response: Some(invocation_response::Response::Finished(
                InvocationSessionCompletion {
                    outcome: Some(invocation_session_completion::Outcome::Failure(
                        InvocationFailure {
                            kind: kind as i32,
                            code: code.to_string(),
                            message,
                            worker_error,
                        },
                    )),
                },
            )),
        })
        .await;
}

/// The worker error a session rejection carries for `error`. A refused write is rejected as the
/// worker error it is, which the worker service reads as a routing miss; an unreadable oplog is
/// rejected as the failure of its agent.
pub(super) fn rejection_worker_error(error: &SessionError) -> Option<WorkerExecutionError> {
    match error {
        SessionError::Fenced(fence) => {
            Some(WorkerExecutorError::from(OplogError::Fenced(fence.clone())).into())
        }
        SessionError::Unreadable(unreadable) => {
            Some(WorkerExecutorError::from(unreadable.clone()).into())
        }
        error @ (SessionError::IncompleteOutput(_) | SessionError::RecoveryRequired) => Some(
            error
                .clone()
                .into_worker_executor_error(WorkerExecutorError::runtime)
                .into(),
        ),
        SessionError::Failed(_) => None,
    }
}

/// A protocol failure finishes the session. Infrastructure failures abort the attachment:
/// its poisoned producer cannot certify the stream terminals required by `Finished`.
pub(super) async fn send_protocol_failure(
    responses: &super::InvocationSessionSender,
    error: impl Into<SessionError>,
) {
    match error.into() {
        SessionError::Fenced(fence) => {
            send_worker_failure(
                responses,
                WorkerExecutorError::from(OplogError::Fenced(fence)),
            )
            .await
        }
        SessionError::Unreadable(unreadable) => {
            send_worker_failure(responses, WorkerExecutorError::from(unreadable)).await
        }
        error @ (SessionError::IncompleteOutput(_) | SessionError::RecoveryRequired) => {
            send_worker_failure(
                responses,
                error.into_worker_executor_error(WorkerExecutorError::runtime),
            )
            .await
        }
        SessionError::Failed(details) => {
            send_failure(
                responses,
                InvocationFailureKind::Protocol,
                "protocol",
                details,
                None,
            )
            .await
        }
    }
}

/// The answer to a failure while preparing an attachment, before it is ready. A request that the
/// executor has not decided yet gets `rejection`. An attachment that a queued `Accepted` already
/// announced is aborted with the cause: the invocation stays accepted, and a resume reads its
/// outcome, so the failure is neither a rejection nor a completion.
fn preparation_failure(
    queued_accepted: bool,
    error: WorkerExecutorError,
    rejection: InvocationRejected,
) -> Result<InvocationResponse, tonic::Status> {
    if queued_accepted {
        Err(worker_failure_status(error))
    } else {
        Ok(InvocationResponse {
            response: Some(invocation_response::Response::Rejected(rejection)),
        })
    }
}

/// The answer to a failed input read while a start prepares its attachment.
pub fn start_preparation_failure(
    queued_accepted: bool,
    error: SessionError,
    start: &InvocationStart,
) -> Result<InvocationResponse, tonic::Status> {
    let rejection = start_rejection(
        InvocationRejectionReason::Internal,
        error.to_string(),
        rejection_worker_error(&error),
        start,
    );
    preparation_failure(
        queued_accepted,
        error.into_worker_executor_error(WorkerExecutorError::runtime),
        rejection,
    )
}

/// The idempotency key and agent ID that a resume requested, which its rejection echoes.
pub type ResumeIdentity = (
    Option<golem_schema::proto::golem::common::Uuid>,
    Option<golem_api_grpc::proto::golem::worker::AgentId>,
);

/// The keyed rejection of a resume that failed before the executor decided.
pub fn resume_rejection(
    error: WorkerExecutorError,
    (idempotency_key, agent_id): ResumeIdentity,
) -> InvocationRejected {
    InvocationRejected {
        reason: pre_acceptance_rejection_reason(&error) as i32,
        error: error.to_string(),
        idempotency_key,
        agent_id,
        component_revision: None,
        worker_error: Some(error.into()),
    }
}

/// The answer to a failure while a resume prepares its attachment.
pub fn resume_preparation_failure(
    queued_accepted: bool,
    error: WorkerExecutorError,
    identity: ResumeIdentity,
) -> Result<InvocationResponse, tonic::Status> {
    let rejection = resume_rejection(error.clone(), identity);
    preparation_failure(queued_accepted, error, rejection)
}

/// Ends the attachment unless its durable authority still holds it, and returns whether it ended.
/// A later epoch or a detach fences the attachment, which sends `AttachmentRevoked` with
/// `details`. A failed authority read, such as an unreadable oplog, is no replacement: it aborts
/// the attachment with the typed cause.
pub async fn end_unless_current_attachment(
    responses: &super::InvocationSessionSender,
    streams: &StreamSession,
    details: &str,
) -> bool {
    match streams.ensure_current_attachment().await {
        Ok(()) => false,
        Err(error) if error.starts_with("StaleEpoch:") => {
            let _ = responses
                .send(InvocationResponse {
                    response: Some(invocation_response::Response::AttachmentRevoked(
                        golem_api_grpc::proto::golem::worker::AttachmentRevoked {
                            details: details.to_string(),
                        },
                    )),
                })
                .await;
            true
        }
        Err(error) => {
            abort_worker_failure(
                responses,
                error.into_worker_executor_error(WorkerExecutorError::runtime),
            )
            .await;
            true
        }
    }
}

/// Sends a decided answer, or aborts the attachment with its status.
pub async fn send_or_abort(
    responses: &super::InvocationSessionSender,
    answer: Result<InvocationResponse, tonic::Status>,
) {
    match answer {
        Ok(response) => {
            let _ = responses.send(response).await;
        }
        Err(status) => responses.abort(status).await,
    }
}

fn worker_failure_status(error: WorkerExecutorError) -> tonic::Status {
    use prost::Message;
    let status: tonic::Status = error.clone().into();
    let details = WorkerExecutionError::from(error).encode_to_vec();
    tonic::Status::with_details(status.code(), status.message(), details.into())
}

pub async fn abort_worker_failure(
    responses: &super::InvocationSessionSender,
    error: WorkerExecutorError,
) {
    responses.abort(worker_failure_status(error)).await;
}

pub(super) async fn send_worker_failure(
    responses: &super::InvocationSessionSender,
    error: WorkerExecutorError,
) {
    if matches!(
        error,
        WorkerExecutorError::ShardingNotReady
            | WorkerExecutorError::OplogFenced { .. }
            | WorkerExecutorError::OplogFailed { .. }
            | WorkerExecutorError::RecoveryRequired { .. }
    ) {
        abort_worker_failure(responses, error).await;
        return;
    }
    let message = error.to_string();
    send_failure(
        responses,
        InvocationFailureKind::Execution,
        "worker-execution",
        message,
        Some(error.into()),
    )
    .await;
}

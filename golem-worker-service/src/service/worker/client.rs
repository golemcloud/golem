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

use super::WorkerResult;
use super::{
    AcceptedInvocation, AgentCall, AllExecutors, CallWorkerExecutorError, HasWorkerExecutorClients,
    RandomExecutor, ResponseMapResult, RoutedTarget, RoutingLogic, WorkerServiceError,
    WorkerStream,
};
use crate::service::auth::AuthServiceError;
use async_trait::async_trait;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use golem_api_grpc::invocation_session_protocol::InvocationSessionState;
use golem_api_grpc::proto::golem::worker::invocation_request;
use golem_api_grpc::proto::golem::worker::invocation_response;
use golem_api_grpc::proto::golem::worker::invocation_session_completion;
use golem_api_grpc::proto::golem::worker::invocation_session_result;
use golem_api_grpc::proto::golem::worker::{
    InvocationAccepted, InvocationContext, InvocationFailure, InvocationFailureKind,
    InvocationRejected, InvocationRejectionReason, InvocationRequest, InvocationResponse,
    InvocationSessionResult, InvocationStart, LogEvent,
};
use golem_api_grpc::proto::golem::workerexecutor;
use golem_api_grpc::proto::golem::workerexecutor::v1::worker_executor_client::WorkerExecutorClient;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    ActivatePluginRequest, CancelInvocationRequest, CompletePromiseRequest, ConnectWorkerRequest,
    CreateStreamSessionRequest, CreateStreamSessionSuccess, CreateWorkerRequest,
    DeactivatePluginRequest, DeliverCardTransferRequest, DurableStreamAttachmentControlRequest,
    DurableStreamSegmentReadRequest, ExportStreamControlResult, ForkWorkerRequest,
    InterruptWorkerRequest, ProcessOplogEntriesRequest, ReadStreamSlotRequest,
    ReadStreamSlotSuccess, ResolveRevertLastInvocationsRequest, ResumeWorkerRequest,
    RevertWorkerRequest, SearchOplogResponse, SimulateCrashRequest, UpdateWorkerRequest,
};
use golem_common::model::RetryConfig;
use golem_common::model::account::{AccountEmail, AccountId};
use golem_common::model::agent::AgentConfigEntryDto;
use golem_common::model::agent::AgentMode;
use golem_common::model::agent::AgentUpdateMode;
use golem_common::model::agent::InvocationFreshnessDisposition;
use golem_common::model::agent::{AgentMetadataDto, ResolvedRevert, RevertWorkerTarget};
use golem_common::model::caller::{Caller, ClaimVisibility};
use golem_common::model::card::{CardId, StoredCard};
use golem_common::model::component::{
    CanonicalFilePath, ComponentId, ComponentRevision, PluginPriority,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::filesystem::{
    FILE_READ_CHUNK_SIZE, FileByteSelection, FileReadError, FileReadExtent, FileReadHead,
    FileReadMode, FileReadSource, validate_file_read_path,
};
use golem_common::model::oplog::{
    OplogCursor, OplogIndex, OplogRevisionScan, OplogScan, OplogScanAllowance,
    PublicOplogEntryRead, PublicOplogEntryWithIndex, PublicOplogPageEntry,
};
use golem_common::model::type_id::TypeId;
use golem_common::model::{
    AgentFilter, AgentFingerprint, AgentId, AgentStatus, FilterComparator, IdempotencyKey,
    IdempotencyScope, InvocationRequestKey, PageScanGrant, PageScanRequest, PromiseId, ScanCursor,
};
use golem_common::model::{
    AgentInvocationOutput, AgentInvocationResult, BackgroundFailure, InvocationStatus,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::grpc::client::MultiTargetGrpcClient;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::{ComponentFileSystemNode, FileReadResponse, GetOplogResponse};
use golem_service_base::service::routing_table::{HasRoutingTableService, RoutingTableService};
use golem_service_support::cache::{
    BackgroundEvictionMode, Cache, FullCacheEvictionMode, SimpleCache,
};
use std::pin::Pin;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio::sync::{Semaphore, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::Channel;
use tonic::{Code, Status};
use tonic_tracing_opentelemetry::middleware::client::OtelGrpcService;

fn freshness_disposition_for_dispatch(
    requested: InvocationFreshnessDisposition,
    first_dispatch: &AtomicBool,
) -> InvocationFreshnessDisposition {
    if requested == InvocationFreshnessDisposition::KnownFresh
        && first_dispatch.swap(false, Ordering::AcqRel)
    {
        InvocationFreshnessDisposition::KnownFresh
    } else {
        InvocationFreshnessDisposition::MayExist
    }
}

/// The range and the scan allowance of an oplog range read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OplogRangeRead {
    /// The last oplog index of the range, inclusive.
    pub to: OplogIndex,
    /// The allowance that the read may still spend; without it, the executor applies its
    /// configured allowance.
    pub allowance: Option<OplogScanAllowance>,
}

fn decode_file_read_error(value: i32) -> FileReadError {
    FileReadError::try_from(value).unwrap_or(FileReadError::InvalidResponse)
}

async fn decode_file_read_response(
    stream: impl Stream<Item = Result<workerexecutor::v1::GetFileContentsResponse, Status>>
    + Send
    + Unpin
    + 'static,
    selection: FileByteSelection,
) -> WorkerResult<FileReadResponse> {
    use workerexecutor::v1::get_file_contents_response::Result as Frame;
    let (first, stream) = stream.into_future().await;
    let first = first
        .ok_or(WorkerServiceError::FileRead(FileReadError::InvalidResponse))?
        .map_err(|_| WorkerServiceError::FileRead(FileReadError::Lifecycle))?;
    let (head, source) = match first.result {
        Some(Frame::Failure(error)) => {
            return Err(WorkerExecutorError::try_from(error)
                .map_err(|_| WorkerServiceError::FileRead(FileReadError::InvalidResponse))?
                .into());
        }
        Some(Frame::ReadFailure(error)) => {
            return Err(WorkerServiceError::FileRead(decode_file_read_error(error)));
        }
        Some(Frame::Header(head)) => {
            let source = head
                .source
                .ok_or(FileReadError::InvalidResponse)
                .and_then(FileReadSource::try_from)
                .map_err(WorkerServiceError::FileRead)?;
            (
                FileReadHead::try_from(head).map_err(WorkerServiceError::FileRead)?,
                source,
            )
        }
        _ => return Err(WorkerServiceError::FileRead(FileReadError::InvalidResponse)),
    };
    if let FileReadHead::File(metadata) = &head {
        metadata
            .validate_for(selection)
            .map_err(WorkerServiceError::FileRead)?;
    }
    let expected = match &head {
        FileReadHead::File(metadata) => match metadata.selection {
            FileReadExtent::Selected { length, .. } => length,
            FileReadExtent::Unsatisfiable => 0,
        },
        _ => 0,
    };
    let body = futures::stream::unfold(Some((stream, 0u64)), move |state| async move {
        let (mut stream, read) = state?;
        let terminal = |error| Some((Err(error), None));
        match stream.next().await {
            None if read == expected => None,
            None => terminal(FileReadError::InvalidResponse),
            Some(Err(_)) => terminal(FileReadError::Lifecycle),
            Some(Ok(response)) => match response.result {
                Some(Frame::Success(bytes)) => {
                    let length = bytes.len() as u64;
                    if length == 0
                        || bytes.len() > FILE_READ_CHUNK_SIZE
                        || read
                            .checked_add(length)
                            .is_none_or(|total| total > expected)
                    {
                        terminal(FileReadError::InvalidResponse)
                    } else {
                        Some((Ok(Bytes::from(bytes)), Some((stream, read + length))))
                    }
                }
                Some(Frame::ReadFailure(error)) => terminal(decode_file_read_error(error)),
                _ => terminal(FileReadError::InvalidResponse),
            },
        }
    });
    Ok(FileReadResponse {
        head,
        source,
        body: Box::pin(body),
    })
}

/// One call of an agent listing: the cursor of the next call, the listed agents, and, for a call
/// of a listing page, what the executor granted it.
#[derive(Debug, Clone, PartialEq)]
pub struct FoundAgents<T> {
    pub cursor: Option<ScanCursor>,
    pub agents: Vec<T>,
    pub page_scan: Option<PageScanGrant>,
}

/// A call of a listing page with no keys or no time to spend cannot make progress.
fn validate_page_scan(page_scan: Option<PageScanRequest>) -> Result<(), WorkerExecutorError> {
    match page_scan {
        Some(page_scan) if page_scan.keys == 0 || page_scan.millis == 0 => {
            Err(WorkerExecutorError::invalid_request(
                "The keys and the millis of a page scan must be at least 1",
            ))
        }
        _ => Ok(()),
    }
}

fn validate_agent_enumeration_count(count: u64) -> Result<(), WorkerExecutorError> {
    if count == 0 || count > i64::MAX as u64 {
        Err(WorkerExecutorError::invalid_request(format!(
            "Agent enumeration count must be between 1 and {}",
            i64::MAX
        )))
    } else {
        Ok(())
    }
}

pub type InvocationRequestStream = Pin<Box<dyn Stream<Item = InvocationRequest> + Send + 'static>>;
pub type InvocationResponseStream =
    Pin<Box<dyn Stream<Item = Result<InvocationResponse, Status>> + Send + 'static>>;
/// One dispatch of an invocation session's opening frame, read up to the executor's decision.
#[derive(Debug)]
struct SessionDispatch {
    decision: Option<InvocationResponse>,
    responses: tonic::Streaming<InvocationResponse>,
    /// Feeds the executor the rest of the caller's request stream. Nothing is sent on it before
    /// the executor accepts, and a dispatch that is not accepted drops it unused.
    tail: mpsc::Sender<InvocationRequest>,
}

impl SessionDispatch {
    fn routing_miss(&self) -> Option<WorkerExecutorError> {
        match &self.decision {
            Some(InvocationResponse {
                response: Some(invocation_response::Response::Rejected(rejected)),
            }) => routing_miss_error(rejected),
            _ => None,
        }
    }

    fn accepted(&self) -> bool {
        matches!(
            self.decision,
            Some(InvocationResponse {
                response: Some(invocation_response::Response::Accepted(_)),
            })
        )
    }
}

async fn dispatch_invocation_session(
    client: &mut WorkerExecutorClient<OtelGrpcService<Channel>>,
    first: InvocationRequest,
) -> Result<SessionDispatch, Status> {
    let (tail, receiver) = mpsc::channel(1);
    let mut responses = client
        .invoke_agent_session(
            futures::stream::once(std::future::ready(first)).chain(ReceiverStream::new(receiver)),
        )
        .await?
        .into_inner();
    // `tail` stays open while the decision is awaited: an executor rejects a request stream that
    // closes before acceptance as a protocol violation.
    let decision = responses.message().await?;
    Ok(SessionDispatch {
        decision,
        responses,
        tail,
    })
}

#[derive(Debug)]
enum OneShotInvocationSessionResult {
    Success(Box<AgentInvocationOutput>),
    Accepted(AcceptedInvocation),
    Rejected(InvocationRejected),
    Failure(WorkerExecutorError),
    ProtocolFailure(String),
}

#[derive(Debug)]
pub enum OneShotInvocationOutput {
    Completed(Box<AgentInvocationOutput>),
    Accepted(AcceptedInvocation),
}

fn protocol_failure(details: impl Into<String>) -> OneShotInvocationSessionResult {
    OneShotInvocationSessionResult::ProtocolFailure(details.into())
}

/// The executor error a rejection carries when the request reached an executor that does not
/// own the agent's shard: a stale route, a lapsed lease, or an oplog with a new owner. Not a
/// refusal of the invocation - the caller retries it on the shard's owner after refreshing its
/// routing table - which is why it is read off the typed error rather than
/// [`decode_invocation_rejection`], whose result is a service error nothing retries.
fn routing_miss_error(rejected: &InvocationRejected) -> Option<WorkerExecutorError> {
    if rejected.reason != InvocationRejectionReason::Internal as i32 {
        return None;
    }
    let error: WorkerExecutorError = rejected.worker_error.clone()?.try_into().ok()?;
    // A fenced oplog crosses the wire as `ShardingNotReady`.
    matches!(
        error,
        WorkerExecutorError::InvalidShardId { .. } | WorkerExecutorError::ShardingNotReady
    )
    .then_some(error)
}

fn protocol_executor_error(details: impl Into<String>) -> WorkerExecutorError {
    WorkerExecutorError::Unknown {
        details: details.into(),
    }
}

fn decode_invocation_rejection(rejected: InvocationRejected) -> WorkerServiceError {
    match InvocationRejectionReason::try_from(rejected.reason) {
        Ok(InvocationRejectionReason::NotFound) => rejected
            .agent_id
            .map(TryInto::try_into)
            .transpose()
            .map_err(WorkerServiceError::TypeChecker)
            .and_then(|agent_id| match agent_id {
                Some(agent_id) => Ok(WorkerServiceError::AgentNotFound(agent_id)),
                // A key target has no agent ID in the rejection; its typed error names the
                // agent that was not found.
                None => rejected
                    .worker_error
                    .clone()
                    .and_then(|error| WorkerExecutorError::try_from(error).ok())
                    .map(WorkerServiceError::GolemError)
                    .ok_or_else(|| WorkerServiceError::Internal(rejected.error.clone())),
            })
            .unwrap_or_else(|error| error),
        Ok(InvocationRejectionReason::Unauthorized) => {
            WorkerServiceError::AuthError(AuthServiceError::CouldNotAuthenticate)
        }
        Ok(
            InvocationRejectionReason::Internal | InvocationRejectionReason::IdempotencyConflict,
        ) => match rejected.worker_error {
            Some(worker_error) => worker_error
                .try_into()
                .map(WorkerServiceError::GolemError)
                .unwrap_or_else(|error| {
                    WorkerServiceError::Internal(format!(
                        "failed to decode worker execution error: {error}"
                    ))
                }),
            None if rejected.reason() == InvocationRejectionReason::IdempotencyConflict => {
                WorkerServiceError::GolemError(WorkerExecutorError::invalid_request(format!(
                    "IdempotencyConflict: {}",
                    rejected.error
                )))
            }
            None => WorkerServiceError::Internal(rejected.error),
        },
        _ => WorkerServiceError::TypeChecker(rejected.error),
    }
}

/// An executor aborts a session with a status when the session cannot finish, as when it lost
/// the agent's shard. The status carries the typed worker error, and the session fails with it,
/// so routing retries a routing miss on the shard's owner. A status without one stays a
/// transport error.
fn aborted_session_outcome(status: Status) -> Result<OneShotInvocationSessionResult, Status> {
    match WorkerExecutorError::from_status_details(&status) {
        Some(error) => Ok(OneShotInvocationSessionResult::Failure(error)),
        None => Err(status),
    }
}

fn decode_invocation_failure(failure: InvocationFailure) -> WorkerExecutorError {
    if failure.kind == InvocationFailureKind::Protocol as i32 {
        protocol_executor_error(failure.message)
    } else if let Some(worker_error) = failure.worker_error {
        worker_error
            .try_into()
            .unwrap_or_else(|error| WorkerExecutorError::Unknown {
                details: format!("failed to decode worker execution error: {error}"),
            })
    } else {
        WorkerExecutorError::Unknown {
            details: failure.message,
        }
    }
}

fn decode_invocation_result(
    wire: InvocationSessionResult,
) -> Result<AgentInvocationOutput, String> {
    let result = match wire.result.ok_or("invocation result has no payload")? {
        invocation_session_result::Result::MethodResult(value) => {
            AgentInvocationResult::AgentMethod {
                output: value.try_into()?,
            }
        }
        invocation_session_result::Result::NoResult(_) => {
            AgentInvocationResult::AgentInitialization
        }
        invocation_session_result::Result::ToolResult(result) => {
            let result: golem_common::model::oplog::PublicExternalToolResult = result.try_into()?;
            AgentInvocationResult::ExternalTool {
                result: match result {
                    golem_common::model::oplog::PublicExternalToolResult::Success(result) => {
                        Ok(result)
                    }
                    golem_common::model::oplog::PublicExternalToolResult::Failure(error) => {
                        Err(error)
                    }
                },
            }
        }
    };
    let background_failure = wire
        .background_failure
        .map(|failure| {
            let error = WorkerExecutorError::try_from(failure)?;
            BackgroundFailure::try_from(error)
                .map_err(|error| format!("unexpected background failure: {error}"))
        })
        .transpose()?;
    let invocation_status = wire.status.and_then(|status| {
        golem_api_grpc::proto::golem::worker::InvocationStatus::try_from(status)
            .ok()
            .map(InvocationStatus::from)
    });
    Ok(AgentInvocationOutput {
        result,
        consumed_fuel: wire.fuel_consumed,
        invocation_status,
        component_revision: wire
            .component_revision
            .map(ComponentRevision::new)
            .transpose()
            .map_err(|error| error.to_string())?,
        agent_id: wire.agent_id.map(TryInto::try_into).transpose()?,
        idempotency_key: wire.idempotency_key.map(Into::into),
        oplog_index: wire.oplog_index.map(OplogIndex::from_u64),
        agent_fingerprint: wire
            .agent_fingerprint
            .map(|uuid| AgentFingerprint(uuid.into())),
        background_failure,
    })
}

async fn run_one_shot_invocation_session(
    client: &mut WorkerExecutorClient<OtelGrpcService<Channel>>,
    start: InvocationStart,
    accepted: &OnceLock<AcceptedInvocation>,
    result_wait: Option<std::time::Duration>,
    accepted_at: &tokio::sync::watch::Sender<Option<tokio::time::Instant>>,
) -> Result<OneShotInvocationSessionResult, Status> {
    let (requests, receiver) = mpsc::channel(1);
    let environment_id = start.environment_id;
    let request = InvocationRequest {
        request: Some(invocation_request::Request::Start(start)),
    };
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&request)
        .map_err(Status::invalid_argument)?;
    requests
        .send(request)
        .await
        .map_err(|_| Status::unavailable("invocation session request ended before start"))?;
    let responses = client
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    collect_one_shot_invocation_session(
        responses,
        state,
        accepted,
        environment_id,
        result_wait,
        accepted_at,
    )
    .await
}

fn remember_acceptance(
    accepted: &OnceLock<AcceptedInvocation>,
    identity: InvocationAccepted,
    environment_id: Option<golem_api_grpc::proto::golem::common::EnvironmentId>,
) -> Result<(), String> {
    let identity = AcceptedInvocation {
        id: golem_common::model::OwnedInvocationId::new(
            golem_common::model::AgentId::try_from(
                identity.agent_id.ok_or("acceptance has no agent ID")?,
            )?,
            identity
                .idempotency_key
                .ok_or("acceptance has no invocation ID")?
                .into(),
        ),
        environment_id: identity
            .environment_id
            .or(environment_id)
            .ok_or("acceptance has no environment ID")?
            .try_into()?,
    };
    if accepted.get_or_init(|| identity.clone()) != &identity {
        return Err("invocation identity changed between dispatch attempts".into());
    }
    Ok(())
}

fn accepted_invocation_error(
    error: WorkerServiceError,
    accepted: &OnceLock<AcceptedInvocation>,
) -> WorkerServiceError {
    match accepted.get() {
        Some(accepted) => WorkerServiceError::AcceptedInvocation {
            accepted: accepted.clone(),
            source: Box::new(error),
        },
        None => error,
    }
}

async fn collect_one_shot_invocation_session<S>(
    mut responses: S,
    mut state: InvocationSessionState,
    accepted: &OnceLock<AcceptedInvocation>,
    environment_id: Option<golem_api_grpc::proto::golem::common::EnvironmentId>,
    result_wait: Option<std::time::Duration>,
    accepted_at: &tokio::sync::watch::Sender<Option<tokio::time::Instant>>,
) -> Result<OneShotInvocationSessionResult, Status>
where
    S: Stream<Item = Result<InvocationResponse, Status>> + Unpin,
{
    let mut result = None;
    let mut terminal_outcome = None;
    let mut deadline = None;

    loop {
        let response = match deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, responses.next()).await {
                Ok(response) => response,
                Err(_) => {
                    return Ok(OneShotInvocationSessionResult::Accepted(
                        accepted
                            .get()
                            .expect("deadline starts after acceptance")
                            .clone(),
                    ));
                }
            },
            None => responses.next().await,
        };
        let Some(response) = response else { break };
        let response = match response {
            Ok(response) => response,
            Err(status) => return aborted_session_outcome(status),
        };
        if let Err(details) = state.validate_response(&response) {
            return Ok(protocol_failure(details));
        }
        match response.response {
            Some(invocation_response::Response::Accepted(identity)) => {
                if let Err(details) = remember_acceptance(accepted, identity, environment_id) {
                    return Ok(protocol_failure(details));
                }
                accepted_at.send_if_modified(|first| {
                    if first.is_none() {
                        *first = Some(tokio::time::Instant::now());
                        true
                    } else {
                        false
                    }
                });
                deadline = result_wait.map(|wait| accepted_at.borrow().unwrap() + wait);
            }
            Some(invocation_response::Response::Ready(_)) => {}
            Some(invocation_response::Response::Rejected(rejected)) => {
                terminal_outcome = Some(Ok(OneShotInvocationSessionResult::Rejected(rejected)));
            }
            Some(invocation_response::Response::Result(invocation_result)) => {
                result = match decode_invocation_result(invocation_result) {
                    Ok(result) => Some(result),
                    Err(details) => return Ok(protocol_failure(details)),
                };
            }
            Some(invocation_response::Response::Finished(finished)) => {
                terminal_outcome = Some(match finished.outcome {
                    Some(invocation_session_completion::Outcome::Success(_)) => result
                        .take()
                        .map(Box::new)
                        .map(OneShotInvocationSessionResult::Success)
                        .ok_or_else(|| Status::internal("invocation completed without a result")),
                    Some(invocation_session_completion::Outcome::Failure(failure)) => {
                        if failure.kind == InvocationFailureKind::Transport as i32 {
                            Err(Status::unavailable(failure.message))
                        } else {
                            Ok(OneShotInvocationSessionResult::Failure(
                                decode_invocation_failure(failure),
                            ))
                        }
                    }
                    None => Ok(protocol_failure("invocation completion has no outcome")),
                });
            }
            Some(
                invocation_response::Response::OutputItem(_)
                | invocation_response::Response::StreamEnd(_)
                | invocation_response::Response::InputAck(_),
            ) => {
                return Ok(protocol_failure(
                    "a non-streaming invocation received a stream frame",
                ));
            }
            Some(invocation_response::Response::AttachmentRevoked(_)) => {
                unreachable!("response validation rejects attachment revocation")
            }
            None => unreachable!("response validation rejects empty frames"),
        }
    }

    terminal_outcome.unwrap_or_else(|| {
        Err(Status::unavailable(
            "invocation session response ended before completion",
        ))
    })
}

async fn await_one_shot_invocation(
    invocation: impl std::future::Future<Output = WorkerResult<OneShotInvocationOutput>>,
    accepted: &OnceLock<AcceptedInvocation>,
    result_wait: Option<std::time::Duration>,
    mut acceptance_time: tokio::sync::watch::Receiver<Option<tokio::time::Instant>>,
) -> WorkerResult<OneShotInvocationOutput> {
    let deadline = async {
        if let Some(wait) = result_wait {
            let first = *acceptance_time
                .wait_for(Option::is_some)
                .await
                .expect("the invocation retains its acceptance sender");
            tokio::time::sleep_until(first.unwrap() + wait).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        biased;
        result = invocation => result.map_err(|error| accepted_invocation_error(error, accepted)),
        _ = deadline => Ok(OneShotInvocationOutput::Accepted(
            accepted.get().expect("a deadline requires validated acceptance").clone(),
        )),
    }
}

/// The metadata of an existing agent, with the component of its Create entry, which
/// authorizes requests to the agent. The public metadata has no component.
#[derive(Clone, Debug)]
pub struct ExistingAgent {
    pub metadata: AgentMetadataDto,
    pub component_id: Option<ComponentId>,
    pub standalone_tool: Option<golem_common::model::oplog::StandaloneToolInvocation>,
    pub standalone_tool_input: Option<AcceptedToolInput>,
    /// The index of the latest oplog entry other than an invocation settlement.
    pub state_oplog_index: OplogIndex,
    pub retained_start: Option<OplogIndex>,
}

#[derive(Clone, Debug)]
pub struct AcceptedToolInput {
    pub input: golem_common::schema::TypedSchemaValue,
    pub stdin: bool,
}

impl ExistingAgent {
    pub(crate) fn set_standalone_tool_input(
        &mut self,
        evidence: Option<workerexecutor::v1::StandaloneToolInput>,
    ) -> Result<(), String> {
        self.standalone_tool_input = match evidence {
            None => None,
            Some(evidence) => {
                let pin = self
                    .standalone_tool
                    .as_ref()
                    .ok_or("accepted tool input has no standalone pin")?;
                if evidence.agent_id != Some(self.metadata.agent_id.into())
                    || evidence.environment_id != Some(self.metadata.environment_id.into())
                    || evidence.agent_fingerprint != Some(self.metadata.fingerprint.0.into())
                    || evidence.invocation_id != Some(pin.invocation_id.0.into())
                {
                    return Err("accepted tool input does not belong to this owner, incarnation and invocation".into());
                }
                Some(AcceptedToolInput {
                    input: evidence
                        .input
                        .ok_or("accepted tool input is missing")?
                        .try_into()?,
                    stdin: evidence.stdin,
                })
            }
        };
        Ok(())
    }

    pub fn agent_component_id(&self) -> WorkerResult<ComponentId> {
        if self.standalone_tool.is_some() {
            return Err(WorkerServiceError::TypeChecker(
                "standalone tools require tool management, not component-agent management".into(),
            ));
        }
        self.component_id.ok_or_else(|| {
            WorkerServiceError::Internal("Component-agent metadata has no component".into())
        })
    }
}

impl TryFrom<golem_api_grpc::proto::golem::worker::AgentMetadata> for ExistingAgent {
    type Error = String;

    fn try_from(
        metadata: golem_api_grpc::proto::golem::worker::AgentMetadata,
    ) -> Result<Self, Self::Error> {
        let component_id = metadata.component_id.map(TryInto::try_into).transpose()?;
        let state_oplog_index = OplogIndex::from_u64(metadata.state_oplog_idx);
        Ok(Self {
            metadata: metadata.try_into()?,
            component_id,
            standalone_tool: None,
            standalone_tool_input: None,
            state_oplog_index,
            retained_start: None,
        })
    }
}

/// What an invocation read takes from the request entry of the invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvocationCallerRead {
    /// No caller; the request entry is not read.
    Skip,
    /// The caller without claims.
    Hidden,
    /// The caller with claims, only when the request entry is still the one at `request_index`,
    /// which the worker service authorized.
    Shown { request_index: u64 },
}

impl InvocationCallerRead {
    fn claims(self) -> ClaimVisibility {
        match self {
            Self::Shown { .. } => ClaimVisibility::Shown,
            Self::Skip | Self::Hidden => ClaimVisibility::Hidden,
        }
    }

    fn expected_request_index(self) -> Option<u64> {
        match self {
            Self::Shown { request_index } => Some(request_index),
            Self::Skip | Self::Hidden => None,
        }
    }
}

#[async_trait]
pub trait WorkerClient: Send + Sync {
    async fn relay_awaited_rpc(
        &self,
        request: golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
    ) -> WorkerResult<golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result>;

    async fn invocation_handle(
        &self,
        request: workerexecutor::v1::InvocationHandleRequest,
    ) -> WorkerResult<workerexecutor::v1::InvocationHandleSuccess>;

    async fn prepare(
        &self,
        target: &RoutedTarget,
        environment_variables: HashMap<String, String>,
        config: Vec<AgentConfigEntryDto>,
        ignore_already_existing: bool,
        account_id: AccountId,
        environment_id: EnvironmentId,
        auth_ctx: AuthCtx,
        invocation_context: Option<InvocationContext>,
        caller: golem_api_grpc::proto::golem::component::Caller,
        ancestors: Option<golem_api_grpc::proto::golem::worker::InvocationAncestors>,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
    ) -> WorkerResult<(AgentId, AgentFingerprint)>;

    async fn create(
        &self,
        target: &RoutedTarget,
        environment_variables: HashMap<String, String>,
        config: Vec<AgentConfigEntryDto>,
        ignore_already_existing: bool,
        account_id: AccountId,
        environment_id: EnvironmentId,
        auth_ctx: AuthCtx,
        invocation_context: Option<InvocationContext>,
        caller: golem_api_grpc::proto::golem::component::Caller,
        ancestors: Option<golem_api_grpc::proto::golem::worker::InvocationAncestors>,
        idempotency_key: Option<IdempotencyKey>,
        invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
    ) -> WorkerResult<(AgentId, AgentFingerprint)>;

    async fn connect(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        account_id: AccountId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<WorkerStream<LogEvent>>;

    async fn delete(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()>;

    async fn complete_promise(
        &self,
        promise_id: &PromiseId,
        data: Vec<u8>,
        environment_id: EnvironmentId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<bool>;

    /// Interrupts the agent as Golem's own work. No caller asks for it.
    async fn interrupt(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()>;

    /// Simulates a crash of the agent, with `requester` as the requester of its `SimulatedCrash`.
    async fn simulate_crash(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        requester: Caller,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()>;

    async fn get_metadata(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        include_retained_start: bool,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<ExistingAgent> {
        self.get_metadata_with_tool_input(
            agent_id,
            environment_id,
            include_retained_start,
            None,
            auth_ctx,
        )
        .await
    }

    /// Requests accepted input only after the service proves the exact invocation's starter.
    async fn get_metadata_with_tool_input(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        include_retained_start: bool,
        accepted_tool_input: Option<(AgentFingerprint, golem_common::model::InvocationId)>,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<ExistingAgent>;

    /// Lists the agents of a type. With `page_scan`, the call is a call of a listing page: it
    /// takes no fast path, the routing makes one attempt, and the executor scans within the page
    /// share and time that it grants.
    #[allow(clippy::too_many_arguments)]
    async fn find_metadata(
        &self,
        type_id: TypeId,
        filter: Option<AgentFilter>,
        cursor: ScanCursor,
        count: u64,
        precise: bool,
        page_scan: Option<PageScanRequest>,
        environment_id: EnvironmentId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<FoundAgents<ExistingAgent>>;

    /// With `wake`, a wake of an RPC waiter: the executor activates the agent only when it is
    /// suspended or on its way to a suspension.
    async fn resume(
        &self,
        agent_id: &AgentId,
        force: bool,
        wake: bool,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        requester: Caller,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()>;

    /// Updates an agent. `requester` is who asked for the update; the agent records it.
    async fn update(
        &self,
        agent_id: &AgentId,
        update_mode: AgentUpdateMode,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
        requester: Caller,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<OplogIndex>;

    /// Reads an oplog page. With `range`, the read is a range read: it reads no entry after
    /// `range.to`, and the response accounts its scan. With `ClaimVisibility::Shown`, the callers
    /// in the entries hold the users' verified claims; the caller asks for it only after its
    /// oplog read check.
    #[allow(clippy::too_many_arguments)]
    async fn get_oplog(
        &self,
        agent_id: &AgentId,
        from_oplog_index: Option<OplogIndex>,
        cursor: Option<OplogCursor>,
        count: u64,
        range: Option<OplogRangeRead>,
        claims: ClaimVisibility,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        auth_ctx: AuthCtx,
    ) -> Result<GetOplogResponse, WorkerServiceError>;

    /// Searches the oplog. `claims` is as for [`WorkerClient::get_oplog`].
    async fn search_oplog(
        &self,
        agent_id: &AgentId,
        cursor: Option<OplogCursor>,
        count: u64,
        query: String,
        claims: ClaimVisibility,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        auth_ctx: AuthCtx,
    ) -> Result<GetOplogResponse, WorkerServiceError>;

    /// Reads a page of the agent's recorded output: the `Log` entries of its oplog. The read
    /// never loads the agent.
    async fn get_agent_log(
        &self,
        agent_id: &AgentId,
        cursor: Option<OplogCursor>,
        count: u64,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        auth_ctx: AuthCtx,
    ) -> Result<GetOplogResponse, WorkerServiceError>;

    /// Reads one oplog entry in full. The executor streams the entry in chunks, so the entry
    /// can be larger than the gRPC message size limit. Without `component_revision`, the
    /// executor scans for the revision from `revision_scan`, or else from the retained start,
    /// within `allowance` or else its configured allowance, and gives no entry when the scan
    /// spends it. `claims` is as for [`WorkerClient::get_oplog`].
    async fn get_oplog_entry(
        &self,
        agent_id: &AgentId,
        oplog_index: OplogIndex,
        component_revision: Option<ComponentRevision>,
        revision_scan: Option<OplogRevisionScan>,
        allowance: Option<OplogScanAllowance>,
        claims: ClaimVisibility,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        auth_ctx: AuthCtx,
    ) -> Result<PublicOplogEntryRead, WorkerServiceError>;

    /// Lists the node at `path` of the agent in `mode`, as a file read in that mode finds the
    /// files, and gives where the listing found them.
    async fn get_file_system_node(
        &self,
        agent_id: &AgentId,
        path: CanonicalFilePath,
        mode: FileReadMode,
        environment_id: EnvironmentId,
        account_id: AccountId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<(FileReadSource, Vec<ComponentFileSystemNode>)>;

    async fn get_agent_wallet(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        account_id: AccountId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<Vec<StoredCard>>;

    async fn get_file_contents(
        &self,
        target: &RoutedTarget,
        path: CanonicalFilePath,
        selection: FileByteSelection,
        mode: FileReadMode,
        environment_id: EnvironmentId,
        account_id: AccountId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<FileReadResponse>;

    async fn activate_plugin(
        &self,
        agent_id: &AgentId,
        plugin_priority: PluginPriority,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        requester: Caller,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()>;

    async fn deactivate_plugin(
        &self,
        agent_id: &AgentId,
        plugin_priority: PluginPriority,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        requester: Caller,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()>;

    async fn fork_worker(
        &self,
        source_agent_id: &AgentId,
        target_agent_id: &AgentId,
        oplog_index_cut_off: OplogIndex,
        environment_id: EnvironmentId,
        account_id: AccountId,
        account_email: AccountEmail,
        caller: Caller,
        expected_fingerprint: AgentFingerprint,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()>;

    async fn revert_worker(
        &self,
        agent_id: &AgentId,
        target: RevertWorkerTarget,
        resolved_revert: Option<ResolvedRevert>,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        requester: Caller,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()>;

    async fn resolve_revert_last_invocations(
        &self,
        agent_id: &AgentId,
        number_of_invocations: u64,
        environment_id: EnvironmentId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<ResolvedRevert>;

    async fn cancel_invocation(
        &self,
        agent_id: &AgentId,
        idempotency_key: &golem_common::model::InvocationId,
        environment_id: EnvironmentId,
        requester: Option<Caller>,
        auth_ctx: AuthCtx,
        expected_fingerprint: Option<AgentFingerprint>,
    ) -> WorkerResult<bool>;

    /// No summary when the agent has no invocation with this ID.
    async fn get_invocation(
        &self,
        agent_id: &AgentId,
        invocation_id: &golem_common::model::InvocationId,
        environment_id: EnvironmentId,
        caller: InvocationCallerRead,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<workerexecutor::v1::GetInvocationSuccess>;

    /// Lists one page. The agent, environment and caller of `request` are filled in here.
    async fn list_invocations(
        &self,
        agent_id: &AgentId,
        request: workerexecutor::v1::ListInvocationsRequest,
        environment_id: EnvironmentId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<workerexecutor::v1::ListInvocationsSuccess>;

    async fn lookup_invocations(
        &self,
        agent_id: &AgentId,
        scope: &IdempotencyScope,
        idempotency_key: &IdempotencyKey,
        operation: Option<String>,
        environment_id: EnvironmentId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<Vec<workerexecutor::v1::InvocationSummary>>;

    async fn invoke_agent(
        &self,
        target: &RoutedTarget,
        method_name: Option<String>,
        method_parameters: Option<golem_common::model::agent::AgentMethodInput>,
        mode: i32,
        schedule_at: Option<::prost_types::Timestamp>,
        request_key: InvocationRequestKey,
        supplied_key: Option<IdempotencyKey>,
        invocation_context: Option<InvocationContext>,
        freshness_disposition: InvocationFreshnessDisposition,
        config: Vec<AgentConfigEntryDto>,
        environment_id: EnvironmentId,
        account_id: AccountId,
        auth_ctx: AuthCtx,
        caller: golem_api_grpc::proto::golem::component::Caller,
        ancestors: Option<golem_api_grpc::proto::golem::worker::InvocationAncestors>,
        scope_card: Option<golem_api_grpc::proto::golem::worker::EncodedScopeCard>,
        expected_fingerprint: Option<AgentFingerprint>,
        requires_own_record: bool,
    ) -> WorkerResult<AgentInvocationOutput>;

    async fn invoke_agent_session(
        &self,
        _agent_id: &AgentId,
        _request: InvocationRequestStream,
    ) -> WorkerResult<InvocationResponseStream> {
        Err(WorkerServiceError::Internal(
            "invocation sessions are not supported by this worker client".to_string(),
        ))
    }

    async fn invoke_agent_session_one_shot(
        &self,
        _agent_id: &AgentId,
        _start: InvocationStart,
        _result_wait: Option<std::time::Duration>,
    ) -> WorkerResult<OneShotInvocationOutput> {
        Err(WorkerServiceError::Internal(
            "one-shot invocation sessions are not supported by this worker client".to_string(),
        ))
    }

    async fn create_stream_session(
        &self,
        _agent_id: &AgentId,
        _request: CreateStreamSessionRequest,
    ) -> WorkerResult<CreateStreamSessionSuccess> {
        Err(WorkerServiceError::Internal(
            "durable stream sessions are not supported by this worker client".to_string(),
        ))
    }

    async fn read_stream_slot(
        &self,
        _agent_id: &AgentId,
        _request: ReadStreamSlotRequest,
    ) -> WorkerResult<Option<ReadStreamSlotSuccess>> {
        Err(WorkerServiceError::Internal(
            "durable stream slot reads are not supported by this worker client".to_string(),
        ))
    }

    async fn fork_stream_slot(
        &self,
        _agent_id: &AgentId,
        _request: workerexecutor::v1::ForkStreamSlotRequest,
    ) -> WorkerResult<workerexecutor::v1::fork_stream_slot_response::Result> {
        Err(WorkerServiceError::Internal(
            "durable stream forks are not supported by this worker client".to_string(),
        ))
    }

    async fn append_to_stream_slot(
        &self,
        _agent_id: &AgentId,
        _request: workerexecutor::v1::AppendToStreamSlotRequest,
    ) -> WorkerResult<workerexecutor::v1::AppendToStreamSlotResponse> {
        Err(WorkerServiceError::Internal(
            "durable stream appends are not supported by this worker client".to_string(),
        ))
    }

    async fn control_export_stream(
        &self,
        _agent_id: &AgentId,
        _request: DurableStreamAttachmentControlRequest,
    ) -> WorkerResult<ExportStreamControlResult> {
        Err(WorkerServiceError::Internal(
            "export stream control is not supported by this worker client".to_string(),
        ))
    }

    async fn control_durable_stream_attachment(
        &self,
        _producer_agent_id: &AgentId,
        _producer_environment_id: EnvironmentId,
        _consumer_agent_id: &AgentId,
        _consumer_environment_id: EnvironmentId,
        _expected_consumer_fingerprint: AgentFingerprint,
        _payload: Vec<u8>,
        _auth_ctx: AuthCtx,
    ) -> WorkerResult<bool> {
        Err(WorkerServiceError::Internal(
            "durable stream attachment control is not supported by this worker client".to_string(),
        ))
    }

    async fn read_durable_stream_segment(
        &self,
        _producer_agent_id: &AgentId,
        _producer_environment_id: EnvironmentId,
        _consumer_agent_id: Option<&AgentId>,
        _consumer_environment_id: Option<EnvironmentId>,
        _expected_consumer_fingerprint: Option<AgentFingerprint>,
        _payload: Vec<u8>,
        _auth_ctx: AuthCtx,
    ) -> WorkerResult<Vec<u8>> {
        Err(WorkerServiceError::Internal(
            "durable stream segment reads are not supported by this worker client".to_string(),
        ))
    }

    async fn deliver_card_transfer(
        &self,
        target_agent_id: &AgentId,
        environment_id: EnvironmentId,
        transfer_id: uuid::Uuid,
        source_card_id: CardId,
        card: StoredCard,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()>;

    async fn process_oplog_entries(
        &self,
        target_agent_id: &AgentId,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        idempotency_key: golem_common::model::InvocationId,
        account_id: AccountId,
        config: Vec<golem_api_grpc::proto::golem::worker::TypedAgentConfigEntry>,
        metadata: golem_api_grpc::proto::golem::worker::AgentMetadata,
        first_entry_index: OplogIndex,
        entries: Vec<golem_api_grpc::proto::golem::worker::RawOplogEntry>,
        auth_ctx: AuthCtx,
        caller: golem_api_grpc::proto::golem::component::Caller,
    ) -> WorkerResult<()>;
}

#[derive(Clone)]
pub struct WorkerExecutorWorkerClient {
    worker_executor_clients: MultiTargetGrpcClient<WorkerExecutorClient<OtelGrpcService<Channel>>>,
    // NOTE: unlike other retries, reaching max_attempts for the worker executor
    //       (with retryable errors) does not end the retry loop,
    //       rather it emits a warn log and resets the retry state.
    worker_executor_retries: RetryConfig,
    routing_table_service: Arc<RoutingTableService>,
    /// Admits oplog entry reads, each of which holds one full oplog entry in memory.
    oplog_entry_reads: Arc<Semaphore>,
    running_snapshots: Cache<RunningSnapshotKey, (), Arc<Vec<ExistingAgent>>, WorkerExecutorError>,
    listings: Cache<ListingKey, (), Arc<tokio::sync::Mutex<Listing>>, WorkerExecutorError>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ListingKey {
    id: uuid::Uuid,
    environment_id: EnvironmentId,
    type_id: TypeId,
    filter: Option<AgentFilter>,
    precise: bool,
    caller: AuthCtx,
}

/// The worker service owns the walk: two successive storage pages may come from different
/// executors. Only the most recent continuation can be retried, with its original limits.
#[derive(Default)]
struct Listing {
    seen: HashSet<AgentId>,
    storage_cursor: Option<ScanCursor>,
    next_page: u64,
    last_response: Option<(u64, Option<PageScanRequest>, FoundAgents<ExistingAgent>)>,
}

const MAX_LISTING_IDS: usize = 65_536;

impl Listing {
    /// Do not refill a short or empty page: the executor's grant bounds the original scan.
    /// Commit the new IDs and the next storage cursor together, only after a successful scan.
    fn finish_page(
        &mut self,
        id: uuid::Uuid,
        count: u64,
        page_scan: Option<PageScanRequest>,
        mut response: FoundAgents<ExistingAgent>,
    ) -> WorkerResult<FoundAgents<ExistingAgent>> {
        let mut new_ids = HashSet::new();
        response.agents.retain(|agent| {
            let id = agent.metadata.agent_id;
            !self.seen.contains(&id) && new_ids.insert(id)
        });
        let first = self.next_page == 0;
        if first && response.cursor.is_none() {
            return Ok(response);
        }
        if self.seen.len() + new_ids.len() > MAX_LISTING_IDS {
            return Err(WorkerExecutorError::invalid_request(
                "Agent listing reached its in-memory ID limit; restart with a narrower filter",
            )
            .into());
        }
        self.next_page += 1;
        self.storage_cursor = response.cursor.take();
        if self.storage_cursor.is_some() {
            self.seen.extend(new_ids);
            response.cursor = Some(ScanCursor::new(format!("list1_{id}:{}", self.next_page)));
        } else {
            self.seen = HashSet::new();
        }
        if !first {
            self.last_response = Some((count, page_scan, response.clone()));
        }
        Ok(response)
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct RunningSnapshotKey {
    id: uuid::Uuid,
    environment_id: EnvironmentId,
    type_id: TypeId,
    filter: AgentFilter,
    caller: AuthCtx,
}

impl WorkerExecutorWorkerClient {
    pub fn new(
        worker_executor_clients: MultiTargetGrpcClient<
            WorkerExecutorClient<OtelGrpcService<Channel>>,
        >,
        worker_executor_retries: RetryConfig,
        routing_table_service: Arc<RoutingTableService>,
        max_concurrent_oplog_entry_reads: usize,
    ) -> Self {
        Self {
            worker_executor_clients,
            worker_executor_retries,
            routing_table_service,
            oplog_entry_reads: Arc::new(Semaphore::new(max_concurrent_oplog_entry_reads)),
            running_snapshots: Cache::new(
                Some(64),
                FullCacheEvictionMode::LeastRecentlyUsed(1),
                BackgroundEvictionMode::OlderThan {
                    ttl: std::time::Duration::from_secs(60),
                    period: std::time::Duration::from_secs(10),
                },
                "running_agent_snapshots",
            ),
            listings: Cache::new(
                Some(64),
                FullCacheEvictionMode::LeastRecentlyUsed(1),
                BackgroundEvictionMode::OlderThan {
                    ttl: std::time::Duration::from_secs(60),
                    period: std::time::Duration::from_secs(10),
                },
                "agent_listing_sessions",
            ),
        }
    }

    async fn find_running_metadata_internal(
        &self,
        type_id: TypeId,
        environment_id: EnvironmentId,
        filter: Option<AgentFilter>,
        auth_ctx: AuthCtx,
        replayable: bool,
    ) -> WorkerResult<Vec<ExistingAgent>> {
        let result = self.call_worker_executor(
            AllExecutors { replayable },
            "get_running_workers_metadata",
            move |worker_executor_client| {
                Box::pin(
                    worker_executor_client.get_running_workers_metadata(
                        workerexecutor::v1::GetRunningWorkersMetadataRequest {
                            type_id: type_id.get(),
                            filter: filter.clone().map(|f| f.into()),
                            auth_ctx: Some(auth_ctx.clone().into()),
                            environment_id: Some(environment_id.into()),
                        }
                    )
                )
            },
            |responses| {
                responses.into_iter().map(|response| {
                    match response.into_inner() {
                        workerexecutor::v1::GetRunningWorkersMetadataResponse {
                            result:
                            Some(workerexecutor::v1::get_running_workers_metadata_response::Result::Success(workerexecutor::v1::GetRunningWorkersMetadataSuccessResponse {
                                                                                                                workers
                                                                                                            })),
                        } => {
                            let workers: Vec<ExistingAgent> = workers.into_iter().map(|w| w.try_into()).collect::<Result<Vec<_>, _>>().map_err(|_| WorkerExecutorError::unknown("Convert response error"))?;
                            Ok(workers)
                        }
                        workerexecutor::v1::GetRunningWorkersMetadataResponse {
                            result:
                            Some(workerexecutor::v1::get_running_workers_metadata_response::Result::Failure(err)),
                        } => Err(err.into()),
                        workerexecutor::v1::GetRunningWorkersMetadataResponse { .. } => {
                            Err("Empty response".into())
                        }
                    }
                }).collect::<Result<Vec<_>, ResponseMapResult>>()
            },
            WorkerServiceError::InternalCallError,
        ).await?;

        Ok(result.into_iter().flatten().collect())
    }

    #[allow(clippy::too_many_arguments)]
    async fn find_metadata_internal(
        &self,
        type_id: TypeId,
        filter: Option<AgentFilter>,
        cursor: ScanCursor,
        count: u64,
        precise: bool,
        page_scan: Option<PageScanRequest>,
        environment_id: EnvironmentId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<FoundAgents<ExistingAgent>> {
        let result = self
            .call_worker_executor(
                RandomExecutor {
                    replayable: page_scan.is_none(),
                },
                "get_workers_metadata",
                move |worker_executor_client| {
                    Box::pin(worker_executor_client.get_workers_metadata(
                        workerexecutor::v1::GetWorkersMetadataRequest {
                            type_id: type_id.get(),
                            filter: filter.clone().map(|f| f.into()),
                            cursor: Some(cursor.clone().into()),
                            count,
                            precise,
                            environment_id: Some(environment_id.into()),
                            auth_ctx: Some(auth_ctx.clone().into()),
                            page_scan: page_scan.map(Into::into),
                        },
                    ))
                },
                |response| match response.into_inner() {
                    workerexecutor::v1::GetWorkersMetadataResponse {
                        result:
                            Some(workerexecutor::v1::get_workers_metadata_response::Result::Success(
                                workerexecutor::v1::GetWorkersMetadataSuccessResponse {
                                    workers,
                                    cursor,
                                    page_scan,
                                },
                            )),
                    } => {
                        let workers = workers
                            .into_iter()
                            .map(|w| w.try_into())
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(|err| {
                                WorkerExecutorError::unknown(format!(
                                    "Unexpected worker metadata in response: {err}"
                                ))
                            })?;
                        Ok(FoundAgents {
                            cursor: cursor.map(|c| c.into()),
                            agents: workers,
                            page_scan: page_scan.map(Into::into),
                        })
                    }
                    workerexecutor::v1::GetWorkersMetadataResponse {
                        result:
                            Some(workerexecutor::v1::get_workers_metadata_response::Result::Failure(
                                err,
                            )),
                    } => Err(err.into()),
                    workerexecutor::v1::GetWorkersMetadataResponse { .. } => {
                        Err("Empty response".into())
                    }
                },
                WorkerServiceError::InternalCallError,
            )
            .await?;

        Ok(result)
    }
}

impl HasRoutingTableService for WorkerExecutorWorkerClient {
    fn routing_table_service(&self) -> &Arc<RoutingTableService> {
        &self.routing_table_service
    }
}

impl HasWorkerExecutorClients for WorkerExecutorWorkerClient {
    fn worker_executor_clients(
        &self,
    ) -> &MultiTargetGrpcClient<WorkerExecutorClient<OtelGrpcService<Channel>>> {
        &self.worker_executor_clients
    }

    fn worker_executor_retry_config(&self) -> &RetryConfig {
        &self.worker_executor_retries
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl WorkerClient for WorkerExecutorWorkerClient {
    async fn relay_awaited_rpc(
        &self,
        request: golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
    ) -> WorkerResult<golem_api_grpc::proto::golem::worker::awaited_rpc_relay_response::Result>
    {
        use golem_api_grpc::proto::golem::worker::{
            AwaitedRpcRelayResponse, awaited_rpc_relay_response::Result as RelayResult,
        };
        let agent_id: AgentId = request
            .agent_id
            .ok_or_else(|| WorkerExecutorError::invalid_request("agent_id not found"))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        self.call_worker_executor(
            agent_id,
            "relay_awaited_rpc",
            move |client| Box::pin(client.relay_awaited_rpc(request.clone())),
            |response: tonic::Response<AwaitedRpcRelayResponse>| match response.into_inner().result
            {
                Some(RelayResult::Failure(error)) => Err(error.into()),
                Some(result) => Ok(result),
                None => Err("Empty awaited RPC relay response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn invocation_handle(
        &self,
        request: workerexecutor::v1::InvocationHandleRequest,
    ) -> WorkerResult<workerexecutor::v1::InvocationHandleSuccess> {
        use crate::service::worker::{AgentCall, ResponseMapResult};
        let agent_id = request
            .agent_id
            .ok_or_else(|| WorkerExecutorError::invalid_request("agent_id not found"))?
            .try_into()
            .map_err(WorkerExecutorError::invalid_request)?;
        self.call_worker_executor(
            AgentCall {
                agent_id,
                replayable: false,
            },
            "invocation_handle",
            move |client| Box::pin(client.invocation_handle(request.clone())),
            |response: tonic::Response<workerexecutor::v1::InvocationHandleResponse>| match response
                .into_inner()
                .result
            {
                Some(workerexecutor::v1::invocation_handle_response::Result::Success(success)) => {
                    Ok(success)
                }
                Some(workerexecutor::v1::invocation_handle_response::Result::Failure(error)) => {
                    // A routing failure may follow target acquisition. Do not resolve a new
                    // incarnation transparently after an observer has pinned its owner.
                    Err(ResponseMapResult::Other(WorkerServiceError::GolemError(
                        error
                            .try_into()
                            .unwrap_or_else(WorkerExecutorError::unknown),
                    )))
                }
                None => Err("Empty invocation handle response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn prepare(
        &self,
        target: &RoutedTarget,
        environment_variables: HashMap<String, String>,
        config: Vec<AgentConfigEntryDto>,
        ignore_already_existing: bool,
        account_id: AccountId,
        environment_id: EnvironmentId,
        auth_ctx: AuthCtx,
        invocation_context: Option<InvocationContext>,
        caller: golem_api_grpc::proto::golem::component::Caller,
        ancestors: Option<golem_api_grpc::proto::golem::worker::InvocationAncestors>,
        idempotency_key: Option<IdempotencyKey>,
        freshness_disposition: InvocationFreshnessDisposition,
        invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
    ) -> WorkerResult<(AgentId, AgentFingerprint)> {
        let agent_id = target.agent_id;
        let (constructor, unkeyed_id, component_id) = target.create_fields()?;
        let first_dispatch = Arc::new(AtomicBool::new(true));
        let fingerprint = self
            .call_worker_executor(
                agent_id,
                "prepare_worker",
                move |client| {
                    let freshness_disposition =
                        freshness_disposition_for_dispatch(freshness_disposition, &first_dispatch);
                    Box::pin(client.prepare_worker(CreateWorkerRequest {
                        constructor: Some(constructor.clone()),
                        unkeyed_id,
                        component_id: Some(component_id.into()),
                        env: environment_variables.clone(),
                        config: config.clone().into_iter().map(Into::into).collect(),
                        component_owner_account_id: Some(account_id.into()),
                        environment_id: Some(environment_id.into()),
                        ignore_already_existing,
                        auth_ctx: Some(auth_ctx.clone().into()),
                        caller: Some(caller.clone()),
                        invocation_context: invocation_context.clone(),
                        idempotency_key: idempotency_key.clone().map(Into::into),
                        invocation: invocation.clone(),
                        ancestors: ancestors.clone(),
                        freshness_disposition: match freshness_disposition {
                            InvocationFreshnessDisposition::KnownFresh => golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::KnownFresh as i32,
                            InvocationFreshnessDisposition::MayExist => golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist as i32,
                        },
                    }))
                },
                move |response| match response.into_inner() {
                    workerexecutor::v1::CreateWorkerResponse {
                        result: Some(workerexecutor::v1::create_worker_response::Result::Success(success)),
                    } => created_fingerprint(success, agent_id),
                    workerexecutor::v1::CreateWorkerResponse {
                        result: Some(workerexecutor::v1::create_worker_response::Result::Failure(error)),
                    } => Err(error.into()),
                    workerexecutor::v1::CreateWorkerResponse { .. } => Err("Empty response".into()),
                },
                WorkerServiceError::InternalCallError,
            )
            .await?;

        Ok((agent_id, fingerprint))
    }

    async fn create(
        &self,
        target: &RoutedTarget,
        environment_variables: HashMap<String, String>,
        config: Vec<AgentConfigEntryDto>,
        ignore_already_existing: bool,
        account_id: AccountId,
        environment_id: EnvironmentId,
        auth_ctx: AuthCtx,
        invocation_context: Option<InvocationContext>,
        caller: golem_api_grpc::proto::golem::component::Caller,
        ancestors: Option<golem_api_grpc::proto::golem::worker::InvocationAncestors>,
        idempotency_key: Option<IdempotencyKey>,
        invocation: Option<golem_api_grpc::proto::golem::worker::InvocationStart>,
    ) -> WorkerResult<(AgentId, AgentFingerprint)> {
        let agent_id = target.agent_id;
        let (constructor, unkeyed_id, component_id) = target.create_fields()?;
        let account_id_clone = account_id;
        let idempotency_key = idempotency_key.unwrap_or_else(IdempotencyKey::fresh);
        let fingerprint = self
            .call_worker_executor(
                agent_id,
                "create_worker",
                move |worker_executor_client| {
                    Box::pin(
                        worker_executor_client.create_worker(CreateWorkerRequest {
                            constructor: Some(constructor.clone()),
                            unkeyed_id,
                            component_id: Some(component_id.into()),
                            env: environment_variables.clone(),
                            config: config
                                .clone()
                                .into_iter()
                                .map(
                                    golem_api_grpc::proto::golem::worker::AgentConfigEntryDto::from,
                                )
                                .collect(),
                            component_owner_account_id: Some(account_id_clone.into()),
                            environment_id: Some(environment_id.into()),
                            ignore_already_existing,
                            auth_ctx: Some(auth_ctx.clone().into()),
                            caller: Some(caller.clone()),
                            invocation_context: invocation_context.clone(),
                            idempotency_key: Some(idempotency_key.clone().into()),
                            freshness_disposition: 0,
                            invocation: invocation.clone(),
                            ancestors: ancestors.clone(),
                        }),
                    )
                },
                move |response| match response.into_inner() {
                    workerexecutor::v1::CreateWorkerResponse {
                        result:
                            Some(workerexecutor::v1::create_worker_response::Result::Success(success)),
                    } => created_fingerprint(success, agent_id),
                    workerexecutor::v1::CreateWorkerResponse {
                        result:
                            Some(workerexecutor::v1::create_worker_response::Result::Failure(err)),
                    } => Err(err.into()),
                    workerexecutor::v1::CreateWorkerResponse { .. } => Err("Empty response".into()),
                },
                WorkerServiceError::InternalCallError,
            )
            .await?;

        Ok((agent_id, fingerprint))
    }

    async fn connect(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        account_id: AccountId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<WorkerStream<LogEvent>> {
        let agent_id_clone = *agent_id;
        let account_id_clone = account_id;
        let agent_id_err = *agent_id;
        let stream = self
            .call_worker_executor(
                *agent_id,
                "connect_worker",
                move |worker_executor_client| {
                    Box::pin(worker_executor_client.connect_worker(ConnectWorkerRequest {
                        agent_id: Some(agent_id_clone.into()),
                        component_owner_account_id: Some(account_id_clone.into()),
                        environment_id: Some(environment_id.into()),
                        auth_ctx: Some(auth_ctx.clone().into()),
                        // The 1.6 load caller; the caller of Golem-started work is set later.
                        caller: Some(Caller::anonymous().into()),
                    }))
                },
                |response| Ok(WorkerStream::new(response.into_inner())),
                |error| match error {
                    CallWorkerExecutorError::FailedToConnectToPod(status) => {
                        if status.code() == Code::NotFound {
                            WorkerServiceError::AgentNotFound(agent_id_err)
                        } else if let Some(error) =
                            WorkerExecutorError::from_status_details(&status)
                        {
                            WorkerServiceError::GolemError(error)
                        } else {
                            WorkerServiceError::InternalCallError(
                                CallWorkerExecutorError::FailedToConnectToPod(status),
                            )
                        }
                    }
                    _ => WorkerServiceError::InternalCallError(error),
                },
            )
            .await?;

        Ok(stream)
    }

    async fn delete(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()> {
        // Built once here, cloned per attempt below, the same way
        // `invoke_agent` builds its request: every attempt has to be the same
        // request as the first.
        let request = workerexecutor::v1::DeleteWorkerRequest {
            agent_id: Some(golem_api_grpc::proto::golem::worker::AgentId::from(
                *agent_id,
            )),
            environment_id: Some(environment_id.into()),
            auth_ctx: Some(auth_ctx.into()),
            caller: Some(Caller::anonymous().into()),
            expected_fingerprint: Some(expected_fingerprint.0.into()),
        };

        // How many times the request has been handed to a connection. Both
        // retry layers bump this: `call_worker_executor` reroutes to a new
        // owner when an attempt fails at the transport, and the gRPC client
        // beneath it reconnects and re-sends on a broken connection. Counting
        // dispatches rather than routing attempts is deliberate, because only
        // the lower layer knows about the second kind.
        //
        // A dispatch that was handed to a connection may or may not have
        // reached the executor: `attempt` races the call against the connection
        // being retired, and a lost reply looks the same as a request that
        // never left. That ambiguity is what is being counted — it is the
        // reason the count exists, not an imprecision in it. Dispatches the
        // executor provably turned away are taken back out again below.
        let dispatches = Arc::new(AtomicU64::new(0));

        self.call_worker_executor(
            *agent_id,
            "delete_worker",
            {
                let dispatches = dispatches.clone();
                move |worker_executor_client| {
                    dispatches.fetch_add(1, Ordering::SeqCst);
                    Box::pin(worker_executor_client.delete_worker(request.clone()))
                }
            },
            {
                let dispatches = dispatches.clone();
                move |response| handle_delete_reply(response.into_inner(), &dispatches)
            },
            WorkerServiceError::InternalCallError,
        )
        .await?;

        Ok(())
    }

    async fn complete_promise(
        &self,
        promise_id: &PromiseId,
        data: Vec<u8>,
        environment_id: EnvironmentId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<bool> {
        let promise_id = promise_id.clone();

        let result = self
            .call_worker_executor(
                promise_id.agent_id,
                "complete_promise",
                move |worker_executor_client| {
                    let promise_id = promise_id.clone();
                    let data = data.clone();
                    Box::pin(
                        worker_executor_client
                            .complete_promise(CompletePromiseRequest {
                                promise_id: Some(promise_id.into()),
                                data,
                                environment_id: Some(environment_id.into()),
                                auth_ctx: Some(auth_ctx.clone().into())
                            })
                    )
                },
                |response| {
                    match response.into_inner() {
                        workerexecutor::v1::CompletePromiseResponse {
                            result:
                            Some(workerexecutor::v1::complete_promise_response::Result::Success(
                                     success,
                                 )),
                        } => Ok(success.completed),
                        workerexecutor::v1::CompletePromiseResponse {
                            result:
                            Some(workerexecutor::v1::complete_promise_response::Result::Failure(
                                     err,
                                 )),
                        } => Err(err.into()),
                        workerexecutor::v1::CompletePromiseResponse { .. } => {
                            Err("Empty response".into())
                        }
                    }
                },
                WorkerServiceError::InternalCallError,
            )
            .await?;
        Ok(result)
    }

    async fn interrupt(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()> {
        let agent_id = *agent_id;
        self.call_worker_executor(
            agent_id,
            "interrupt_worker",
            move |worker_executor_client| {
                let agent_id = agent_id;
                Box::pin(
                    worker_executor_client.interrupt_worker(InterruptWorkerRequest {
                        agent_id: Some(agent_id.into()),
                        environment_id: Some(environment_id.into()),
                        expected_fingerprint: Some(expected_fingerprint.0.into()),
                        auth_ctx: Some(auth_ctx.clone().into()),
                    }),
                )
            },
            |response| match response.into_inner() {
                workerexecutor::v1::InterruptWorkerResponse {
                    result: Some(workerexecutor::v1::interrupt_worker_response::Result::Success(_)),
                } => Ok(()),
                workerexecutor::v1::InterruptWorkerResponse {
                    result:
                        Some(workerexecutor::v1::interrupt_worker_response::Result::Failure(err)),
                } => Err(err.into()),
                workerexecutor::v1::InterruptWorkerResponse { .. } => Err("Empty response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await?;

        Ok(())
    }

    async fn simulate_crash(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        requester: Caller,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()> {
        let agent_id = *agent_id;
        self.call_worker_executor(
            agent_id,
            "simulate_crash",
            move |worker_executor_client| {
                let agent_id = agent_id;
                Box::pin(worker_executor_client.simulate_crash(SimulateCrashRequest {
                    agent_id: Some(agent_id.into()),
                    environment_id: Some(environment_id.into()),
                    expected_fingerprint: Some(expected_fingerprint.0.into()),
                    auth_ctx: Some(auth_ctx.clone().into()),
                    caller: Some(requester.clone().into()),
                }))
            },
            |response| match response.into_inner() {
                workerexecutor::v1::SimulateCrashResponse {
                    result: Some(workerexecutor::v1::simulate_crash_response::Result::Success(_)),
                } => Ok(()),
                workerexecutor::v1::SimulateCrashResponse {
                    result: Some(workerexecutor::v1::simulate_crash_response::Result::Failure(err)),
                } => Err(err.into()),
                workerexecutor::v1::SimulateCrashResponse { .. } => Err("Empty response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await?;

        Ok(())
    }

    async fn get_metadata_with_tool_input(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        include_retained_start: bool,
        accepted_tool_input: Option<(AgentFingerprint, golem_common::model::InvocationId)>,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<ExistingAgent> {
        let agent_id = *agent_id;
        let metadata = self.call_worker_executor(
            agent_id,
            "get_metadata",
            move |worker_executor_client| {
                let agent_id = agent_id;
                Box::pin(worker_executor_client.get_agent_metadata(
                    workerexecutor::v1::GetAgentMetadataRequest {
                        agent_id: Some(golem_api_grpc::proto::golem::worker::AgentId::from(agent_id)),
                        environment_id: Some(environment_id.into()),
                        auth_ctx: Some(auth_ctx.clone().into()),
                        include_retained_start,
                        accepted_tool_input: accepted_tool_input.map(|(fingerprint, invocation_id)| workerexecutor::v1::AcceptedToolInputRequest {
                            agent_fingerprint: Some(fingerprint.0.into()),
                            invocation_id: Some(invocation_id.0.into()),
                        }),
                    }
                ))
            },
            |response| {
                match response.into_inner() {
                    workerexecutor::v1::GetAgentMetadataResponse {
                        result:
                        Some(workerexecutor::v1::get_agent_metadata_response::Result::Success(metadata)),
                        retained_start,
                        standalone_tool,
                        standalone_tool_input,
                    } => {
                        let mut existing: ExistingAgent = metadata
                            .try_into()
                            .map_err(|err: String| ResponseMapResult::Other(WorkerServiceError::Internal(err)))?;
                        existing.retained_start = retained_start.map(OplogIndex::from_u64);
                        existing.standalone_tool = standalone_tool
                            .map(|bytes| golem_common::serialization::deserialize(&bytes))
                            .transpose()
                            .map_err(|error| ResponseMapResult::Other(WorkerServiceError::Internal(
                                format!("Invalid standalone tool pin in agent metadata: {error}")
                            )))?;
                        if let Some(pin) = &existing.standalone_tool {
                            pin.validate_owner(agent_id, environment_id, existing.component_id)
                                .map_err(|error| ResponseMapResult::Other(WorkerServiceError::Internal(error)))?;
                        } else if existing.component_id.is_none() {
                            return Err(ResponseMapResult::Other(WorkerServiceError::Internal(
                                "Agent metadata has neither a component nor a standalone tool pin".into()
                            )));
                        }
                        if existing.metadata.agent_id != agent_id || existing.metadata.environment_id != environment_id {
                            return Err(ResponseMapResult::Other(WorkerServiceError::Internal("Agent metadata does not match the requested owner".into())));
                        }
                        existing.set_standalone_tool_input(standalone_tool_input)
                            .map_err(|error| ResponseMapResult::Other(WorkerServiceError::Internal(error)))?;
                        if let Some((fingerprint, invocation_id)) = accepted_tool_input {
                            if existing.metadata.fingerprint != fingerprint || existing.standalone_tool.as_ref().map(|pin| pin.invocation_id) != Some(invocation_id) {
                                return Err(ResponseMapResult::Other(WorkerServiceError::AgentNotFound(agent_id)));
                            }
                        } else if existing.standalone_tool_input.is_some() {
                            return Err(ResponseMapResult::Other(WorkerServiceError::Internal("Unrequested accepted tool input evidence".into())));
                        }
                        Ok(existing)
                    }
                    workerexecutor::v1::GetAgentMetadataResponse {
                        result:
                        Some(workerexecutor::v1::get_agent_metadata_response::Result::Failure(err)),
                        ..
                    } => {
                        Err(err.into())
                    }
                    workerexecutor::v1::GetAgentMetadataResponse { .. } => {
                        Err("Empty response".into())
                    }
                }
            },
            WorkerServiceError::InternalCallError,
        ).await?;

        Ok(metadata)
    }

    async fn find_metadata(
        &self,
        type_id: TypeId,
        filter: Option<AgentFilter>,
        cursor: ScanCursor,
        count: u64,
        precise: bool,
        page_scan: Option<PageScanRequest>,
        environment_id: EnvironmentId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<FoundAgents<ExistingAgent>> {
        validate_agent_enumeration_count(count)?;
        validate_page_scan(page_scan)?;

        if let Some(running_filter) = running_metadata_fast_path_filter(&filter) {
            // One resident fan-out uses the whole call allowance. It does not examine stored keys.
            let grant = page_scan.map(|r| PageScanGrant {
                calls: 1,
                keys: r.keys,
                millis: r.millis,
            });
            let invalid = || {
                WorkerExecutorError::invalid_request(
                    "Invalid or expired running-agent snapshot cursor; restart the listing",
                )
            };
            let (id, offset) = if cursor.is_finished() {
                (uuid::Uuid::new_v4(), 0usize)
            } else {
                let (id, offset) = cursor
                    .as_str()
                    .strip_prefix("run1_")
                    .and_then(|s| s.split_once(':'))
                    .ok_or_else(invalid)?;
                (
                    id.parse().map_err(|_| invalid())?,
                    offset.parse().map_err(|_| invalid())?,
                )
            };
            let key = RunningSnapshotKey {
                id,
                environment_id,
                type_id,
                filter: running_filter,
                caller: auth_ctx,
            };
            let snapshot = if cursor.is_finished() {
                let mut agents = self
                    .find_running_metadata_internal(
                        type_id,
                        environment_id,
                        Some(key.filter.clone()),
                        key.caller.clone(),
                        page_scan.is_none(),
                    )
                    .await?;
                agents.sort_unstable_by_key(|a| a.metadata.agent_id);
                agents.dedup_by_key(|a| a.metadata.agent_id);
                if agents.len() as u64 <= count {
                    return Ok(FoundAgents {
                        cursor: None,
                        agents,
                        page_scan: grant,
                    });
                }
                self.running_snapshots
                    .get_or_insert_simple(&key, async move || Ok(Arc::new(agents)))
                    .await?
            } else {
                self.running_snapshots.get(&key).await.ok_or_else(invalid)?
            };
            if offset >= snapshot.len() {
                return Err(invalid().into());
            }
            let end = offset
                .saturating_add(usize::try_from(count).unwrap_or(usize::MAX))
                .min(snapshot.len());
            return Ok(FoundAgents {
                cursor: (end < snapshot.len()).then(|| ScanCursor::new(format!("run1_{id}:{end}"))),
                agents: snapshot[offset..end].to_vec(),
                page_scan: grant,
            });
        }
        let invalid = || {
            WorkerExecutorError::invalid_request(
                "Invalid or expired agent listing cursor; restart the listing",
            )
        };
        let first = cursor.is_finished();
        let (id, page) = if first {
            (uuid::Uuid::new_v4(), 0u64)
        } else {
            let (id, page) = cursor
                .as_str()
                .strip_prefix("list1_")
                .and_then(|s| s.split_once(':'))
                .ok_or_else(invalid)?;
            (
                id.parse().map_err(|_| invalid())?,
                page.parse().map_err(|_| invalid())?,
            )
        };
        let key = ListingKey {
            id,
            environment_id,
            type_id,
            filter,
            precise,
            caller: auth_ctx,
        };
        let session = if first {
            Arc::default()
        } else {
            self.listings.get(&key).await.ok_or_else(invalid)?
        };
        let mut listing = session.lock().await;
        if !first && page.checked_add(1) == Some(listing.next_page) {
            let (previous_count, previous_scan, response) =
                listing.last_response.as_ref().ok_or_else(invalid)?;
            if (*previous_count, *previous_scan) != (count, page_scan) {
                return Err(invalid().into());
            }
            return Ok(response.clone());
        }
        if page != listing.next_page {
            return Err(invalid().into());
        }
        let storage_cursor = if first {
            ScanCursor::default()
        } else {
            listing.storage_cursor.clone().ok_or_else(invalid)?
        };
        let response = self
            .find_metadata_internal(
                type_id,
                key.filter.clone(),
                storage_cursor,
                count,
                precise,
                page_scan,
                environment_id,
                key.caller.clone(),
            )
            .await?;
        let response = listing.finish_page(id, count, page_scan, response)?;
        drop(listing);
        if first && response.cursor.is_some() {
            self.listings
                .get_or_insert_simple(&key, async move || Ok(session))
                .await?;
        }
        Ok(response)
    }

    async fn resume(
        &self,
        agent_id: &AgentId,
        force: bool,
        wake: bool,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        requester: Caller,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()> {
        let agent_id = *agent_id;
        self.call_worker_executor(
            agent_id,
            "resume_worker",
            move |worker_executor_client| {
                let agent_id = agent_id;
                Box::pin(worker_executor_client.resume_worker(ResumeWorkerRequest {
                    agent_id: Some(agent_id.into()),
                    force: Some(force),
                    environment_id: Some(environment_id.into()),
                    expected_fingerprint: Some(expected_fingerprint.0.into()),
                    auth_ctx: Some(auth_ctx.clone().into()),
                    caller: Some(requester.clone().into()),
                    wake,
                }))
            },
            |response| match response.into_inner() {
                workerexecutor::v1::ResumeWorkerResponse {
                    result: Some(workerexecutor::v1::resume_worker_response::Result::Success(_)),
                } => Ok(()),
                workerexecutor::v1::ResumeWorkerResponse {
                    result: Some(workerexecutor::v1::resume_worker_response::Result::Failure(err)),
                } => Err(err.into()),
                workerexecutor::v1::ResumeWorkerResponse { .. } => Err("Empty response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await?;
        Ok(())
    }

    async fn update(
        &self,
        agent_id: &AgentId,
        update_mode: AgentUpdateMode,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
        requester: Caller,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<OplogIndex> {
        let agent_id = *agent_id;
        self.call_worker_executor(
            agent_id,
            "update_worker",
            move |worker_executor_client| {
                let agent_id = agent_id;
                Box::pin(worker_executor_client.update_worker(UpdateWorkerRequest {
                    agent_id: Some(agent_id.into()),
                    mode: golem_api_grpc::proto::golem::worker::UpdateMode::from(update_mode)
                        as i32,
                    target_revision: target_revision.into(),
                    environment_id: Some(environment_id.into()),
                    expected_fingerprint: Some(expected_fingerprint.0.into()),
                    auth_ctx: Some(auth_ctx.clone().into()),
                    disable_wakeup,
                    caller: Some(requester.clone().into()),
                }))
            },
            |response| match response.into_inner() {
                workerexecutor::v1::UpdateWorkerResponse {
                    result: Some(workerexecutor::v1::update_worker_response::Result::Success(index)),
                } => Ok(OplogIndex::from_u64(index)),
                workerexecutor::v1::UpdateWorkerResponse {
                    result: Some(workerexecutor::v1::update_worker_response::Result::Failure(err)),
                } => Err(err.into()),
                workerexecutor::v1::UpdateWorkerResponse { .. } => Err("Empty response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn get_oplog(
        &self,
        agent_id: &AgentId,
        from_oplog_index: Option<OplogIndex>,
        cursor: Option<OplogCursor>,
        count: u64,
        range: Option<OplogRangeRead>,
        claims: ClaimVisibility,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        auth_ctx: AuthCtx,
    ) -> Result<GetOplogResponse, WorkerServiceError> {
        let agent_id = *agent_id;
        // A range read is sent at most once: an attempt that failed after it was sent can have
        // spent scan allowance that no response reports, and a replay would spend it again.
        let target = AgentCall {
            agent_id,
            replayable: range.is_none(),
        };
        self.call_worker_executor(
            target,
            "get_oplog",
            move |worker_executor_client| {
                let request = workerexecutor::v1::GetOplogRequest {
                    agent_id: Some(agent_id.into()),
                    from_oplog_index: from_oplog_index.map(Into::into),
                    cursor: cursor.clone().map(|c| c.into()),
                    count,
                    environment_id: Some(environment_id.into()),
                    auth_ctx: Some(auth_ctx.clone().into()),
                    to_oplog_index: range.map(|range| range.to.into()),
                    scan_allowance: range.and_then(|range| range.allowance).map(Into::into),
                    claims: claims.to_protobuf(),
                    expected_fingerprint: Some(expected_fingerprint.0.into()),
                };
                Box::pin(worker_executor_client.get_oplog(request))
            },
            |response| match response.into_inner() {
                workerexecutor::v1::GetOplogResponse {
                    result:
                        Some(workerexecutor::v1::get_oplog_response::Result::Success(
                            workerexecutor::v1::GetOplogSuccessResponse {
                                entries,
                                next,
                                first_index_in_chunk,
                                last_index,
                                scan,
                            },
                        )),
                } => {
                    let entries: Vec<PublicOplogPageEntry> = entries
                        .into_iter()
                        .map(|e| e.try_into())
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|err| {
                            WorkerExecutorError::unknown(format!(
                                "Unexpected oplog entries in error: {err}"
                            ))
                        })?;
                    let scan = scan
                        .map(OplogScan::try_from)
                        .transpose()
                        .map_err(WorkerExecutorError::unknown)?;
                    if range.is_some() && scan.is_none() {
                        return Err(WorkerExecutorError::unknown(
                            "The oplog range read has no scan accounting",
                        )
                        .into());
                    }
                    Ok(GetOplogResponse {
                        entries,
                        next: next.map(|c| c.into()),
                        first_index_in_chunk,
                        last_index,
                        scan,
                    })
                }
                workerexecutor::v1::GetOplogResponse {
                    result: Some(workerexecutor::v1::get_oplog_response::Result::Failure(err)),
                } => Err(err.into()),
                workerexecutor::v1::GetOplogResponse { .. } => Err("Empty response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn get_oplog_entry(
        &self,
        agent_id: &AgentId,
        oplog_index: OplogIndex,
        component_revision: Option<ComponentRevision>,
        revision_scan: Option<OplogRevisionScan>,
        allowance: Option<OplogScanAllowance>,
        claims: ClaimVisibility,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        auth_ctx: AuthCtx,
    ) -> Result<PublicOplogEntryRead, WorkerServiceError> {
        let _admission = self
            .oplog_entry_reads
            .acquire()
            .await
            .expect("the oplog entry read semaphore is never closed");
        let agent_id = *agent_id;
        self.call_worker_executor(
            agent_id,
            "get_oplog_entry",
            move |worker_executor_client| {
                let request = workerexecutor::v1::GetOplogEntryRequest {
                    agent_id: Some(agent_id.into()),
                    environment_id: Some(environment_id.into()),
                    auth_ctx: Some(auth_ctx.clone().into()),
                    oplog_index: oplog_index.into(),
                    component_revision: component_revision.map(Into::into),
                    claims: claims.to_protobuf(),
                    expected_fingerprint: Some(expected_fingerprint.0.into()),
                    revision_scan: revision_scan.map(Into::into),
                    scan_allowance: allowance.map(Into::into),
                };
                Box::pin(async move {
                    use workerexecutor::v1::get_oplog_entry_response::Result as Frame;

                    let mut stream = worker_executor_client
                        .get_oplog_entry(request)
                        .await?
                        .into_inner();
                    let mut scan = None;
                    let mut encoded = Vec::new();
                    while let Some(response) = stream.message().await? {
                        match response.result {
                            Some(Frame::Scan(frame)) => scan = Some(frame),
                            Some(Frame::Chunk(chunk)) => encoded.extend(chunk),
                            Some(Frame::Failure(error)) => return Ok(Err(error)),
                            None => return Err(Status::internal("Empty oplog entry response")),
                        }
                    }
                    let scan =
                        scan.ok_or_else(|| Status::internal("Oplog entry response without scan"))?;
                    Ok(Ok((scan, encoded)))
                })
            },
            |result| match result {
                Ok((scan, encoded)) => {
                    let unexpected = |err: String| {
                        WorkerExecutorError::unknown(format!("Unexpected oplog entry read: {err}"))
                    };
                    let entry = if encoded.is_empty() {
                        None
                    } else {
                        let entry: golem_api_grpc::proto::golem::worker::OplogEntryWithIndex =
                            prost::Message::decode(encoded.as_slice()).map_err(|err| {
                                WorkerExecutorError::unknown(format!(
                                    "Failed to decode oplog entry: {err}"
                                ))
                            })?;
                        drop(encoded);
                        Some(PublicOplogEntryWithIndex::try_from(entry).map_err(unexpected)?)
                    };
                    Ok(PublicOplogEntryRead {
                        entry,
                        revision_scan: scan
                            .revision_scan
                            .ok_or("Missing revision_scan field".to_string())
                            .and_then(TryInto::try_into)
                            .map_err(unexpected)?,
                        scan: scan
                            .scan
                            .ok_or("Missing scan field".to_string())
                            .and_then(TryInto::try_into)
                            .map_err(unexpected)?,
                    })
                }
                Err(error) => Err(error.into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn search_oplog(
        &self,
        agent_id: &AgentId,
        cursor: Option<OplogCursor>,
        count: u64,
        query: String,
        claims: ClaimVisibility,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        auth_ctx: AuthCtx,
    ) -> Result<GetOplogResponse, WorkerServiceError> {
        let agent_id = *agent_id;
        self.call_worker_executor(
            agent_id,
            "search_oplog",
            move |worker_executor_client| {
                let agent_id = agent_id;
                let query_clone = query.clone();
                Box::pin(
                    worker_executor_client.search_oplog(workerexecutor::v1::SearchOplogRequest {
                        agent_id: Some(agent_id.into()),
                        query: query_clone,
                        cursor: cursor.clone().map(|c| c.into()),
                        count,
                        environment_id: Some(environment_id.into()),
                        auth_ctx: Some(auth_ctx.clone().into()),
                        claims: claims.to_protobuf(),
                        expected_fingerprint: Some(expected_fingerprint.0.into()),
                    }),
                )
            },
            |response| match response.into_inner() {
                workerexecutor::v1::SearchOplogResponse {
                    result:
                    Some(golem_api_grpc::proto::golem::workerexecutor::v1::search_oplog_response::Result::Success(
                             workerexecutor::v1::SearchOplogSuccessResponse {
                                 entries,
                                 next,
                                 last_index,
                             },
                         )),
                } => {
                    let entries: Vec<PublicOplogPageEntry> = entries
                        .into_iter()
                        .map(|e| e.try_into())
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|err| WorkerExecutorError::unknown(format!("Unexpected oplog entries in error: {err}")))?;
                    let first_index_in_chunk = entries.first().map(|entry| entry.oplog_index()).unwrap_or(OplogIndex::INITIAL).into();
                    Ok(GetOplogResponse {
                        entries,
                        next: next.map(|c| c.into()),
                        first_index_in_chunk,
                        last_index,
                        scan: None,
                    })
                }
                SearchOplogResponse {
                    result: Some(workerexecutor::v1::search_oplog_response::Result::Failure(err)),
                } => Err(err.into()),
                SearchOplogResponse { .. } => Err("Empty response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
            .await
    }

    async fn get_agent_log(
        &self,
        agent_id: &AgentId,
        cursor: Option<OplogCursor>,
        count: u64,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        auth_ctx: AuthCtx,
    ) -> Result<GetOplogResponse, WorkerServiceError> {
        let agent_id = *agent_id;
        self.call_worker_executor(
            agent_id,
            "get_agent_log",
            move |worker_executor_client| {
                Box::pin(worker_executor_client.get_agent_log(
                    workerexecutor::v1::GetAgentLogRequest {
                        agent_id: Some(agent_id.into()),
                        environment_id: Some(environment_id.into()),
                        auth_ctx: Some(auth_ctx.clone().into()),
                        cursor: cursor.clone().map(|c| c.into()),
                        count,
                        expected_fingerprint: Some(expected_fingerprint.0.into()),
                    },
                ))
            },
            |response| match response.into_inner().result {
                Some(workerexecutor::v1::get_agent_log_response::Result::Success(
                    workerexecutor::v1::SearchOplogSuccessResponse {
                        entries,
                        next,
                        last_index,
                    },
                )) => {
                    let entries: Vec<PublicOplogPageEntry> = entries
                        .into_iter()
                        .map(|e| e.try_into())
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|err| {
                            WorkerExecutorError::unknown(format!(
                                "Unexpected oplog entries in error: {err}"
                            ))
                        })?;
                    let first_index_in_chunk = entries
                        .first()
                        .map(|entry| entry.oplog_index())
                        .unwrap_or(OplogIndex::INITIAL)
                        .into();
                    Ok(GetOplogResponse {
                        entries,
                        next: next.map(|c| c.into()),
                        first_index_in_chunk,
                        last_index,
                        scan: None,
                    })
                }
                Some(workerexecutor::v1::get_agent_log_response::Result::Failure(err)) => {
                    Err(err.into())
                }
                None => Err("Empty response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn get_file_system_node(
        &self,
        agent_id: &AgentId,
        path: CanonicalFilePath,
        mode: FileReadMode,
        environment_id: EnvironmentId,
        account_id: AccountId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<(FileReadSource, Vec<ComponentFileSystemNode>)> {
        let agent_id = *agent_id;
        let path_clone = path.clone();
        self.call_worker_executor(
            agent_id,
            "get_file_system_node",
            move |worker_executor_client| {
                let agent_id = agent_id;
                Box::pin(worker_executor_client.get_file_system_node(
                    workerexecutor::v1::GetFileSystemNodeRequest {
                        agent_id: Some(agent_id.into()),
                        component_owner_account_id: Some(account_id.into()),
                        path: path_clone.to_string(),
                        environment_id: Some(environment_id.into()),
                        auth_ctx: Some(auth_ctx.clone().into()),
                        caller: Some(Caller::anonymous().into()),
                        mode: golem_api_grpc::proto::golem::worker::FileReadMode::from(mode) as i32,
                    },
                ))
            },
            |response| {
                let response = response.into_inner();
                let source = || {
                    response
                        .source
                        .ok_or(FileReadError::InvalidResponse)
                        .and_then(FileReadSource::try_from)
                        .map_err(WorkerServiceError::FileRead)
                };
                match response.result.clone() {
                    Some(
                        workerexecutor::v1::get_file_system_node_response::Result::DirSuccess(
                            success,
                        ),
                    ) => {
                        let nodes = success
                            .nodes
                            .into_iter()
                            .map(|v| {
                                ComponentFileSystemNode::try_from(v).map_err(|_| {
                                    WorkerServiceError::Internal(
                                        "Failed to convert node".to_string(),
                                    )
                                })
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        Ok((source()?, nodes))
                    }
                    Some(workerexecutor::v1::get_file_system_node_response::Result::Failure(
                        err,
                    )) => Err(err.into()),
                    Some(workerexecutor::v1::get_file_system_node_response::Result::ReadError(
                        err,
                    )) => Err(WorkerServiceError::FileRead(
                        FileReadError::try_from(err).unwrap_or(FileReadError::InvalidResponse),
                    )
                    .into()),
                    Some(workerexecutor::v1::get_file_system_node_response::Result::NotFound(
                        _,
                    )) => Err(WorkerServiceError::FileNotFound(path.clone()).into()),
                    Some(
                        workerexecutor::v1::get_file_system_node_response::Result::FileSuccess(
                            file_response,
                        ),
                    ) => {
                        let file_node = file_response
                            .file
                            .ok_or(WorkerServiceError::Internal(
                                "Missing file data in response".to_string(),
                            ))?
                            .try_into()
                            .map_err(|_| {
                                WorkerServiceError::Internal(
                                    "Failed to convert file node".to_string(),
                                )
                            })?;
                        Ok((source()?, vec![file_node]))
                    }
                    None => Err("Empty response".into()),
                }
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn get_agent_wallet(
        &self,
        agent_id: &AgentId,
        environment_id: EnvironmentId,
        account_id: AccountId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<Vec<StoredCard>> {
        let agent_id = *agent_id;
        self.call_worker_executor(
            agent_id,
            "get_agent_wallet",
            move |worker_executor_client| {
                let agent_id = agent_id;
                Box::pin(worker_executor_client.get_agent_wallet(
                    workerexecutor::v1::GetAgentWalletRequest {
                        agent_id: Some(agent_id.into()),
                        component_owner_account_id: Some(account_id.into()),
                        environment_id: Some(environment_id.into()),
                        auth_ctx: Some(auth_ctx.clone().into()),
                        caller: Some(Caller::anonymous().into()),
                    },
                ))
            },
            |response| match response.into_inner() {
                workerexecutor::v1::GetAgentWalletResponse {
                    result:
                        Some(workerexecutor::v1::get_agent_wallet_response::Result::Success(
                            success,
                        )),
                } => success
                    .wallet_cards
                    .into_iter()
                    .map(|bytes| {
                        golem_common::serialization::deserialize(&bytes).map_err(|e| {
                            WorkerServiceError::Internal(format!(
                                "Failed to decode wallet card: {e}"
                            ))
                            .into()
                        })
                    })
                    .collect::<Result<Vec<_>, _>>(),
                workerexecutor::v1::GetAgentWalletResponse {
                    result: Some(workerexecutor::v1::get_agent_wallet_response::Result::Failure(err)),
                } => Err(err.into()),
                workerexecutor::v1::GetAgentWalletResponse { result: None } => {
                    Err("Empty response".into())
                }
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn get_file_contents(
        &self,
        target: &RoutedTarget,
        path: CanonicalFilePath,
        selection: FileByteSelection,
        mode: FileReadMode,
        environment_id: EnvironmentId,
        account_id: AccountId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<FileReadResponse> {
        validate_file_read_path(path.as_abs_str()).map_err(WorkerServiceError::FileRead)?;
        selection.validate().map_err(WorkerServiceError::FileRead)?;
        let agent_id = target.agent_id;
        let (target, _, component_id) = target.invoke_fields();
        let path_clone = path.clone();
        let (first, stream) = self
            .call_worker_executor(
                agent_id,
                "read_file",
                move |worker_executor_client| {
                    let request = workerexecutor::v1::GetFileContentsRequest {
                            target: Some(target.clone()),
                            component_id,
                            component_owner_account_id: Some(account_id.into()),
                            file_path: path_clone.to_string(),
                            environment_id: Some(environment_id.into()),
                            auth_ctx: Some(auth_ctx.clone().into()),
                            caller: Some(Caller::anonymous().into()),
                            selection: Some(selection.into()),
                            mode: golem_api_grpc::proto::golem::worker::FileReadMode::from(mode) as i32,
                        };
                    Box::pin(async move {
                        let mut stream = worker_executor_client.get_file_contents(request).await?.into_inner();
                        let first = stream.message().await?;
                        Ok((first, stream))
                    })
                },
                |(first, stream)| {
                    if let Some(workerexecutor::v1::GetFileContentsResponse {
                        result: Some(workerexecutor::v1::get_file_contents_response::Result::Failure(error)),
                    }) = &first {
                        return Err(error.clone().into());
                    }
                    Ok((first, stream))
                },
                WorkerServiceError::InternalCallError,
            )
            .await?;

        decode_file_read_response(
            futures::stream::iter(first.map(Ok)).chain(stream),
            selection,
        )
        .await
    }

    async fn activate_plugin(
        &self,
        agent_id: &AgentId,
        plugin_priority: PluginPriority,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        requester: Caller,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()> {
        let agent_id = *agent_id;
        self.call_worker_executor(
            agent_id,
            "activate_plugin",
            move |worker_executor_client| {
                let agent_id = agent_id;
                Box::pin(
                    worker_executor_client.activate_plugin(ActivatePluginRequest {
                        agent_id: Some(agent_id.into()),
                        plugin_priority: plugin_priority.0,
                        environment_id: Some(environment_id.into()),
                        expected_fingerprint: Some(expected_fingerprint.0.into()),
                        auth_ctx: Some(auth_ctx.clone().into()),
                        caller: Some(requester.clone().into()),
                    }),
                )
            },
            |response| match response.into_inner() {
                workerexecutor::v1::ActivatePluginResponse {
                    result: Some(workerexecutor::v1::activate_plugin_response::Result::Success(_)),
                } => Ok(()),
                workerexecutor::v1::ActivatePluginResponse {
                    result:
                    Some(workerexecutor::v1::activate_plugin_response::Result::Failure(err)),
                } => Err(err.into()),
                workerexecutor::v1::ActivatePluginResponse { .. } => Err("Empty response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
            .await?;

        Ok(())
    }

    async fn deactivate_plugin(
        &self,
        agent_id: &AgentId,
        plugin_priority: PluginPriority,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        requester: Caller,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()> {
        let agent_id = *agent_id;
        self.call_worker_executor(
            agent_id,
            "deactivate_plugin",
            move |worker_executor_client| {
                let agent_id = agent_id;
                Box::pin(
                    worker_executor_client.deactivate_plugin(DeactivatePluginRequest {
                        agent_id: Some(agent_id.into()),
                        plugin_priority: plugin_priority.0,
                        environment_id: Some(environment_id.into()),
                        expected_fingerprint: Some(expected_fingerprint.0.into()),
                        auth_ctx: Some(auth_ctx.clone().into()),
                        caller: Some(requester.clone().into()),
                    }),
                )
            },
            |response| match response.into_inner() {
                workerexecutor::v1::DeactivatePluginResponse {
                    result: Some(workerexecutor::v1::deactivate_plugin_response::Result::Success(_)),
                } => Ok(()),
                workerexecutor::v1::DeactivatePluginResponse {
                    result:
                    Some(workerexecutor::v1::deactivate_plugin_response::Result::Failure(err)),
                } => Err(err.into()),
                workerexecutor::v1::DeactivatePluginResponse { .. } => Err("Empty response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
            .await?;

        Ok(())
    }

    async fn fork_worker(
        &self,
        source_agent_id: &AgentId,
        target_agent_id: &AgentId,
        oplog_index_cut_off: OplogIndex,
        environment_id: EnvironmentId,
        account_id: AccountId,
        account_email: AccountEmail,
        caller: Caller,
        expected_fingerprint: AgentFingerprint,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()> {
        let source_agent_id = *source_agent_id;
        let target_agent_id = *target_agent_id;
        let caller: golem_api_grpc::proto::golem::component::Caller = caller.into();
        self.call_worker_executor(
            source_agent_id,
            "fork_worker",
            move |worker_executor_client| {
                let source_agent_id = source_agent_id;
                let target_agent_id = target_agent_id;
                Box::pin(worker_executor_client.fork_worker(ForkWorkerRequest {
                    source_agent_id: Some(source_agent_id.into()),
                    target_agent_id: Some(target_agent_id.into()),
                    component_owner_account_id: Some(account_id.into()),
                    component_owner_account_email: account_email.as_str().to_string(),
                    oplog_index_cutoff: oplog_index_cut_off.into(),
                    expected_fingerprint: Some(expected_fingerprint.0.into()),
                    environment_id: Some(environment_id.into()),
                    auth_ctx: Some(auth_ctx.clone().into()),
                    caller: Some(caller.clone()),
                    never_live: false,
                }))
            },
            |response| match response.into_inner() {
                workerexecutor::v1::ForkWorkerResponse {
                    result: Some(workerexecutor::v1::fork_worker_response::Result::Success(_)),
                } => Ok(()),
                workerexecutor::v1::ForkWorkerResponse {
                    result: Some(workerexecutor::v1::fork_worker_response::Result::Failure(err)),
                } => Err(err.into()),
                workerexecutor::v1::ForkWorkerResponse { .. } => Err("Empty response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await?;
        Ok(())
    }

    async fn revert_worker(
        &self,
        agent_id: &AgentId,
        target: RevertWorkerTarget,
        resolved_revert: Option<ResolvedRevert>,
        environment_id: EnvironmentId,
        expected_fingerprint: AgentFingerprint,
        requester: Caller,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()> {
        let agent_id = *agent_id;
        self.call_worker_executor(
            agent_id,
            "revert_worker",
            move |worker_executor_client| {
                let agent_id = agent_id;
                let target = target.clone();
                let resolved_revert = resolved_revert.clone();
                Box::pin(worker_executor_client.revert_worker(RevertWorkerRequest {
                    agent_id: Some(agent_id.into()),
                    target: Some(target.into()),
                    environment_id: Some(environment_id.into()),
                    expected_fingerprint: Some(expected_fingerprint.0.into()),
                    auth_ctx: Some(auth_ctx.clone().into()),
                    caller: Some(requester.clone().into()),
                    resolved_revert: resolved_revert.map(|resolved| {
                        golem_api_grpc::proto::golem::common::ResolvedRevert {
                            last_oplog_index: resolved.last_oplog_index.as_u64(),
                        }
                    }),
                }))
            },
            |response| match response.into_inner() {
                workerexecutor::v1::RevertWorkerResponse {
                    result: Some(workerexecutor::v1::revert_worker_response::Result::Success(_)),
                } => Ok(()),
                workerexecutor::v1::RevertWorkerResponse {
                    result: Some(workerexecutor::v1::revert_worker_response::Result::Failure(err)),
                } => Err(err.into()),
                workerexecutor::v1::RevertWorkerResponse { .. } => Err("Empty response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await?;
        Ok(())
    }

    async fn resolve_revert_last_invocations(
        &self,
        agent_id: &AgentId,
        number_of_invocations: u64,
        environment_id: EnvironmentId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<ResolvedRevert> {
        let agent_id = *agent_id;
        self.call_worker_executor(
            agent_id,
            "resolve_revert_last_invocations",
            move |worker_executor_client| {
                let agent_id = agent_id;
                Box::pin(worker_executor_client.resolve_revert_last_invocations(
                    ResolveRevertLastInvocationsRequest {
                        agent_id: Some(agent_id.into()),
                        number_of_invocations,
                        environment_id: Some(environment_id.into()),
                        auth_ctx: Some(auth_ctx.clone().into()),
                    },
                ))
            },
            |response| match response.into_inner() {
                workerexecutor::v1::ResolveRevertLastInvocationsResponse {
                    result:
                        Some(
                            workerexecutor::v1::resolve_revert_last_invocations_response::Result::Success(
                                resolved,
                            ),
                        ),
                } => Ok(ResolvedRevert {
                    last_oplog_index: OplogIndex::from_u64(resolved.last_oplog_index),
                }),
                workerexecutor::v1::ResolveRevertLastInvocationsResponse {
                    result:
                        Some(
                            workerexecutor::v1::resolve_revert_last_invocations_response::Result::Failure(
                                err,
                            ),
                        ),
                } => Err(err.into()),
                workerexecutor::v1::ResolveRevertLastInvocationsResponse { .. } => {
                    Err("Empty response".into())
                }
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn cancel_invocation(
        &self,
        agent_id: &AgentId,
        idempotency_key: &golem_common::model::InvocationId,
        environment_id: EnvironmentId,
        requester: Option<Caller>,
        auth_ctx: AuthCtx,
        expected_fingerprint: Option<AgentFingerprint>,
    ) -> WorkerResult<bool> {
        let agent_id = *agent_id;
        let idempotency_key = *idempotency_key;
        let canceled = self.call_worker_executor(
            agent_id,
            "cancel_invocation",
            move |worker_executor_client| {
                let agent_id = agent_id;
                Box::pin(worker_executor_client.cancel_invocation(CancelInvocationRequest {
                    agent_id: Some(agent_id.into()),
                    idempotency_key: Some(idempotency_key.into()),
                    environment_id: Some(environment_id.into()),
                    expected_fingerprint: expected_fingerprint.map(|fingerprint| fingerprint.0.into()),
                    auth_ctx: Some(auth_ctx.clone().into()),
                    caller: requester.clone().map(Into::into),
                }))
            },
            |response| match response.into_inner() {
                workerexecutor::v1::CancelInvocationResponse {
                    result: Some(workerexecutor::v1::cancel_invocation_response::Result::Success(canceled)),
                } => Ok(canceled),
                workerexecutor::v1::CancelInvocationResponse {
                    result: Some(workerexecutor::v1::cancel_invocation_response::Result::Failure(err)),
                } => Err(err.into()),
                workerexecutor::v1::CancelInvocationResponse { .. } => Err("Empty response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
            .await?;
        Ok(canceled)
    }

    async fn get_invocation(
        &self,
        agent_id: &AgentId,
        invocation_id: &golem_common::model::InvocationId,
        environment_id: EnvironmentId,
        caller: InvocationCallerRead,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<workerexecutor::v1::GetInvocationSuccess> {
        let agent_id = *agent_id;
        let invocation_id = *invocation_id;
        self.call_worker_executor(
            agent_id,
            "get_invocation",
            move |worker_executor_client| {
                Box::pin(worker_executor_client.get_invocation(
                    workerexecutor::v1::GetInvocationRequest {
                        agent_id: Some(agent_id.into()),
                        environment_id: Some(environment_id.into()),
                        auth_ctx: Some(auth_ctx.clone().into()),
                        invocation_id: Some(invocation_id.0.into()),
                        claims: caller.claims().to_protobuf(),
                        expected_request_index: caller.expected_request_index(),
                        include_caller: caller != InvocationCallerRead::Skip,
                    },
                ))
            },
            |response| match response.into_inner().result {
                Some(workerexecutor::v1::get_invocation_response::Result::Success(success)) => {
                    Ok(success)
                }
                Some(workerexecutor::v1::get_invocation_response::Result::Failure(err)) => {
                    Err(err.into())
                }
                None => Err("Empty response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn list_invocations(
        &self,
        agent_id: &AgentId,
        request: workerexecutor::v1::ListInvocationsRequest,
        environment_id: EnvironmentId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<workerexecutor::v1::ListInvocationsSuccess> {
        let request = workerexecutor::v1::ListInvocationsRequest {
            agent_id: Some((*agent_id).into()),
            environment_id: Some(environment_id.into()),
            auth_ctx: Some(auth_ctx.into()),
            ..request
        };
        self.call_worker_executor(
            *agent_id,
            "list_invocations",
            move |worker_executor_client| {
                Box::pin(worker_executor_client.list_invocations(request.clone()))
            },
            |response| match response.into_inner().result {
                Some(workerexecutor::v1::list_invocations_response::Result::Success(success)) => {
                    Ok(success)
                }
                Some(workerexecutor::v1::list_invocations_response::Result::Failure(err)) => {
                    Err(err.into())
                }
                None => Err("Empty response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn lookup_invocations(
        &self,
        agent_id: &AgentId,
        scope: &IdempotencyScope,
        idempotency_key: &IdempotencyKey,
        operation: Option<String>,
        environment_id: EnvironmentId,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<Vec<workerexecutor::v1::InvocationSummary>> {
        let request = workerexecutor::v1::LookupInvocationsRequest {
            agent_id: Some((*agent_id).into()),
            environment_id: Some(environment_id.into()),
            auth_ctx: Some(auth_ctx.into()),
            idempotency_key: Some(idempotency_key.clone().into()),
            operation,
            scope: Some(scope.clone().into()),
        };
        self.call_worker_executor(
            *agent_id,
            "lookup_invocations",
            move |worker_executor_client| {
                Box::pin(worker_executor_client.lookup_invocations(request.clone()))
            },
            |response| match response.into_inner().result {
                Some(workerexecutor::v1::lookup_invocations_response::Result::Success(success)) => {
                    Ok(success.invocations)
                }
                Some(workerexecutor::v1::lookup_invocations_response::Result::Failure(err)) => {
                    Err(err.into())
                }
                None => Err("Empty response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn create_stream_session(
        &self,
        agent_id: &AgentId,
        request: CreateStreamSessionRequest,
    ) -> WorkerResult<CreateStreamSessionSuccess> {
        self.call_worker_executor(
            *agent_id,
            "create_stream_session",
            move |worker_executor_client| {
                Box::pin(worker_executor_client.create_stream_session(request.clone()))
            },
            |response| match response.into_inner() {
                workerexecutor::v1::CreateStreamSessionResponse {
                    result: Some(
                        workerexecutor::v1::create_stream_session_response::Result::Success(
                            success,
                        ),
                    ),
                } => Ok(success),
                workerexecutor::v1::CreateStreamSessionResponse {
                    result: Some(
                        workerexecutor::v1::create_stream_session_response::Result::Failure(error),
                    ),
                } => Err(error.into()),
                workerexecutor::v1::CreateStreamSessionResponse { .. } => {
                    Err("Empty create stream session response".into())
                }
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn read_stream_slot(
        &self,
        agent_id: &AgentId,
        request: ReadStreamSlotRequest,
    ) -> WorkerResult<Option<ReadStreamSlotSuccess>> {
        if request.admission
            == workerexecutor::v1::StreamSlotReadAdmission::TouchingOriginGet as i32
        {
            let routing_table = self
                .routing_table_service
                .get_routing_table()
                .await
                .map_err(|error| {
                    WorkerServiceError::InternalCallError(
                        CallWorkerExecutorError::FailedToGetRoutingTable(error),
                    )
                })?;
            let pod = routing_table.lookup(agent_id).ok_or_else(|| {
                WorkerServiceError::InternalCallError(
                    CallWorkerExecutorError::FailedToConnectToPod(Status::unavailable(format!(
                        "no active shard for agent {agent_id}"
                    ))),
                )
            })?;
            let response = self
                .worker_executor_clients
                .call_without_retry(
                    "read_stream_slot",
                    pod.uri(self.worker_executor_clients.uses_tls()),
                    move |client| {
                        let request = request.clone();
                        Box::pin(async move {
                            client
                                .read_stream_slot(request)
                                .await?
                                .into_inner()
                                .message()
                                .await?
                                .ok_or_else(|| {
                                    Status::internal("Empty read stream slot response stream")
                                })
                        })
                    },
                )
                .await
                .map_err(|status| {
                    WorkerServiceError::InternalCallError(
                        CallWorkerExecutorError::FailedToConnectToPod(status),
                    )
                })?;
            return match response.result {
                Some(workerexecutor::v1::read_stream_slot_response::Result::Success(success)) => {
                    Ok(Some(success))
                }
                Some(workerexecutor::v1::read_stream_slot_response::Result::Failure(error)) => {
                    let error: WorkerExecutorError =
                        error.try_into().map_err(WorkerServiceError::Internal)?;
                    Err(WorkerServiceError::GolemError(error))
                }
                Some(workerexecutor::v1::read_stream_slot_response::Result::NotFound(_)) => {
                    Ok(None)
                }
                None => Err(WorkerServiceError::Internal(
                    "Empty read stream slot response".into(),
                )),
            };
        }
        self.call_worker_executor(
            *agent_id,
            "read_stream_slot",
            move |worker_executor_client| {
                let request = request.clone();
                Box::pin(async move {
                    let mut responses = worker_executor_client
                        .read_stream_slot(request)
                        .await?
                        .into_inner();
                    responses
                        .message()
                        .await?
                        .ok_or_else(|| Status::internal("Empty read stream slot response stream"))
                })
            },
            |response| match response {
                workerexecutor::v1::ReadStreamSlotResponse {
                    result: Some(workerexecutor::v1::read_stream_slot_response::Result::Success(
                        success,
                    )),
                } => Ok(Some(success)),
                workerexecutor::v1::ReadStreamSlotResponse {
                    result: Some(workerexecutor::v1::read_stream_slot_response::Result::Failure(
                        error,
                    )),
                } => Err(error.into()),
                workerexecutor::v1::ReadStreamSlotResponse {
                    result: Some(workerexecutor::v1::read_stream_slot_response::Result::NotFound(_)),
                } => Ok(None),
                workerexecutor::v1::ReadStreamSlotResponse { .. } => {
                    Err("Empty read stream slot response".into())
                }
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn fork_stream_slot(
        &self,
        agent_id: &AgentId,
        request: workerexecutor::v1::ForkStreamSlotRequest,
    ) -> WorkerResult<workerexecutor::v1::fork_stream_slot_response::Result> {
        self.call_worker_executor(
            *agent_id,
            "fork_stream_slot",
            move |client| Box::pin(client.fork_stream_slot(request.clone())),
            |response| match response.into_inner().result {
                Some(workerexecutor::v1::fork_stream_slot_response::Result::Failure(error)) => {
                    Err(error.into())
                }
                Some(result) => Ok(result),
                None => Err("Empty fork stream slot response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn invoke_agent(
        &self,
        target: &RoutedTarget,
        method_name: Option<String>,
        method_parameters: Option<golem_common::model::agent::AgentMethodInput>,
        mode: i32,
        schedule_at: Option<::prost_types::Timestamp>,
        request_key: InvocationRequestKey,
        supplied_key: Option<IdempotencyKey>,
        invocation_context: Option<InvocationContext>,
        freshness_disposition: InvocationFreshnessDisposition,
        config: Vec<AgentConfigEntryDto>,
        environment_id: EnvironmentId,
        account_id: AccountId,
        auth_ctx: AuthCtx,
        caller: golem_api_grpc::proto::golem::component::Caller,
        ancestors: Option<golem_api_grpc::proto::golem::worker::InvocationAncestors>,
        scope_card: Option<golem_api_grpc::proto::golem::worker::EncodedScopeCard>,
        expected_fingerprint: Option<AgentFingerprint>,
        requires_own_record: bool,
    ) -> WorkerResult<AgentInvocationOutput> {
        let agent_id = target.agent_id;
        let target = target.clone();
        let first_dispatch = Arc::new(AtomicBool::new(true));
        let attempt_id = uuid::Uuid::new_v4();
        let accepted = Arc::new(OnceLock::new());
        let attempt_acceptance = accepted.clone();
        let captured_method_input = method_parameters
            .as_ref()
            .map(golem_common::serialization::serialize)
            .transpose()
            .map_err(WorkerServiceError::Internal)?;
        let idempotency_key = supplied_key.or_else(|| match &request_key {
            InvocationRequestKey::External { key, .. }
            | InvocationRequestKey::Internal(key)
            | InvocationRequestKey::RouteSession { key, .. } => Some(key.clone()),
            InvocationRequestKey::Unkeyed(_) => None,
        });

        let result = self
            .call_worker_executor(
                agent_id,
                "invoke_agent_session",
                move |worker_executor_client| {
                    let freshness_disposition =
                        freshness_disposition_for_dispatch(freshness_disposition, &first_dispatch);
                    let mut start = InvocationStart {
                        requires_own_record,
                        awaited_rpc_proof: None,
                        target: None,
                        constructor: None,
                        component_id: None,
                        method_name: method_name.clone(),
                        captured_method_input: captured_method_input.clone(),
                        allow_streams: false,
                        input: None,
                        idempotency_key: idempotency_key.clone().map(Into::into),
                        request_key: Some(request_key.clone().into()),
                        context: invocation_context.clone(),
                        auth_ctx: Some(auth_ctx.clone().into()),
                        caller: Some(caller.clone()),
                        environment_id: Some(environment_id.into()),
                        config: config.clone().into_iter().map(Into::into).collect(),
                        component_owner_account_id: Some(account_id.into()),
                        mode,
                        schedule_at,
                        freshness_disposition: match freshness_disposition {
                            InvocationFreshnessDisposition::MayExist => {
                                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                                    as i32
                            }
                            InvocationFreshnessDisposition::KnownFresh => {
                                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::KnownFresh
                                    as i32
                            }
                        },
                        attempt_id: Some(attempt_id.into()),
                        expected_callee_fingerprint: expected_fingerprint
                            .map(|fingerprint| fingerprint.0.into()),
                        durable_input_mappings: Vec::new(),
                        scope_card: scope_card.clone(),
                        origin_invocation: None,
                        external_tool: None,
                        ancestors: ancestors.clone(),
                    };
                    target.apply(&mut start);
                    let accepted = attempt_acceptance.clone();
                    Box::pin(async move {
                        let (accepted_at, _) = tokio::sync::watch::channel(None);
                        run_one_shot_invocation_session(worker_executor_client, start, &accepted, None, &accepted_at).await
                    })
                },
                |outcome| match outcome {
                    OneShotInvocationSessionResult::Success(output) => Ok(*output),
                    OneShotInvocationSessionResult::Accepted(_) => unreachable!("unbounded invocation wait"),
                    OneShotInvocationSessionResult::Rejected(rejected) => {
                        // A routing miss is retried on the shard's owner, like the typed failure
                        // an executor sends for the same condition after accepting.
                        match routing_miss_error(&rejected) {
                            Some(error) => {
                                tracing::debug!(
                                    %error,
                                    "Executor turned the invocation away as a routing miss"
                                );
                                Err(error.into())
                            }
                            None => Err(decode_invocation_rejection(rejected).into()),
                        }
                    }
                    OneShotInvocationSessionResult::Failure(error) => Err(error.into()),
                    OneShotInvocationSessionResult::ProtocolFailure(details) => {
                        Err(protocol_executor_error(details).into())
                    }
                },
                WorkerServiceError::InternalCallError,
            )
            .await
            .map_err(|error| accepted_invocation_error(error, &accepted))?;

        Ok(result)
    }

    async fn invoke_agent_session(
        &self,
        agent_id: &AgentId,
        request: InvocationRequestStream,
    ) -> WorkerResult<InvocationResponseStream> {
        // An executor that does not own the agent's shard rejects the session before accepting
        // it, and no input may precede acceptance. So the opening frame alone is dispatched, and
        // is dispatched again after the routing table is refreshed, exactly like the unary path;
        // the caller's input is attached only to the executor that accepted. A transport failure
        // before the decision arrives also sends the opening frame again, with the same attempt
        // id and downgraded to MayExist, as the unary path does. Two consequences: input a caller
        // sends too early is held until acceptance, so it is the response validator rather than
        // the executor that refuses it; and while no executor owns the shard the session waits,
        // which keeps a WebSocket session's connection open for as long as that lasts.
        let mut request = request;
        let first = request.next().await.ok_or_else(|| {
            WorkerServiceError::Internal(
                "invocation session request ended before start".to_string(),
            )
        })?;
        let first_dispatch = Arc::new(AtomicBool::new(true));

        let dispatch = self
            .call_worker_executor(
                *agent_id,
                "invoke_agent_session",
                move |worker_executor_client| {
                    let mut first = first.clone();
                    if let Some(invocation_request::Request::Start(start)) = &mut first.request
                        && start.freshness_disposition
                            == golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::KnownFresh
                                as i32
                        && freshness_disposition_for_dispatch(
                            InvocationFreshnessDisposition::KnownFresh,
                            &first_dispatch,
                        ) == InvocationFreshnessDisposition::MayExist
                    {
                        start.freshness_disposition =
                            golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                                as i32;
                    }
                    Box::pin(dispatch_invocation_session(worker_executor_client, first))
                },
                |dispatch| match dispatch.routing_miss() {
                    Some(error) => {
                        tracing::debug!(
                            %error,
                            "Executor turned the invocation session away as a routing miss"
                        );
                        Err(error.into())
                    }
                    None => Ok(dispatch),
                },
                WorkerServiceError::InternalCallError,
            )
            .await?;

        if dispatch.accepted() {
            let tail = dispatch.tail;
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        item = request.next() => match item {
                            Some(item) => {
                                if tail.send(item).await.is_err() {
                                    break;
                                }
                            }
                            None => break,
                        },
                        // The session ended on the executor's side while the caller still had
                        // input to send; stop holding the caller's stream.
                        _ = tail.closed() => break,
                    }
                }
            });
        }
        Ok(Box::pin(
            futures::stream::iter(dispatch.decision.map(Ok)).chain(dispatch.responses),
        ))
    }

    async fn invoke_agent_session_one_shot(
        &self,
        agent_id: &AgentId,
        start: InvocationStart,
        result_wait: Option<std::time::Duration>,
    ) -> WorkerResult<OneShotInvocationOutput> {
        let agent_id = *agent_id;
        let first_dispatch = Arc::new(AtomicBool::new(true));
        let accepted = Arc::new(OnceLock::new());
        let attempt_acceptance = accepted.clone();
        let (accepted_at, acceptance_time) = tokio::sync::watch::channel(None);
        let invocation = self.call_worker_executor(
            agent_id,
            "invoke_agent_session",
            move |worker_executor_client| {
                let mut start = start.clone();
                let requested = if start.freshness_disposition
                    == golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::KnownFresh
                        as i32
                {
                    InvocationFreshnessDisposition::KnownFresh
                } else {
                    InvocationFreshnessDisposition::MayExist
                };
                start.freshness_disposition = match freshness_disposition_for_dispatch(
                    requested,
                    &first_dispatch,
                ) {
                    InvocationFreshnessDisposition::KnownFresh => golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::KnownFresh as i32,
                    InvocationFreshnessDisposition::MayExist => golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist as i32,
                };
                let accepted = attempt_acceptance.clone();
                let accepted_at = accepted_at.clone();
                Box::pin(async move {
                    run_one_shot_invocation_session(worker_executor_client, start, &accepted, result_wait, &accepted_at).await
                })
            },
            |outcome| match outcome {
                OneShotInvocationSessionResult::Success(output) => Ok(OneShotInvocationOutput::Completed(output)),
                OneShotInvocationSessionResult::Accepted(accepted) => Ok(OneShotInvocationOutput::Accepted(accepted)),
                OneShotInvocationSessionResult::Rejected(rejected) => {
                    // A routing miss is retried on the shard's owner, as in `invoke_agent`.
                    match routing_miss_error(&rejected) {
                        Some(error) => Err(error.into()),
                        None => Err(decode_invocation_rejection(rejected).into()),
                    }
                }
                OneShotInvocationSessionResult::Failure(error) => Err(error.into()),
                OneShotInvocationSessionResult::ProtocolFailure(details) => {
                    Err(WorkerExecutorError::invalid_request(details).into())
                }
            },
            WorkerServiceError::InternalCallError,
        );
        await_one_shot_invocation(invocation, &accepted, result_wait, acceptance_time).await
    }

    async fn control_export_stream(
        &self,
        agent_id: &AgentId,
        request: DurableStreamAttachmentControlRequest,
    ) -> WorkerResult<ExportStreamControlResult> {
        use workerexecutor::v1::durable_stream_attachment_control_response::Result;
        self.call_worker_executor(
            *agent_id,
            "control_export_stream",
            move |client| Box::pin(client.control_durable_stream_attachment(request.clone())),
            |response| match response.into_inner().result {
                Some(Result::ExportResult(result)) => ExportStreamControlResult::try_from(result)
                    .map_err(|_| "Invalid export stream control result".into()),
                Some(Result::Failure(error)) => Err(error.into()),
                _ => Err("Invalid export stream control response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn append_to_stream_slot(
        &self,
        agent_id: &AgentId,
        request: workerexecutor::v1::AppendToStreamSlotRequest,
    ) -> WorkerResult<workerexecutor::v1::AppendToStreamSlotResponse> {
        let routing_table = self
            .routing_table_service
            .get_routing_table()
            .await
            .map_err(|error| {
                WorkerServiceError::InternalCallError(
                    CallWorkerExecutorError::FailedToGetRoutingTable(error),
                )
            })?;
        let pod = routing_table.lookup(agent_id).ok_or_else(|| {
            WorkerServiceError::InternalCallError(CallWorkerExecutorError::FailedToConnectToPod(
                Status::unavailable(format!("no active shard for agent {agent_id}")),
            ))
        })?;
        // A plain append has no retry identity. Let the HTTP producer decide whether
        // to retry an ambiguous response, rather than silently appending twice.
        let response = self
            .worker_executor_clients
            .call_without_retry(
                "append_to_stream_slot",
                pod.uri(self.worker_executor_clients.uses_tls()),
                move |client| Box::pin(client.append_to_stream_slot(request.clone())),
            )
            .await
            .map_err(|status| {
                WorkerServiceError::InternalCallError(
                    CallWorkerExecutorError::FailedToConnectToPod(status),
                )
            })?;
        let response = response.into_inner();
        match response.result.as_ref() {
            Some(workerexecutor::v1::append_to_stream_slot_response::Result::Failure(error)) => {
                let error: WorkerExecutorError = error
                    .clone()
                    .try_into()
                    .map_err(WorkerServiceError::Internal)?;
                Err(WorkerServiceError::GolemError(error))
            }
            Some(_) => Ok(response),
            None => Err(WorkerServiceError::Internal(
                "Empty append stream response".into(),
            )),
        }
    }
    async fn control_durable_stream_attachment(
        &self,
        producer_agent_id: &AgentId,
        producer_environment_id: EnvironmentId,
        consumer_agent_id: &AgentId,
        consumer_environment_id: EnvironmentId,
        expected_consumer_fingerprint: AgentFingerprint,
        payload: Vec<u8>,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<bool> {
        let producer_agent_id = *producer_agent_id;
        let consumer_agent_id = *consumer_agent_id;
        self.call_worker_executor(
            producer_agent_id,
            "control_durable_stream_attachment",
            move |worker_executor_client| {
                Box::pin(worker_executor_client.control_durable_stream_attachment(
                    DurableStreamAttachmentControlRequest {
                        producer_agent_id: Some(producer_agent_id.into()),
                        producer_environment_id: Some(producer_environment_id.into()),
                        payload: payload.clone(),
                        consumer_agent_id: Some(consumer_agent_id.into()),
                        consumer_environment_id: Some(consumer_environment_id.into()),
                        expected_consumer_fingerprint: Some(expected_consumer_fingerprint.0.into()),
                        auth_ctx: Some(auth_ctx.clone().into()),
                        export_control: None,
                    },
                ))
            },
            |response| match response.into_inner() {
                workerexecutor::v1::DurableStreamAttachmentControlResponse {
                    result: Some(
                        workerexecutor::v1::durable_stream_attachment_control_response::Result::Replayed(
                            replayed,
                        ),
                    ),
                } => Ok(replayed),
                workerexecutor::v1::DurableStreamAttachmentControlResponse {
                    result: Some(
                        workerexecutor::v1::durable_stream_attachment_control_response::Result::Failure(
                            error,
                        ),
                    ),
                } => Err(error.into()),
                _ => Err("Empty durable stream attachment control response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn read_durable_stream_segment(
        &self,
        producer_agent_id: &AgentId,
        producer_environment_id: EnvironmentId,
        consumer_agent_id: Option<&AgentId>,
        consumer_environment_id: Option<EnvironmentId>,
        expected_consumer_fingerprint: Option<AgentFingerprint>,
        payload: Vec<u8>,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<Vec<u8>> {
        let producer_agent_id = *producer_agent_id;
        let consumer_agent_id = consumer_agent_id.cloned();
        self.call_worker_executor(
            producer_agent_id,
            "read_durable_stream_segment",
            move |worker_executor_client| {
                Box::pin(worker_executor_client.read_durable_stream_segment(
                    DurableStreamSegmentReadRequest {
                        producer_agent_id: Some(producer_agent_id.into()),
                        producer_environment_id: Some(producer_environment_id.into()),
                        payload: payload.clone(),
                        consumer_agent_id: consumer_agent_id.map(Into::into),
                        consumer_environment_id: consumer_environment_id.map(Into::into),
                        expected_consumer_fingerprint: expected_consumer_fingerprint
                            .map(|fingerprint| fingerprint.0.into()),
                        auth_ctx: Some(auth_ctx.clone().into()),
                    },
                ))
            },
            |response| match response.into_inner() {
                workerexecutor::v1::DurableStreamSegmentReadResponse {
                    result: Some(
                        workerexecutor::v1::durable_stream_segment_read_response::Result::Payload(
                            payload,
                        ),
                    ),
                } => Ok(payload),
                workerexecutor::v1::DurableStreamSegmentReadResponse {
                    result: Some(
                        workerexecutor::v1::durable_stream_segment_read_response::Result::Failure(
                            error,
                        ),
                    ),
                } => Err(error.into()),
                _ => Err("Empty durable stream segment read response".into()),
            },
            WorkerServiceError::InternalCallError,
        )
        .await
    }

    async fn deliver_card_transfer(
        &self,
        target_agent_id: &AgentId,
        environment_id: EnvironmentId,
        transfer_id: uuid::Uuid,
        source_card_id: CardId,
        card: StoredCard,
        auth_ctx: AuthCtx,
    ) -> WorkerResult<()> {
        let target_agent_id = *target_agent_id;
        let card = desert_rust::serialize_to_byte_vec(&card)
            .map_err(|error| WorkerServiceError::Internal(error.to_string()))?;

        self.call_worker_executor(
            target_agent_id,
            "deliver_card_transfer",
            move |worker_executor_client| {
                let target_agent_id = target_agent_id;
                let card = card.clone();
                let auth_ctx = auth_ctx.clone();
                Box::pin(
                    worker_executor_client.deliver_card_transfer(DeliverCardTransferRequest {
                        target_agent_id: Some(target_agent_id.into()),
                        environment_id: Some(environment_id.into()),
                        transfer_id: Some(transfer_id.into()),
                        card,
                        auth_ctx: Some(auth_ctx.into()),
                        source_card_id: Some(source_card_id.0.into()),
                    }),
                )
            },
            |response| match response.into_inner() {
                workerexecutor::v1::DeliverCardTransferResponse {
                    result:
                        Some(
                            workerexecutor::v1::deliver_card_transfer_response::Result::Success(_),
                        ),
                } => Ok(()),
                workerexecutor::v1::DeliverCardTransferResponse {
                    result:
                        Some(
                            workerexecutor::v1::deliver_card_transfer_response::Result::Failure(
                                error,
                            ),
                        ),
                } => Err(error.into()),
                workerexecutor::v1::DeliverCardTransferResponse { .. } => {
                    Err("Empty response".into())
                }
            },
            WorkerServiceError::InternalCallError,
        )
        .await?;

        Ok(())
    }

    async fn process_oplog_entries(
        &self,
        target_agent_id: &AgentId,
        environment_id: EnvironmentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        idempotency_key: golem_common::model::InvocationId,
        account_id: AccountId,
        config: Vec<golem_api_grpc::proto::golem::worker::TypedAgentConfigEntry>,
        metadata: golem_api_grpc::proto::golem::worker::AgentMetadata,
        first_entry_index: OplogIndex,
        entries: Vec<golem_api_grpc::proto::golem::worker::RawOplogEntry>,
        auth_ctx: AuthCtx,
        caller: golem_api_grpc::proto::golem::component::Caller,
    ) -> WorkerResult<()> {
        let target_agent_id = *target_agent_id;
        self.call_worker_executor(
            target_agent_id,
            "process_oplog_entries",
            move |worker_executor_client| {
                let target_agent_id = target_agent_id;
                Box::pin(
                    worker_executor_client
                        .process_oplog_entries(ProcessOplogEntriesRequest {
                            agent_id: Some(target_agent_id.into()),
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
                            caller: Some(caller.clone()),
                        }),
                )
            },
            |response| match response.into_inner() {
                workerexecutor::v1::ProcessOplogEntriesResponse {
                    result:
                        Some(
                            workerexecutor::v1::process_oplog_entries_response::Result::Success(_),
                        ),
                } => Ok(()),
                workerexecutor::v1::ProcessOplogEntriesResponse {
                    result:
                        Some(
                            workerexecutor::v1::process_oplog_entries_response::Result::Failure(err),
                        ),
                } => Err(err.into()),
                workerexecutor::v1::ProcessOplogEntriesResponse { .. } => {
                    Err("Empty response".into())
                }
            },
            WorkerServiceError::InternalCallError,
        )
        .await?;
        Ok(())
    }
}

/// The fingerprint of the agent that a create response reports. The executor must have created
/// the agent at the routed ID, because the routed ID is the one the caller receives.
fn created_fingerprint(
    success: workerexecutor::v1::CreateWorkerSuccessResponse,
    routed: AgentId,
) -> Result<AgentFingerprint, ResponseMapResult> {
    let fingerprint = success
        .instance_id
        .ok_or("Missing instance_id in create response")?;
    let created: AgentId = success
        .agent_id
        .ok_or("Missing agent_id in create response")?
        .try_into()
        .map_err(|err: String| ResponseMapResult::Other(WorkerServiceError::Internal(err)))?;
    if created != routed {
        return Err(ResponseMapResult::Other(WorkerServiceError::Internal(
            format!("The executor created agent {created} instead of the routed agent {routed}"),
        )));
    }
    Ok(AgentFingerprint(fingerprint.into()))
}

/// One attempt's worth of `delete_worker` reply handling.
///
/// Reads the reply against the dispatch count, and takes the dispatch back out
/// of the count when the executor proved it touched nothing. Shared with the
/// retry closure in [`WorkerExecutorWorkerClient::delete`] so that a test can
/// drive a real sequence of attempts through the same arithmetic.
fn handle_delete_reply(
    response: workerexecutor::v1::DeleteWorkerResponse,
    dispatches: &AtomicU64,
) -> Result<(), ResponseMapResult> {
    let reply = map_delete_worker_response(response, dispatches.load(Ordering::SeqCst));
    if reply.touched_nothing {
        dispatches.fetch_sub(1, Ordering::SeqCst);
    }
    reply.result
}

/// What a `delete_worker` reply means for the caller, and what it proves about
/// the dispatch that produced it.
struct DeleteReply {
    result: Result<(), ResponseMapResult>,
    /// Set when the executor turned the dispatch away before touching the
    /// agent, so it must not be counted among the dispatches that might have
    /// deleted it.
    touched_nothing: bool,
}

impl DeleteReply {
    /// The executor answered for this agent.
    fn answered(result: Result<(), ResponseMapResult>) -> Self {
        Self {
            result,
            touched_nothing: false,
        }
    }

    /// The executor refused the dispatch before looking the agent up.
    fn turned_away(error: ResponseMapResult) -> Self {
        Self {
            result: Err(error),
            touched_nothing: true,
        }
    }
}

/// Reads a `delete_worker` reply, given how many dispatches of the request
/// might have reached the executor.
///
/// Deleting is not idempotent in its *response*. `delete_worker_internal` opens
/// with a metadata lookup and reports the agent missing when there is nothing
/// left to delete, so a delete that landed and then lost its reply comes back on
/// the next dispatch as though the agent had never existed. That is what an
/// executor dying between doing the work and answering produces: the agent is
/// really gone, and the caller is told it was never there.
///
/// So a not-found answer is only trustworthy while this is the only dispatch
/// that could have done anything. Past that, the agent being absent is equally
/// well explained by an earlier dispatch of this very delete having done it, and
/// the delete is reported as having succeeded.
///
/// Which is why the routing refusals are singled out rather than just passed
/// through. `delete_worker_internal` checks it owns the agent *before* it looks
/// up metadata, and the storage refuses the oplog delete of an executor that has
/// lost the shard, so a dispatch answered with `InvalidShardId` or
/// `ShardingNotReady` removed no oplog. It confirms its epoch before removing
/// anything else, so the only other state it can have removed is what the new
/// owner rebuilds from that oplog. It may still have stopped the agent's runtime,
/// recorded `ConsumerDeleting` and sent `finalize_attachment` RPCs, which the new
/// owner's deletion repeats. It is retried, and if it still counted, the honest
/// not-found that came back from the real owner would be reported to the caller
/// as a successful delete —
/// which for an ordinary rebalance over an agent that never existed needs no
/// crash at all to happen.
///
/// What stops this from swallowing the answer #3133 deliberately introduced is
/// that `WorkerService::delete` settles existence with a *read* before any
/// delete goes out. An agent that was never there is refused up there, and never
/// reaches this. So by the time a not-found arrives here, the agent did exist
/// when the caller asked, and something removed it since.
///
/// Which leaves one case rounding the other way: the agent existed at that read
/// and a *third party* deleted it before an earlier dispatch of ours landed. The
/// caller sees success for a delete somebody else performed. It is narrow, it
/// needs a concurrent deleter, and the agent is gone either way.
///
/// Every other failure is passed through unchanged at any dispatch count.
fn map_delete_worker_response(
    response: workerexecutor::v1::DeleteWorkerResponse,
    dispatches: u64,
) -> DeleteReply {
    match response {
        workerexecutor::v1::DeleteWorkerResponse {
            result: Some(workerexecutor::v1::delete_worker_response::Result::Success(_)),
        } => DeleteReply::answered(Ok(())),
        workerexecutor::v1::DeleteWorkerResponse {
            result: Some(workerexecutor::v1::delete_worker_response::Result::Failure(err)),
        } => {
            let mapped: ResponseMapResult = err.into();
            match mapped {
                error @ (ResponseMapResult::InvalidShardId { .. }
                | ResponseMapResult::ShardingNotReady) => DeleteReply::turned_away(error),
                ResponseMapResult::Expected(WorkerServiceError::GolemError(
                    WorkerExecutorError::AgentNotFound { .. },
                )) if dispatches > 1 => DeleteReply::answered(Ok(())),
                other => DeleteReply::answered(Err(other)),
            }
        }
        workerexecutor::v1::DeleteWorkerResponse { .. } => {
            DeleteReply::answered(Err("Empty response".into()))
        }
    }
}

fn is_filter_with_running_status(filter: &AgentFilter) -> bool {
    match filter {
        AgentFilter::Status(f)
            if f.value == AgentStatus::Running && f.comparator == FilterComparator::Equal =>
        {
            true
        }
        AgentFilter::And(f) => f.filters.iter().any(is_filter_with_running_status),
        _ => false,
    }
}

/// The filter for a resident running-agent snapshot. The enumeration of
/// running agents has no default durability mode, so the filter gets the default of the full
/// enumeration: durable agents only, unless the filter mentions a mode.
fn running_metadata_fast_path_filter(filter: &Option<AgentFilter>) -> Option<AgentFilter> {
    let filter = filter.as_ref()?;
    if !is_filter_with_running_status(filter) {
        return None;
    }
    Some(if filter.mentions_mode() {
        filter.clone()
    } else {
        filter.and(AgentFilter::new_mode(
            FilterComparator::Equal,
            AgentMode::Durable,
        ))
    })
}

#[cfg(test)]
mod running_metadata_fast_path_tests {
    use super::running_metadata_fast_path_filter;
    use golem_common::base_model::worker_filter::FilterComparator;
    use golem_common::model::agent::AgentMode;
    use golem_common::model::{AgentFilter, AgentStatus};
    use test_r::test;

    fn running() -> AgentFilter {
        AgentFilter::new_status(FilterComparator::Equal, AgentStatus::Running)
    }

    fn mode(mode: AgentMode) -> AgentFilter {
        AgentFilter::new_mode(FilterComparator::Equal, mode)
    }

    #[test]
    fn fast_path_lists_durable_agents_unless_the_filter_mentions_a_mode() {
        assert_eq!(
            running_metadata_fast_path_filter(&Some(running())),
            Some(AgentFilter::new_and(vec![
                running(),
                mode(AgentMode::Durable)
            ]))
        );
        let ephemeral = AgentFilter::new_and(vec![
            running(),
            AgentFilter::new_or(vec![mode(AgentMode::Ephemeral), mode(AgentMode::Durable)]),
        ]);
        assert_eq!(
            running_metadata_fast_path_filter(&Some(ephemeral.clone())),
            Some(ephemeral)
        );
    }
}

#[cfg(test)]
mod freshness_tests {
    use super::freshness_disposition_for_dispatch;
    use golem_common::model::agent::InvocationFreshnessDisposition;
    use std::sync::atomic::AtomicBool;
    use test_r::test;

    #[test]
    fn known_fresh_is_only_used_for_the_first_dispatch() {
        let first_dispatch = AtomicBool::new(true);

        assert_eq!(
            freshness_disposition_for_dispatch(
                InvocationFreshnessDisposition::KnownFresh,
                &first_dispatch,
            ),
            InvocationFreshnessDisposition::KnownFresh
        );
        assert_eq!(
            freshness_disposition_for_dispatch(
                InvocationFreshnessDisposition::KnownFresh,
                &first_dispatch,
            ),
            InvocationFreshnessDisposition::MayExist
        );
    }

    #[test]
    fn may_exist_remains_may_exist_on_every_dispatch() {
        let first_dispatch = AtomicBool::new(true);

        assert_eq!(
            freshness_disposition_for_dispatch(
                InvocationFreshnessDisposition::MayExist,
                &first_dispatch,
            ),
            InvocationFreshnessDisposition::MayExist
        );
        assert_eq!(
            freshness_disposition_for_dispatch(
                InvocationFreshnessDisposition::MayExist,
                &first_dispatch,
            ),
            InvocationFreshnessDisposition::MayExist
        );
    }
}

#[cfg(test)]
mod one_shot_session_tests {
    use super::{
        OneShotInvocationSessionResult, decode_invocation_failure, decode_invocation_result,
        protocol_executor_error,
    };
    use futures::stream;
    use golem_api_grpc::invocation_session_protocol::InvocationSessionState;
    use golem_api_grpc::proto::golem::worker::{
        AgentId, IdempotencyKey, InvocationAccepted, InvocationFailure, InvocationFailureKind,
        InvocationRequest, InvocationResponse, InvocationSessionCompletion,
        InvocationSessionResult, InvocationStart, invocation_request, invocation_response,
        invocation_session_completion, invocation_session_result,
    };
    use golem_common::model::AgentFingerprint;
    use golem_common::model::oplog::{AgentError, OplogIndex};
    use golem_schema::proto::golem::common::Empty;
    use golem_schema::proto::golem::schema::{SchemaValue, schema_value};
    use golem_service_base::error::worker_executor::WorkerExecutorError;
    use test_r::test;
    use tonic::Status;

    async fn collect_one_shot_invocation_session<S>(
        responses: S,
        state: InvocationSessionState,
    ) -> Result<OneShotInvocationSessionResult, Status>
    where
        S: futures::Stream<Item = Result<InvocationResponse, Status>> + Unpin,
    {
        super::collect_one_shot_invocation_session(
            responses,
            state,
            &Default::default(),
            Some(golem_common::model::environment::EnvironmentId::new().into()),
            None,
            &tokio::sync::watch::channel(None).0,
        )
        .await
    }

    fn key() -> Option<golem_schema::proto::golem::common::Uuid> {
        Some(uuid::Uuid::nil().into())
    }

    #[test]
    fn session_output_preserves_final_invocation_id() {
        let id = golem_common::model::InvocationId(uuid::Uuid::from_u128((1 << 64) + 2));
        let result = decode_invocation_result(InvocationSessionResult {
            result: Some(invocation_session_result::Result::NoResult(Empty {})),
            idempotency_key: Some(id.into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(result.idempotency_key, Some(id));
    }

    fn agent_id() -> Option<AgentId> {
        Some(golem_common::model::AgentId::from_parts(7, 1).into())
    }

    fn state_after_start() -> InvocationSessionState {
        let mut state = InvocationSessionState::default();
        state
            .validate_trusted_request(&InvocationRequest {
                request: Some(invocation_request::Request::Start(InvocationStart {
                    method_name: Some("run".to_string()),
                    input: Some(SchemaValue {
                        value: Some(schema_value::Value::U8Value(1)),
                    }),
                    idempotency_key: Some(IdempotencyKey {
                        value: "raw-request-key".to_string(),
                    }),
                    ..Default::default()
                })),
            })
            .unwrap();
        state
    }

    fn frame(response: invocation_response::Response) -> Result<InvocationResponse, Status> {
        Ok(InvocationResponse {
            response: Some(response),
        })
    }

    fn accepted() -> invocation_response::Response {
        invocation_response::Response::Accepted(InvocationAccepted {
            agent_id: agent_id(),
            idempotency_key: key(),
            component_revision: Some(3),
            ..Default::default()
        })
    }

    #[test]
    fn bounded_wait_starts_only_after_acceptance_and_retains_the_invocation() {
        use std::time::Duration;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(async {
                let environment = golem_common::model::environment::EnvironmentId::new();
                let receipt = std::sync::OnceLock::new();
                let (sender, receiver) = tokio::sync::mpsc::channel(4);
                let (accepted_at, _) = tokio::sync::watch::channel(None);
                let pending = super::collect_one_shot_invocation_session(
                    tokio_stream::wrappers::ReceiverStream::new(receiver),
                    state_after_start(),
                    &receipt,
                    Some(environment.into()),
                    Some(Duration::from_secs(1)),
                    &accepted_at,
                );
                tokio::pin!(pending);
                assert!(futures::poll!(&mut pending).is_pending());
                tokio::time::advance(Duration::from_secs(5)).await;
                assert!(futures::poll!(&mut pending).is_pending());
                assert!(receipt.get().is_none());
                sender.send(frame(accepted())).await.unwrap();
                assert!(futures::poll!(&mut pending).is_pending());
                tokio::time::advance(Duration::from_millis(999)).await;
                assert!(futures::poll!(&mut pending).is_pending());
                tokio::time::advance(Duration::from_millis(1)).await;
                let OneShotInvocationSessionResult::Accepted(identity) = pending.await.unwrap()
                else {
                    panic!("slow invocation must return its accepted identity");
                };
                assert_eq!(identity.environment_id, environment);
                assert_eq!(
                    identity.id.id(),
                    golem_common::model::InvocationId(uuid::Uuid::nil())
                );
                assert_eq!(identity, *receipt.get().unwrap());
            });
    }

    #[test]
    fn bounded_wait_keeps_first_acceptance_deadline_during_a_stalled_retry() {
        use std::time::Duration;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(async {
                let environment = golem_common::model::environment::EnvironmentId::new();
                let receipt = std::sync::OnceLock::new();
                let (accepted_at, acceptance_time) = tokio::sync::watch::channel(None);
                let (sender, receiver) = tokio::sync::mpsc::channel(4);
                let retry_started = std::cell::Cell::new(false);
                let invocation = async {
                    let error = super::collect_one_shot_invocation_session(
                        tokio_stream::wrappers::ReceiverStream::new(receiver),
                        state_after_start(),
                        &receipt,
                        Some(environment.into()),
                        Some(Duration::from_secs(1)),
                        &accepted_at,
                    )
                    .await
                    .unwrap_err();
                    assert_eq!(error.code(), tonic::Code::Unavailable);
                    retry_started.set(true);
                    std::future::pending().await
                };
                let pending = super::await_one_shot_invocation(
                    invocation,
                    &receipt,
                    Some(Duration::from_secs(1)),
                    acceptance_time,
                );
                tokio::pin!(pending);
                sender.send(frame(accepted())).await.unwrap();
                assert!(futures::poll!(&mut pending).is_pending());
                tokio::time::advance(Duration::from_millis(900)).await;
                sender
                    .send(Err(Status::unavailable("lost accepted session")))
                    .await
                    .unwrap();
                assert!(futures::poll!(&mut pending).is_pending());
                assert!(retry_started.get());
                tokio::time::advance(Duration::from_millis(99)).await;
                assert!(futures::poll!(&mut pending).is_pending());
                tokio::time::advance(Duration::from_millis(1)).await;
                let super::OneShotInvocationOutput::Accepted(identity) = pending.await.unwrap()
                else {
                    panic!("the original acceptance must bound the stalled routing retry");
                };
                assert_eq!(identity.environment_id, environment);
                assert_eq!(identity, *receipt.get().unwrap());
            });
    }

    #[test]
    fn bounded_wait_does_not_complete_until_transport_eof() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(async {
                for illegal_tail in [false, true] {
                    let receipt = std::sync::OnceLock::new();
                    let (sender, receiver) = tokio::sync::mpsc::channel(4);
                    let (accepted_at, _) = tokio::sync::watch::channel(None);
                    sender.send(frame(accepted())).await.unwrap();
                    sender
                        .send(frame(string_result("fast".into())))
                        .await
                        .unwrap();
                    sender
                        .send(frame(finished(
                            invocation_session_completion::Outcome::Success(Empty {}),
                        )))
                        .await
                        .unwrap();
                    let pending = super::collect_one_shot_invocation_session(
                        tokio_stream::wrappers::ReceiverStream::new(receiver),
                        state_after_start(),
                        &receipt,
                        Some(golem_common::model::environment::EnvironmentId::new().into()),
                        Some(std::time::Duration::from_secs(1)),
                        &accepted_at,
                    );
                    tokio::pin!(pending);
                    assert!(futures::poll!(&mut pending).is_pending());
                    if illegal_tail {
                        sender
                            .send(frame(string_result("illegal".into())))
                            .await
                            .unwrap();
                        assert!(matches!(
                            pending.await.unwrap(),
                            OneShotInvocationSessionResult::ProtocolFailure(_)
                        ));
                    } else {
                        tokio::time::advance(std::time::Duration::from_secs(1)).await;
                        assert!(matches!(
                            pending.await.unwrap(),
                            OneShotInvocationSessionResult::Accepted(_)
                        ));
                    }
                }
            });
    }

    #[test]
    async fn bounded_wait_returns_a_fast_result_inline() {
        let receipt = std::sync::OnceLock::new();
        let result = super::collect_one_shot_invocation_session(
            stream::iter([
                frame(accepted()),
                frame(string_result("fast".into())),
                frame(finished(invocation_session_completion::Outcome::Success(
                    Empty {},
                ))),
            ]),
            state_after_start(),
            &receipt,
            Some(golem_common::model::environment::EnvironmentId::new().into()),
            Some(std::time::Duration::from_secs(1)),
            &tokio::sync::watch::channel(None).0,
        )
        .await
        .unwrap();
        let OneShotInvocationSessionResult::Success(output) = result else {
            panic!("fast invocation must return its result");
        };
        let golem_common::model::AgentInvocationResult::AgentMethod { output } = output.result
        else {
            panic!("expected method output");
        };
        assert_eq!(
            output,
            golem_common::schema::SchemaValue::String("fast".into())
        );
    }

    #[test]
    async fn adversarial_invalid_acceptance_cannot_poison_receipt() {
        use golem_common::model::environment::EnvironmentId;
        use std::sync::OnceLock;

        let environment = EnvironmentId::new();
        for prior_acceptance in [false, true] {
            for invalid_kind in 0..3 {
                let receipt = OnceLock::new();
                let mut frames = Vec::new();
                if prior_acceptance {
                    frames.push(frame(accepted()));
                }
                let mut invalid = InvocationAccepted {
                    agent_id: agent_id(),
                    idempotency_key: key(),
                    component_revision: Some(3),
                    ..Default::default()
                };
                match invalid_kind {
                    0 => invalid.agent_id = None,
                    1 => invalid.idempotency_key = None,
                    // Supplying an environment alone is an incomplete durable acceptance.
                    _ => invalid.environment_id = Some(EnvironmentId::new().into()),
                }
                frames.push(frame(invocation_response::Response::Accepted(invalid)));
                frames.push(Err(Status::unavailable(
                    "transport lost after invalid acceptance",
                )));
                let result = super::collect_one_shot_invocation_session(
                    stream::iter(frames),
                    state_after_start(),
                    &receipt,
                    Some(environment.into()),
                    None,
                    &tokio::sync::watch::channel(None).0,
                )
                .await
                .unwrap();
                assert!(matches!(
                    result,
                    OneShotInvocationSessionResult::ProtocolFailure(_)
                ));
                assert_eq!(receipt.get().is_some(), prior_acceptance);
                if let Some(receipt) = receipt.get() {
                    assert_eq!(receipt.environment_id, environment);
                    assert_eq!(
                        *receipt.id.agent_id().unwrap(),
                        golem_common::model::AgentId::from_parts(7, 1)
                    );
                    assert_eq!(
                        receipt.id.id(),
                        golem_common::model::InvocationId(uuid::Uuid::nil())
                    );
                }
            }
        }
    }

    fn no_result() -> invocation_response::Response {
        invocation_response::Response::Result(InvocationSessionResult {
            result: Some(invocation_session_result::Result::NoResult(Empty {})),
            component_revision: Some(3),
            agent_id: agent_id(),
            idempotency_key: key(),
            ..Default::default()
        })
    }

    fn finished(outcome: invocation_session_completion::Outcome) -> invocation_response::Response {
        invocation_response::Response::Finished(InvocationSessionCompletion {
            outcome: Some(outcome),
        })
    }

    #[test]
    async fn queued_ready_preserves_acceptance_receipt() {
        use std::sync::OnceLock;
        let environment = golem_common::model::environment::EnvironmentId::new();
        let mut queued = InvocationAccepted {
            agent_id: agent_id(),
            idempotency_key: key(),
            environment_id: Some(environment.into()),
            callee_fingerprint: Some(uuid::Uuid::from_u128(31).into()),
            attachment_id: Some(uuid::Uuid::from_u128(32).into()),
            attempt_id: Some(uuid::Uuid::from_u128(33).into()),
            epoch: 1,
            method_name: Some("run".into()),
            ..Default::default()
        };
        let initial = frame(invocation_response::Response::Accepted(queued.clone()));
        queued.component_revision = Some(3);
        let receipt = OnceLock::new();
        let result = super::collect_one_shot_invocation_session(
            stream::iter([
                initial,
                frame(invocation_response::Response::Ready(queued)),
                frame(no_result()),
                frame(finished(invocation_session_completion::Outcome::Success(
                    Empty {},
                ))),
            ]),
            state_after_start(),
            &receipt,
            Some(environment.into()),
            None,
            &tokio::sync::watch::channel(None).0,
        )
        .await
        .unwrap();
        assert!(
            matches!(result, OneShotInvocationSessionResult::Success(_)),
            "{result:?}"
        );
        let receipt = receipt
            .get()
            .expect("queued acceptance must retain its receipt");
        assert_eq!(receipt.environment_id, environment);
        assert_eq!(
            receipt.id.id(),
            golem_common::model::InvocationId(uuid::Uuid::nil())
        );
    }

    fn string_result(value: String) -> invocation_response::Response {
        invocation_response::Response::Result(InvocationSessionResult {
            result: Some(invocation_session_result::Result::MethodResult(
                SchemaValue {
                    value: Some(schema_value::Value::StringValue(value)),
                },
            )),
            component_revision: Some(3),
            agent_id: agent_id(),
            idempotency_key: key(),
            ..Default::default()
        })
    }

    #[test]
    async fn scalar_string_result_preserves_utf8_without_a_provider_specific_limit() {
        for extra in [0, 1] {
            let document = format!("{}{}", "é".repeat(524_288), "x".repeat(extra));
            assert_eq!(document.len(), 1_048_576 + extra);
            let responses = stream::iter([
                frame(accepted()),
                frame(string_result(document.clone())),
                frame(finished(invocation_session_completion::Outcome::Success(
                    Empty {},
                ))),
            ]);
            let result = collect_one_shot_invocation_session(responses, state_after_start())
                .await
                .unwrap();
            let OneShotInvocationSessionResult::Success(output) = result else {
                panic!("expected an ordinary scalar invocation result");
            };
            let golem_common::model::AgentInvocationResult::AgentMethod { output } = output.result
            else {
                panic!("expected a method result");
            };
            assert_eq!(output, golem_common::schema::SchemaValue::String(document));
        }
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn scalar_result_does_not_complete_before_session_success_and_transport_eof() {
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        sender.send(frame(accepted())).await.unwrap();
        sender
            .send(frame(string_result("{\"paths\":{}}".into())))
            .await
            .unwrap();
        let result = collect_one_shot_invocation_session(
            tokio_stream::wrappers::ReceiverStream::new(receiver),
            state_after_start(),
        );
        tokio::pin!(result);
        assert!(futures::poll!(&mut result).is_pending());
        sender
            .send(frame(finished(
                invocation_session_completion::Outcome::Success(Empty {}),
            )))
            .await
            .unwrap();
        assert!(futures::poll!(&mut result).is_pending());
        drop(sender);
        assert!(matches!(
            result.await.unwrap(),
            OneShotInvocationSessionResult::Success(_)
        ));
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn dropping_scalar_waiter_closes_response_consumer() {
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        sender.send(frame(accepted())).await.unwrap();
        {
            let result = collect_one_shot_invocation_session(
                tokio_stream::wrappers::ReceiverStream::new(receiver),
                state_after_start(),
            );
            tokio::pin!(result);
            assert!(futures::poll!(&mut result).is_pending());
            assert!(!sender.is_closed());
        }
        sender.closed().await;
        assert!(sender.is_closed());
    }

    #[test]
    async fn scalar_result_is_not_returned_after_session_failure() {
        let responses = stream::iter([
            frame(accepted()),
            frame(string_result("{\"paths\":{}}".into())),
            frame(finished(invocation_session_completion::Outcome::Failure(
                InvocationFailure {
                    kind: InvocationFailureKind::Execution as i32,
                    code: "execution".into(),
                    message: "failed after result".into(),
                    worker_error: None,
                },
            ))),
        ]);
        let result = collect_one_shot_invocation_session(responses, state_after_start())
            .await
            .unwrap();
        assert!(matches!(
            result,
            OneShotInvocationSessionResult::Failure(WorkerExecutorError::Unknown { details })
                if details == "failed after result"
        ));
    }

    #[test]
    async fn successful_session_preserves_unary_result_metadata() {
        let responses = stream::iter([
            frame(accepted()),
            frame(invocation_response::Response::Result(
                InvocationSessionResult {
                    result: Some(invocation_session_result::Result::NoResult(Empty {})),
                    component_revision: Some(3),
                    agent_id: agent_id(),
                    idempotency_key: key(),
                    fuel_consumed: Some(17),
                    status: Some(
                        golem_api_grpc::proto::golem::worker::InvocationStatus::Complete as i32,
                    ),
                    oplog_index: Some(29),
                    agent_fingerprint: Some(uuid::Uuid::nil().into()),
                    new_stream_mappings: Vec::new(),
                    background_failure: Some(
                        WorkerExecutorError::PreviousInvocationFailed {
                            error: AgentError::Unknown("background work trapped".to_string()),
                            stderr: "guest stderr".to_string(),
                        }
                        .into(),
                    ),
                },
            )),
            frame(finished(invocation_session_completion::Outcome::Success(
                Empty {},
            ))),
        ]);

        let result = collect_one_shot_invocation_session(responses, state_after_start())
            .await
            .unwrap();
        let OneShotInvocationSessionResult::Success(output) = result else {
            panic!("expected a successful invocation session");
        };
        assert_eq!(
            output.agent_id.unwrap(),
            golem_common::model::AgentId::from_parts(7, 1)
        );
        assert_eq!(
            output.idempotency_key.unwrap(),
            golem_common::model::InvocationId(uuid::Uuid::nil())
        );
        assert_eq!(output.component_revision.unwrap().get(), 3);
        assert_eq!(output.consumed_fuel, Some(17));
        assert_eq!(
            output.invocation_status,
            Some(golem_common::model::InvocationStatus::Complete)
        );
        assert_eq!(output.oplog_index, Some(OplogIndex::from_u64(29)));
        assert_eq!(
            output.agent_fingerprint,
            Some(AgentFingerprint(uuid::Uuid::nil()))
        );
        assert_eq!(
            output.background_failure,
            Some(golem_common::model::BackgroundFailure::Trapped {
                error: AgentError::Unknown("background work trapped".to_string()),
                stderr: "guest stderr".to_string(),
            })
        );
    }

    #[test]
    async fn typed_executor_failure_survives_the_session_adapter() {
        let expected = WorkerExecutorError::InvocationFailed {
            error: AgentError::Unknown("failed".to_string()),
            stderr: "guest stderr".to_string(),
        };
        let responses = stream::iter([
            frame(accepted()),
            frame(finished(invocation_session_completion::Outcome::Failure(
                InvocationFailure {
                    kind: InvocationFailureKind::Execution as i32,
                    code: "execution".to_string(),
                    message: "failed".to_string(),
                    worker_error: Some(expected.clone().into()),
                },
            ))),
        ]);

        let result = collect_one_shot_invocation_session(responses, state_after_start())
            .await
            .unwrap();
        let OneShotInvocationSessionResult::Failure(error) = result else {
            panic!("expected an invocation failure");
        };
        assert_eq!(error, expected);
    }

    #[test]
    async fn successful_completion_before_result_is_a_protocol_failure() {
        let responses = stream::iter([
            frame(accepted()),
            frame(finished(invocation_session_completion::Outcome::Success(
                Empty {},
            ))),
        ]);

        let result = collect_one_shot_invocation_session(responses, state_after_start())
            .await
            .unwrap();
        assert!(matches!(
            result,
            OneShotInvocationSessionResult::ProtocolFailure(details)
                if details.contains("before publishing a result")
        ));
    }

    #[test]
    fn invocation_protocol_failures_are_internal_errors() {
        let decoded = decode_invocation_failure(InvocationFailure {
            kind: InvocationFailureKind::Protocol as i32,
            code: "protocol".to_string(),
            message: "invalid session sequence".to_string(),
            worker_error: None,
        });
        assert!(matches!(decoded, WorkerExecutorError::Unknown { .. }));
        assert!(matches!(
            protocol_executor_error("session ended before publishing a result"),
            WorkerExecutorError::Unknown { .. }
        ));
    }

    #[test]
    async fn session_is_drained_and_rejects_frames_after_completion() {
        let responses = stream::iter([
            frame(accepted()),
            frame(no_result()),
            frame(finished(invocation_session_completion::Outcome::Success(
                Empty {},
            ))),
            frame(no_result()),
        ]);

        let result = collect_one_shot_invocation_session(responses, state_after_start())
            .await
            .unwrap();
        assert!(matches!(
            result,
            OneShotInvocationSessionResult::ProtocolFailure(details)
                if details.contains("after completion")
        ));
    }

    #[test]
    async fn response_transport_error_after_completion_is_retriable() {
        let responses = stream::iter([
            frame(accepted()),
            frame(no_result()),
            frame(finished(invocation_session_completion::Outcome::Success(
                Empty {},
            ))),
            Err(Status::unavailable("response did not close cleanly")),
        ]);

        let error = collect_one_shot_invocation_session(responses, state_after_start())
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::Unavailable);
    }

    #[test]
    async fn an_aborted_session_fails_with_the_worker_error_of_its_status() {
        let status: Status = WorkerExecutorError::ShardingNotReady.into();
        let details = golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError::from(
            WorkerExecutorError::ShardingNotReady,
        );
        let responses = stream::iter([
            frame(accepted()),
            Err(Status::with_details(
                status.code(),
                status.message(),
                prost::Message::encode_to_vec(&details).into(),
            )),
        ]);

        let result = collect_one_shot_invocation_session(responses, state_after_start())
            .await
            .unwrap();
        let OneShotInvocationSessionResult::Failure(error) = result else {
            panic!("an abort with a worker error must fail the session, got {result:?}");
        };
        assert!(
            matches!(error, WorkerExecutorError::ShardingNotReady),
            "routing retries only the typed routing miss"
        );
    }

    #[test]
    async fn typed_transport_failure_is_retriable() {
        let responses = stream::iter([
            frame(accepted()),
            frame(finished(invocation_session_completion::Outcome::Failure(
                InvocationFailure {
                    kind: InvocationFailureKind::Transport as i32,
                    code: "transport".to_string(),
                    message: "request transport failed".to_string(),
                    worker_error: None,
                },
            ))),
        ]);

        let error = collect_one_shot_invocation_session(responses, state_after_start())
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::Unavailable);
        assert!(error.message().contains("request transport failed"));
    }
}

#[cfg(test)]
mod rejection_mapping_tests {
    use super::{
        WorkerClient, WorkerExecutorWorkerClient, WorkerServiceError, decode_invocation_rejection,
        validate_agent_enumeration_count,
    };
    use crate::service::worker::RoutedTarget;
    use futures::{Stream, StreamExt, stream};
    use golem_api_grpc::proto::golem::shardmanager::{
        IpAddress, Pod as GrpcPod, RoutingTable as GrpcRoutingTable, RoutingTableEntry, ShardId,
        ip_address,
    };
    use golem_api_grpc::proto::golem::worker::v1::{AgentError, agent_error};
    use golem_api_grpc::proto::golem::worker::{
        InvocationAccepted, InvocationFreshnessDisposition as WireFreshness, InvocationRejected,
        InvocationRejectionReason, InvocationRequest, InvocationResponse, InvocationStart,
        StreamEnd, invocation_request, invocation_response,
    };
    use golem_api_grpc::proto::golem::workerexecutor::v1::worker_executor_server::{
        WorkerExecutor, WorkerExecutorServer,
    };
    use golem_api_grpc::proto::golem::workerexecutor::v1::*;
    use golem_common::model::account::AccountId;
    use golem_common::model::agent::InvocationFreshnessDisposition;
    use golem_common::model::caller::Caller;
    use golem_common::model::caller::ClaimVisibility;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::oplog::AgentError as OplogAgentError;
    use golem_common::model::oplog::{OplogIndex, PublicOplogEntryWithIndex};
    use golem_common::model::quota::{ResourceDefinitionId, ResourceName};
    use golem_common::model::{AgentId, RetryConfig, RoutingTable, ShardEpoch};
    use golem_schema::proto::golem::schema::{SchemaValue, schema_value};
    use golem_service_base::clients::shard_manager::{
        BatchRenewalEntry, ExecutorEndpoint, QuotaError, ShardLease, ShardLeaseError, ShardManager,
        ShardManagerError, ShardRegistration,
    };
    use golem_service_base::error::worker_executor::WorkerExecutorError;
    use golem_service_base::grpc::client::{GrpcClientConfig, MultiTargetGrpcClient};
    use golem_service_base::model::auth::AuthCtx;
    use golem_service_base::model::quota_lease::{PendingReservation, QuotaLease};
    use golem_service_base::service::routing_table::{RoutingTableConfig, RoutingTableService};
    use std::collections::BTreeMap;
    use std::net::Ipv4Addr;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use test_r::test;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::ReceiverStream;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::codec::CompressionEncoding;
    use tonic::{Request, Response, Status};
    use tonic_tracing_opentelemetry::middleware::client::OtelGrpcService;

    fn public_error_for_rejection(reason: InvocationRejectionReason) -> agent_error::Error {
        let rejection = InvocationRejected {
            reason: reason as i32,
            error: "rejected".to_string(),
            ..Default::default()
        };
        let error: AgentError = decode_invocation_rejection(rejection).into();
        error.error.expect("missing public error")
    }

    #[test]
    fn a_page_call_needs_keys_and_time() {
        use golem_common::model::PageScanRequest;
        assert!(super::validate_page_scan(None).is_ok());
        assert!(super::validate_page_scan(Some(PageScanRequest::FIRST)).is_ok());
        assert!(super::validate_page_scan(Some(PageScanRequest { keys: 1, millis: 1 })).is_ok());
        assert!(super::validate_page_scan(Some(PageScanRequest { keys: 0, millis: 1 })).is_err());
        assert!(super::validate_page_scan(Some(PageScanRequest { keys: 1, millis: 0 })).is_err());
    }

    #[test]
    fn agent_enumeration_count_bounds_are_validated() {
        assert!(validate_agent_enumeration_count(1).is_ok());
        assert!(validate_agent_enumeration_count(i64::MAX as u64).is_ok());
        assert!(validate_agent_enumeration_count(0).is_err());
        assert!(validate_agent_enumeration_count(i64::MAX as u64 + 1).is_err());
    }

    #[test]
    fn validation_rejection_remains_a_bad_request() {
        assert!(matches!(
            public_error_for_rejection(InvocationRejectionReason::Validation),
            agent_error::Error::BadRequest(_)
        ));
    }

    #[test]
    fn typed_pre_acceptance_rejection_preserves_previous_invocation_failure() {
        let expected = WorkerExecutorError::PreviousInvocationFailed {
            error: OplogAgentError::Unknown("guest failure".to_string()),
            stderr: "guest stderr".to_string(),
        };
        let rejection = InvocationRejected {
            reason: InvocationRejectionReason::Internal as i32,
            error: expected.to_string(),
            worker_error: Some(expected.clone().into()),
            ..Default::default()
        };

        assert!(matches!(
            decode_invocation_rejection(rejection),
            super::WorkerServiceError::GolemError(error) if error == expected
        ));
    }

    #[test]
    fn rejection_reason_remains_authoritative_with_typed_worker_error() {
        let validation: AgentError = decode_invocation_rejection(InvocationRejected {
            reason: InvocationRejectionReason::Validation as i32,
            error: "invalid request".to_string(),
            worker_error: Some(WorkerExecutorError::invalid_request("invalid request").into()),
            ..Default::default()
        })
        .into();
        let unauthorized: AgentError = decode_invocation_rejection(InvocationRejected {
            reason: InvocationRejectionReason::Unauthorized as i32,
            error: "unauthorized".to_string(),
            worker_error: Some(WorkerExecutorError::InvalidAccount.into()),
            ..Default::default()
        })
        .into();

        assert!(matches!(
            validation.error,
            Some(agent_error::Error::BadRequest(_))
        ));
        assert!(matches!(
            unauthorized.error,
            Some(agent_error::Error::Unauthorized(_))
        ));
    }

    #[test]
    fn unauthorized_rejection_remains_unauthorized() {
        assert!(matches!(
            public_error_for_rejection(InvocationRejectionReason::Unauthorized),
            agent_error::Error::Unauthorized(_)
        ));
    }

    #[test]
    fn internal_rejection_remains_internal() {
        assert!(matches!(
            public_error_for_rejection(InvocationRejectionReason::Internal),
            agent_error::Error::InternalError(_)
        ));
    }

    /// A shard manager whose routing table, or failure to read it, changes only when a test sets
    /// it, and which counts how often it is asked for it.
    #[derive(Clone)]
    struct StaticShardManager(
        Arc<std::sync::Mutex<Result<RoutingTable, ShardManagerError>>>,
        Arc<AtomicUsize>,
    );

    impl StaticShardManager {
        fn new(routing_table: RoutingTable) -> Self {
            Self(
                Arc::new(std::sync::Mutex::new(Ok(routing_table))),
                Arc::default(),
            )
        }
    }

    #[async_trait::async_trait]
    #[golem_async_trait::region_simple]
    impl ShardManager for StaticShardManager {
        async fn get_live_shard_epoch(
            &self,
            _: golem_common::model::ShardId,
        ) -> Result<Option<golem_common::model::ShardEpoch>, ShardManagerError> {
            unreachable!()
        }

        async fn get_routing_table(&self) -> Result<RoutingTable, ShardManagerError> {
            self.1.fetch_add(1, Ordering::SeqCst);
            self.0.lock().unwrap().clone()
        }

        async fn register(
            &self,
            _endpoint: ExecutorEndpoint,
            _pod_name: Option<String>,
            _executor_id: uuid::Uuid,
        ) -> Result<ShardRegistration, ShardManagerError> {
            unreachable!()
        }

        async fn renew_shard_lease(
            &self,
            _executor_id: uuid::Uuid,
            _shard_epochs: std::collections::BTreeMap<golem_common::model::ShardId, ShardEpoch>,
        ) -> Result<ShardLease, ShardLeaseError> {
            unreachable!()
        }

        async fn deregister(
            &self,
            _executor_id: uuid::Uuid,
            _shard_epochs: std::collections::BTreeMap<golem_common::model::ShardId, ShardEpoch>,
        ) -> Result<(), ShardLeaseError> {
            unreachable!()
        }

        async fn acquire_quota_lease(
            &self,
            _environment_id: EnvironmentId,
            _resource_name: ResourceName,
            _endpoint: ExecutorEndpoint,
        ) -> Result<QuotaLease, QuotaError> {
            unreachable!()
        }

        async fn renew_quota_lease(
            &self,
            _resource_definition_id: ResourceDefinitionId,
            _endpoint: ExecutorEndpoint,
            _epoch: u64,
            _unused: u64,
            _pending_reservations: Vec<PendingReservation>,
        ) -> Result<QuotaLease, QuotaError> {
            unreachable!()
        }

        async fn batch_renew_quota_leases(
            &self,
            _endpoint: ExecutorEndpoint,
            _renewals: Vec<BatchRenewalEntry>,
        ) -> Result<Vec<Result<QuotaLease, QuotaError>>, ShardManagerError> {
            unreachable!()
        }

        async fn release_quota_lease(
            &self,
            _resource_definition_id: ResourceDefinitionId,
            _endpoint: ExecutorEndpoint,
            _epoch: u64,
            _unused: u64,
        ) -> Result<(), QuotaError> {
            unreachable!()
        }
    }

    type OneShotResponses = std::collections::VecDeque<Vec<Result<InvocationResponse, Status>>>;
    /// The RPC and the expected fingerprint of an oplog read.
    type OplogRead = (&'static str, Option<uuid::Uuid>);

    /// Rejects every invocation as `NotFound`, after first rejecting `routing_misses` of them as
    /// having reached an executor that does not own the agent's shard. With `accept` it accepts
    /// instead of rejecting as `NotFound`, and keeps the session open until its request stream ends.
    /// Every `get_workers_metadata` call counts in `calls`, and fails with `listing_failure` or
    /// finds no agents.
    #[derive(Clone, Default)]
    struct RejectingExecutor {
        routing_misses: Arc<AtomicUsize>,
        create_request: Arc<std::sync::Mutex<Option<CreateWorkerRequest>>>,
        create_sharding_error: bool,
        delete_requests: Arc<std::sync::Mutex<Vec<DeleteWorkerRequest>>>,
        delete_sharding_error: bool,
        cancel_requests: Arc<std::sync::Mutex<Vec<CancelInvocationRequest>>>,
        interrupt_requests: Arc<std::sync::Mutex<Vec<InterruptWorkerRequest>>>,
        simulate_crash_requests: Arc<std::sync::Mutex<Vec<SimulateCrashRequest>>>,
        handle_requests: Arc<std::sync::Mutex<Vec<InvocationHandleRequest>>>,
        handle_responses: Arc<
            std::sync::Mutex<std::collections::VecDeque<Result<InvocationHandleResponse, Status>>>,
        >,
        accept: bool,
        calls: Arc<AtomicUsize>,
        one_shot_responses: Option<Arc<std::sync::Mutex<OneShotResponses>>>,
        /// The opening frame's freshness disposition, one per call in call order.
        dispositions: Arc<std::sync::Mutex<Vec<i32>>>,
        request_keys: Arc<
            std::sync::Mutex<
                Vec<Option<golem_api_grpc::proto::golem::worker::InvocationRequestKey>>,
            >,
        >,
        supplied_keys: Arc<std::sync::Mutex<Vec<Option<String>>>>,
        /// Receives `(call index, frames after the opening one)` once a call's request stream has
        /// ended, which happens after the call returned its response stream.
        tail_frames: Option<tokio::sync::mpsc::UnboundedSender<(usize, usize)>>,
        /// With this set, `get_oplog_entry` counts the call in `calls`, waits for one permit of
        /// the semaphore, and returns a `Log` entry at the requested index.
        oplog_entry_release: Option<Arc<tokio::sync::Semaphore>>,
        listing_failure: Option<tonic::Code>,
        residents: Arc<std::sync::Mutex<Vec<golem_api_grpc::proto::golem::worker::AgentMetadata>>>,
        listing_pages: BTreeMap<String, GetWorkersMetadataSuccessResponse>,
        /// The RPC and the expected fingerprint of each oplog read, in call order. The first
        /// read of each RPC loses its response, so the client sends a replayable read again.
        oplog_reads: Arc<std::sync::Mutex<Vec<OplogRead>>>,
    }

    impl RejectingExecutor {
        /// Records an oplog read of `rpc` that names `fingerprint`, and gives its failure.
        fn record_oplog_read(&self, rpc: &'static str, fingerprint: Option<uuid::Uuid>) -> Status {
            let mut reads = self.oplog_reads.lock().unwrap();
            let first = !reads.iter().any(|(read, _)| *read == rpc);
            reads.push((rpc, fingerprint));
            if first {
                Status::unavailable("oplog read response lost")
            } else {
                Status::unimplemented(rpc)
            }
        }
    }

    macro_rules! unimplemented_unary {
        ($name:ident, $request:ty, $response:ty) => {
            fn $name<'life0, 'async_trait>(
                &'life0 self,
                _request: Request<$request>,
            ) -> Pin<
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
    impl WorkerExecutor for RejectingExecutor {
        unimplemented_unary!(
            relay_awaited_rpc,
            golem_api_grpc::proto::golem::worker::AwaitedRpcRelayRequest,
            golem_api_grpc::proto::golem::worker::AwaitedRpcRelayResponse
        );

        type ConnectWorkerStream = Pin<
            Box<
                dyn Stream<Item = Result<golem_api_grpc::proto::golem::worker::LogEvent, Status>>
                    + Send,
            >,
        >;
        type GetFileContentsStream =
            Pin<Box<dyn Stream<Item = Result<GetFileContentsResponse, Status>> + Send>>;
        type GetOplogEntryStream =
            Pin<Box<dyn Stream<Item = Result<GetOplogEntryResponse, Status>> + Send>>;
        type InvokeAgentSessionStream =
            Pin<Box<dyn Stream<Item = Result<InvocationResponse, Status>> + Send>>;

        type ReadStreamSlotStream = Pin<Box<dyn Stream<Item = Result<golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotResponse, Status>> + Send>>;
        unimplemented_unary!(
            read_stream_slot,
            golem_api_grpc::proto::golem::workerexecutor::v1::ReadStreamSlotRequest,
            Self::ReadStreamSlotStream
        );
        unimplemented_unary!(
            append_to_stream_slot,
            golem_api_grpc::proto::golem::workerexecutor::v1::AppendToStreamSlotRequest,
            golem_api_grpc::proto::golem::workerexecutor::v1::AppendToStreamSlotResponse
        );
        unimplemented_unary!(
            create_stream_session,
            golem_api_grpc::proto::golem::workerexecutor::v1::CreateStreamSessionRequest,
            golem_api_grpc::proto::golem::workerexecutor::v1::CreateStreamSessionResponse
        );

        async fn create_worker(
            &self,
            request: Request<CreateWorkerRequest>,
        ) -> Result<Response<CreateWorkerResponse>, Status> {
            use create_worker_response::Result as Reply;

            let request = request.into_inner();
            let mut stored = self.create_request.lock().unwrap();
            let result = if let Some(original) = stored.as_ref() {
                if request.idempotency_key.is_some()
                    && request.idempotency_key == original.idempotency_key
                {
                    Reply::Success(CreateWorkerSuccessResponse {
                        instance_id: Some(uuid::Uuid::from_u128(17).into()),
                        agent_id: request.unkeyed_id,
                    })
                } else {
                    Reply::Failure(
                        WorkerExecutorError::worker_already_exists(
                            request.unkeyed_id.unwrap().try_into().unwrap(),
                        )
                        .into(),
                    )
                }
            } else {
                // The first attempt persisted Create, but its caller did not receive success.
                *stored = Some(request);
                if !self.create_sharding_error {
                    return Err(Status::unavailable("response lost after Create"));
                }
                Reply::Failure(WorkerExecutorError::ShardingNotReady.into())
            };
            Ok(Response::new(CreateWorkerResponse {
                result: Some(result),
            }))
        }
        unimplemented_unary!(prepare_worker, CreateWorkerRequest, CreateWorkerResponse);
        async fn delete_worker(
            &self,
            request: Request<DeleteWorkerRequest>,
        ) -> Result<Response<DeleteWorkerResponse>, Status> {
            use golem_api_grpc::proto::golem::workerexecutor::v1::delete_worker_response::Result as Reply;
            let first = {
                let mut requests = self.delete_requests.lock().unwrap();
                requests.push(request.into_inner());
                requests.len() == 1
            };
            if first && !self.delete_sharding_error {
                return Err(Status::unavailable("delete response lost"));
            }
            Ok(Response::new(DeleteWorkerResponse {
                result: Some(if first {
                    Reply::Failure(WorkerExecutorError::ShardingNotReady.into())
                } else {
                    Reply::Success(Default::default())
                }),
            }))
        }
        unimplemented_unary!(
            complete_promise,
            CompletePromiseRequest,
            CompletePromiseResponse
        );
        async fn interrupt_worker(
            &self,
            request: Request<InterruptWorkerRequest>,
        ) -> Result<Response<InterruptWorkerResponse>, Status> {
            self.interrupt_requests
                .lock()
                .unwrap()
                .push(request.into_inner());
            Ok(Response::new(InterruptWorkerResponse {
                result: Some(
                    golem_api_grpc::proto::golem::workerexecutor::v1::interrupt_worker_response::Result::Success(
                        Default::default(),
                    ),
                ),
            }))
        }
        async fn simulate_crash(
            &self,
            request: Request<SimulateCrashRequest>,
        ) -> Result<Response<SimulateCrashResponse>, Status> {
            self.simulate_crash_requests
                .lock()
                .unwrap()
                .push(request.into_inner());
            Ok(Response::new(SimulateCrashResponse {
                result: Some(
                    golem_api_grpc::proto::golem::workerexecutor::v1::simulate_crash_response::Result::Success(
                        Default::default(),
                    ),
                ),
            }))
        }
        unimplemented_unary!(revoke_shards, RevokeShardsRequest, RevokeShardsResponse);
        unimplemented_unary!(assign_shards, AssignShardsRequest, AssignShardsResponse);
        unimplemented_unary!(
            get_agent_metadata,
            GetAgentMetadataRequest,
            GetAgentMetadataResponse
        );
        unimplemented_unary!(lookup_agent, LookupAgentRequest, LookupAgentResponse);
        async fn invocation_handle(
            &self,
            request: Request<InvocationHandleRequest>,
        ) -> Result<Response<InvocationHandleResponse>, Status> {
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
        unimplemented_unary!(resume_worker, ResumeWorkerRequest, ResumeWorkerResponse);
        async fn get_running_workers_metadata(
            &self,
            _: Request<GetRunningWorkersMetadataRequest>,
        ) -> Result<Response<GetRunningWorkersMetadataResponse>, Status> {
            Ok(Response::new(GetRunningWorkersMetadataResponse {
                result: Some(get_running_workers_metadata_response::Result::Success(
                    GetRunningWorkersMetadataSuccessResponse {
                        workers: self.residents.lock().unwrap().clone(),
                    },
                )),
            }))
        }
        async fn get_workers_metadata(
            &self,
            request: Request<GetWorkersMetadataRequest>,
        ) -> Result<Response<GetWorkersMetadataResponse>, Status> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(code) = self.listing_failure {
                return Err(Status::new(code, "connection reset"));
            }
            let request = request.into_inner();
            let page_scan = request.page_scan.map(|page_scan| PageScanGrant {
                calls: 1,
                keys: page_scan.keys,
                millis: page_scan.millis,
            });
            let mut page = if self.listing_pages.is_empty() {
                GetWorkersMetadataSuccessResponse::default()
            } else {
                let cursor: super::ScanCursor = request.cursor.unwrap().into();
                self.listing_pages
                    .get(cursor.as_str())
                    .cloned()
                    .ok_or_else(|| Status::invalid_argument("unexpected storage cursor"))?
            };
            page.page_scan = page_scan;
            Ok(Response::new(GetWorkersMetadataResponse {
                result: Some(get_workers_metadata_response::Result::Success(page)),
            }))
        }
        unimplemented_unary!(update_worker, UpdateWorkerRequest, UpdateWorkerResponse);
        async fn get_oplog(
            &self,
            request: Request<GetOplogRequest>,
        ) -> Result<Response<GetOplogResponse>, Status> {
            Err(self.record_oplog_read(
                "get_oplog",
                request
                    .into_inner()
                    .expected_fingerprint
                    .map(uuid::Uuid::from),
            ))
        }
        async fn search_oplog(
            &self,
            request: Request<SearchOplogRequest>,
        ) -> Result<Response<SearchOplogResponse>, Status> {
            Err(self.record_oplog_read(
                "search_oplog",
                request
                    .into_inner()
                    .expected_fingerprint
                    .map(uuid::Uuid::from),
            ))
        }
        async fn get_agent_log(
            &self,
            request: Request<golem_api_grpc::proto::golem::workerexecutor::v1::GetAgentLogRequest>,
        ) -> Result<
            Response<golem_api_grpc::proto::golem::workerexecutor::v1::GetAgentLogResponse>,
            Status,
        > {
            Err(self.record_oplog_read(
                "get_agent_log",
                request
                    .into_inner()
                    .expected_fingerprint
                    .map(uuid::Uuid::from),
            ))
        }
        unimplemented_unary!(fork_worker, ForkWorkerRequest, ForkWorkerResponse);
        unimplemented_unary!(
            fork_stream_slot,
            ForkStreamSlotRequest,
            ForkStreamSlotResponse
        );
        unimplemented_unary!(revert_worker, RevertWorkerRequest, RevertWorkerResponse);
        unimplemented_unary!(
            resolve_revert_last_invocations,
            ResolveRevertLastInvocationsRequest,
            ResolveRevertLastInvocationsResponse
        );
        async fn cancel_invocation(
            &self,
            request: Request<CancelInvocationRequest>,
        ) -> Result<Response<CancelInvocationResponse>, Status> {
            self.cancel_requests
                .lock()
                .unwrap()
                .push(request.into_inner());
            Ok(Response::new(CancelInvocationResponse {
                result: Some(cancel_invocation_response::Result::Success(true)),
            }))
        }
        unimplemented_unary!(
            get_invocation,
            golem_api_grpc::proto::golem::workerexecutor::v1::GetInvocationRequest,
            golem_api_grpc::proto::golem::workerexecutor::v1::GetInvocationResponse
        );
        unimplemented_unary!(
            list_invocations,
            golem_api_grpc::proto::golem::workerexecutor::v1::ListInvocationsRequest,
            golem_api_grpc::proto::golem::workerexecutor::v1::ListInvocationsResponse
        );
        unimplemented_unary!(
            lookup_invocations,
            golem_api_grpc::proto::golem::workerexecutor::v1::LookupInvocationsRequest,
            golem_api_grpc::proto::golem::workerexecutor::v1::LookupInvocationsResponse
        );
        unimplemented_unary!(
            control_durable_stream_attachment,
            DurableStreamAttachmentControlRequest,
            DurableStreamAttachmentControlResponse
        );
        unimplemented_unary!(
            read_durable_stream_segment,
            DurableStreamSegmentReadRequest,
            DurableStreamSegmentReadResponse
        );
        unimplemented_unary!(
            get_file_system_node,
            GetFileSystemNodeRequest,
            GetFileSystemNodeResponse
        );
        unimplemented_unary!(
            get_agent_wallet,
            GetAgentWalletRequest,
            GetAgentWalletResponse
        );
        unimplemented_unary!(
            activate_plugin,
            ActivatePluginRequest,
            ActivatePluginResponse
        );
        unimplemented_unary!(
            deactivate_plugin,
            DeactivatePluginRequest,
            DeactivatePluginResponse
        );
        unimplemented_unary!(
            process_oplog_entries,
            ProcessOplogEntriesRequest,
            ProcessOplogEntriesResponse
        );
        unimplemented_unary!(
            deliver_card_transfer,
            DeliverCardTransferRequest,
            DeliverCardTransferResponse
        );

        async fn connect_worker(
            &self,
            _request: Request<ConnectWorkerRequest>,
        ) -> Result<Response<Self::ConnectWorkerStream>, Status> {
            Err(Status::unimplemented("connect_worker"))
        }

        async fn get_file_contents(
            &self,
            _request: Request<GetFileContentsRequest>,
        ) -> Result<Response<Self::GetFileContentsStream>, Status> {
            Err(Status::unimplemented("get_file_contents"))
        }

        async fn get_oplog_entry(
            &self,
            request: Request<GetOplogEntryRequest>,
        ) -> Result<Response<Self::GetOplogEntryStream>, Status> {
            use golem_api_grpc::proto::golem::workerexecutor::v1::get_oplog_entry_response::Result as Frame;

            let request = request.into_inner();
            let Some(release) = self.oplog_entry_release.clone() else {
                return Err(self.record_oplog_read(
                    "get_oplog_entry",
                    request.expected_fingerprint.map(uuid::Uuid::from),
                ));
            };
            self.calls.fetch_add(1, Ordering::SeqCst);
            release.acquire().await.unwrap().forget();
            let entry: golem_api_grpc::proto::golem::worker::OplogEntryWithIndex =
                PublicOplogEntryWithIndex {
                    oplog_index: OplogIndex::from_u64(request.oplog_index),
                    attribution: golem_common::model::oplog::PublicOplogEntryAttribution::agent(),
                    entry: golem_common::model::oplog::PublicOplogEntry::Log(
                        golem_common::model::oplog::public_oplog_entry::LogParams {
                            timestamp: golem_common::model::Timestamp::now_utc(),
                            invocation_id: None,
                            level: golem_common::model::oplog::LogLevel::Info,
                            context: String::new(),
                            message: String::new(),
                            trace_context: None,
                        },
                    ),
                }
                .try_into()
                .unwrap();
            let scan = golem_api_grpc::proto::golem::workerexecutor::v1::OplogEntryScan {
                revision_scan: Some(golem_api_grpc::proto::golem::worker::OplogRevisionScan {
                    next_oplog_index: request.oplog_index,
                    component_revision: 0,
                }),
                scan: Some(golem_api_grpc::proto::golem::worker::OplogScan {
                    limit: Some(golem_api_grpc::proto::golem::worker::OplogScanAllowance {
                        entries: 1,
                        millis: 1,
                    }),
                    charged_entries: 0,
                    charged_millis: 0,
                    exhausted: false,
                }),
            };
            let frames = [
                GetOplogEntryResponse {
                    result: Some(Frame::Scan(scan)),
                },
                GetOplogEntryResponse {
                    result: Some(Frame::Chunk(prost::Message::encode_to_vec(&entry))),
                },
            ];
            Ok(Response::new(Box::pin(futures::stream::iter(
                frames.map(Ok),
            ))))
        }

        async fn invoke_agent_session(
            &self,
            request: Request<tonic::Streaming<InvocationRequest>>,
        ) -> Result<Response<Self::InvokeAgentSessionStream>, Status> {
            let mut requests = request.into_inner();
            let start = requests.message().await?.expect("missing invocation start");
            let (agent_id, freshness_disposition, request_key, supplied_key) = match start.request {
                Some(golem_api_grpc::proto::golem::worker::invocation_request::Request::Start(
                    start,
                )) => (
                    start.target_agent_id().cloned(),
                    start.freshness_disposition,
                    start.request_key,
                    start.idempotency_key.map(|key| key.value),
                ),
                other => panic!("expected invocation start, got {other:?}"),
            };
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            self.request_keys.lock().unwrap().push(request_key);
            self.supplied_keys.lock().unwrap().push(supplied_key);
            self.dispositions
                .lock()
                .unwrap()
                .push(freshness_disposition);
            if let Some(attempts) = &self.one_shot_responses {
                let frames = attempts
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("unexpected retry");
                return Ok(Response::new(Box::pin(futures::stream::iter(frames))));
            }
            let routing_miss = self
                .routing_misses
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok();
            let response = if !routing_miss && self.accept {
                invocation_response::Response::Accepted(InvocationAccepted {
                    agent_id,
                    idempotency_key: Some(uuid::Uuid::from_u128(37).into()),
                    ..Default::default()
                })
            } else {
                let (reason, error, worker_error) = if routing_miss {
                    let error = WorkerExecutorError::InvalidShardId {
                        shard_id: golem_common::model::ShardId::new(0),
                        shard_ids: Vec::new(),
                    };
                    (
                        InvocationRejectionReason::Internal,
                        error.to_string(),
                        Some(error.into()),
                    )
                } else {
                    (
                        InvocationRejectionReason::NotFound,
                        "agent not found".to_string(),
                        None,
                    )
                };
                invocation_response::Response::Rejected(InvocationRejected {
                    reason: reason as i32,
                    error,
                    idempotency_key: None,
                    agent_id,
                    component_revision: None,
                    worker_error,
                })
            };
            let accepted = matches!(response, invocation_response::Response::Accepted(_));

            let (responses, receiver) = tokio::sync::mpsc::channel(1);
            responses
                .send(Ok(InvocationResponse {
                    response: Some(response),
                }))
                .await
                .expect("the response stream was dropped before it was returned");
            // A rejected session ends at once, as an executor's does. An accepted one stays open
            // until the caller's request stream ends, or its forwarded input could be cut off.
            let held_open = accepted.then_some(responses);
            let tail_frames = self.tail_frames.clone();
            tokio::spawn(async move {
                let mut frames = 0;
                // An error ends the count as well: a caller drops a rejected session's request
                // stream rather than finishing it.
                while let Ok(Some(_)) = requests.message().await {
                    frames += 1;
                }
                if let Some(tail_frames) = tail_frames {
                    let _ = tail_frames.send((call, frames));
                }
                drop(held_open);
            });
            Ok(Response::new(Box::pin(ReceiverStream::new(receiver))))
        }
    }

    fn routing_table_without_executors() -> RoutingTable {
        GrpcRoutingTable {
            number_of_shards: 1,
            shard_assignments: vec![],
        }
        .try_into()
        .unwrap()
    }

    /// A worker service client with no executor in its routing table, and the count of its
    /// routing table reads.
    fn client_without_executors() -> (WorkerExecutorWorkerClient, Arc<AtomicUsize>) {
        let shard_manager = StaticShardManager::new(routing_table_without_executors());
        let reads = shard_manager.1.clone();
        (client_routed_by(shard_manager), reads)
    }

    /// One agent listing call of `client`, a page call when `page_scan` is set.
    async fn find_agents(
        client: &WorkerExecutorWorkerClient,
        page_scan: Option<golem_common::model::PageScanRequest>,
    ) -> Result<super::FoundAgents<super::ExistingAgent>, WorkerServiceError> {
        client
            .find_metadata(
                golem_common::model::type_id::TypeId::try_from(7u32).unwrap(),
                None,
                golem_common::model::ScanCursor::default(),
                10,
                false,
                page_scan,
                EnvironmentId::new(),
                AuthCtx::System,
            )
            .await
    }

    fn http_status(error: WorkerServiceError) -> poem::http::StatusCode {
        use poem::IntoResponse;
        crate::api::common::ApiEndpointError::from(error)
            .into_response()
            .status()
    }

    #[test]
    async fn running_pages_keep_the_original_resident_snapshot() {
        use golem_common::base_model::worker_filter::FilterComparator;
        use golem_common::model::{AgentFilter, AgentStatus, PageScanRequest, ScanCursor};
        let env = EnvironmentId::new();
        let executor = RejectingExecutor::default();
        let residents = executor.residents.clone();
        let general_calls = executor.calls.clone();
        let agent = |n| golem_api_grpc::proto::golem::worker::AgentMetadata {
            agent_id: Some(AgentId::from_parts(7, n).into()),
            component_id: Some(super::ComponentId::new().into()),
            environment_id: Some(env.into()),
            created_by: Some(AccountId::new().into()),
            created_at: Some(Default::default()),
            component_revision: 1,
            ..Default::default()
        };
        *residents.lock().unwrap() = vec![agent(2), agent(1)];
        let (client, _) = client_against(executor, 32 * 1024 * 1024).await;
        let page = |env, cursor| {
            client.find_metadata(
                7u32.try_into().unwrap(),
                Some(AgentFilter::new_status(
                    FilterComparator::Equal,
                    AgentStatus::Running,
                )),
                cursor,
                1,
                false,
                Some(PageScanRequest::FIRST),
                env,
                AuthCtx::System,
            )
        };
        let first = page(env, ScanCursor::default()).await.unwrap();
        assert_eq!(first.agents[0].metadata.agent_id, AgentId::from_parts(7, 1));
        let cursor = first.cursor.unwrap();
        *residents.lock().unwrap() = vec![agent(3)];
        assert!(page(EnvironmentId::new(), cursor.clone()).await.is_err());
        for _ in 0..2 {
            let last = page(env, cursor.clone()).await.unwrap();
            assert!(last.cursor.is_none());
            assert_eq!(last.agents[0].metadata.agent_id, AgentId::from_parts(7, 2));
        }
        let fresh = page(env, ScanCursor::default()).await.unwrap();
        assert_eq!(fresh.agents[0].metadata.agent_id, AgentId::from_parts(7, 3));
        assert_eq!(general_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    async fn general_listing_skips_archived_prefix_of_an_agent_already_returned() {
        use golem_common::model::{PageScanRequest, ScanCursor};
        let env = EnvironmentId::new();
        let agent = |n| golem_api_grpc::proto::golem::worker::AgentMetadata {
            agent_id: Some(AgentId::from_parts(7, n).into()),
            component_id: Some(super::ComponentId::new().into()),
            environment_id: Some(env.into()),
            created_by: Some(AccountId::new().into()),
            created_at: Some(Default::default()),
            component_revision: 1,
            ..Default::default()
        };
        let storage_page = |ids: &[u64], next: Option<&str>| GetWorkersMetadataSuccessResponse {
            workers: ids.iter().map(|n| agent((*n).into())).collect(),
            cursor: next.map(|s| ScanCursor::new(s.to_string()).into()),
            page_scan: None,
        };
        let executor = RejectingExecutor {
            listing_pages: BTreeMap::from([
                (String::new(), storage_page(&[1, 2], Some("archive"))),
                ("archive".into(), storage_page(&[1], Some("archive-next"))),
                ("archive-next".into(), storage_page(&[3, 2], None)),
            ]),
            ..Default::default()
        };
        let calls = executor.calls.clone();
        let (client, _) = client_against(executor, 32 * 1024 * 1024).await;
        let page = |env, cursor| {
            client.find_metadata(
                7u32.try_into().unwrap(),
                None,
                cursor,
                2,
                false,
                Some(PageScanRequest {
                    keys: 2,
                    millis: 10,
                }),
                env,
                AuthCtx::System,
            )
        };
        let ids = |p: &super::FoundAgents<super::ExistingAgent>| {
            p.agents
                .iter()
                .map(|a| a.metadata.agent_id)
                .collect::<Vec<_>>()
        };
        let first = page(env, ScanCursor::default()).await.unwrap();
        assert_eq!(
            ids(&first),
            [AgentId::from_parts(7, 1), AgentId::from_parts(7, 2)]
        );
        let cursor = first.cursor.unwrap();
        assert!(page(EnvironmentId::new(), cursor.clone()).await.is_err());
        let second = page(env, cursor.clone()).await.unwrap();
        assert!(second.agents.is_empty());
        assert_eq!(second.page_scan.unwrap().keys, 2);
        let retry = page(env, cursor.clone()).await.unwrap();
        assert!(retry.agents.is_empty());
        assert_eq!(retry.cursor, second.cursor);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let next = second.cursor.unwrap();
        let last = page(env, next.clone()).await.unwrap();
        assert!(last.cursor.is_none());
        assert_eq!(ids(&last), [AgentId::from_parts(7, 3)]);
        assert_eq!(ids(&page(env, next).await.unwrap()), ids(&last));
        assert!(page(env, cursor).await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    /// A page call that found no executor fails at once: the routing would retry it with no end,
    /// and no grant reaches the page while it waits.
    #[test]
    async fn a_page_call_without_an_executor_fails_after_one_attempt() {
        let (client, reads) = client_without_executors();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            find_agents(&client, Some(golem_common::model::PageScanRequest::FIRST)),
        )
        .await
        .expect("a page call must not wait for an executor")
        .expect_err("a page call without an executor must fail");
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert!(
            matches!(&error, WorkerServiceError::Internal(message) if message.contains("NoActiveShards")),
            "{error:?}"
        );
        assert_eq!(
            http_status(error),
            poem::http::StatusCode::INTERNAL_SERVER_ERROR
        );

        // A call that is not a page call still waits for an executor.
        let (client, reads) = client_without_executors();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), find_agents(&client, None))
                .await
                .is_err()
        );
        assert!(reads.load(Ordering::SeqCst) > 1);
    }

    /// A page call whose connection failed after it was sent is neither replayed nor retried,
    /// and keeps the cause of the failure.
    #[test]
    async fn a_page_call_that_failed_after_it_was_sent_is_not_sent_again() {
        let executor = RejectingExecutor {
            listing_failure: Some(tonic::Code::Unavailable),
            ..RejectingExecutor::default()
        };
        let calls = executor.calls.clone();
        let (client, _) = client_against(executor, 32 * 1024 * 1024).await;
        let error = find_agents(&client, Some(golem_common::model::PageScanRequest::FIRST))
            .await
            .expect_err("the executor fails every listing call");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let WorkerServiceError::InternalCallError(
            super::CallWorkerExecutorError::FailedToConnectToPod(status),
        ) = &error
        else {
            panic!("unexpected error: {error:?}");
        };
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
        assert!(status.message().contains("connection reset"), "{status:?}");
        assert_eq!(
            http_status(error),
            poem::http::StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    /// A page call that failed at a stale routing table, without an executor or at an executor that
    /// failed, does not keep that routing table: the next page call of the same client reads a new
    /// one and reaches the executor that the shard manager returns now.
    #[test]
    async fn the_page_call_after_a_stale_routing_table_reads_a_new_one() {
        let listing_executor = RejectingExecutor::default();
        let listing_calls = listing_executor.calls.clone();
        let listing_table = serve(listing_executor, 32 * 1024 * 1024).await;
        let failing_executor = RejectingExecutor {
            listing_failure: Some(tonic::Code::Unavailable),
            ..RejectingExecutor::default()
        };
        let failing_calls = failing_executor.calls.clone();
        let failing_table = serve(failing_executor, 32 * 1024 * 1024).await;

        for (stale_table, cause) in [
            (routing_table_without_executors(), "no executor"),
            (failing_table, "a failed executor"),
        ] {
            let shard_manager = StaticShardManager::new(stale_table);
            let client = client_routed_by(shard_manager.clone());
            let error = find_agents(&client, Some(golem_common::model::PageScanRequest::FIRST))
                .await
                .expect_err(cause);
            assert_eq!(
                http_status(error),
                poem::http::StatusCode::INTERNAL_SERVER_ERROR,
                "{cause}"
            );

            *shard_manager.0.lock().unwrap() = Ok(listing_table.clone());
            let found = find_agents(&client, Some(golem_common::model::PageScanRequest::FIRST))
                .await
                .unwrap_or_else(|error| panic!("after {cause}: {error:?}"));
            assert!(found.agents.is_empty(), "{cause}");
            assert!(found.page_scan.is_some(), "{cause}");
            assert_eq!(shard_manager.1.load(Ordering::SeqCst), 2, "{cause}");
        }
        assert_eq!(failing_calls.load(Ordering::SeqCst), 1);
        assert_eq!(listing_calls.load(Ordering::SeqCst), 2);
    }

    /// A page call that failed at its executor with a status that the routing does not retry
    /// keeps the cached routing table: its executor is still in the routing table.
    #[test]
    async fn a_page_call_that_failed_for_another_reason_keeps_the_routing_table() {
        let executor = RejectingExecutor {
            listing_failure: Some(tonic::Code::InvalidArgument),
            ..RejectingExecutor::default()
        };
        let calls = executor.calls.clone();
        let shard_manager = StaticShardManager::new(serve(executor, 32 * 1024 * 1024).await);
        let client = client_routed_by(shard_manager.clone());
        for _ in 0..2 {
            let error = find_agents(&client, Some(golem_common::model::PageScanRequest::FIRST))
                .await
                .expect_err("the executor fails every listing call");
            let WorkerServiceError::InternalCallError(
                super::CallWorkerExecutorError::FailedToConnectToPod(status),
            ) = &error
            else {
                panic!("unexpected error: {error:?}");
            };
            assert_eq!(status.code(), tonic::Code::InvalidArgument);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(shard_manager.1.load(Ordering::SeqCst), 1);
    }

    /// A page call whose routing table read failed has no routing table to invalidate, so it does
    /// not spend the one invalidation that the routing table service allows per
    /// `invalidation_min_delay`: the next page call that finds a stale routing table invalidates it.
    #[test]
    async fn a_page_call_whose_routing_table_read_failed_keeps_the_next_invalidation() {
        let executor = RejectingExecutor::default();
        let calls = executor.calls.clone();
        let listing_table = serve(executor, 32 * 1024 * 1024).await;
        let shard_manager = StaticShardManager::new(routing_table_without_executors());
        *shard_manager.0.lock().unwrap() = Err(ShardManagerError::InternalServerError(
            "shard manager unavailable".to_string(),
        ));
        let client = client_routed_with(
            shard_manager.clone(),
            RoutingTableConfig {
                invalidation_min_delay: Duration::from_secs(3600),
            },
        );

        let error = find_agents(&client, Some(golem_common::model::PageScanRequest::FIRST))
            .await
            .expect_err("the routing table read fails");
        assert!(
            matches!(
                &error,
                WorkerServiceError::InternalCallError(
                    super::CallWorkerExecutorError::FailedToGetRoutingTable(_)
                )
            ),
            "{error:?}"
        );

        *shard_manager.0.lock().unwrap() = Ok(routing_table_without_executors());
        let error = find_agents(&client, Some(golem_common::model::PageScanRequest::FIRST))
            .await
            .expect_err("the routing table has no executor");
        assert!(
            matches!(&error, WorkerServiceError::Internal(message) if message.contains("NoActiveShards")),
            "{error:?}"
        );

        *shard_manager.0.lock().unwrap() = Ok(listing_table);
        find_agents(&client, Some(golem_common::model::PageScanRequest::FIRST))
            .await
            .expect("the page call reads the new routing table");
        assert_eq!(shard_manager.1.load(Ordering::SeqCst), 3);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// A worker service client whose only executor is `executor`, and an agent to invoke through
    /// it.
    async fn client_against(
        executor: RejectingExecutor,
        max_decoding_message_size: usize,
    ) -> (WorkerExecutorWorkerClient, AgentId) {
        let routing_table = serve(executor, max_decoding_message_size).await;
        let client = client_routed_by(StaticShardManager::new(routing_table));
        let agent_id = AgentId::from_parts(7, 1);
        (client, agent_id)
    }

    /// Serves `executor`, and returns a routing table whose only executor it is.
    async fn serve(executor: RejectingExecutor, max_decoding_message_size: usize) -> RoutingTable {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(
                    WorkerExecutorServer::new(executor)
                        .max_decoding_message_size(max_decoding_message_size)
                        .accept_compressed(CompressionEncoding::Gzip)
                        .send_compressed(CompressionEncoding::Gzip),
                )
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .unwrap();
        });

        GrpcRoutingTable {
            number_of_shards: 1,
            shard_assignments: vec![RoutingTableEntry {
                shard_id: Some(ShardId { value: 0 }),
                pod: Some(GrpcPod {
                    ip: Some(IpAddress {
                        kind: Some(ip_address::Kind::Ipv4(u32::from(Ipv4Addr::LOCALHOST))),
                    }),
                    port: port.into(),
                }),
            }],
        }
        .try_into()
        .unwrap()
    }

    fn client_routed_by(shard_manager: StaticShardManager) -> WorkerExecutorWorkerClient {
        client_routed_with(shard_manager, RoutingTableConfig::default())
    }

    fn client_routed_with(
        shard_manager: StaticShardManager,
        routing_config: RoutingTableConfig,
    ) -> WorkerExecutorWorkerClient {
        let routing = Arc::new(RoutingTableService::new(
            routing_config,
            Arc::new(shard_manager),
        ));
        let clients = MultiTargetGrpcClient::new(
            "provisional-rejecting-executor",
            |channel: OtelGrpcService<_>, max_message_size| {
                golem_api_grpc::proto::golem::workerexecutor::v1::worker_executor_client::WorkerExecutorClient::new(channel)
                    .send_compressed(CompressionEncoding::Gzip)
                    .accept_compressed(CompressionEncoding::Gzip)
                    .max_decoding_message_size(max_message_size)
                    .max_encoding_message_size(max_message_size)
            },
            GrpcClientConfig::default(),
        );
        WorkerExecutorWorkerClient::new(clients, RetryConfig::default(), routing, 1)
    }

    /// A target that creates the agent without a key at `agent_id`, of the agent type `missing`
    /// without constructor parameters.
    fn creating_target(agent_id: AgentId) -> RoutedTarget {
        use golem_common::base_model::component_metadata::KnownExports;
        use golem_common::model::agent::{AgentTypeName, ParsedAgentKey, Snapshotting};
        use golem_common::model::component_metadata::ComponentMetadata;
        use golem_common::schema::{
            AgentConstructorSchema, AgentTypeSchema, InputSchema, SchemaGraph, SchemaType,
            TypedSchemaValue,
        };
        use golem_schema::Empty;
        let agent_type_name = AgentTypeName("missing".to_string());
        let mut component = crate::service::component::tests::component();
        component.metadata = ComponentMetadata::from_parts(
            KnownExports::default(),
            vec![],
            vec![AgentTypeSchema {
                kind: golem_common::schema::agent::AgentTypeKind::Regular,
                type_name: agent_type_name.clone(),
                description: String::new(),
                source_language: String::new(),
                schema: SchemaGraph::empty(),
                constructor: AgentConstructorSchema {
                    name: None,
                    description: String::new(),
                    prompt_hint: None,
                    input_schema: InputSchema::Parameters(vec![]),
                },
                methods: vec![],
                dependencies: vec![],
                mode: golem_common::model::agent::AgentMode::Durable,
                serial: true,
                http_mount: None,
                snapshotting: Snapshotting::Disabled(Empty {}),
                config: vec![],
                a2a: None,
            }],
            BTreeMap::new(),
        );
        RoutedTarget::unkeyed(
            agent_id,
            &component,
            &ParsedAgentKey::new(
                agent_type_name,
                TypedSchemaValue::new(
                    SchemaGraph::anonymous(SchemaType::record(vec![])),
                    golem_schema::schema::SchemaValue::Record { fields: vec![] },
                ),
            ),
        )
        .unwrap()
    }

    /// Invokes an agent through a worker service whose only executor is `executor`, and returns
    /// the error the invocation ends with.
    async fn invoke_against(
        executor: RejectingExecutor,
        max_decoding_message_size: usize,
    ) -> WorkerServiceError {
        let (client, agent_id) = client_against(executor, max_decoding_message_size).await;

        invoke_once(&client, agent_id, EnvironmentId::new(), None)
            .await
            .unwrap_err()
    }

    async fn invoke_once(
        client: &WorkerExecutorWorkerClient,
        agent_id: AgentId,
        environment_id: EnvironmentId,
        supplied_key: Option<golem_common::model::IdempotencyKey>,
    ) -> super::WorkerResult<golem_common::model::AgentInvocationOutput> {
        client
            .invoke_agent(
                &RoutedTarget::existing(agent_id, None),
                Some("run".to_string()),
                Some(golem_common::model::agent::AgentMethodInput::Native(
                    golem_common::model::agent::NativeMethodInput::capture(
                        SchemaValue {
                            value: Some(schema_value::Value::TupleValue(Default::default())),
                        },
                        Vec::new(),
                    )
                    .unwrap()
                    .0,
                )),
                golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
                None,
                golem_common::model::InvocationRequestKey::external(None, supplied_key.as_ref()),
                supplied_key,
                None,
                InvocationFreshnessDisposition::MayExist,
                vec![],
                environment_id,
                AccountId::new(),
                AuthCtx::System,
                Caller::anonymous().into(),
                None,
                None,
                None,
                false,
            )
            .await
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn one_shot_acceptance_survives_transport_and_routing_retries() {
        use crate::service::worker::WorkerServiceError;
        use golem_api_grpc::proto::golem::worker::{
            InvocationFailure, InvocationFailureKind, InvocationSessionCompletion,
            InvocationSessionResult, invocation_session_completion, invocation_session_result,
        };
        use golem_schema::proto::golem::common::Empty;

        let owner = AgentId::from_parts(7, 19);
        let environment = EnvironmentId::new();
        let invocation = golem_common::model::InvocationId(uuid::Uuid::from_u128(91));
        for durable in [false, true] {
            let accepted = || {
                Ok(InvocationResponse {
                    response: Some(invocation_response::Response::Accepted(
                        InvocationAccepted {
                            agent_id: Some(owner.into()),
                            environment_id: durable.then(|| environment.into()),
                            idempotency_key: Some(invocation.into()),
                            component_revision: Some(3),
                            attachment_id: durable.then(|| uuid::Uuid::from_u128(1).into()),
                            attempt_id: durable.then(|| uuid::Uuid::from_u128(2).into()),
                            epoch: if durable { 1 } else { 0 },
                            callee_fingerprint: durable.then(|| uuid::Uuid::from_u128(3).into()),
                            ..Default::default()
                        },
                    )),
                })
            };
            let finished = || {
                vec![
                    accepted(),
                    Ok(InvocationResponse {
                        response: Some(invocation_response::Response::Result(
                            InvocationSessionResult {
                                result: Some(invocation_session_result::Result::NoResult(Empty {})),
                                agent_id: Some(owner.into()),
                                idempotency_key: Some(invocation.into()),
                                component_revision: Some(3),
                                ..Default::default()
                            },
                        )),
                    }),
                    Ok(InvocationResponse {
                        response: Some(invocation_response::Response::Finished(
                            InvocationSessionCompletion {
                                outcome: Some(invocation_session_completion::Outcome::Success(
                                    Empty {},
                                )),
                            },
                        )),
                    }),
                ]
            };
            let routing_rejection = || {
                vec![Ok(InvocationResponse {
                    response: Some(invocation_response::Response::Rejected(
                        InvocationRejected {
                            reason: InvocationRejectionReason::Internal as i32,
                            worker_error: Some(WorkerExecutorError::ShardingNotReady.into()),
                            ..Default::default()
                        },
                    )),
                })]
            };
            for outcome in 0..4 {
                let last = match outcome {
                    0 => finished(),
                    1 => vec![Err(Status::permission_denied(
                        "transport authorization lost",
                    ))],
                    2 => vec![
                        accepted(),
                        Ok(InvocationResponse {
                            response: Some(invocation_response::Response::Finished(
                                InvocationSessionCompletion {
                                    outcome: Some(invocation_session_completion::Outcome::Failure(
                                        InvocationFailure {
                                            kind: InvocationFailureKind::Execution as i32,
                                            message: "execution failed after acceptance".into(),
                                            ..Default::default()
                                        },
                                    )),
                                },
                            )),
                        }),
                    ],
                    _ => vec![Ok(InvocationResponse {
                        response: Some(invocation_response::Response::Accepted(
                            InvocationAccepted {
                                agent_id: Some(owner.into()),
                                environment_id: durable.then(|| environment.into()),
                                idempotency_key: Some(
                                    golem_common::model::InvocationId(uuid::Uuid::from_u128(92))
                                        .into(),
                                ),
                                component_revision: Some(3),
                                attachment_id: durable.then(|| uuid::Uuid::from_u128(1).into()),
                                attempt_id: durable.then(|| uuid::Uuid::from_u128(2).into()),
                                epoch: if durable { 1 } else { 0 },
                                callee_fingerprint: durable
                                    .then(|| uuid::Uuid::from_u128(3).into()),
                                ..Default::default()
                            },
                        )),
                    })],
                };
                let attempts = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
                    routing_rejection(),
                    vec![
                        accepted(),
                        Err(Status::unavailable("accepted response lost")),
                    ],
                    routing_rejection(),
                    last,
                ])));
                let executor = RejectingExecutor {
                    one_shot_responses: Some(attempts.clone()),
                    ..Default::default()
                };
                let keys = executor.request_keys.clone();
                let supplied_keys = executor.supplied_keys.clone();
                let (client, target) = client_against(executor, 32 * 1024 * 1024).await;
                let result = invoke_once(
                    &client,
                    target,
                    environment,
                    Some(golem_common::model::IdempotencyKey::new("k1".into())),
                )
                .await;
                if outcome != 0 {
                    let WorkerServiceError::AcceptedInvocation { accepted, source } =
                        result.unwrap_err()
                    else {
                        panic!("terminal error lost the accepted identity");
                    };
                    assert_eq!(accepted.id.agent_id(), Some(&owner));
                    assert_eq!(accepted.id.id(), invocation);
                    assert_eq!(accepted.environment_id, environment);
                    if outcome == 1 {
                        assert!(matches!(*source, WorkerServiceError::InternalCallError(_)));
                    } else if outcome == 3 {
                        assert!(
                            matches!(*source, WorkerServiceError::GolemError(WorkerExecutorError::Unknown { details }) if details.contains("invocation identity changed between dispatch attempts"))
                        );
                    } else {
                        assert!(matches!(*source, WorkerServiceError::GolemError(_)));
                    }
                } else {
                    let result = result.unwrap();
                    assert_eq!(result.agent_id, Some(owner));
                    assert_eq!(result.idempotency_key, Some(invocation));
                }
                assert!(attempts.lock().unwrap().is_empty());
                let keys = keys.lock().unwrap();
                assert_eq!(keys.len(), 4);
                assert!(keys.iter().all(|key| key == &keys[0]));
                let decoded: golem_common::model::InvocationRequestKey =
                    keys[0].clone().unwrap().try_into().unwrap();
                assert!(matches!(
                    decoded,
                    golem_common::model::InvocationRequestKey::Unkeyed(_)
                ));
                assert_eq!(*supplied_keys.lock().unwrap(), vec![Some("k1".into()); 4]);
            }
        }
    }

    async fn assert_handle_failure_is_not_replayed(routing_error: bool) {
        use crate::service::worker::CallWorkerExecutorError;
        use golem_api_grpc::proto::golem::workerexecutor::v1::{
            InvocationHandleOperation, invocation_handle_response,
        };

        let executor = RejectingExecutor::default();
        let requests = executor.handle_requests.clone();
        let responses = executor.handle_responses.clone();
        let (client, agent_id) = client_against(executor, 32 * 1024 * 1024).await;
        for operation in [
            InvocationHandleOperation::Status,
            InvocationHandleOperation::Await,
            InvocationHandleOperation::Cancel,
        ] {
            requests.lock().unwrap().clear();
            let failure = if routing_error {
                Ok(InvocationHandleResponse {
                    result: Some(invocation_handle_response::Result::Failure(
                        WorkerExecutorError::ShardingNotReady.into(),
                    )),
                })
            } else {
                Err(Status::unavailable("handle response lost after dispatch"))
            };
            *responses.lock().unwrap() = [
                failure,
                Ok(InvocationHandleResponse {
                    result: Some(invocation_handle_response::Result::Success(
                        Default::default(),
                    )),
                }),
            ]
            .into();
            let request = InvocationHandleRequest {
                agent_id: Some(agent_id.into()),
                environment_id: Some(EnvironmentId::new().into()),
                invocation_id: Some(uuid::Uuid::new_v4().into()),
                caller: None,
                auth_ctx: Some(AuthCtx::System.into()),
                operation: operation as i32,
                ancestors: None,
                known_contract_digests: Vec::new(),
            };
            let error = client.invocation_handle(request.clone()).await.unwrap_err();
            if routing_error {
                assert!(
                    matches!(
                        error,
                        WorkerServiceError::GolemError(WorkerExecutorError::ShardingNotReady)
                    ),
                    "{error:?}"
                );
            } else {
                let WorkerServiceError::InternalCallError(
                    CallWorkerExecutorError::FailedToConnectToPod(status),
                ) = error
                else {
                    panic!("expected original transport failure, got {error:?}");
                };
                assert_eq!(status.code(), tonic::Code::FailedPrecondition);
                assert_eq!(
                    status.message(),
                    format!(
                        "a call that cannot be replayed failed after it was sent ({}): handle response lost after dispatch",
                        tonic::Code::Unavailable
                    )
                );
            }
            assert_eq!(*requests.lock().unwrap(), vec![request]);
        }
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn invocation_handle_does_not_replay_target_routing_failure() {
        assert_handle_failure_is_not_replayed(true).await;
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn invocation_handle_does_not_replay_ambiguous_transport_failure() {
        assert_handle_failure_is_not_replayed(false).await;
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn delete_retries_keep_the_authorized_fingerprint() {
        for delete_sharding_error in [false, true] {
            let executor = RejectingExecutor {
                delete_sharding_error,
                ..Default::default()
            };
            let requests = executor.delete_requests.clone();
            let (client, agent_id) = client_against(executor, 32 * 1024 * 1024).await;
            let fingerprint = golem_common::model::AgentFingerprint(uuid::Uuid::new_v4());
            client
                .delete(
                    &agent_id,
                    EnvironmentId::new(),
                    fingerprint,
                    AuthCtx::system(),
                )
                .await
                .unwrap();
            let requests = requests.lock().unwrap();
            assert!(requests.len() >= 2);
            for request in requests.iter() {
                assert_eq!(
                    request.expected_fingerprint.map(uuid::Uuid::from),
                    Some(fingerprint.0)
                );
            }
        }
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn oplog_reads_send_the_authorized_fingerprint() {
        let executor = RejectingExecutor::default();
        let reads = executor.oplog_reads.clone();
        let (client, agent_id) = client_against(executor, 32 * 1024 * 1024).await;
        let environment_id = EnvironmentId::new();
        let fingerprint = golem_common::model::AgentFingerprint(uuid::Uuid::new_v4());
        let page = |range| {
            client.get_oplog(
                &agent_id,
                Some(OplogIndex::INITIAL),
                None,
                10,
                range,
                ClaimVisibility::Hidden,
                environment_id,
                fingerprint,
                AuthCtx::system(),
            )
        };
        assert!(page(None).await.is_err());
        assert!(
            page(Some(crate::service::worker::OplogRangeRead {
                to: OplogIndex::from_u64(10),
                allowance: None,
            }))
            .await
            .is_err()
        );
        assert!(
            client
                .search_oplog(
                    &agent_id,
                    None,
                    10,
                    "query".to_string(),
                    ClaimVisibility::Hidden,
                    environment_id,
                    fingerprint,
                    AuthCtx::system(),
                )
                .await
                .is_err()
        );
        assert!(
            client
                .get_agent_log(
                    &agent_id,
                    None,
                    10,
                    environment_id,
                    fingerprint,
                    AuthCtx::system()
                )
                .await
                .is_err()
        );
        assert!(
            client
                .get_oplog_entry(
                    &agent_id,
                    OplogIndex::INITIAL,
                    None,
                    None,
                    None,
                    ClaimVisibility::Hidden,
                    environment_id,
                    fingerprint,
                    AuthCtx::system(),
                )
                .await
                .is_err()
        );

        // Each read names the fingerprint, also when the client sends it again after the lost
        // response of its first attempt. The range read cannot be replayed and is sent once.
        let expected = Some(fingerprint.0);
        assert_eq!(
            *reads.lock().unwrap(),
            vec![
                ("get_oplog", expected),
                ("get_oplog", expected),
                ("get_oplog", expected),
                ("search_oplog", expected),
                ("search_oplog", expected),
                ("get_agent_log", expected),
                ("get_agent_log", expected),
                ("get_oplog_entry", expected),
                ("get_oplog_entry", expected),
            ]
        );
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn delete_request_has_a_decodable_caller() {
        let executor = RejectingExecutor::default();
        let requests = executor.delete_requests.clone();
        let (client, agent_id) = client_against(executor, 32 * 1024 * 1024).await;
        client
            .delete(
                &agent_id,
                EnvironmentId::new(),
                golem_common::model::AgentFingerprint(uuid::Uuid::new_v4()),
                AuthCtx::system(),
            )
            .await
            .unwrap();
        let requests = requests.lock().unwrap();
        assert!(!requests.is_empty());
        for request in requests.iter() {
            let caller = request
                .caller
                .clone()
                .expect("executor rejects a missing caller");
            Caller::try_from(caller).expect("executor rejects a malformed caller");
        }
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn cancel_request_has_a_decodable_caller() {
        let executor = RejectingExecutor::default();
        let requests = executor.cancel_requests.clone();
        let (client, agent_id) = client_against(executor, 32 * 1024 * 1024).await;
        client
            .cancel_invocation(
                &agent_id,
                &golem_common::model::InvocationId(uuid::Uuid::new_v4()),
                EnvironmentId::new(),
                Some(Caller::anonymous()),
                AuthCtx::system(),
                Some(golem_common::model::AgentFingerprint(uuid::Uuid::new_v4())),
            )
            .await
            .unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let caller = requests[0]
            .caller
            .clone()
            .expect("executor rejects a missing caller");
        Caller::try_from(caller).expect("executor rejects a malformed caller");
    }

    /// A simulated crash and a cancel carry their requester to the executor as the `caller`, and
    /// the worker service's own work, which has no requester, sends none. An interrupt and a
    /// simulated crash carry the expected fingerprint that they were given.
    #[test]
    #[test_r::timeout("30s")]
    async fn controls_reach_the_executor_call_of_their_kind_with_exactly_their_requester() {
        let executor = RejectingExecutor::default();
        let interrupts = executor.interrupt_requests.clone();
        let crashes = executor.simulate_crash_requests.clone();
        let cancels = executor.cancel_requests.clone();
        let (client, agent_id) = client_against(executor, 32 * 1024 * 1024).await;
        let requester = Caller::anonymous();
        let interrupted = golem_common::model::AgentFingerprint(uuid::Uuid::new_v4());
        let crashed = golem_common::model::AgentFingerprint(uuid::Uuid::new_v4());

        client
            .interrupt(
                &agent_id,
                EnvironmentId::new(),
                interrupted,
                AuthCtx::system(),
            )
            .await
            .unwrap();
        client
            .simulate_crash(
                &agent_id,
                EnvironmentId::new(),
                crashed,
                requester.clone(),
                AuthCtx::system(),
            )
            .await
            .unwrap();
        for sent in [Some(requester.clone()), None] {
            client
                .cancel_invocation(
                    &agent_id,
                    &golem_common::model::InvocationId(uuid::Uuid::new_v4()),
                    EnvironmentId::new(),
                    sent,
                    AuthCtx::system(),
                    None,
                )
                .await
                .unwrap();
        }

        let decoded = |caller: Option<golem_api_grpc::proto::golem::component::Caller>| {
            caller.map(|caller| Caller::try_from(caller).expect("a decodable caller"))
        };
        assert_eq!(
            interrupts
                .lock()
                .unwrap()
                .iter()
                .map(|request| request.expected_fingerprint)
                .collect::<Vec<_>>(),
            vec![Some(interrupted.0.into())]
        );
        assert_eq!(
            crashes
                .lock()
                .unwrap()
                .iter()
                .map(|request| request.expected_fingerprint)
                .collect::<Vec<_>>(),
            vec![Some(crashed.0.into())]
        );
        assert_eq!(
            crashes
                .lock()
                .unwrap()
                .iter()
                .map(|request| decoded(request.caller.clone()))
                .collect::<Vec<_>>(),
            vec![Some(requester.clone())]
        );
        assert_eq!(
            cancels
                .lock()
                .unwrap()
                .iter()
                .map(|request| decoded(request.caller.clone()))
                .collect::<Vec<_>>(),
            vec![Some(requester), None]
        );
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn exclusive_create_retries_the_same_identity_after_a_lost_response() {
        for create_sharding_error in [false, true] {
            let executor = RejectingExecutor {
                create_sharding_error,
                ..Default::default()
            };
            let (client, agent_id) = client_against(executor, 32 * 1024 * 1024).await;
            let account_id = AccountId::new();
            let environment_id = EnvironmentId::new();
            let target = creating_target(agent_id);
            let create = || {
                client.create(
                    &target,
                    Default::default(),
                    vec![],
                    false,
                    account_id,
                    environment_id,
                    AuthCtx::System,
                    None,
                    Caller::anonymous().into(),
                    None,
                    None,
                    None,
                )
            };

            let (created_id, fingerprint) = create().await.unwrap();
            assert_eq!(created_id, agent_id);
            assert_eq!(fingerprint.0, uuid::Uuid::from_u128(17));
            assert!(matches!(
                create().await,
                Err(WorkerServiceError::GolemError(
                    WorkerExecutorError::AgentAlreadyExists { agent_id: existing }
                )) if existing == agent_id
            ));
        }
    }

    #[test]
    async fn unary_not_found_rejection_preserves_the_public_error_category() {
        let error = invoke_against(RejectingExecutor::default(), 32 * 1024 * 1024).await;

        let public_error: AgentError = error.into();
        assert!(
            matches!(public_error.error, Some(agent_error::Error::NotFound(_))),
            "InvocationRejected(NotFound) must remain a public not-found error, got {public_error:?}"
        );
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn oversized_opening_frame_maps_to_413_for_both_http_apis() {
        use crate::api::common::ApiEndpointError;
        use crate::custom_api::error::RequestHandlerError;
        use crate::service::worker::CallWorkerExecutorError;
        use poem::IntoResponse;

        for custom_api in [false, true] {
            let error = invoke_against(RejectingExecutor::default(), 1).await;
            let WorkerServiceError::InternalCallError(CallWorkerExecutorError::MessageTooLarge(
                ref status,
            )) = error
            else {
                panic!("expected a gRPC size-limit error, got {error:?}");
            };
            let message = status.message().to_string();
            let api_error = if custom_api {
                ApiEndpointError::from(RequestHandlerError::AgentInvocationFailed(error))
            } else {
                ApiEndpointError::from(error)
            };
            let response = api_error.into_response();
            assert_eq!(response.status(), http::StatusCode::PAYLOAD_TOO_LARGE);
            let body: serde_json::Value = response.into_body().into_json().await.unwrap();
            assert_eq!(body["code"], "REQUEST_PAYLOAD_TOO_LARGE");
            assert!(body["error"].as_str().unwrap().contains(&message));
        }
    }

    #[test]
    async fn oplog_entry_reads_beyond_the_limit_wait_for_a_running_read_to_end() {
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let executor = RejectingExecutor {
            oplog_entry_release: Some(release.clone()),
            ..Default::default()
        };
        let calls = executor.calls.clone();
        // `client_against` admits one oplog entry read at a time.
        let (client, agent_id) = client_against(executor, 32 * 1024 * 1024).await;
        let read = |oplog_index: u64| {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .get_oplog_entry(
                        &agent_id,
                        OplogIndex::from_u64(oplog_index),
                        None,
                        None,
                        None,
                        ClaimVisibility::Hidden,
                        EnvironmentId::new(),
                        golem_common::model::AgentFingerprint(uuid::Uuid::new_v4()),
                        AuthCtx::System,
                    )
                    .await
                    .map(|read| read.entry.unwrap().oplog_index)
            })
        };
        let wait_for_calls = |expected: usize| {
            let calls = calls.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(10), async {
                    while calls.load(Ordering::SeqCst) < expected {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("the executor should receive the read");
            }
        };

        let first = read(3);
        wait_for_calls(1).await;
        let second = read(4);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the second read must wait while the first one holds the only admission"
        );

        release.add_permits(1);
        assert_eq!(first.await.unwrap().unwrap(), OplogIndex::from_u64(3));
        wait_for_calls(2).await;
        release.add_permits(1);
        assert_eq!(second.await.unwrap().unwrap(), OplogIndex::from_u64(4));
    }

    #[test]
    async fn a_routing_miss_rejection_is_retried_rather_than_surfaced() {
        // An executor that has just lost the agent's shard rejects before accepting. The worker
        // service has to retry that on the shard's owner - here the same fake, answering the second
        // time - rather than fail the invocation with the first rejection.
        let executor = RejectingExecutor {
            routing_misses: Arc::new(AtomicUsize::new(1)),
            ..Default::default()
        };
        let calls = executor.calls.clone();
        let request_keys = executor.request_keys.clone();

        let error = invoke_against(executor, 32 * 1024 * 1024).await;
        let keys = request_keys.lock().unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0], keys[1]);
        assert!(matches!(
            golem_common::model::InvocationRequestKey::try_from(keys[0].clone().unwrap()).unwrap(),
            golem_common::model::InvocationRequestKey::Unkeyed(_)
        ));

        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "the routing miss must be retried, exactly once"
        );
        let public_error: AgentError = error.into();
        assert!(
            matches!(public_error.error, Some(agent_error::Error::NotFound(_))),
            "the retried call's answer must be the one surfaced, got {public_error:?}"
        );
    }

    fn session_start(agent_id: &AgentId) -> InvocationRequest {
        InvocationRequest {
            request: Some(invocation_request::Request::Start(InvocationStart {
                target: Some(golem_api_grpc::proto::golem::worker::AgentTarget {
                    target: Some(
                        golem_api_grpc::proto::golem::worker::agent_target::Target::Id(
                            (*agent_id).into(),
                        ),
                    ),
                }),
                method_name: Some("run".to_string()),
                request_key: Some(
                    golem_common::model::InvocationRequestKey::external(None, None).into(),
                ),
                idempotency_key: Some(
                    golem_common::model::IdempotencyKey::new("session-key".to_string()).into(),
                ),
                freshness_disposition: WireFreshness::KnownFresh as i32,
                ..Default::default()
            })),
        }
    }

    #[test]
    async fn a_routing_miss_rejection_on_a_session_is_retried_on_the_shard_owner() {
        // A streaming session meets the same routing miss as a unary invocation and has to be
        // retried the same way, including giving up KnownFresh once a dispatch may have reached
        // an executor.
        let executor = RejectingExecutor {
            routing_misses: Arc::new(AtomicUsize::new(1)),
            ..Default::default()
        };
        let calls = executor.calls.clone();
        let dispositions = executor.dispositions.clone();
        let request_keys = executor.request_keys.clone();
        let (client, agent_id) = client_against(executor, 32 * 1024 * 1024).await;

        let responses = client
            .invoke_agent_session(
                &agent_id,
                Box::pin(stream::iter([session_start(&agent_id)])),
            )
            .await
            .expect("the session was not dispatched");
        let responses =
            tokio::time::timeout(Duration::from_secs(30), responses.collect::<Vec<_>>())
                .await
                .expect("the session's response stream never ended");
        let keys = request_keys.lock().unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0], keys[1]);
        assert!(matches!(
            golem_common::model::InvocationRequestKey::try_from(keys[0].clone().unwrap()).unwrap(),
            golem_common::model::InvocationRequestKey::Unkeyed(_)
        ));

        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "the routing miss must be retried, exactly once"
        );
        assert_eq!(
            *dispositions.lock().unwrap(),
            vec![
                WireFreshness::KnownFresh as i32,
                WireFreshness::MayExist as i32
            ]
        );
        match responses.as_slice() {
            [
                Ok(InvocationResponse {
                    response: Some(invocation_response::Response::Rejected(rejected)),
                }),
            ] => assert_eq!(
                rejected.reason,
                InvocationRejectionReason::NotFound as i32,
                "the retried call's answer must be the one surfaced"
            ),
            other => panic!("expected only the retried call's rejection, got {other:?}"),
        }
    }

    #[test]
    async fn a_routing_miss_rejection_on_a_one_shot_session_is_retried_on_the_shard_owner() {
        // Standalone tool invocations use the one-shot session. Right after a shard moves, the
        // first executor turns it away, and the caller must get the shard owner's answer.
        let executor = RejectingExecutor {
            routing_misses: Arc::new(AtomicUsize::new(1)),
            ..Default::default()
        };
        let calls = executor.calls.clone();
        let (client, agent_id) = client_against(executor, 32 * 1024 * 1024).await;
        let Some(invocation_request::Request::Start(start)) = session_start(&agent_id).request
        else {
            unreachable!()
        };

        let error = client
            .invoke_agent_session_one_shot(&agent_id, start, None)
            .await
            .expect_err("the fake executor never accepts");

        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "the routing miss must be retried, exactly once"
        );
        let public_error: AgentError = error.into();
        assert!(
            matches!(public_error.error, Some(agent_error::Error::NotFound(_))),
            "the retried call's answer must be the one surfaced, got {public_error:?}"
        );
    }

    #[test]
    async fn a_rejection_that_is_not_a_routing_miss_is_not_dispatched_again() {
        // An executor that cannot read a resumed session's input streams rejects the resume with
        // the storage failure. Another executor would read the same storage, so the caller must
        // get that cause from the one dispatch instead of retrying.
        let cause = WorkerExecutorError::oplog_failed(
            AgentId::from_parts(7, 19),
            "input terminal is unreadable",
        );
        let attempts = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
            vec![Ok(InvocationResponse {
                response: Some(invocation_response::Response::Rejected(
                    InvocationRejected {
                        reason: InvocationRejectionReason::Internal as i32,
                        error: cause.to_string(),
                        worker_error: Some(cause.clone().into()),
                        ..Default::default()
                    },
                )),
            })],
        ])));
        let executor = RejectingExecutor {
            one_shot_responses: Some(attempts),
            ..Default::default()
        };
        let calls = executor.calls.clone();
        let (client, agent_id) = client_against(executor, 32 * 1024 * 1024).await;
        let Some(invocation_request::Request::Start(start)) = session_start(&agent_id).request
        else {
            unreachable!()
        };

        let error = client
            .invoke_agent_session_one_shot(&agent_id, start, None)
            .await
            .expect_err("the fake executor rejects the invocation");

        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the rejection must not be retried"
        );
        // An oplog failure crosses the wire as a runtime error with the failure's text.
        let expected = cause.to_string();
        assert!(
            matches!(
                &error,
                WorkerServiceError::GolemError(WorkerExecutorError::Runtime { details })
                    if *details == expected
            ),
            "the caller must get the rejection's cause, got {error:?}"
        );
    }

    #[test]
    async fn an_attachment_aborted_after_acceptance_keeps_its_cause_and_is_not_dispatched_again() {
        // Once the executor accepted, a storage failure ends only the attachment. The caller
        // gets the accepted invocation with the status's cause, and no completion is invented.
        let owner = AgentId::from_parts(7, 19);
        let invocation = golem_common::model::InvocationId(uuid::Uuid::from_u128(91));
        let cause = WorkerExecutorError::oplog_failed(owner, "input terminal is unreadable");
        let status: Status = cause.clone().into();
        let details =
            golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError::from(cause.clone());
        let attempts = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
            vec![
                Ok(InvocationResponse {
                    response: Some(invocation_response::Response::Accepted(
                        InvocationAccepted {
                            agent_id: Some(owner.into()),
                            idempotency_key: Some(invocation.into()),
                            component_revision: Some(3),
                            ..Default::default()
                        },
                    )),
                }),
                Err(Status::with_details(
                    status.code(),
                    status.message(),
                    prost::Message::encode_to_vec(&details).into(),
                )),
            ],
        ])));
        let executor = RejectingExecutor {
            one_shot_responses: Some(attempts),
            ..Default::default()
        };
        let calls = executor.calls.clone();
        let (client, target) = client_against(executor, 32 * 1024 * 1024).await;

        let error = invoke_once(&client, target, EnvironmentId::new(), None)
            .await
            .expect_err("the attachment was aborted");

        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the abort must not be retried"
        );
        let WorkerServiceError::AcceptedInvocation { accepted, source } = error else {
            panic!("the abort must keep the accepted identity, got {error:?}");
        };
        assert_eq!(accepted.id.id(), invocation);
        // An oplog failure crosses the wire as a runtime error with the failure's text.
        let expected = cause.to_string();
        assert!(
            matches!(
                &*source,
                WorkerServiceError::GolemError(WorkerExecutorError::Runtime { details })
                    if *details == expected
            ),
            "the caller must get the status's cause, got {source:?}"
        );
    }

    #[test]
    async fn session_input_reaches_only_the_executor_that_accepted() {
        // No input may precede acceptance, so the executor that turned the session away must have
        // seen the opening frame alone, and the caller's input must reach the one that accepted.
        let (tail_frames, mut ended) = tokio::sync::mpsc::unbounded_channel();
        let executor = RejectingExecutor {
            routing_misses: Arc::new(AtomicUsize::new(1)),
            accept: true,
            tail_frames: Some(tail_frames),
            ..Default::default()
        };
        let (client, agent_id) = client_against(executor, 32 * 1024 * 1024).await;
        let request = stream::iter([
            session_start(&agent_id),
            InvocationRequest {
                request: Some(invocation_request::Request::StreamEnd(StreamEnd::default())),
            },
        ]);

        // Held until the end: dropping it would cancel the session before its input arrived.
        let mut responses = client
            .invoke_agent_session(&agent_id, Box::pin(request))
            .await
            .expect("the session was not dispatched");
        let first = tokio::time::timeout(Duration::from_secs(30), responses.next())
            .await
            .expect("the session sent no first frame")
            .expect("the session's response stream ended without a frame");
        assert!(
            matches!(
                first,
                Ok(InvocationResponse {
                    response: Some(invocation_response::Response::Accepted(_)),
                })
            ),
            "the caller must see the acceptance first, got {first:?}"
        );

        let mut frames_per_call = BTreeMap::new();
        while frames_per_call.len() < 2 {
            let (call, frames) = tokio::time::timeout(Duration::from_secs(30), ended.recv())
                .await
                .expect("a dispatch's request stream never ended")
                .expect("the executor stopped reporting");
            frames_per_call.insert(call, frames);
        }
        assert_eq!(
            frames_per_call,
            BTreeMap::from([(0, 0), (1, 1)]),
            "input must reach only the executor that accepted"
        );
    }
}

#[cfg(test)]
mod delete_reply_tests {
    use super::*;
    use golem_common::model::ShardId;
    use test_r::test;

    fn agent_id() -> AgentId {
        AgentId::from_parts(7, 1)
    }

    fn success() -> workerexecutor::v1::DeleteWorkerResponse {
        workerexecutor::v1::DeleteWorkerResponse {
            result: Some(workerexecutor::v1::delete_worker_response::Result::Success(
                golem_schema::proto::golem::common::Empty {},
            )),
        }
    }

    fn failure(error: WorkerExecutorError) -> workerexecutor::v1::DeleteWorkerResponse {
        workerexecutor::v1::DeleteWorkerResponse {
            result: Some(workerexecutor::v1::delete_worker_response::Result::Failure(
                error.into(),
            )),
        }
    }

    fn not_found() -> workerexecutor::v1::DeleteWorkerResponse {
        failure(WorkerExecutorError::worker_not_found(agent_id()))
    }

    fn wrong_shard() -> workerexecutor::v1::DeleteWorkerResponse {
        failure(WorkerExecutorError::InvalidShardId {
            shard_id: ShardId::new(1),
            shard_ids: vec![ShardId::new(2)],
        })
    }

    /// Mirrors the one line in the retry closure that records a dispatch, so a
    /// sequence test drives the same arithmetic the production path does.
    fn dispatched(dispatches: &AtomicU64) {
        dispatches.fetch_add(1, Ordering::SeqCst);
    }

    /// The one dispatch that can honestly say the agent was never there.
    ///
    /// Nothing else has touched the agent on this code path, so the executor's
    /// answer is the whole story and the caller gets the not-found it asked
    /// about. Deleting an agent that does not exist keeps returning
    /// `AGENT_NOT_FOUND`.
    #[test]
    fn the_only_dispatch_of_a_delete_still_reports_a_missing_agent() {
        let reply = map_delete_worker_response(not_found(), 1);

        assert!(!reply.touched_nothing);
        assert!(matches!(
            reply.result,
            Err(ResponseMapResult::Expected(WorkerServiceError::GolemError(
                WorkerExecutorError::AgentNotFound { .. }
            )))
        ));
    }

    /// The bug this exists for: a delete that worked, reported as if it had not.
    ///
    /// `delete_worker_internal` opens with a metadata lookup, so an executor
    /// that deleted the agent and died before replying leaves the next dispatch
    /// nothing to find. Chaos scenario S6 saw 7 of 10 in-flight deletes come
    /// back as `AGENT_NOT_FOUND` this way, every one of them against an agent
    /// that really was gone.
    ///
    /// Checked past the second dispatch as well, because the reroute is not
    /// bounded at one: the answer must not flip back on the third.
    #[test]
    fn a_delete_whose_reply_was_lost_is_not_reported_as_a_missing_agent() {
        for dispatches in [2, 3, 7] {
            let reply = map_delete_worker_response(not_found(), dispatches);

            assert!(
                reply.result.is_ok(),
                "dispatch {dispatches} must read a missing agent as its own delete having \
                 landed, got {:?}",
                reply.result
            );
        }
    }

    /// A dispatch the executor refused deleted nothing, and must not make the
    /// next answer ambiguous.
    ///
    /// `delete_worker_internal` checks ownership before it looks the agent up,
    /// so `InvalidShardId` and `ShardingNotReady` both prove the dispatch was
    /// turned away untouched. Both are retried. Without taking them back out of
    /// the count, deleting an agent that never existed during an ordinary
    /// rebalance would report success — no crash, no lost reply, just a stale
    /// routing table.
    ///
    /// Driven through `handle_delete_reply` rather than asserted on the flag
    /// alone, so the count really does come back down.
    #[test]
    fn a_dispatch_the_executor_turned_away_is_taken_back_out_of_the_count() {
        for refusal in [wrong_shard, || {
            failure(WorkerExecutorError::ShardingNotReady)
        }] {
            let dispatches = AtomicU64::new(0);

            dispatched(&dispatches);
            let refused = handle_delete_reply(refusal(), &dispatches);
            assert!(refused.is_err(), "the refusal itself must still reroute");
            assert_eq!(
                dispatches.load(Ordering::SeqCst),
                0,
                "a refused dispatch must not stay in the count"
            );

            dispatched(&dispatches);
            let answer = handle_delete_reply(not_found(), &dispatches);
            assert!(
                matches!(
                    answer,
                    Err(ResponseMapResult::Expected(WorkerServiceError::GolemError(
                        WorkerExecutorError::AgentNotFound { .. }
                    )))
                ),
                "only the reroute preceded this, so the agent really was never \
                 there: {answer:?}"
            );
        }
    }

    /// The positive control for the test above: an earlier dispatch that got no
    /// reply at all is the ambiguous one, and still converts.
    ///
    /// A transport failure never reaches `handle_delete_reply`, so the count
    /// keeps it — which is the whole point of counting dispatches rather than
    /// replies.
    #[test]
    fn a_dispatch_that_was_never_answered_still_makes_the_next_answer_ambiguous() {
        let dispatches = AtomicU64::new(0);

        dispatched(&dispatches); // lost at the transport: no reply to handle
        dispatched(&dispatches);

        assert!(handle_delete_reply(not_found(), &dispatches).is_ok());
    }

    /// Only not-found is reinterpreted, and only ever into success.
    #[test]
    fn a_re_sent_delete_still_surfaces_every_other_failure() {
        let unrelated =
            map_delete_worker_response(failure(WorkerExecutorError::unknown("boom")), 2);
        assert!(!unrelated.touched_nothing);
        assert!(matches!(unrelated.result, Err(ResponseMapResult::Other(_))));

        let empty = map_delete_worker_response(
            workerexecutor::v1::DeleteWorkerResponse { result: None },
            2,
        );
        assert!(!empty.touched_nothing);
        assert!(matches!(empty.result, Err(ResponseMapResult::Other(_))));
    }

    /// A delete that is answered is a delete that succeeded, on any dispatch.
    #[test]
    fn a_confirmed_delete_reads_the_same_on_every_dispatch() {
        for dispatches in [1, 2] {
            let reply = map_delete_worker_response(success(), dispatches);
            assert!(!reply.touched_nothing);
            assert!(reply.result.is_ok());
        }
    }
}

#[cfg(test)]
mod file_read_tests {
    use super::*;
    use golem_common::model::filesystem::FileReadMetadata;
    use test_r::test;
    use workerexecutor::v1::GetFileContentsResponse as Response;
    use workerexecutor::v1::get_file_contents_response::Result as Frame;

    fn frame(result: Frame) -> Result<Response, Status> {
        Ok(Response {
            result: Some(result),
        })
    }

    fn head(total_size: u64, offset: u64, length: u64) -> Result<Response, Status> {
        let mut header: golem_api_grpc::proto::golem::worker::FileReadHead =
            FileReadHead::File(FileReadMetadata {
                total_size,
                selection: FileReadExtent::Selected { offset, length },
                modified_at: None,
            })
            .into();
        header.source = Some(FileReadSource::Live.into());
        frame(Frame::Header(header))
    }

    #[test]
    async fn selected_bytes_and_metadata_are_validated_independently() {
        let response = decode_file_read_response(
            futures::stream::iter([
                head(9, 2, 5),
                frame(Frame::Success(b"cd".to_vec())),
                frame(Frame::Success(b"efg".to_vec())),
            ]),
            FileByteSelection::Bounded {
                start: 2,
                end_inclusive: 6,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            response.body.collect::<Vec<_>>().await,
            vec![
                Ok(Bytes::from_static(b"cd")),
                Ok(Bytes::from_static(b"efg"))
            ]
        );
        for selection in [
            FileByteSelection::Full,
            FileByteSelection::MetadataOnly,
            FileByteSelection::Suffix { length: 5 },
        ] {
            let response =
                decode_file_read_response(futures::stream::iter([head(9, 2, 5)]), selection).await;
            assert!(matches!(
                response,
                Err(WorkerServiceError::FileRead(FileReadError::InvalidResponse))
            ));
        }
    }

    #[test]
    async fn missing_metadata_and_prehead_errors_are_not_file_misses() {
        for frames in [
            vec![],
            vec![frame(Frame::Success(vec![1]))],
            vec![Ok(Response { result: None })],
        ] {
            assert!(matches!(
                decode_file_read_response(futures::stream::iter(frames), FileByteSelection::Full)
                    .await,
                Err(WorkerServiceError::FileRead(FileReadError::InvalidResponse))
            ));
        }
        for error in [FileReadError::Storage, FileReadError::Lifecycle] {
            let response = decode_file_read_response(
                futures::stream::iter([frame(Frame::ReadFailure(
                    golem_api_grpc::proto::golem::worker::FileReadError::from(error) as i32,
                ))]),
                FileByteSelection::Full,
            )
            .await;
            assert!(
                matches!(response, Err(WorkerServiceError::FileRead(actual)) if actual == error)
            );
        }
    }

    #[test]
    async fn malformed_or_failed_body_has_one_terminal_and_never_continues() {
        let cases = [
            (vec![], FileReadError::InvalidResponse),
            (
                vec![frame(Frame::Success(vec![]))],
                FileReadError::InvalidResponse,
            ),
            (
                vec![frame(Frame::Success(vec![1, 2, 3]))],
                FileReadError::InvalidResponse,
            ),
            (vec![head(2, 0, 2)], FileReadError::InvalidResponse),
            (
                vec![Err(Status::unavailable("connection lost"))],
                FileReadError::Lifecycle,
            ),
            (
                vec![frame(Frame::ReadFailure(
                    golem_api_grpc::proto::golem::worker::FileReadError::Storage as i32,
                ))],
                FileReadError::Storage,
            ),
        ];
        for (mut body, expected) in cases {
            if !body.is_empty() {
                body.push(frame(Frame::Success(vec![8, 9])));
            }
            let response = decode_file_read_response(
                futures::stream::iter(std::iter::once(head(2, 0, 2)).chain(body)),
                FileByteSelection::Full,
            )
            .await
            .unwrap();
            assert_eq!(response.body.collect::<Vec<_>>().await, vec![Err(expected)]);
        }
        let response = decode_file_read_response(
            futures::stream::iter([head(2, 0, 2), frame(Frame::Success(vec![1]))]),
            FileByteSelection::Full,
        )
        .await
        .unwrap();
        assert_eq!(
            response.body.collect::<Vec<_>>().await,
            vec![
                Ok(Bytes::from_static(&[1])),
                Err(FileReadError::InvalidResponse)
            ]
        );
        let response = decode_file_read_response(
            futures::stream::iter([
                head(2, 0, 2),
                frame(Frame::Success(vec![1, 2])),
                frame(Frame::Success(vec![3])),
            ]),
            FileByteSelection::Full,
        )
        .await
        .unwrap();
        assert_eq!(
            response.body.collect::<Vec<_>>().await,
            vec![
                Ok(Bytes::from_static(&[1, 2])),
                Err(FileReadError::InvalidResponse)
            ]
        );
    }

    #[test]
    async fn zero_byte_responses_and_chunk_bounds_do_not_allocate_file_length() {
        for selection in [FileByteSelection::Full, FileByteSelection::MetadataOnly] {
            let response =
                decode_file_read_response(futures::stream::iter([head(0, 0, 0)]), selection)
                    .await
                    .unwrap();
            assert!(response.body.collect::<Vec<_>>().await.is_empty());
        }
        for (length, valid) in [(65536, true), (65537, false)] {
            let response = decode_file_read_response(
                futures::stream::iter([
                    head(u64::MAX, 0, u64::MAX),
                    frame(Frame::Success(vec![7; length])),
                ]),
                FileByteSelection::Full,
            )
            .await
            .unwrap();
            let mut body = response.body;
            let first = body.next().await.unwrap();
            assert_eq!(first.is_ok(), valid);
            if valid {
                assert_eq!(first.unwrap().len(), 65536);
                assert_eq!(body.next().await, Some(Err(FileReadError::InvalidResponse)));
            }
            assert!(body.next().await.is_none());
        }
    }
}

#[cfg(test)]
mod invocation_rejection_status {
    use super::decode_invocation_rejection;
    use crate::api::common::ApiEndpointError;
    use golem_api_grpc::proto::golem::worker::v1::agent_error;
    use golem_api_grpc::proto::golem::worker::{InvocationRejected, InvocationRejectionReason};
    use golem_service_base::error::worker_executor::WorkerExecutorError;
    use poem::IntoResponse;
    use test_r::test;

    #[test]
    fn pre_acceptance_idempotency_conflict_rejection_is_a_public_422() {
        let error = WorkerExecutorError::invalid_request(
            "IdempotencyConflict: invocation identity was already accepted with a different request",
        );
        let rejection = InvocationRejected {
            reason: InvocationRejectionReason::IdempotencyConflict as i32,
            error: error.to_string(),
            worker_error: Some(error.into()),
            ..Default::default()
        };
        let response =
            ApiEndpointError::from(decode_invocation_rejection(rejection)).into_response();
        assert_eq!(response.status(), http::StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[test]
    fn idempotency_conflict_rejection_without_worker_error_is_a_public_422() {
        let rejection = InvocationRejected {
            reason: InvocationRejectionReason::IdempotencyConflict as i32,
            error: "invocation identity was already accepted with a different request".into(),
            worker_error: None,
            ..Default::default()
        };
        let response =
            ApiEndpointError::from(decode_invocation_rejection(rejection)).into_response();
        assert_eq!(response.status(), http::StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[test]
    fn idempotency_conflict_rejection_is_a_grpc_client_error() {
        let error = WorkerExecutorError::invalid_request(
            "IdempotencyConflict: invocation identity was already accepted with a different request",
        );
        let rejection = InvocationRejected {
            reason: InvocationRejectionReason::IdempotencyConflict as i32,
            error: error.to_string(),
            worker_error: Some(error.into()),
            ..Default::default()
        };
        let grpc_error = agent_error::Error::from(decode_invocation_rejection(rejection));
        let agent_error::Error::BadRequest(body) = grpc_error else {
            panic!("expected a bad request, got {grpc_error:?}");
        };
        assert_eq!(
            body.code,
            golem_common::base_model::api::error_code::IDEMPOTENCY_CONFLICT
        );
    }
}

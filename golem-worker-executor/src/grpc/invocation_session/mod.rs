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

use super::WorkerExecutorImpl;
use crate::durable_host::durable_session::{
    StreamSession, durable_stream_mapping_from_proto, durable_stream_mapping_to_proto,
    with_input_server_terminals,
};
use crate::durable_host::durable_stream::{ProducerRegistrationRequest, SessionError};
use crate::grpc::invocation::from_proto_invocation_context;
use crate::services::oplog::OplogError;
use crate::services::{HasAll, HasComponentService, UsesAllDeps};
use crate::worker::{DurableStreamingInvocationRequest, Worker};
use crate::workerctx::WorkerCtx;

use futures::Stream;
use golem_api_grpc::invocation_session_protocol::InvocationSessionState;
use golem_api_grpc::proto::golem;
use golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError;
use golem_api_grpc::proto::golem::worker::{
    InputStreamAck, InvocationAccepted, InvocationFailure, InvocationFailureKind,
    InvocationRejected, InvocationRejectionReason, InvocationRequest, InvocationResponse,
    InvocationSessionCompletion, InvocationSessionResult, InvocationStart, ResumeAttach,
    ResumeOperation, invocation_request, invocation_response, invocation_session_completion,
    invocation_session_result,
};
use golem_common::base_model::durable_stream::{
    MAX_DURABLE_STREAM_ITEM_SIZE, MAX_NEW_STREAM_HANDLES_PER_VALUE, ResumeAttemptDescriptor,
    StreamCancellationRequest, StreamEndpointSide, StreamItemsPayload,
    StreamRegistrationInvocation, StreamResumeCursor, StreamResumeOperation, StreamTerminal,
    StreamTerminalAuthor,
};
use golem_common::model::account::AccountId;
use golem_common::model::agent::InvocationFreshnessDisposition;
use golem_common::model::caller::Principal;
use golem_common::model::card::ScopeCard;
use golem_common::model::component::ComponentRevision;
use golem_common::model::durable_stream::{
    AttachmentId, AttemptId, DURABLE_STREAM_FORMAT_VERSION, PersistedInvocationTarget,
    PersistedStreamInvocationDescriptor, SessionStreamRole, StartAttemptDescriptor,
    StreamInvocationId, StreamRegistrationCoordinate, StreamRootKind, StreamSessionMapping,
    StreamSourceKind, StreamValuePathStep, ToolByteStreamRole,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::tool::{ToolInvocationInput, ToolInvocationOutput};
use golem_common::model::{
    AgentId, AgentInvocation, AgentInvocationOutput, AgentInvocationResult, InvocationStatus,
};
use golem_common::schema::SchemaValue;
use golem_common::schema::agent::FieldSource;
use golem_common::schema::conversion::{FromSchema, IntoTypedSchemaValue};
use golem_common::schema::streaming::{
    decode_recursive_stream_value, decode_recursive_stream_value_with_schema,
    encode_recursive_stream_value_with_schema,
};
use golem_schema::schema::{
    NamedFieldType, SchemaGraph, SchemaType, SchemaValueStream, schema_fingerprint_v1,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::grpc::proto_agent_id_string;
use prost::Message;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::mpsc;
use tonic::{Request, Response, Status};
use tracing::Instrument;

mod external_tool;
pub(crate) use external_tool::admit_external_tool;

pub(super) type InvocationSessionStream =
    Pin<Box<dyn Stream<Item = Result<InvocationResponse, Status>> + Send + 'static>>;

type ResponseLease = Arc<std::sync::Mutex<Option<Arc<crate::worker::EphemeralResponseLease>>>>;

/// Frames and attachment aborts share one FIFO; an abort is not a session completion.
#[derive(Clone)]
pub struct InvocationSessionSender(mpsc::Sender<Result<InvocationResponse, Status>>);

impl InvocationSessionSender {
    pub fn channel(capacity: usize) -> (Self, mpsc::Receiver<Result<InvocationResponse, Status>>) {
        let (sender, receiver) = mpsc::channel(capacity);
        (Self(sender), receiver)
    }

    pub async fn send(
        &self,
        response: InvocationResponse,
    ) -> Result<(), mpsc::error::SendError<Result<InvocationResponse, Status>>> {
        self.0.send(Ok(response)).await
    }

    async fn abort(&self, error: Status) {
        let _ = self.0.send(Err(error)).await;
    }

    async fn closed(&self) {
        self.0.closed().await;
    }
}

pub(super) async fn invoke_agent_session<
    Ctx: WorkerCtx,
    Svcs: HasAll<Ctx> + UsesAllDeps<Ctx = Ctx> + Send + Sync + 'static,
>(
    executor: &WorkerExecutorImpl<Ctx, Svcs>,
    request: Request<tonic::Streaming<InvocationRequest>>,
) -> Result<Response<InvocationSessionStream>, Status> {
    let mut inbound = request.into_inner();
    // A decode failure has no invocation identity and must remain a transport error.
    let first = inbound.message().await?;
    let (responses, receiver) = InvocationSessionSender::channel(32);
    let response_lease = ResponseLease::default();
    let handler_lease = response_lease.clone();
    let executor = (*executor).clone();
    let span = tracing::info_span!(
        "invoke_agent_session",
        agent_id = tracing::field::Empty,
        idempotency_key = tracing::field::Empty
    );
    tokio::spawn(
        async move {
            let scope = crate::worker::tasks::TaskScope::default();
            scope
                .run(Box::pin(executor.run_agent_session(
                    inbound,
                    first,
                    responses,
                    handler_lease,
                    &scope,
                )))
                .await;
        }
        .instrument(span),
    );
    Ok(Response::new(retained_response_stream(
        receiver,
        response_lease,
    )))
}

fn retained_response_stream(
    receiver: mpsc::Receiver<Result<InvocationResponse, Status>>,
    response_lease: ResponseLease,
) -> InvocationSessionStream {
    Box::pin(futures::stream::unfold(
        (Some(receiver), response_lease),
        |(receiver, lease)| async move {
            let mut receiver = receiver?;
            let response = receiver.recv().await?;
            let next = response.is_ok().then_some(receiver);
            Some((response, (next, lease)))
        },
    ))
}

struct AcceptedInvocation {
    /// The agent that accepted the invocation, which a key target resolves to.
    agent_id: AgentId,
    idempotency_key: golem_common::model::InvocationId,
    component_revision: Option<ComponentRevision>,
    durable_streams: Option<StreamSession>,
    prepared: Option<golem_common::model::durable_stream::StreamSessionPreparedRecord>,
    durable_replayed: bool,
    joined_origin_observer: bool,
    queued: Option<(
        golem_common::model::durable_stream::StreamSessionAttachedRecord,
        QueuedReadiness,
    )>,
}

/// Resolves when a queued method session becomes ready to execute.
type QueuedReadiness = futures::future::BoxFuture<
    'static,
    Result<
        (
            golem_common::model::durable_stream::StreamSessionPreparedRecord,
            StreamSession,
        ),
        WorkerExecutorError,
    >,
>;

pub(crate) struct TransportStreamId(pub(crate) u64);

mod admission;
#[cfg(test)]
use admission::decode_invocation_freshness_disposition;
use admission::{AcceptanceRace, publish_acceptance, race_invocation_acceptance};

mod request;
pub(crate) use request::{
    build_durable_streaming_request, capture_method_input, capture_session_acceptance,
    decode_invocation_input, resumed_input_schema, stream_element_schema,
};
use request::{
    build_resume_attempt, request_agent_id, request_idempotency_key, route_durable_request,
};
#[cfg(test)]
use request::{effective_session_identity, require_expected_callee_fingerprint};

mod response;
use response::{
    ResumeIdentity, abort_worker_failure, end_unless_current_attachment,
    persisted_invocation_result, persisted_result_and_finished, pre_acceptance_rejection_reason,
    resume_preparation_failure, resume_rejection, send_attachment_revocation, send_or_abort,
    send_protocol_failure, send_rejection, send_rejection_with_worker_error, send_resumed_finished,
    send_unvalidated_rejection, send_worker_failure, start_preparation_failure,
};

mod attachment;
use attachment::{
    detach_durable_attachment, end_attachment_on_failure, ends_only_the_attachment,
    is_attachment_termination, until_response_closed,
};

#[cfg(test)]
mod freshness_tests;

#[cfg(test)]
mod tests;

mod resume;
mod start;

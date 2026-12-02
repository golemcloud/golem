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

use futures::{SinkExt, StreamExt};
use golem_api_grpc::invocation_session_protocol::InvocationSessionState;
use golem_api_grpc::proto::golem::worker::v1::worker_service_client::WorkerServiceClient;
use golem_api_grpc::proto::golem::worker::{
    DurableStreamMapping, InputStreamItem, InvocationAccepted, InvocationFailure,
    InvocationFailureKind, InvocationRejectionReason, InvocationRequest, InvocationResponse,
    InvocationStart, ResumeAttach as PrivateResumeAttach,
    ResumeOperation as PrivateResumeOperation, StreamDirection, StreamEnd, StreamTerminalAuthor,
    input_stream_item, invocation_request, invocation_response, invocation_session_completion,
    invocation_session_result, stream_terminal,
};
use golem_client::model::ComponentDto;
use golem_common::base_model::durable_stream::AttachmentId;
use golem_common::model::agent::{AgentMode, AgentTypeName, OwnedAgentId, ParsedAgentKey};
use golem_common::model::auth::TokenSecret;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_session_public::{
    DecimalU64, INVOCATION_SESSION_SUBPROTOCOL, INVOCATION_SESSION_VERSION, InvocationSelector,
    PublicClientMessage, PublicErrorCode, PublicInvocationOutcome, PublicInvocationResult,
    PublicResumeOperation, PublicServerMessage, PublicStreamDirection, PublicStreamOutcome,
    decode_server_text, encode_client_text,
};
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{
    AgentId, AgentStatus, IdempotencyKey, InvocationRequestKey, PromiseId, RoutingTable,
};
use golem_common::schema::{FromSchema, ResultValuePayload, SchemaValue, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_schema::proto::golem::schema::{
    RecordValue, SchemaValue as ProtoSchemaValue, SchemaValueStreamReference, schema_value,
};
use golem_service_base::model::auth::AuthCtx;
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::{TestDsl, TestDslExtended};
use integration_tests::agents::{
    agent_type_id, id_target, key_target, keyed_agent_id, proto_agent_key,
};
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, SEC_WEBSOCKET_PROTOCOL};
use tokio_tungstenite::tungstenite::{Error as WebSocketError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use std::collections::{HashMap, HashSet};
use std::time::Duration;

inherit_test_dep!(EnvBasedTestDependencies);

pub(crate) type PublicInvocationSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

pub(crate) async fn connect_public_invocation_socket(
    deps: &EnvBasedTestDependencies,
    environment_id: EnvironmentId,
    token: Option<&TokenSecret>,
) -> Result<PublicInvocationSocket, WebSocketError> {
    connect_public_invocation_socket_with_subprotocol(
        deps,
        environment_id,
        token,
        Some(INVOCATION_SESSION_SUBPROTOCOL),
    )
    .await
}

async fn connect_public_invocation_socket_with_subprotocol(
    deps: &EnvBasedTestDependencies,
    environment_id: EnvironmentId,
    token: Option<&TokenSecret>,
    subprotocol: Option<&str>,
) -> Result<PublicInvocationSocket, WebSocketError> {
    let worker_service = deps.worker_service();
    let url = format!(
        "ws://{}:{}/v1/runtime/envs/{environment_id}/invoke-agent-session",
        worker_service.http_host(),
        worker_service.http_port()
    );
    let mut request = url.into_client_request()?;
    if let Some(token) = token {
        request.headers_mut().insert(
            AUTHORIZATION,
            format!("Bearer {}", token.secret()).parse().unwrap(),
        );
    }
    if let Some(subprotocol) = subprotocol {
        request
            .headers_mut()
            .insert(SEC_WEBSOCKET_PROTOCOL, subprotocol.parse().unwrap());
    }
    let (socket, response) = tokio_tungstenite::connect_async(request).await?;
    if subprotocol == Some(INVOCATION_SESSION_SUBPROTOCOL) {
        assert_eq!(
            response
                .headers()
                .get(SEC_WEBSOCKET_PROTOCOL)
                .and_then(|value| value.to_str().ok()),
            Some(INVOCATION_SESSION_SUBPROTOCOL)
        );
    }
    Ok(socket)
}

pub(crate) async fn send_public_request(
    socket: &mut PublicInvocationSocket,
    request: &PublicClientMessage,
) -> anyhow::Result<()> {
    socket
        .send(Message::Text(encode_client_text(request)?.into()))
        .await?;
    Ok(())
}

pub(crate) async fn receive_public_response(
    socket: &mut PublicInvocationSocket,
) -> anyhow::Result<PublicServerMessage> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                return decode_server_text(text.as_bytes()).map_err(Into::into);
            }
            Some(Ok(Message::Ping(payload))) => socket.send(Message::Pong(payload)).await?,
            Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
            Some(Ok(Message::Binary(_))) => {
                anyhow::bail!("public invocation returned an unexpected binary frame")
            }
            Some(Ok(Message::Close(close))) => {
                anyhow::bail!("public invocation closed before its next response: {close:?}")
            }
            Some(Err(error)) => return Err(error.into()),
            None => anyhow::bail!("public invocation connection ended before its next response"),
        }
    }
}

pub(crate) async fn receive_public_stream_readiness(
    socket: &mut PublicInvocationSocket,
) -> anyhow::Result<PublicServerMessage> {
    let response = receive_public_response(socket).await?;
    match response {
        PublicServerMessage::InvocationAccepted { ref mappings, .. } if mappings.is_empty() => {
            let ready = receive_public_response(socket).await?;
            anyhow::ensure!(
                matches!(ready, PublicServerMessage::InvocationReady { .. }),
                "expected stream readiness, got {ready:?}"
            );
            Ok(ready)
        }
        PublicServerMessage::InvocationAccepted { .. } => Ok(response),
        other => anyhow::bail!("invocation was not accepted: {other:?}"),
    }
}

fn public_start(
    application_name: &str,
    environment_name: &str,
    agent_name: &str,
    method_name: &str,
    method_parameters: serde_json::Value,
) -> PublicClientMessage {
    PublicClientMessage::InvocationStart {
        attempt_id: uuid::Uuid::new_v4(),
        config: Vec::new(),
        idempotency_key: IdempotencyKey::fresh().value,
        method_parameters: method_parameters.try_into().unwrap(),
        selector: Box::new(InvocationSelector {
            agent_type: "StreamingRpcTarget".to_string(),
            application: application_name.to_string(),
            target: golem_common::model::invocation_session_public::PublicAgentTarget::Key {
                constructor_parameters: native_record([serde_json::json!({
                    "kind": "string",
                    "value": agent_name
                })]),
            },
            environment: environment_name.to_string(),
            method: method_name.to_string(),
        }),
        version: INVOCATION_SESSION_VERSION,
    }
}

fn native_record(fields: impl IntoIterator<Item = serde_json::Value>) -> serde_json::Value {
    serde_json::json!({"kind": "record", "value": {"fields": fields.into_iter().collect::<Vec<_>>()}})
}

fn native_u32(value: u32) -> serde_json::Value {
    serde_json::json!({"kind": "u32", "value": value})
}

fn native_stream(reference: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"kind": "stream", "value": reference})
}

async fn run_public_session(
    deps: &EnvBasedTestDependencies,
    environment_id: EnvironmentId,
    token: &TokenSecret,
    start: PublicClientMessage,
) -> anyhow::Result<Vec<PublicServerMessage>> {
    let mut socket = connect_public_invocation_socket(deps, environment_id, Some(token)).await?;
    send_public_request(&mut socket, &start).await?;

    let mut responses = Vec::new();
    loop {
        let response = receive_public_response(&mut socket).await?;
        let terminal = matches!(
            response,
            PublicServerMessage::InvocationRejected { .. }
                | PublicServerMessage::InvocationFinished { .. }
        );
        responses.push(response);
        if terminal {
            break;
        }
    }
    match socket.next().await {
        Some(Ok(Message::Close(_))) => {}
        other => anyhow::bail!("completed public invocation must close cleanly, got {other:?}"),
    }
    Ok(responses)
}

async fn resume_public_input_with_end(
    deps: &EnvBasedTestDependencies,
    environment_id: EnvironmentId,
    token: &TokenSecret,
    session_token: String,
    input_channel: u32,
) -> anyhow::Result<()> {
    let resume = PublicClientMessage::ResumeAttach {
        attempt_id: uuid::Uuid::new_v4(),
        operation: PublicResumeOperation::Resume,
        output_cursors: Vec::new(),
        session_token,
        version: INVOCATION_SESSION_VERSION,
    };
    let mut socket = connect_public_invocation_socket(deps, environment_id, Some(token)).await?;
    send_public_request(&mut socket, &resume).await?;
    let resumed = receive_public_stream_readiness(&mut socket).await?;
    let resumed_channel = match resumed {
        PublicServerMessage::InvocationAccepted { mappings, .. }
        | PublicServerMessage::InvocationReady { mappings, .. } => mappings
            .into_iter()
            .find(|mapping| {
                mapping.direction == PublicStreamDirection::Input
                    && mapping.input_high_water.as_ref().is_some_and(|high_water| {
                        high_water.sequence == DecimalU64(0) && !high_water.terminal
                    })
            })
            .map(|mapping| mapping.channel)
            .ok_or_else(|| anyhow::anyhow!("resume omitted its fresh input channel"))?,
        other => anyhow::bail!("detached public invocation did not resume: {other:?}"),
    };
    assert_ne!(resumed_channel, input_channel);
    let end = PublicClientMessage::StreamEnd {
        channel: resumed_channel,
        direction: PublicStreamDirection::Input,
        outcome: PublicStreamOutcome::Finished,
        sequence: DecimalU64(0),
        version: INVOCATION_SESSION_VERSION,
    };
    send_public_request(&mut socket, &end).await?;
    loop {
        let response = receive_public_response(&mut socket).await?;
        if matches!(response, PublicServerMessage::InvocationFinished { .. }) {
            break;
        }
    }
    Ok(())
}

/// A caller and target name whose keyed `caller_type` and `target_type` agents are owned by
/// different executors.
async fn cross_executor_caller(
    user: &TestUserContext<EnvBasedTestDependencies>,
    component: &ComponentDto,
    routing_table: &RoutingTable,
    caller_type: &str,
    target_type: &str,
    name_prefix: &str,
) -> anyhow::Result<(String, ParsedAgentKey)> {
    let caller_type_id =
        agent_type_id(user, component, &AgentTypeName(caller_type.to_string())).await?;
    let target_type_id =
        agent_type_id(user, component, &AgentTypeName(target_type.to_string())).await?;
    for index in 0..10_000 {
        let name = format!("{name_prefix}-{index}");
        let caller_id = agent_key!(caller_type, name.clone());
        let target = agent_key!(target_type, name.clone());
        let caller = keyed_agent_id(component, caller_type_id, &caller_id)?;
        let target = keyed_agent_id(component, target_type_id, &target)?;
        let caller_pod = routing_table
            .lookup(&caller.agent_id)
            .ok_or_else(|| anyhow::anyhow!("caller agent has no executor assignment"))?;
        let target_pod = routing_table
            .lookup(&target.agent_id)
            .ok_or_else(|| anyhow::anyhow!("target agent has no executor assignment"))?;
        if caller_pod != target_pod {
            return Ok((name, caller_id));
        }
    }

    anyhow::bail!(
        "could not find {caller_type} and {target_type} agent IDs assigned to different executors"
    )
}

async fn invoke_agent_session(
    deps: &EnvBasedTestDependencies,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    method_name: &str,
    params: TypedSchemaValue,
) -> anyhow::Result<Result<SchemaValue, InvocationFailure>> {
    let target = key_target(agent_id)?;
    let (_, input) = params.into_parts();
    let input = input.try_into().map_err(anyhow::Error::msg)?;
    let (frames, receiver) = mpsc::channel(8);
    let request = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            requires_own_record: false,
            target: Some(target),
            method_name: Some(method_name.to_string()),
            input: Some(input),
            captured_method_input: None,
            allow_streams: true,
            idempotency_key: Some(IdempotencyKey::fresh().into()),
            context: None,
            auth_ctx: Some(AuthCtx::System.into()),
            caller: Some(golem_common::model::caller::Caller::anonymous().into()),
            environment_id: Some(component.environment_id.into()),
            config: Vec::new(),
            component_owner_account_id: None,
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            schedule_at: None,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: None,
            durable_input_mappings: Vec::new(),
            scope_card: None,
            origin_invocation: None,
            external_tool: None,
            request_key: None,
            constructor: None,
            component_id: Some(component.id.into()),
        })),
    };
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&request)
        .map_err(anyhow::Error::msg)?;
    frames.send(request).await?;

    let worker_service = deps.worker_service();
    let mut client = WorkerServiceClient::connect(format!(
        "http://{}:{}",
        worker_service.grpc_host(),
        worker_service.gprc_port()
    ))
    .await?;
    let mut inbound = client
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let mut result = None;
    let mut terminal = None;
    while let Some(response) = inbound.message().await? {
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        match response.response {
            Some(
                invocation_response::Response::Accepted(_)
                | invocation_response::Response::Ready(_),
            ) => {}
            Some(invocation_response::Response::Rejected(rejected)) => {
                anyhow::bail!("invocation session was rejected: {}", rejected.error);
            }
            Some(invocation_response::Response::Result(value)) => {
                if result.is_some() {
                    anyhow::bail!("invocation session returned more than one result");
                }
                result = match value.result {
                    Some(invocation_session_result::Result::MethodResult(value)) => {
                        Some(value.try_into().map_err(anyhow::Error::msg)?)
                    }
                    Some(invocation_session_result::Result::NoResult(_))
                    | Some(invocation_session_result::Result::ToolResult(_))
                    | None => {
                        anyhow::bail!("invocation session returned no method result")
                    }
                };
            }
            Some(invocation_response::Response::Finished(finished)) => {
                terminal = Some(match finished.outcome {
                    Some(invocation_session_completion::Outcome::Success(_)) => {
                        result.take().map(Ok).ok_or_else(|| {
                            anyhow::anyhow!("invocation session ended without a result")
                        })?
                    }
                    Some(invocation_session_completion::Outcome::Failure(failure)) => Err(failure),
                    None => anyhow::bail!("invocation session completion has no outcome"),
                });
            }
            Some(other) => {
                anyhow::bail!("unexpected outer invocation session frame: {other:?}")
            }
            None => anyhow::bail!("empty outer invocation session frame"),
        }
    }
    terminal.ok_or_else(|| anyhow::anyhow!("invocation session response ended before completion"))
}

struct TrustedInvocationSession {
    method_name: String,
    requests: mpsc::Sender<InvocationRequest>,
    responses: mpsc::Receiver<Result<InvocationResponse, String>>,
    response_task: Option<tokio::task::JoinHandle<()>>,
    state: InvocationSessionState,
    acceptance: InvocationAccepted,
    mappings: HashMap<u64, DurableStreamMapping>,
    unsent_requests: Vec<InvocationRequest>,
}

impl TrustedInvocationSession {
    async fn start(
        deps: &EnvBasedTestDependencies,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        method_name: &str,
        input: ProtoSchemaValue,
    ) -> anyhow::Result<Self> {
        Self::start_with(deps, component, agent_id, method_name, input, true).await
    }

    async fn start_with(
        deps: &EnvBasedTestDependencies,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        method_name: &str,
        input: ProtoSchemaValue,
        ephemeral: bool,
    ) -> anyhow::Result<Self> {
        Self::start_with_schedule(
            deps,
            component,
            agent_id,
            method_name,
            input,
            ephemeral,
            None,
        )
        .await
    }

    async fn start_with_schedule(
        deps: &EnvBasedTestDependencies,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        method_name: &str,
        input: ProtoSchemaValue,
        ephemeral: bool,
        schedule: Option<(
            golem_common::model::caller::Caller,
            golem_common::model::Timestamp,
        )>,
    ) -> anyhow::Result<Self> {
        let idempotency_key = IdempotencyKey::fresh();
        // A system request has no caller scope, so its key never deduplicates.
        let request_key = InvocationRequestKey::external(None, Some(&idempotency_key));
        // An ephemeral invocation runs on an instance of its own, whose ID derives from the
        // invocation's owner key, and the executor creates it from the constructor.
        let (target, constructor) = if ephemeral {
            let type_id =
                agent_type_id(&deps.admin().await, component, &agent_id.agent_type).await?;
            let instance = AgentId::ephemeral_invocation(
                component.environment_id,
                type_id,
                &request_key.owner_key(method_name),
            );
            (id_target(instance), Some(proto_agent_key(agent_id)?))
        } else {
            (key_target(agent_id)?, None)
        };
        let (caller, schedule_at) = match schedule {
            Some((caller, deadline)) => (caller, Some(deadline.into())),
            None => (golem_common::model::caller::Caller::anonymous(), None),
        };
        let scheduled = schedule_at.is_some();
        let mode = if scheduled {
            golem_api_grpc::proto::golem::worker::AgentInvocationMode::Schedule
        } else {
            golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await
        };
        let (requests, receiver) = mpsc::channel(32);
        let request = InvocationRequest {
            request: Some(invocation_request::Request::Start(InvocationStart {
                requires_own_record: false,
                target: Some(target),
                method_name: Some(method_name.to_string()),
                input: Some(input),
                captured_method_input: None,
                allow_streams: true,
                idempotency_key: Some(idempotency_key.into()),
                context: None,
                auth_ctx: Some(AuthCtx::System.into()),
                caller: Some(caller.into()),
                environment_id: Some(component.environment_id.into()),
                config: Vec::new(),
                component_owner_account_id: None,
                mode: mode as i32,
                schedule_at,
                freshness_disposition: if ephemeral {
                    golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::KnownFresh
                        as i32
                } else {
                    golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                        as i32
                },
                attempt_id: Some(uuid::Uuid::new_v4().into()),
                expected_callee_fingerprint: None,
                durable_input_mappings: Vec::new(),
                scope_card: None,
                origin_invocation: None,
                external_tool: None,
                request_key: Some(request_key.into()),
                constructor,
                component_id: Some(component.id.into()),
            })),
        };
        let mut state = InvocationSessionState::default();
        state
            .validate_trusted_request(&request)
            .map_err(anyhow::Error::msg)?;
        requests.send(request).await?;

        let worker_service = deps.worker_service();
        let mut client = WorkerServiceClient::connect(format!(
            "http://{}:{}",
            worker_service.grpc_host(),
            worker_service.gprc_port()
        ))
        .await?;
        let mut inbound = client
            .invoke_agent_session(ReceiverStream::new(receiver))
            .await?
            .into_inner();
        let (response_sender, responses) = mpsc::channel(32);
        let response_task = tokio::spawn(async move {
            loop {
                match inbound.message().await {
                    Ok(Some(response)) => {
                        if response_sender.send(Ok(response)).await.is_err() {
                            return;
                        }
                    }
                    Ok(None) => return,
                    Err(error) => {
                        let _ = response_sender.send(Err(error.to_string())).await;
                        return;
                    }
                }
            }
        });
        let mut session = Self {
            method_name: method_name.to_string(),
            requests,
            responses,
            response_task: Some(response_task),
            state,
            acceptance: InvocationAccepted::default(),
            mappings: HashMap::new(),
            unsent_requests: Vec::new(),
        };
        let response = session.receive().await?;
        let accepted = match response.response {
            Some(invocation_response::Response::Accepted(accepted)) => accepted,
            Some(invocation_response::Response::Rejected(rejected)) => {
                anyhow::bail!("trusted invocation was rejected: {}", rejected.error)
            }
            other => anyhow::bail!("trusted invocation was not accepted: {other:?}"),
        };
        // A scheduled invocation selects its component revision only when it runs, so its
        // session ends with no result instead of reporting it ready.
        session.acceptance = if accepted.component_revision.is_some() || scheduled {
            accepted
        } else {
            match session.receive().await?.response {
                Some(invocation_response::Response::Ready(ready)) => ready,
                other => anyhow::bail!("trusted invocation was not ready: {other:?}"),
            }
        };
        Ok(session)
    }

    async fn receive(&mut self) -> anyhow::Result<InvocationResponse> {
        let response =
            tokio::time::timeout(std::time::Duration::from_secs(30), self.responses.recv())
                .await
                .map_err(|_| {
                    anyhow::anyhow!(
                        "trusted invocation session for {} made no progress for 30 seconds",
                        self.method_name
                    )
                })?
                .ok_or_else(|| {
                    anyhow::anyhow!("trusted invocation response ended before protocol completion")
                })?
                .map_err(anyhow::Error::msg)?;
        self.state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        self.remember_mappings(&response);
        Ok(response)
    }

    fn remember_mappings(&mut self, response: &InvocationResponse) {
        let mappings = match response.response.as_ref() {
            Some(invocation_response::Response::Accepted(accepted))
            | Some(invocation_response::Response::Ready(accepted)) => &accepted.stream_mappings,
            Some(invocation_response::Response::Result(result)) => &result.new_stream_mappings,
            Some(invocation_response::Response::OutputItem(item)) => &item.new_stream_mappings,
            Some(invocation_response::Response::InputAck(ack)) => &ack.new_stream_mappings,
            _ => return,
        };
        self.mappings.extend(
            mappings
                .iter()
                .cloned()
                .map(|mapping| (mapping.transport_stream_id, mapping)),
        );
    }

    fn stream_identity(
        &self,
        transport_stream_id: u64,
    ) -> anyhow::Result<golem_schema::proto::golem::common::Uuid> {
        self.mappings
            .get(&transport_stream_id)
            .and_then(|mapping| mapping.handle.as_ref())
            .and_then(|handle| handle.stream_id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "stream {transport_stream_id} has no durable invocation-session mapping"
                )
            })
    }

    /// Sends a request frame unless the executor already finished the RPC.
    ///
    /// A gRPC server may complete a bidirectional call while the client is still streaming
    /// requests; HTTP/2 then resets the stream with `NO_ERROR` after the complete response and
    /// the request channel closes. Frames that could not be sent are recorded and the session
    /// outcome is read from the responses in `finish`, which reports the unsent frames if the
    /// invocation did not complete successfully.
    async fn send(&mut self, request: InvocationRequest) -> anyhow::Result<()> {
        self.state
            .validate_trusted_request(&request)
            .map_err(anyhow::Error::msg)?;
        if !self.unsent_requests.is_empty() {
            self.unsent_requests.push(request);
            return Ok(());
        }
        if let Err(error) = self.requests.send(request).await {
            self.unsent_requests.push(error.0);
        }
        Ok(())
    }

    async fn send_input_value(
        &mut self,
        transport_stream_id: u64,
        sequence: u64,
        value: SchemaValue,
    ) -> anyhow::Result<()> {
        let durable_stream_id = self.stream_identity(transport_stream_id)?;
        self.send(InvocationRequest {
            request: Some(invocation_request::Request::InputItem(InputStreamItem {
                transport_stream_id,
                sequence,
                payload: Some(input_stream_item::Payload::Value(
                    value.try_into().map_err(anyhow::Error::msg)?,
                )),
                durable_stream_id: Some(durable_stream_id),
                epoch: self.acceptance.epoch,
            })),
        })
        .await
    }

    async fn end_input(&mut self, transport_stream_id: u64, sequence: u64) -> anyhow::Result<()> {
        let durable_stream_id = self.stream_identity(transport_stream_id)?;
        self.send(InvocationRequest {
            request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                transport_stream_id,
                producer_sequence: sequence,
                direction: StreamDirection::Input as i32,
                authored_by: StreamTerminalAuthor::Guest as i32,
                outcome: Some(
                    golem_common::base_model::durable_stream::StreamTerminal::Finished
                        .try_into()
                        .map_err(anyhow::Error::msg)?,
                ),
                durable_stream_id: Some(durable_stream_id),
                epoch: self.acceptance.epoch,
                ..Default::default()
            })),
        })
        .await
    }

    async fn cancel_stream(
        &mut self,
        transport_stream_id: u64,
        producer_sequence: u64,
        direction: StreamDirection,
    ) -> anyhow::Result<()> {
        let durable_stream_id = self.stream_identity(transport_stream_id)?;
        self.send(InvocationRequest {
            request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                transport_stream_id,
                producer_sequence: if direction == StreamDirection::Output { 0 } else { producer_sequence },
                direction: direction as i32,
                authored_by: StreamTerminalAuthor::Guest as i32,
                outcome: Some(if direction == StreamDirection::Output {
                    golem_common::base_model::durable_stream::StreamTerminal::ConsumerCancelled {
                        details: Some("integration test cancelled the stream".to_string()),
                    }
                } else {
                    golem_common::base_model::durable_stream::StreamTerminal::Failed(
                        golem_common::base_model::durable_stream::StreamError::Interrupted("integration test cancelled the stream".to_string()),
                    )
                }.try_into().map_err(anyhow::Error::msg)?),
                durable_stream_id: Some(durable_stream_id),
                epoch: self.acceptance.epoch,
                durable_offset: Vec::new(),
            })),
        })
        .await
    }

    async fn finish(
        mut self,
        mut report: TrustedInvocationReport,
    ) -> anyhow::Result<TrustedInvocationReport> {
        while !self.state.is_complete() {
            let response = self.receive().await.map_err(|error| {
                let error = error.context(format!(
                    "received result={}, output streams={}, stream cancellations={}",
                    report.result.is_some(),
                    report.outputs.len(),
                    report.stream_cancels.len()
                ));
                if self.unsent_requests.is_empty() {
                    error
                } else {
                    error.context(format!(
                        "the request channel closed before these frames were sent: {:#?}",
                        self.unsent_requests
                    ))
                }
            })?;
            report.record(response)?;
        }
        report.unsent_requests = std::mem::take(&mut self.unsent_requests);
        let trailing =
            tokio::time::timeout(std::time::Duration::from_secs(10), self.responses.recv())
                .await
                .map_err(|_| {
                    anyhow::anyhow!("completed trusted invocation did not close its endpoint")
                })?;
        if let Some(trailing) = trailing {
            anyhow::bail!("trusted invocation emitted a frame after completion: {trailing:?}");
        }
        self.response_task
            .take()
            .expect("trusted invocation response task is present")
            .await?;
        Ok(report)
    }
}

#[derive(Default)]
struct TrustedInvocationReport {
    result: Option<ProtoSchemaValue>,
    outputs: HashMap<u64, Vec<ProtoSchemaValue>>,
    output_ends: HashSet<u64>,
    output_errors: HashMap<u64, golem_api_grpc::proto::golem::worker::StreamError>,
    input_acks: HashMap<u64, usize>,
    stream_cancels: Vec<StreamEnd>,
    completion: Option<Result<(), InvocationFailure>>,
    /// Request frames the client could not send because the server finished the RPC first.
    unsent_requests: Vec<InvocationRequest>,
}

#[test]
fn trusted_invocation_report_rejects_tool_results() {
    let response = |result| InvocationResponse {
        response: Some(invocation_response::Response::Result(
            golem_api_grpc::proto::golem::worker::InvocationSessionResult {
                result: Some(result),
                ..Default::default()
            },
        )),
    };
    let mut report = TrustedInvocationReport::default();
    assert!(
        report
            .record(response(invocation_session_result::Result::ToolResult(
                Default::default(),
            )))
            .is_err()
    );
    let value = ProtoSchemaValue::try_from(SchemaValue::U32(17)).unwrap();
    report
        .record(response(invocation_session_result::Result::MethodResult(
            value.clone(),
        )))
        .unwrap();
    assert_eq!(report.result, Some(value));
}

impl TrustedInvocationReport {
    fn record(&mut self, response: InvocationResponse) -> anyhow::Result<()> {
        match response.response {
            Some(invocation_response::Response::Result(result)) => {
                if self.result.is_some() {
                    anyhow::bail!("trusted invocation returned more than one result");
                }
                self.result = match result.result {
                    Some(invocation_session_result::Result::MethodResult(value)) => Some(value),
                    Some(invocation_session_result::Result::NoResult(_))
                    | Some(invocation_session_result::Result::ToolResult(_))
                    | None => {
                        anyhow::bail!("trusted invocation returned no method result")
                    }
                };
            }
            Some(invocation_response::Response::OutputItem(item)) => {
                self.outputs
                    .entry(item.transport_stream_id)
                    .or_default()
                    .push(
                        item.value.ok_or_else(|| {
                            anyhow::anyhow!("output stream item omitted its value")
                        })?,
                    );
            }
            Some(invocation_response::Response::StreamEnd(end)) => {
                match end
                    .outcome
                    .as_ref()
                    .and_then(|outcome| outcome.terminal.as_ref())
                {
                    Some(stream_terminal::Terminal::Finished(_)) => {
                        anyhow::ensure!(
                            end.direction == StreamDirection::Output as i32,
                            "unexpected input producer end"
                        );
                        self.output_ends.insert(end.transport_stream_id);
                    }
                    Some(stream_terminal::Terminal::Failed(error)) => {
                        anyhow::ensure!(
                            end.direction == StreamDirection::Output as i32,
                            "unexpected input producer failure"
                        );
                        self.output_errors
                            .insert(end.transport_stream_id, error.clone());
                    }
                    Some(stream_terminal::Terminal::ConsumerCancelled(_)) => {
                        self.stream_cancels.push(end)
                    }
                    None => anyhow::bail!("stream end omitted its outcome"),
                }
            }
            Some(invocation_response::Response::InputAck(ack)) => {
                *self.input_acks.entry(ack.transport_stream_id).or_default() += 1;
            }
            Some(invocation_response::Response::Finished(finished)) => {
                self.completion = Some(match finished.outcome {
                    Some(invocation_session_completion::Outcome::Success(_)) => Ok(()),
                    Some(invocation_session_completion::Outcome::Failure(failure)) => Err(failure),
                    None => anyhow::bail!("trusted invocation completion has no outcome"),
                });
            }
            Some(invocation_response::Response::Rejected(rejected)) => {
                anyhow::bail!("trusted invocation was rejected: {}", rejected.error)
            }
            Some(invocation_response::Response::Accepted(_)) => {
                anyhow::bail!("trusted invocation was accepted more than once")
            }
            Some(invocation_response::Response::Ready(_)) => {}
            Some(invocation_response::Response::AttachmentRevoked(revoked)) => {
                anyhow::bail!(
                    "trusted invocation attachment was revoked: {}",
                    revoked.details
                )
            }
            None => anyhow::bail!("trusted invocation returned an empty response frame"),
        }
        Ok(())
    }

    fn successful_result(&self) -> anyhow::Result<&ProtoSchemaValue> {
        match self.completion.as_ref() {
            Some(Ok(())) => {}
            other => anyhow::bail!(
                "trusted invocation did not complete successfully: {other:?}; unsent requests: {:#?}",
                self.unsent_requests
            ),
        }
        self.result
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("trusted invocation completed without a result"))
    }

    fn failure(&self) -> anyhow::Result<&InvocationFailure> {
        match self.completion.as_ref() {
            Some(Err(failure)) => Ok(failure),
            other => anyhow::bail!("trusted invocation did not fail as expected: {other:?}"),
        }
    }

    fn decoded_output(&self, stream_id: u64) -> anyhow::Result<Vec<SchemaValue>> {
        self.outputs
            .get(&stream_id)
            .into_iter()
            .flatten()
            .cloned()
            .map(|value| value.try_into().map_err(anyhow::Error::msg))
            .collect()
    }
}

fn proto_record_values(fields: Vec<ProtoSchemaValue>) -> ProtoSchemaValue {
    ProtoSchemaValue {
        value: Some(schema_value::Value::RecordValue(RecordValue { fields })),
    }
}

fn proto_stream(stream_id: u64) -> ProtoSchemaValue {
    ProtoSchemaValue {
        value: Some(schema_value::Value::StreamReference(
            SchemaValueStreamReference { stream_id },
        )),
    }
}

fn proto_stream_id(value: &ProtoSchemaValue) -> anyhow::Result<u64> {
    match value.value.as_ref() {
        Some(schema_value::Value::StreamReference(stream)) => Ok(stream.stream_id),
        other => anyhow::bail!("expected a stream reference, got {other:?}"),
    }
}

fn proto_record_fields(value: &ProtoSchemaValue) -> anyhow::Result<&[ProtoSchemaValue]> {
    match value.value.as_ref() {
        Some(schema_value::Value::RecordValue(record)) => Ok(&record.fields),
        other => anyhow::bail!("expected a record value, got {other:?}"),
    }
}

fn proto_tuple_elements(value: &ProtoSchemaValue) -> anyhow::Result<&[ProtoSchemaValue]> {
    match value.value.as_ref() {
        Some(schema_value::Value::TupleValue(tuple)) => Ok(&tuple.elements),
        other => anyhow::bail!("expected a tuple value, got {other:?}"),
    }
}

fn decode_proto_value(value: &ProtoSchemaValue) -> anyhow::Result<SchemaValue> {
    value.clone().try_into().map_err(anyhow::Error::msg)
}

fn assert_streaming_report(value: SchemaValue) {
    assert_eq!(
        value,
        SchemaValue::Record {
            fields: vec![
                SchemaValue::List {
                    elements: vec![
                        SchemaValue::U32(1),
                        SchemaValue::U32(2),
                        SchemaValue::U32(3),
                    ],
                },
                SchemaValue::List {
                    elements: vec![
                        SchemaValue::U32(4),
                        SchemaValue::U32(5),
                        SchemaValue::U32(6),
                    ],
                },
                SchemaValue::List {
                    elements: vec![
                        SchemaValue::U32(70),
                        SchemaValue::U32(80),
                        SchemaValue::U32(90),
                    ],
                },
                SchemaValue::List {
                    elements: vec![
                        SchemaValue::String("left".to_string()),
                        SchemaValue::String("right".to_string()),
                    ],
                },
                SchemaValue::List {
                    elements: vec![SchemaValue::U32(10), SchemaValue::U32(11)],
                },
                SchemaValue::List {
                    elements: vec![
                        SchemaValue::String("first".to_string()),
                        SchemaValue::String("second".to_string()),
                    ],
                },
                SchemaValue::List {
                    elements: vec![
                        SchemaValue::List {
                            elements: vec![SchemaValue::U32(1), SchemaValue::U32(2)],
                        },
                        SchemaValue::List {
                            elements: vec![
                                SchemaValue::U32(3),
                                SchemaValue::U32(4),
                                SchemaValue::U32(5),
                            ],
                        },
                    ],
                },
                SchemaValue::List {
                    elements: vec![
                        SchemaValue::String("a".to_string()),
                        SchemaValue::String("b".to_string()),
                    ],
                },
                SchemaValue::List {
                    elements: (0..64).map(SchemaValue::U32).collect(),
                },
                SchemaValue::U64(42),
            ],
        }
    );
}

fn schema_u32_list(values: impl IntoIterator<Item = u32>) -> SchemaValue {
    SchemaValue::List {
        elements: values.into_iter().map(SchemaValue::U32).collect(),
    }
}

fn schema_string_list(values: impl IntoIterator<Item = impl Into<String>>) -> SchemaValue {
    SchemaValue::List {
        elements: values
            .into_iter()
            .map(|value| SchemaValue::String(value.into()))
            .collect(),
    }
}

fn assert_sdk_streaming_report(value: SchemaValue, scalar_label: &str, target_name: &str) {
    assert_eq!(
        value,
        SchemaValue::Record {
            fields: vec![
                schema_u32_list([1, 2, 3]),
                schema_u32_list([3, 5, 8]),
                schema_u32_list([104, 105, 106]),
                SchemaValue::String(scalar_label.to_string()),
                schema_u32_list([13, 21, 34]),
                schema_string_list(["alpha", "beta", "gamma"]),
                schema_u32_list([7, 8, 9]),
                schema_string_list(["item-0", "item-1", "item-2"]),
                SchemaValue::List {
                    elements: (0..3)
                        .map(|index| schema_u32_list(index * 10..index * 10 + 4))
                        .collect(),
                },
                schema_u32_list(0..192),
                schema_u32_list(1000..1192),
                schema_u32_list(2000..2192),
                SchemaValue::List {
                    elements: vec![
                        SchemaValue::Result(ResultValuePayload::Ok {
                            value: Some(Box::new(SchemaValue::U32(1))),
                        }),
                        SchemaValue::Result(ResultValuePayload::Err {
                            value: Some(Box::new(SchemaValue::String("recoverable".to_string(),))),
                        }),
                        SchemaValue::Result(ResultValuePayload::Ok {
                            value: Some(Box::new(SchemaValue::U32(2))),
                        }),
                    ],
                },
                SchemaValue::U32(0),
                SchemaValue::String(format!("pong:{target_name}")),
                SchemaValue::U64(1),
            ],
        }
    );
}

#[test]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn grpc_invocation_session_routes_resume_and_takeover(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let environment_id = EnvironmentId(uuid::Uuid::new_v4());
    let agent_id = AgentId::from_parts(1, uuid::Uuid::new_v4().as_u128() >> 38);
    let worker_service = deps.worker_service();
    let mut client = WorkerServiceClient::connect(format!(
        "http://{}:{}",
        worker_service.grpc_host(),
        worker_service.gprc_port()
    ))
    .await?;

    for operation in [
        PrivateResumeOperation::Resume,
        PrivateResumeOperation::Takeover,
    ] {
        let idempotency_key = golem_common::model::InvocationId(uuid::Uuid::new_v4());
        let request = InvocationRequest {
            request: Some(invocation_request::Request::ResumeAttach(
                PrivateResumeAttach {
                    idempotency_key: Some(idempotency_key.into()),
                    agent_id: Some(agent_id.into()),
                    environment_id: Some(environment_id.into()),
                    attachment_id: Some(
                        AttachmentId::primary(environment_id, &agent_id, &idempotency_key)?
                            .0
                            .into(),
                    ),
                    attempt_id: Some(uuid::Uuid::new_v4().into()),
                    expected_callee_fingerprint: Some(uuid::Uuid::new_v4().into()),
                    expected_epoch: 1,
                    operation: operation as i32,
                    cursors: Vec::new(),
                    auth_ctx: Some(AuthCtx::System.into()),
                    caller: Some(golem_common::model::caller::Caller::anonymous().into()),
                },
            )),
        };
        let mut state = InvocationSessionState::default();
        state
            .validate_trusted_request(&request)
            .map_err(anyhow::Error::msg)?;
        let (requests, receiver) = mpsc::channel(1);
        requests.send(request).await?;
        drop(requests);
        let mut responses = client
            .invoke_agent_session(ReceiverStream::new(receiver))
            .await?
            .into_inner();
        let response = responses
            .message()
            .await?
            .ok_or_else(|| anyhow::anyhow!("resume endpoint returned no response"))?;
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        let rejected = match response.response {
            Some(invocation_response::Response::Rejected(rejected)) => rejected,
            other => anyhow::bail!("resume endpoint returned an unexpected response: {other:?}"),
        };
        assert_eq!(
            rejected.reason,
            InvocationRejectionReason::NotFound as i32,
            "resume endpoint returned an unexpected rejection: {rejected:?}"
        );
        assert_eq!(rejected.error, format!("Worker not found: {agent_id}"));
        assert!(responses.message().await?.is_none());
        assert!(state.is_complete());
    }
    Ok(())
}

/// A durable guest that drops its input immediately makes the executor emit an input-consumer
/// cancellation once the invocation completes, while the producer has already pushed every item
/// and its end frame through the worker service. Both the worker-service proxy and the client
/// must accept the consumer cancellation arriving after the producer terminal they already
/// forwarded, and the invocation must still complete with the guest's result.
#[test]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn dropped_durable_input_completes_while_producer_items_and_end_are_in_flight(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, environment) = user.app_and_env().await?;
    let component = user
        .component(&environment.id, "golem_it_agent_rpc_rust_release")
        .name("golem-it:agent-rpc-rust")
        .unique()
        .store()
        .await?;
    let target_agent_id = agent_key!(
        "StreamingRpcTarget",
        format!("drop-input-{}", uuid::Uuid::new_v4())
    );
    let input_id = 201;
    let mut session = TrustedInvocationSession::start_with(
        deps,
        &component,
        &target_agent_id,
        "drop_input",
        proto_record_values(vec![proto_stream(input_id)]),
        false,
    )
    .await?;
    for sequence in 0..64u64 {
        session
            .send_input_value(input_id, sequence, SchemaValue::U32(1))
            .await?;
    }
    session.end_input(input_id, 64).await?;
    let report = session.finish(TrustedInvocationReport::default()).await?;
    let result = report
        .successful_result()
        .map_err(|error| anyhow::anyhow!("{error}; failure: {:?}", report.failure()))?;
    assert_eq!(decode_proto_value(result)?, SchemaValue::U64(42));
    assert!(
        report
            .stream_cancels
            .iter()
            .all(|cancel| cancel.transport_stream_id == input_id
                && cancel.direction == StreamDirection::Input as i32),
        "unexpected stream cancellations: {:?}",
        report.stream_cancels
    );
    Ok(())
}

/// Once the executor has cancelled an input because the guest dropped it, later producer items
/// and the producer terminal are discarded instead of failing the invocation protocol.
#[test]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn dropped_durable_input_discards_items_and_end_after_consumer_cancellation(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, environment) = user.app_and_env().await?;
    let component = user
        .component(&environment.id, "golem_it_agent_rpc_rust_release")
        .name("golem-it:agent-rpc-rust")
        .unique()
        .store()
        .await?;
    let target_agent_id = agent_key!(
        "StreamingRpcTarget",
        format!("drop-input-late-end-{}", uuid::Uuid::new_v4())
    );
    let input_id = 202;
    let mut session = TrustedInvocationSession::start_with(
        deps,
        &component,
        &target_agent_id,
        "drop_input",
        proto_record_values(vec![proto_stream(input_id)]),
        false,
    )
    .await?;

    let mut report = TrustedInvocationReport::default();
    loop {
        let response = session.receive().await?;
        let input_consumer_cancelled = matches!(
            response.response.as_ref(),
            Some(invocation_response::Response::StreamEnd(cancel))
                if cancel.transport_stream_id == input_id
                    && cancel.direction == StreamDirection::Input as i32
                    && matches!(cancel.outcome.as_ref().and_then(|outcome| outcome.terminal.as_ref()), Some(stream_terminal::Terminal::ConsumerCancelled(_)))
        );
        report.record(response)?;
        if input_consumer_cancelled {
            break;
        }
        if session.state.is_complete() {
            anyhow::bail!("invocation completed before cancelling its dropped durable input");
        }
    }

    for sequence in 0..64u64 {
        session
            .send_input_value(input_id, sequence, SchemaValue::U32(1))
            .await?;
    }
    session.end_input(input_id, 64).await?;
    let report = session.finish(report).await?;
    let result = report
        .successful_result()
        .map_err(|error| anyhow::anyhow!("{error}; failure: {:?}", report.failure()))?;
    assert_eq!(decode_proto_value(result)?, SchemaValue::U64(42));
    assert!(
        report
            .stream_cancels
            .iter()
            .all(|cancel| cancel.transport_stream_id == input_id
                && cancel.direction == StreamDirection::Input as i32),
        "unexpected stream cancellations: {:?}",
        report.stream_cancels
    );
    Ok(())
}

#[test]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn streaming_rpc_failure_retains_callee_terminal_after_caller_crash(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    use golem_common::model::PromiseId;
    use golem_common::model::durable_stream::{
        StreamSessionRecord, StreamTerminal, StreamTerminalAuthor, StreamTerminalOrigin,
        StreamTerminalRecord,
    };
    use golem_common::model::oplog::{OplogIndex, PublicAgentInvocation, PublicOplogEntry};
    use golem_common::schema::FromSchema;
    use golem_schema::StreamError;
    use std::time::Duration;

    let user = deps.user().await?;
    let (_, environment) = user.app_and_env().await?;
    let component = user
        .component(&environment.id, "golem_it_agent_rpc_rust_release")
        .name("golem-it:agent-rpc-rust")
        .unique()
        .store()
        .await?;
    let routing = deps.shard_manager().get_routing_table().await?;
    for (crash, lose_source) in [(false, false), (true, false), (true, true)] {
        let (name, caller_id) = cross_executor_caller(
            &user,
            &component,
            &routing,
            "StreamingRpcCaller",
            "StreamingRpcTarget",
            &format!("terminal-recovery-{crash}-{lose_source}"),
        )
        .await?;
        let caller = keyed_agent_id(
            &component,
            agent_type_id(&user, &component, &caller_id.agent_type).await?,
            &caller_id,
        )?;
        let target_key = agent_key!("StreamingRpcTarget", name);
        let target = keyed_agent_id(
            &component,
            agent_type_id(&user, &component, &target_key.agent_type).await?,
            &target_key,
        )?;
        let gate = user
            .invoke_and_await_agent(&component, &caller_id, "create_input_gate", data_value!())
            .await?
            .into_typed::<PromiseId>()?;
        let key = IdempotencyKey::fresh();
        let invocation = user.invoke_and_await_agent_with_key(
            &component,
            &caller_id,
            &key,
            "call_producer_error_after_gate",
            data_value!(gate.clone()),
        );
        tokio::pin!(invocation);
        let producer_terminals =
            |history: &[golem_common::model::oplog::PublicOplogEntryWithIndex]| {
                history
                    .iter()
                    .filter_map(|entry| match &entry.entry {
                        PublicOplogEntry::StreamTerminal(params) => Some((
                            entry.oplog_index,
                            StreamTerminalRecord::from_value(params.record.value()).unwrap(),
                        )),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
        let producer_ready = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let caller_history = user.get_oplog(&caller, OplogIndex::INITIAL).await?;
                let observed = caller_history
                    .iter()
                    .filter_map(|entry| match &entry.entry {
                        PublicOplogEntry::StreamSession(params) => {
                            Some(StreamSessionRecord::from_value(params.record.value()).unwrap())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                if observed
                    .iter()
                    .any(|record| matches!(record, StreamSessionRecord::ConsumerItemValue(_)))
                {
                    let target_history = user.get_oplog(&target, OplogIndex::INITIAL).await?;
                    let terminals = producer_terminals(&target_history);
                    if terminals.is_empty() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        continue;
                    }
                    assert!(
                        !observed.iter().any(|record| matches!(
                            record,
                            StreamSessionRecord::ConsumerTerminal(_)
                        )),
                        "the promise must hold the caller before its terminal read"
                    );
                    assert_eq!(terminals.len(), 1);
                    assert_eq!(terminals[0].1.authored_by, StreamTerminalAuthor::Guest);
                    assert_eq!(terminals[0].1.origin, StreamTerminalOrigin::Source);
                    assert_eq!(terminals[0].1.sequence, 1);
                    assert_eq!(
                        terminals[0].1.terminal,
                        StreamTerminal::Failed(StreamError::Failed(Box::new(
                            golem_common::schema::try_into_typed_schema_value(&73u32)?,
                        )))
                    );
                    return Ok::<_, anyhow::Error>(terminals);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let before = tokio::select! {
            result = &mut invocation => {
                anyhow::bail!("caller completed before its terminal-read gate: {result:?}");
            }
            before = producer_ready => before??,
        };
        let target_history = user.get_oplog(&target, OplogIndex::INITIAL).await?;
        assert_eq!(target_history.iter().filter(|entry| matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationStarted(start)
                if matches!(&start.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.method_name == "produce_error")
        )).count(), 1);
        let source_loss = if lose_source {
            user.delete_worker(&target).await?;
            let history = user.get_oplog(&caller, OplogIndex::INITIAL).await?;
            let losses = history
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::StreamSession(params) => {
                        match StreamSessionRecord::from_value(params.record.value()).unwrap() {
                            StreamSessionRecord::SourceUnavailable(record) => {
                                Some((entry.oplog_index, record))
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(losses.len(), 1);
            assert_eq!(losses[0].1.source_offset, before[0].1.offset);
            assert_eq!(losses[0].1.consumer_read_ordinal, 1);
            Some(losses)
        } else {
            None
        };
        if crash {
            user.simulated_crash(&caller).await?;
            invocation.set(user.invoke_and_await_agent_with_key(
                &component,
                &caller_id,
                &key,
                "call_producer_error_after_gate",
                data_value!(gate.clone()),
            ));
        }
        user.complete_promise(&component.environment_id, &gate, vec![])
            .await?;
        let failure = tokio::time::timeout(Duration::from_secs(90), invocation)
            .await?
            .expect_err("failed producer reached the reader as EOF");
        let diagnostic = if lose_source {
            "durable stream source unavailable"
        } else {
            "U32(73)"
        };
        assert!(format!("{failure:#}").contains(diagnostic), "{failure:?}");
        let caller_history = user.get_oplog(&caller, OplogIndex::INITIAL).await?;
        let consumed = caller_history
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::StreamSession(params) => {
                    match StreamSessionRecord::from_value(params.record.value()).unwrap() {
                        StreamSessionRecord::ConsumerTerminal(terminal) => Some(terminal),
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(consumed.len(), 1);
        assert_eq!(
            consumed[0].authored_by,
            if lose_source {
                StreamTerminalAuthor::Protocol
            } else {
                before[0].1.authored_by
            }
        );
        assert_eq!(
            consumed[0].terminal,
            if lose_source {
                StreamTerminal::Failed(StreamError::Interrupted(diagnostic.into()))
            } else {
                before[0].1.terminal.clone()
            }
        );
        assert_eq!(consumed[0].source_offset, before[0].1.offset);
        assert_eq!(caller_history.iter().filter(|entry| matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationStarted(start)
                if matches!(&start.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.method_name == "call_producer_error_after_gate")
        )).count(), 1);
        if let Some(before_loss) = source_loss {
            let after_loss = caller_history
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::StreamSession(params) => {
                        match StreamSessionRecord::from_value(params.record.value()).unwrap() {
                            StreamSessionRecord::SourceUnavailable(record) => {
                                Some((entry.oplog_index, record))
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(after_loss, before_loss);
        } else {
            let target_history = user.get_oplog(&target, OplogIndex::INITIAL).await?;
            assert_eq!(producer_terminals(&target_history), before);
        }
    }
    Ok(())
}

#[test]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn internal_invocation_handle_scheduled_rpc_cross_executor(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::worker::v1::worker_execution_error::Error;
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        InvocationHandleOperation as Operation, InvocationHandleRequest, InvocationLifecycleState,
        invocation_handle_response as response, invocation_handle_success as success,
    };
    use golem_common::model::caller::{AgentPrincipal, Caller, Principal};
    use std::time::Duration;

    let user = deps.user().await?;
    let (_, environment) = user.app_and_env().await?;
    let component = user
        .component(&environment.id, "golem_it_agent_rpc_rust_release")
        .name("golem-it:agent-rpc-rust")
        .unique()
        .store()
        .await?;
    let routing_table = deps.shard_manager().get_routing_table().await?;
    let (name, caller_key) = cross_executor_caller(
        &user,
        &component,
        &routing_table,
        "StreamingRpcCaller",
        "StreamingRpcTarget",
        "internal-invocation-handle-cross",
    )
    .await?;
    let target_key = agent_key!("StreamingRpcTarget", name.clone());
    let caller = user.start_agent(&component.id, caller_key).await?;
    let target = user.start_agent(&component.id, target_key.clone()).await?;
    let other = user
        .start_agent(
            &component.id,
            agent_key!("StreamingRpcCaller", format!("{name}-unrelated")),
        )
        .await?;
    assert_eq!(caller.environment_id, environment.id);
    assert_eq!(target.environment_id, environment.id);
    assert_ne!(
        routing_table.lookup(&caller.agent_id).unwrap(),
        routing_table.lookup(&target.agent_id).unwrap(),
        "the persisted starter and target must belong to distinct executor pods"
    );
    let agent_principal =
        |agent: &golem_common::model::OwnedAgentId,
         fingerprint: golem_common::model::AgentFingerprint| {
            Principal::Agent(AgentPrincipal::of_agent(
                "https://issuer.golem-test.example".to_string(),
                agent.agent_id,
                fingerprint,
                AgentTypeName("StreamingRpcCaller".to_string()),
                environment.id,
            ))
        };
    let caller_principal = agent_principal(
        &caller,
        user.get_worker_metadata(&caller).await?.fingerprint,
    );
    let other_principal =
        agent_principal(&other, user.get_worker_metadata(&other).await?.fingerprint);
    let principal = Caller::entry(caller_principal.clone());
    let (_, input) = data_value!().into_parts();
    // The trusted ingress admits the work as system, with a real persisted immediate caller.
    // Handle reads below have no management grants: only starter ownership can allow them.
    let scheduled = TrustedInvocationSession::start_with_schedule(
        deps,
        &component,
        &target_key,
        "increment_scalar",
        input.try_into().map_err(anyhow::Error::msg)?,
        false,
        Some((
            principal,
            golem_common::model::Timestamp::from(
                golem_common::model::Timestamp::now_utc().to_millis()
                    + Duration::from_secs(3600).as_millis() as u64,
            ),
        )),
    )
    .await?;
    assert_eq!(scheduled.acceptance.agent_id, Some(target.agent_id.into()));
    let auth = AuthCtx::agent_with_effective_surface(
        user.account_id,
        user.account_email.clone(),
        Default::default(),
    );
    let request = InvocationHandleRequest {
        agent_id: Some(target.agent_id.into()),
        environment_id: Some(environment.id.into()),
        invocation_id: scheduled.acceptance.idempotency_key,
        caller: Some(Caller::entry(caller_principal).into()),
        auth_ctx: Some(auth.into()),
        operation: Operation::Status as i32,
    };
    assert!(request.invocation_id.is_some());
    let worker_service = deps.worker_service();
    let mut client = WorkerServiceClient::connect(format!(
        "http://{}:{}",
        worker_service.grpc_host(),
        worker_service.gprc_port()
    ))
    .await?;
    let status = client
        .invocation_handle(request.clone())
        .await?
        .into_inner();
    assert!(
        matches!(status.result, Some(response::Result::Success(value))
        if value.result == Some(success::Result::Status(InvocationLifecycleState::Scheduled as i32)))
    );
    for operation in [Operation::Status, Operation::Await, Operation::Cancel] {
        let denied = client
            .invocation_handle(InvocationHandleRequest {
                caller: Some(Caller::entry(other_principal.clone()).into()),
                operation: operation as i32,
                ..request.clone()
            })
            .await?
            .into_inner();
        assert!(
            matches!(denied.result, Some(response::Result::Failure(error))
            if matches!(error.error, Some(Error::PermissionDenied(_)))),
            "an unrelated ID holder must not observe or cancel the schedule"
        );
    }
    let mut observer_client = client.clone();
    let observing = observer_client.invocation_handle(InvocationHandleRequest {
        operation: Operation::Await as i32,
        ..request.clone()
    });
    tokio::pin!(observing);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut observing)
            .await
            .is_err(),
        "await must stay pending without executing future scheduled work"
    );
    assert_eq!(
        user.invoke_and_await_agent(&component, &target_key, "scalar_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        0,
        "observing a future schedule must not execute its method"
    );
    let cancel = InvocationHandleRequest {
        operation: Operation::Cancel as i32,
        ..request.clone()
    };
    let cancelled = client.invocation_handle(cancel.clone()).await?.into_inner();
    assert!(
        matches!(cancelled.result, Some(response::Result::Success(value))
        if value.result == Some(success::Result::Cancelled(true)))
    );
    let terminal = tokio::time::timeout(Duration::from_secs(30), observing)
        .await??
        .into_inner();
    assert!(
        matches!(terminal.result, Some(response::Result::Success(value))
        if matches!(&value.result, Some(success::Result::InvocationFailure(error))
            if matches!(&error.error, Some(Error::InvocationCancelled(_))))),
        "await must return the recorded cancellation, not a failed observation"
    );
    let repeated = client.invocation_handle(cancel).await?.into_inner();
    assert!(
        matches!(repeated.result, Some(response::Result::Success(value))
        if value.result == Some(success::Result::Cancelled(false)))
    );
    let status = client.invocation_handle(request).await?.into_inner();
    assert!(
        matches!(status.result, Some(response::Result::Success(value))
        if value.result == Some(success::Result::Status(InvocationLifecycleState::Cancelled as i32)))
    );
    assert_eq!(
        user.invoke_and_await_agent(&component, &target_key, "scalar_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        0,
        "withdrawn scheduled work must have no method effects"
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, FromSchema)]
enum GuestRpcOutcome {
    Ok,
    Denied { details: String },
    NotFound { details: String },
    ProtocolError { details: String },
    RemoteInternalError { details: String },
    Conflict { details: String },
    Cancelled { details: String },
    CannotCancelRunning { details: String },
}

/// The answer of one handle operation of the `HandleProbe` fixture agent.
#[derive(Debug, Clone, PartialEq, FromSchema)]
enum HandleAnswer {
    Status { status: String },
    Value { value: u64 },
    Unit,
    Cancel { withdrawn: bool },
    Error { error: GuestRpcOutcome },
}

const HANDLE_START_TIMEOUT: Duration = Duration::from_secs(30);
const HANDLE_POLL_INTERVAL: Duration = Duration::from_millis(50);

async fn probe_answer(
    user: &TestUserContext<EnvBasedTestDependencies>,
    component: &ComponentDto,
    probe: &ParsedAgentKey,
    method: &str,
    input: TypedSchemaValue,
) -> anyhow::Result<HandleAnswer> {
    user.invoke_and_await_agent(component, probe, method, input)
        .await?
        .into_typed::<HandleAnswer>()
}

/// A guest triggers invocations on a target that another executor owns and drives their
/// handles there: the trigger returns while the target runs, a running invocation refuses
/// cancellation, a pending one is withdrawn and awaits as cancelled, the running one delivers
/// its result and completes, and after the target is deleted the handle is not found.
#[test]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn guest_invocation_handles_reach_a_target_on_another_executor(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, environment) = user.app_and_env().await?;
    let component = user
        .component(&environment.id, "golem_it_agent_rpc_rust_release")
        .name("golem-it:agent-rpc-rust")
        .unique()
        .store()
        .await?;
    let routing_table = deps.shard_manager().get_routing_table().await?;
    let (name, probe_key) = cross_executor_caller(
        &user,
        &component,
        &routing_table,
        "HandleProbe",
        "RpcBlockingCounter",
        "guest-handle-cross",
    )
    .await?;
    let counter_key = agent_key!("RpcBlockingCounter", name.clone());
    let probe = user.start_agent(&component.id, probe_key.clone()).await?;
    let counter = user.start_agent(&component.id, counter_key.clone()).await?;
    assert_ne!(
        routing_table.lookup(&probe.agent_id).unwrap(),
        routing_table.lookup(&counter.agent_id).unwrap(),
        "the guest caller and its target must belong to distinct executor pods"
    );
    let promise = user
        .invoke_and_await_agent(&component, &counter_key, "create_promise", data_value!())
        .await?
        .into_typed::<golem_common::model::PromiseId>()?;
    let running = user
        .invoke_and_await_agent(
            &component,
            &probe_key,
            "trigger_blocked",
            data_value!(name.clone(), promise.clone()),
        )
        .await?
        .into_typed::<String>()?;
    let pending = user
        .invoke_and_await_agent(
            &component,
            &probe_key,
            "trigger_inc_by",
            data_value!(name.clone(), 1u64),
        )
        .await?
        .into_typed::<String>()?;

    // Lifecycle on the remote target
    tokio::time::timeout(HANDLE_START_TIMEOUT, async {
        loop {
            let status =
                probe_answer(&user, &component, &probe_key, "held_status", data_value!()).await?;
            match &status {
                HandleAnswer::Status { status } if status == "Running" || status == "Waiting" => {
                    return Ok::<_, anyhow::Error>(());
                }
                HandleAnswer::Status { status } if status == "Pending" => {
                    tokio::time::sleep(HANDLE_POLL_INTERVAL).await;
                }
                other => panic!("the trigger answers before the target finishes: {other:?}"),
            }
        }
    })
    .await??;
    let refused = probe_answer(&user, &component, &probe_key, "held_cancel", data_value!()).await?;
    assert!(
        matches!(
            refused,
            HandleAnswer::Error {
                error: GuestRpcOutcome::CannotCancelRunning { .. }
            }
        ),
        "{refused:?}"
    );
    let withdrawn = probe_answer(
        &user,
        &component,
        &probe_key,
        "cancel",
        data_value!(pending.clone()),
    )
    .await?;
    assert_eq!(withdrawn, HandleAnswer::Cancel { withdrawn: true });
    let cancelled = probe_answer(
        &user,
        &component,
        &probe_key,
        "await_unit",
        data_value!(pending.clone()),
    )
    .await?;
    assert!(
        matches!(
            cancelled,
            HandleAnswer::Error {
                error: GuestRpcOutcome::Cancelled { .. }
            }
        ),
        "{cancelled:?}"
    );
    let repeated = probe_answer(
        &user,
        &component,
        &probe_key,
        "cancel",
        data_value!(pending.clone()),
    )
    .await?;
    assert_eq!(repeated, HandleAnswer::Cancel { withdrawn: false });

    user.complete_promise(&counter.environment_id, &promise, vec![])
        .await?;
    let awaited = probe_answer(&user, &component, &probe_key, "held_await", data_value!()).await?;
    assert_eq!(awaited, HandleAnswer::Value { value: 7 });
    let completed = probe_answer(
        &user,
        &component,
        &probe_key,
        "status",
        data_value!(running.clone()),
    )
    .await?;
    assert_eq!(
        completed,
        HandleAnswer::Status {
            status: "Completed".to_string()
        }
    );
    let after_completion = probe_answer(
        &user,
        &component,
        &probe_key,
        "cancel",
        data_value!(running.clone()),
    )
    .await?;
    assert_eq!(after_completion, HandleAnswer::Cancel { withdrawn: false });
    assert_eq!(
        user.invoke_and_await_agent(&component, &counter_key, "get_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        7,
        "the withdrawn increment never runs"
    );

    // Failure control: a deleted remote target
    user.delete_worker(&counter).await?;
    for method in ["status", "await_value", "cancel"] {
        let answer = probe_answer(
            &user,
            &component,
            &probe_key,
            method,
            data_value!(running.clone()),
        )
        .await?;
        assert!(
            matches!(
                answer,
                HandleAnswer::Error {
                    error: GuestRpcOutcome::NotFound { .. }
                }
            ),
            "{method} after the remote target is deleted: {answer:?}"
        );
    }
    Ok(())
}

/// A caller that suspends while it awaits a target on another executor is woken through the
/// worker service when the target's result is committed, long before its wake fallback.
#[test]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn suspended_rpc_caller_is_woken_by_a_target_on_another_executor(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    const SUSPENDED_WITHIN: Duration = Duration::from_secs(90);
    const WOKEN_WITHIN: Duration = Duration::from_secs(15);
    // Three polls of a caller that did not register (the default `rpc_poll_after` is 5 s).
    const THREE_POLLS: Duration = Duration::from_secs(15);

    let user = deps.user().await?;
    let (_, environment) = user.app_and_env().await?;
    let component = user
        .component(&environment.id, "golem_it_agent_rpc_rust_release")
        .name("golem-it:agent-rpc-rust")
        .unique()
        .store()
        .await?;
    let routing_table = deps.shard_manager().get_routing_table().await?;
    let (name, caller_key) = cross_executor_caller(
        &user,
        &component,
        &routing_table,
        "CancelTester",
        "RpcBlockingCounter",
        "wake-rpc-waiter-cross",
    )
    .await?;
    let counter_key = agent_key!("RpcBlockingCounter", name.clone());
    let counter = user.start_agent(&component.id, counter_key.clone()).await?;
    let caller = user.start_agent(&component.id, caller_key.clone()).await?;
    assert_ne!(
        routing_table.lookup(&caller.agent_id).unwrap(),
        routing_table.lookup(&counter.agent_id).unwrap(),
        "the caller and the target must belong to distinct executor pods"
    );
    let promise = user
        .invoke_and_await_agent(&component, &counter_key, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let waiting = {
        let user = user.clone();
        let component = component.clone();
        let caller_key = caller_key.clone();
        let input = data_value!(name, promise.clone());
        tokio::spawn(async move {
            user.invoke_and_await_agent(&component, &caller_key, "await_counter", input)
                .await
        })
    };
    user.wait_for_status(&caller, AgentStatus::Suspended, SUSPENDED_WITHIN)
        .await?;
    let suspensions = |oplog: &[PublicOplogEntryWithIndex]| {
        oplog
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Suspend(_)))
            .count()
    };
    tokio::time::sleep(THREE_POLLS).await;
    assert_eq!(
        user.get_worker_metadata(&caller).await?.status,
        AgentStatus::Suspended
    );
    assert_eq!(
        suspensions(&user.get_oplog(&caller, OplogIndex::INITIAL).await?),
        1,
        "a caller registered with its remote target does not poll"
    );

    user.complete_promise(&counter.environment_id, &promise, vec![])
        .await?;
    let value = tokio::time::timeout(WOKEN_WITHIN, waiting)
        .await
        .map_err(|_| anyhow::anyhow!("the remote target did not wake the caller"))???
        .into_typed::<u64>()?;

    assert_eq!(value, 7);
    assert_eq!(
        suspensions(&user.get_oplog(&caller, OplogIndex::INITIAL).await?),
        1,
        "the wake resumes the caller from its one suspension"
    );
    let target_history = user.get_oplog(&counter, OplogIndex::INITIAL).await?;
    assert_eq!(
        target_history
            .iter()
            .filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::AgentInvocationStarted(start)
                    if matches!(&start.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                        if method.method_name == "inc_after_promise")))
            .count(),
        1,
        "the target runs the call once"
    );
    Ok(())
}

#[test]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn generated_rust_client_streaming_rpc_cross_executor(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, environment) = user.app_and_env().await?;
    let component = user
        .component(&environment.id, "golem_it_agent_rpc_rust_release")
        .name("golem-it:agent-rpc-rust")
        .unique()
        .store()
        .await?;
    let routing_table = deps.shard_manager().get_routing_table().await?;
    let (_, caller_agent_id) = cross_executor_caller(
        &user,
        &component,
        &routing_table,
        "StreamingRpcCaller",
        "StreamingRpcTarget",
        "generated-rust-streaming-rpc-cross",
    )
    .await?;

    let result = invoke_agent_session(deps, &component, &caller_agent_id, "run", data_value!())
        .await?
        .map_err(|failure| anyhow::Error::msg(failure.message))?;
    assert_streaming_report(result);

    let producer_error = invoke_agent_session(
        deps,
        &component,
        &caller_agent_id,
        "call_producer_error",
        data_value!(),
    )
    .await?
    .expect_err("producer stream error must fail the invocation session");
    assert_eq!(producer_error.kind(), InvocationFailureKind::Execution);
    assert!(
        producer_error.message.contains("Component trapped")
            || producer_error
                .message
                .contains("value-node index out of range: 0"),
        "unexpected producer error: {producer_error:?}"
    );

    let stream_free_caller_id = agent_key!("StreamingRpcCaller", "stream-free-after-stream-error");
    let first = user
        .invoke_and_await_agent(
            &component,
            &stream_free_caller_id,
            "call_stream_free",
            data_value!(),
        )
        .await?
        .into_typed::<u64>()?;
    let second = user
        .invoke_and_await_agent(
            &component,
            &stream_free_caller_id,
            "call_stream_free",
            data_value!(),
        )
        .await?
        .into_typed::<u64>()?;
    assert_eq!((first, second), (1, 2));
    Ok(())
}

#[test]
#[timeout("8 minutes")]
#[tracing::instrument]
async fn generated_moonbit_client_streaming_rpc_cross_executor(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, environment) = user.app_and_env().await?;
    let component = user
        .component(&environment.id, "golem_it_agent_rpc_moonbit_release")
        .name("golem-it:agent-rpc-moonbit")
        .unique()
        .store()
        .await?;
    let routing_table = deps.shard_manager().get_routing_table().await?;
    let (target_name, caller_agent_id) = cross_executor_caller(
        &user,
        &component,
        &routing_table,
        "MoonbitStreamingRpcCaller",
        "MoonbitStreamingRpcCrossTarget",
        "generated-moonbit-streaming-rpc-cross",
    )
    .await?;

    let report = invoke_agent_session(deps, &component, &caller_agent_id, "run", data_value!())
        .await?
        .map_err(|failure| anyhow::Error::msg(failure.message))?;
    assert_sdk_streaming_report(report, "moonbit", &target_name);

    let after_reader_drop = invoke_agent_session(
        deps,
        &component,
        &caller_agent_id,
        "call_scalar",
        data_value!(),
    )
    .await?
    .map_err(|failure| anyhow::Error::msg(failure.message))?;
    assert_eq!(after_reader_drop, SchemaValue::U64(2));

    let (_, failure_caller) = cross_executor_caller(
        &user,
        &component,
        &routing_table,
        "MoonbitStreamingRpcCaller",
        "MoonbitStreamingRpcCrossTarget",
        "generated-moonbit-producer-failure-cross",
    )
    .await?;
    let failure = invoke_agent_session(
        deps,
        &component,
        &failure_caller,
        "call_producer_failure",
        data_value!(),
    )
    .await?
    .expect_err("remote MoonBit producer failure must fail the caller invocation");
    assert_eq!(failure.kind(), InvocationFailureKind::Execution);
    assert!(
        !failure.message.is_empty(),
        "remote producer failure must retain an execution diagnostic"
    );

    let (_, control_caller) = cross_executor_caller(
        &user,
        &component,
        &routing_table,
        "MoonbitStreamingRpcCaller",
        "MoonbitStreamingRpcCrossTarget",
        "generated-moonbit-after-failure-cross",
    )
    .await?;
    for expected in [1, 2] {
        let value = invoke_agent_session(
            deps,
            &component,
            &control_caller,
            "call_scalar",
            data_value!(),
        )
        .await?
        .map_err(|failure| anyhow::Error::msg(failure.message))?;
        assert_eq!(value, SchemaValue::U64(expected));
    }

    let (cancellation_name, cancellation_caller) = cross_executor_caller(
        &user,
        &component,
        &routing_table,
        "MoonbitStreamingRpcCaller",
        "MoonbitStreamingRpcCrossTarget",
        "generated-moonbit-cancellation-cross",
    )
    .await?;
    let cancellation_target =
        agent_key!("MoonbitStreamingRpcCrossTarget", cancellation_name.clone());
    let producer_cancellation = invoke_agent_session(
        deps,
        &component,
        &cancellation_caller,
        "call_producer_cancellation",
        data_value!(),
    )
    .await?
    .map_err(|failure| anyhow::Error::msg(failure.message))?;
    assert_eq!(
        producer_cancellation,
        SchemaValue::Tuple {
            elements: vec![
                SchemaValue::U32(43),
                SchemaValue::String(format!("pong:{cancellation_name}")),
            ],
        }
    );
    let target_after_cancellation = user
        .invoke_and_await_agent(&component, &cancellation_target, "increment", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(target_after_cancellation, 1);

    let (server_cancellation_name, server_cancellation_caller) = cross_executor_caller(
        &user,
        &component,
        &routing_table,
        "MoonbitStreamingRpcCaller",
        "MoonbitStreamingRpcCrossTarget",
        "generated-moonbit-server-cancellation-cross",
    )
    .await?;
    let server_cancellation = invoke_agent_session(
        deps,
        &component,
        &server_cancellation_caller,
        "call_server_cancellation",
        data_value!(),
    )
    .await?
    .map_err(|failure| anyhow::Error::msg(failure.message))?;
    assert_eq!(
        server_cancellation,
        SchemaValue::Tuple {
            elements: vec![
                SchemaValue::U32(50),
                SchemaValue::Bool(true),
                SchemaValue::String(format!("pong:{server_cancellation_name}")),
            ],
        }
    );
    let generated_after_server_cancellation = invoke_agent_session(
        deps,
        &component,
        &server_cancellation_caller,
        "call_scalar",
        data_value!(),
    )
    .await?
    .map_err(|failure| anyhow::Error::msg(failure.message))?;
    assert_eq!(generated_after_server_cancellation, SchemaValue::U64(1));

    Ok(())
}

#[test]
#[timeout("8 minutes")]
#[tracing::instrument]
async fn generated_go_client_streaming_rpc_cross_executor(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, environment) = user.app_and_env().await?;
    let component = user
        .component(&environment.id, "golem_it_agent_rpc_go")
        .name("golem-it:agent-rpc-go")
        .unique()
        .store()
        .await?;
    let routing_table = deps.shard_manager().get_routing_table().await?;
    let (target_name, caller_agent_id) = cross_executor_caller(
        &user,
        &component,
        &routing_table,
        "GoStreamingRpcCaller",
        "GoStreamingRpcCrossTarget",
        "generated-go-streaming-rpc-cross",
    )
    .await?;

    let report = invoke_agent_session(deps, &component, &caller_agent_id, "run", data_value!())
        .await?
        .map_err(|failure| anyhow::Error::msg(failure.message))?;
    assert_sdk_streaming_report(report, "go", &target_name);

    let after_reader_drop = invoke_agent_session(
        deps,
        &component,
        &caller_agent_id,
        "call_scalar",
        data_value!(),
    )
    .await?
    .map_err(|failure| anyhow::Error::msg(failure.message))?;
    assert_eq!(after_reader_drop, SchemaValue::U64(2));

    let (_, failure_caller) = cross_executor_caller(
        &user,
        &component,
        &routing_table,
        "GoStreamingRpcCaller",
        "GoStreamingRpcCrossTarget",
        "generated-go-producer-failure-cross",
    )
    .await?;
    let failure = invoke_agent_session(
        deps,
        &component,
        &failure_caller,
        "call_producer_failure",
        data_value!(),
    )
    .await?
    .expect_err("remote Go producer failure must fail the caller invocation");
    assert_eq!(failure.kind(), InvocationFailureKind::Execution);
    assert!(
        !failure.message.is_empty(),
        "remote producer failure must retain an execution diagnostic"
    );

    let (_, control_caller) = cross_executor_caller(
        &user,
        &component,
        &routing_table,
        "GoStreamingRpcCaller",
        "GoStreamingRpcCrossTarget",
        "generated-go-after-failure-cross",
    )
    .await?;
    for expected in [1, 2] {
        let value = invoke_agent_session(
            deps,
            &component,
            &control_caller,
            "call_scalar",
            data_value!(),
        )
        .await?
        .map_err(|failure| anyhow::Error::msg(failure.message))?;
        assert_eq!(value, SchemaValue::U64(expected));
    }

    let (cancellation_name, cancellation_caller) = cross_executor_caller(
        &user,
        &component,
        &routing_table,
        "GoStreamingRpcCaller",
        "GoStreamingRpcCrossTarget",
        "generated-go-cancellation-cross",
    )
    .await?;
    let cancellation_target = agent_key!("GoStreamingRpcCrossTarget", cancellation_name.clone());
    let producer_cancellation = invoke_agent_session(
        deps,
        &component,
        &cancellation_caller,
        "call_producer_cancellation",
        data_value!(),
    )
    .await?
    .map_err(|failure| anyhow::Error::msg(failure.message))?;
    assert_eq!(
        producer_cancellation,
        SchemaValue::Tuple {
            elements: vec![
                SchemaValue::U32(43),
                SchemaValue::String(format!("pong:{cancellation_name}")),
            ],
        }
    );
    let target_after_cancellation = user
        .invoke_and_await_agent(&component, &cancellation_target, "increment", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(target_after_cancellation, 1);

    let (server_cancellation_name, server_cancellation_caller) = cross_executor_caller(
        &user,
        &component,
        &routing_table,
        "GoStreamingRpcCaller",
        "GoStreamingRpcCrossTarget",
        "generated-go-server-cancellation-cross",
    )
    .await?;
    let server_cancellation = invoke_agent_session(
        deps,
        &component,
        &server_cancellation_caller,
        "call_server_cancellation",
        data_value!(),
    )
    .await?
    .map_err(|failure| anyhow::Error::msg(failure.message))?;
    assert_eq!(
        server_cancellation,
        SchemaValue::Tuple {
            elements: vec![
                SchemaValue::U32(50),
                SchemaValue::Bool(true),
                SchemaValue::String(format!("pong:{server_cancellation_name}")),
            ],
        }
    );
    let generated_after_server_cancellation = invoke_agent_session(
        deps,
        &component,
        &server_cancellation_caller,
        "call_scalar",
        data_value!(),
    )
    .await?
    .map_err(|failure| anyhow::Error::msg(failure.message))?;
    assert_eq!(generated_after_server_cancellation, SchemaValue::U64(1));

    Ok(())
}

#[test]
#[timeout("8 minutes")]
#[tracing::instrument]
async fn moonbit_direct_guest_abi_streaming_lifecycle(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, environment) = user.app_and_env().await?;
    let component = user
        .component(&environment.id, "golem_it_agent_rpc_moonbit_release")
        .name("golem-it:agent-rpc-moonbit")
        .unique()
        .store()
        .await?;
    let name = format!("moonbit-direct-streaming-{}", uuid::Uuid::new_v4());
    let target_agent_id = agent_key!("MoonbitStreamingRpcTarget", name.clone());
    assert_eq!(
        component
            .metadata
            .agent_types
            .iter()
            .map(|agent| &agent.declaration)
            .find(|agent| agent.type_name == target_agent_id.agent_type)
            .ok_or_else(|| anyhow::anyhow!("MoonBit streaming target metadata is missing"))?
            .mode,
        AgentMode::Ephemeral
    );

    let consume_stream_id = 101;
    let mut consume = TrustedInvocationSession::start(
        deps,
        &component,
        &target_agent_id,
        "consume",
        proto_record_values(vec![proto_stream(consume_stream_id)]),
    )
    .await?;
    for (sequence, value) in [1_u32, 2, 3].into_iter().enumerate() {
        consume
            .send_input_value(consume_stream_id, sequence as u64, SchemaValue::U32(value))
            .await?;
    }
    consume.end_input(consume_stream_id, 3).await?;
    let consume = consume.finish(TrustedInvocationReport::default()).await?;
    assert_eq!(
        decode_proto_value(consume.successful_result()?)?,
        SchemaValue::List {
            elements: vec![
                SchemaValue::U32(1),
                SchemaValue::U32(2),
                SchemaValue::U32(3),
            ],
        }
    );
    assert_eq!(consume.input_acks.get(&consume_stream_id), Some(&4));

    let produce = TrustedInvocationSession::start(
        deps,
        &component,
        &target_agent_id,
        "produce",
        proto_record_values(Vec::new()),
    )
    .await?
    .finish(TrustedInvocationReport::default())
    .await?;
    let produce_stream_id = proto_stream_id(produce.successful_result()?)?;
    assert_eq!(
        produce.decoded_output(produce_stream_id)?,
        vec![
            SchemaValue::U32(3),
            SchemaValue::U32(5),
            SchemaValue::U32(8),
        ]
    );
    assert!(produce.output_ends.contains(&produce_stream_id));
    assert!(produce.output_errors.is_empty());

    let transform_input_id = 102;
    let mut transform = TrustedInvocationSession::start(
        deps,
        &component,
        &target_agent_id,
        "transform",
        proto_record_values(vec![proto_stream(transform_input_id)]),
    )
    .await?;
    for (sequence, value) in [4_u32, 5, 6].into_iter().enumerate() {
        transform
            .send_input_value(transform_input_id, sequence as u64, SchemaValue::U32(value))
            .await?;
    }
    transform.end_input(transform_input_id, 3).await?;
    let transform = transform.finish(TrustedInvocationReport::default()).await?;
    let transform_output_id = proto_stream_id(transform.successful_result()?)?;
    assert_eq!(
        transform.decoded_output(transform_output_id)?,
        vec![
            SchemaValue::U32(104),
            SchemaValue::U32(105),
            SchemaValue::U32(106),
        ]
    );
    assert_eq!(transform.input_acks.get(&transform_input_id), Some(&4));
    assert!(transform.output_ends.contains(&transform_output_id));

    let scalar_and_stream = TrustedInvocationSession::start(
        deps,
        &component,
        &target_agent_id,
        "scalar_and_stream",
        proto_record_values(Vec::new()),
    )
    .await?
    .finish(TrustedInvocationReport::default())
    .await?;
    let scalar_and_stream_result = proto_tuple_elements(scalar_and_stream.successful_result()?)?;
    assert_eq!(scalar_and_stream_result.len(), 2);
    assert_eq!(
        decode_proto_value(&scalar_and_stream_result[0])?,
        SchemaValue::String("moonbit".to_string())
    );
    let scalar_stream_id = proto_stream_id(&scalar_and_stream_result[1])?;
    assert_eq!(
        scalar_and_stream.decoded_output(scalar_stream_id)?,
        vec![
            SchemaValue::U32(13),
            SchemaValue::U32(21),
            SchemaValue::U32(34),
        ]
    );
    assert!(scalar_and_stream.output_ends.contains(&scalar_stream_id));

    let nested_labels_id = 103;
    let nested_values_id = 104;
    let mut nested_input = TrustedInvocationSession::start(
        deps,
        &component,
        &target_agent_id,
        "consume_nested",
        proto_record_values(vec![proto_record_values(vec![
            proto_stream(nested_labels_id),
            proto_stream(nested_values_id),
        ])]),
    )
    .await?;
    for (sequence, label) in ["alpha", "beta", "gamma"].into_iter().enumerate() {
        nested_input
            .send_input_value(
                nested_labels_id,
                sequence as u64,
                SchemaValue::String(label.to_string()),
            )
            .await?;
    }
    nested_input.end_input(nested_labels_id, 3).await?;
    for (sequence, value) in [7_u32, 8, 9].into_iter().enumerate() {
        nested_input
            .send_input_value(nested_values_id, sequence as u64, SchemaValue::U32(value))
            .await?;
    }
    nested_input.end_input(nested_values_id, 3).await?;
    let nested_input = nested_input
        .finish(TrustedInvocationReport::default())
        .await?;
    let nested_input_result = proto_tuple_elements(nested_input.successful_result()?)?;
    assert_eq!(nested_input_result.len(), 2);
    assert_eq!(
        decode_proto_value(&nested_input_result[0])?,
        SchemaValue::List {
            elements: ["alpha", "beta", "gamma"]
                .into_iter()
                .map(|value| SchemaValue::String(value.to_string()))
                .collect(),
        }
    );
    assert_eq!(
        decode_proto_value(&nested_input_result[1])?,
        SchemaValue::List {
            elements: vec![
                SchemaValue::U32(7),
                SchemaValue::U32(8),
                SchemaValue::U32(9),
            ],
        }
    );
    assert_eq!(nested_input.input_acks.get(&nested_labels_id), Some(&4));
    assert_eq!(nested_input.input_acks.get(&nested_values_id), Some(&4));

    let nested_output = TrustedInvocationSession::start(
        deps,
        &component,
        &target_agent_id,
        "produce_nested_items",
        proto_record_values(Vec::new()),
    )
    .await?
    .finish(TrustedInvocationReport::default())
    .await?;
    let nested_outer_id = proto_stream_id(nested_output.successful_result()?)?;
    let nested_items = nested_output
        .outputs
        .get(&nested_outer_id)
        .ok_or_else(|| anyhow::anyhow!("nested output stream returned no items"))?;
    assert_eq!(nested_items.len(), 3);
    for (index, item) in nested_items.iter().enumerate() {
        let fields = proto_record_fields(item)?;
        assert_eq!(fields.len(), 2);
        assert_eq!(
            decode_proto_value(&fields[0])?,
            SchemaValue::String(format!("item-{index}"))
        );
        let child_stream_id = proto_stream_id(&fields[1])?;
        assert_eq!(
            nested_output.decoded_output(child_stream_id)?,
            (0..4)
                .map(|offset| SchemaValue::U32((index * 10 + offset) as u32))
                .collect::<Vec<_>>()
        );
        assert!(nested_output.output_ends.contains(&child_stream_id));
    }
    assert!(nested_output.output_ends.contains(&nested_outer_id));
    assert!(nested_output.output_errors.is_empty());

    let siblings = TrustedInvocationSession::start(
        deps,
        &component,
        &target_agent_id,
        "produce_siblings",
        proto_record_values(Vec::new()),
    )
    .await?
    .finish(TrustedInvocationReport::default())
    .await?;
    let sibling_result = proto_tuple_elements(siblings.successful_result()?)?;
    assert_eq!(sibling_result.len(), 2);
    let first_sibling_id = proto_stream_id(&sibling_result[0])?;
    let second_sibling_id = proto_stream_id(&sibling_result[1])?;
    assert_eq!(
        siblings.decoded_output(first_sibling_id)?,
        (0..192).map(SchemaValue::U32).collect::<Vec<_>>()
    );
    assert_eq!(
        siblings.decoded_output(second_sibling_id)?,
        (1000..1192).map(SchemaValue::U32).collect::<Vec<_>>()
    );
    assert!(siblings.output_ends.contains(&first_sibling_id));
    assert!(siblings.output_ends.contains(&second_sibling_id));

    let forward_input_id = 105;
    let mut forward = TrustedInvocationSession::start(
        deps,
        &component,
        &target_agent_id,
        "forward_unread",
        proto_record_values(vec![proto_stream(forward_input_id)]),
    )
    .await?;
    for (sequence, value) in [200_u32, 201, 202].into_iter().enumerate() {
        forward
            .send_input_value(forward_input_id, sequence as u64, SchemaValue::U32(value))
            .await?;
    }
    forward.end_input(forward_input_id, 3).await?;
    let forward = forward.finish(TrustedInvocationReport::default()).await?;
    let forward_output_id = proto_stream_id(forward.successful_result()?)?;
    assert_eq!(
        forward.decoded_output(forward_output_id)?,
        vec![
            SchemaValue::U32(200),
            SchemaValue::U32(201),
            SchemaValue::U32(202),
        ]
    );
    assert_eq!(forward.input_acks.get(&forward_input_id), Some(&4));
    assert!(forward.output_ends.contains(&forward_output_id));

    let recoverable = TrustedInvocationSession::start(
        deps,
        &component,
        &target_agent_id,
        "produce_recoverable_results",
        proto_record_values(Vec::new()),
    )
    .await?
    .finish(TrustedInvocationReport::default())
    .await?;
    let recoverable_stream_id = proto_stream_id(recoverable.successful_result()?)?;
    assert_eq!(
        recoverable.decoded_output(recoverable_stream_id)?,
        vec![
            SchemaValue::Result(ResultValuePayload::Ok {
                value: Some(Box::new(SchemaValue::U32(1))),
            }),
            SchemaValue::Result(ResultValuePayload::Err {
                value: Some(Box::new(SchemaValue::String("recoverable".to_string()))),
            }),
            SchemaValue::Result(ResultValuePayload::Ok {
                value: Some(Box::new(SchemaValue::U32(2))),
            }),
        ]
    );
    assert!(recoverable.output_ends.contains(&recoverable_stream_id));

    let failed_target = agent_key!("MoonbitStreamingRpcTarget", format!("{name}-failure"));
    let producer_failure = TrustedInvocationSession::start(
        deps,
        &component,
        &failed_target,
        "produce_failure",
        proto_record_values(Vec::new()),
    )
    .await?
    .finish(TrustedInvocationReport::default())
    .await?;
    if let Some(result) = &producer_failure.result {
        let stream_id = proto_stream_id(result)?;
        assert_eq!(
            producer_failure.decoded_output(stream_id)?,
            vec![SchemaValue::U32(41)]
        );
        assert_eq!(producer_failure.output_errors.len(), 1);
        assert!(matches!(
            producer_failure.output_errors[&stream_id].error,
            Some(golem_api_grpc::proto::golem::worker::stream_error::Error::Trapped(_))
        ));
    } else {
        assert!(producer_failure.outputs.is_empty());
        assert!(producer_failure.output_errors.is_empty());
    }
    assert!(producer_failure.output_ends.is_empty());
    assert_eq!(
        producer_failure.failure()?.kind(),
        InvocationFailureKind::Execution
    );
    assert!(
        !producer_failure.failure()?.message.is_empty(),
        "producer failure must retain an execution diagnostic"
    );
    assert_moonbit_target_ping(deps, &component, &target_agent_id, &name).await?;

    let cancellable = TrustedInvocationSession::start(
        deps,
        &component,
        &target_agent_id,
        "produce_cancellable",
        proto_record_values(Vec::new()),
    )
    .await?;
    let mut cancellable = cancellable;
    let mut cancellable_report = TrustedInvocationReport::default();
    let (cancellable_stream_id, cancel_sequence) = loop {
        let response = cancellable
            .receive()
            .await
            .map_err(|error| anyhow::anyhow!("waiting for first cancellable item: {error}"))?;
        let observed = match response.response.as_ref() {
            Some(invocation_response::Response::OutputItem(item)) => {
                Some((item.transport_stream_id, item.producer_sequence + 1))
            }
            _ => None,
        };
        cancellable_report.record(response)?;
        if let Some(observed) = observed {
            break observed;
        }
    };
    assert_eq!(
        cancellable_report.decoded_output(cancellable_stream_id)?,
        vec![SchemaValue::U32(43)]
    );
    cancellable
        .cancel_stream(
            cancellable_stream_id,
            cancel_sequence,
            StreamDirection::Output,
        )
        .await?;
    let cancellable = cancellable
        .finish(cancellable_report)
        .await
        .map_err(|error| anyhow::anyhow!("finishing cancelled stream: {error:#}"))?;
    let result_stream_id = proto_stream_id(cancellable.successful_result()?)?;
    assert_eq!(result_stream_id, cancellable_stream_id);
    assert!(!cancellable.output_ends.contains(&cancellable_stream_id));
    assert!(cancellable.stream_cancels.iter().any(|cancel| {
        cancel.transport_stream_id == cancellable_stream_id
            && cancel.direction() == StreamDirection::Output
            && matches!(
                cancel
                    .outcome
                    .as_ref()
                    .and_then(|outcome| outcome.terminal.as_ref()),
                Some(stream_terminal::Terminal::ConsumerCancelled(_))
            )
    }));
    assert_moonbit_target_ping(deps, &component, &target_agent_id, &name).await?;

    let cancelled_input_id = 106;
    let mut cancelled_input = TrustedInvocationSession::start(
        deps,
        &component,
        &target_agent_id,
        "consume",
        proto_record_values(vec![proto_stream(cancelled_input_id)]),
    )
    .await?;
    cancelled_input
        .send_input_value(cancelled_input_id, 0, SchemaValue::U32(99))
        .await?;
    let mut cancelled_input_report = TrustedInvocationReport::default();
    while cancelled_input_report
        .input_acks
        .get(&cancelled_input_id)
        .copied()
        .unwrap_or_default()
        == 0
    {
        let response = cancelled_input.receive().await?;
        cancelled_input_report.record(response)?;
    }
    cancelled_input
        .cancel_stream(cancelled_input_id, 1, StreamDirection::Input)
        .await?;
    let target: AgentId = cancelled_input
        .acceptance
        .agent_id
        .expect("accepted cancellation target")
        .try_into()
        .map_err(anyhow::Error::msg)?;
    let cancelled_input = cancelled_input.finish(cancelled_input_report).await?;
    assert!(cancelled_input.result.is_none());
    assert_eq!(
        cancelled_input.failure()?.kind(),
        InvocationFailureKind::Execution
    );
    let history = user
        .get_oplog(
            &OwnedAgentId::new(component.environment_id, &target),
            golem_common::model::oplog::OplogIndex::INITIAL,
        )
        .await?;
    assert!(history.iter().any(|entry| {
        use golem_common::model::durable_stream::{
            StreamError, StreamSessionRecord, StreamTerminal,
        };
        use golem_common::model::oplog::PublicOplogEntry;
        use golem_schema::FromSchema;
        matches!(&entry.entry, PublicOplogEntry::StreamSession(session)
            if matches!(StreamSessionRecord::from_value(session.record.value()),
                Ok(StreamSessionRecord::ConsumerTerminal(record))
                    if record.terminal == StreamTerminal::Failed(StreamError::Interrupted(
                        "integration test cancelled the stream".into()))))
    }));

    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn binary_transform_large_chunks(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (_, environment) = user.app_and_env().await?;
    let component = user
        .component(&environment.id, "golem_it_agent_rpc_rust_release")
        .name("golem-it:agent-rpc-rust")
        .unique()
        .store()
        .await?;
    let agent = agent_key!("StreamingRpcTarget", uuid::Uuid::new_v4().to_string());
    let mut session = TrustedInvocationSession::start_with(
        deps,
        &component,
        &agent,
        "transform_binary",
        proto_record_values(vec![proto_stream(101)]),
        false,
    )
    .await?;
    let values = [65536, 17]
        .into_iter()
        .map(|size| {
            SchemaValue::Binary(golem_common::schema::BinaryValuePayload {
                bytes: (0..size).map(|i| (i % 251) as u8).collect(),
                mime_type: None,
            })
        })
        .collect::<Vec<_>>();
    for (sequence, value) in values.iter().enumerate() {
        session
            .send_input_value(101, sequence as u64, value.clone())
            .await?;
    }
    session.end_input(101, 2).await?;
    let report = session.finish(TrustedInvocationReport::default()).await?;
    let output_id = proto_stream_id(report.successful_result()?)?;
    assert_eq!(report.decoded_output(output_id)?, values);
    assert!(report.output_ends.contains(&output_id));
    Ok(())
}

async fn assert_moonbit_target_ping(
    deps: &EnvBasedTestDependencies,
    component: &ComponentDto,
    target_agent_id: &ParsedAgentKey,
    name: &str,
) -> anyhow::Result<()> {
    let ping = TrustedInvocationSession::start(
        deps,
        component,
        target_agent_id,
        "ping",
        proto_record_values(Vec::new()),
    )
    .await?
    .finish(TrustedInvocationReport::default())
    .await?;
    let ping = decode_proto_value(ping.successful_result()?)?;
    assert_eq!(ping, SchemaValue::String(format!("pong:{name}")));
    Ok(())
}

#[test]
#[timeout("4 minutes")]
async fn streaming_rpc_disconnect_resume(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    use golem_common::model::durable_stream::StreamSessionRecord;
    use golem_common::model::oplog::{OplogIndex, PublicAgentInvocation, PublicOplogEntry};
    use golem_common::schema::FromSchema;
    use integration_tests::invocation_session::InvocationSession;
    use std::time::Duration;

    let user = deps.user().await?;
    let (_, environment) = user.app_and_env().await?;
    let component = user
        .component(&environment.id, "golem_it_agent_rpc_rust_release")
        .name("golem-it:agent-rpc-rust")
        .unique()
        .store()
        .await?;
    let agent = agent_key!("StreamingRpcTarget", uuid::Uuid::new_v4().to_string());
    let worker = keyed_agent_id(
        &component,
        agent_type_id(&user, &component, &agent.agent_type).await?,
        &agent,
    )?;
    let checkpoint = InvocationSession::start(
        deps,
        &component,
        &agent,
        "benchmark_output",
        data_value!(16u32, 701u32),
        Duration::from_secs(60),
    )
    .await?
    .disconnect_after(4)
    .await?;
    assert_eq!(checkpoint.item_count(), 4);
    let accepted = checkpoint.acceptance.as_ref().unwrap();
    let key = golem_common::model::InvocationId::from(*accepted.idempotency_key.as_ref().unwrap());
    let epoch = accepted.epoch;
    // A finished producer is also a deterministic detach barrier; do not race Resume against
    // the server observing a socket close, and do not use Takeover to hide that distinction.
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if user
                .get_oplog(&worker, OplogIndex::INITIAL)
                .await?
                .iter()
                .any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::StreamSession(session)
                        if matches!(StreamSessionRecord::from_value(session.record.value()),
                            Ok(StreamSessionRecord::Finished(finished))
                                if *finished.session_key.idempotency_key() == key
                                    && finished.result.is_ok()))
                })
            {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    let report = InvocationSession::resume(
        deps,
        checkpoint,
        PrivateResumeOperation::Resume,
        Duration::from_secs(60),
    )
    .await?
    .finish()
    .await?;
    assert_eq!(report.acceptance.as_ref().unwrap().epoch, epoch + 1);
    assert_eq!(report.outputs.len(), 1);
    let output = report.outputs.values().next().unwrap();
    let values = output
        .values()?
        .into_iter()
        .map(|value| SchemaValue::try_from(value).map_err(anyhow::Error::msg))
        .collect::<anyhow::Result<Vec<_>>>()?;
    assert_eq!(
        values,
        (0..16)
            .map(|index| SchemaValue::U32(701 + 3 * index))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        output
            .items
            .iter()
            .filter(|item| item.epoch == epoch + 1)
            .count(),
        12
    );
    let events = &report.attempts[1];
    assert!(events.sent <= events.accepted.unwrap());
    assert!(events.accepted.unwrap() <= events.result.unwrap());
    assert!(events.result.unwrap() <= events.first_item.unwrap());
    assert!(events.first_item.unwrap() <= events.completed.unwrap());
    let oplog = user.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(oplog.iter().filter(|entry| matches!(&entry.entry,
        PublicOplogEntry::AgentInvocationStarted(start)
            if matches!(&start.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                if method.invocation_id == key)
    )).count(), 1);
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::AgentInvocationFinished(finish)
                    if finish.method_name.as_deref() == Some("benchmark_output")
            ))
            .count(),
        1
    );
    Ok(())
}

#[test]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn public_websocket_invocation_forwards_scalar_and_streaming_sessions(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let (application, environment) = user.app_and_env().await?;
    user.component(&environment.id, "golem_it_agent_rpc_rust_release")
        .name("golem-it:agent-rpc-rust")
        .unique()
        .store()
        .await?;
    let application_name = &application.name.0;
    let environment_name = &environment.name.0;
    let agent_name = format!("public-streaming-{}", uuid::Uuid::new_v4());

    let scalar = run_public_session(
        deps,
        environment.id,
        &user.token,
        public_start(
            application_name,
            environment_name,
            &agent_name,
            "ping",
            native_record([]),
        ),
    )
    .await?;
    assert_eq!(scalar.len(), 4);
    assert!(matches!(
        scalar[0],
        PublicServerMessage::InvocationAccepted { .. }
    ));
    assert!(matches!(
        scalar[1],
        PublicServerMessage::InvocationReady { .. }
    ));
    let PublicServerMessage::InvocationResult {
        mappings, result, ..
    } = &scalar[2]
    else {
        anyhow::bail!("scalar public invocation did not return a result")
    };
    let PublicInvocationResult::Value { value, .. } = result.as_ref() else {
        anyhow::bail!("scalar public invocation did not return a value")
    };
    assert!(mappings.is_empty());
    assert_eq!(value, &serde_json::json!({"kind": "u64", "value": "42"}));
    assert!(matches!(
        scalar[3],
        PublicServerMessage::InvocationFinished {
            outcome: PublicInvocationOutcome::Success,
            ..
        }
    ));

    let PublicServerMessage::InvocationAccepted { agent_id, .. } = scalar[0] else {
        unreachable!()
    };
    let mut by_id = public_start(
        application_name,
        environment_name,
        &agent_name,
        "ping",
        native_record([]),
    );
    if let PublicClientMessage::InvocationStart { selector, .. } = &mut by_id {
        selector.target = golem_common::model::invocation_session_public::PublicAgentTarget::Id {
            agent_id,
            expected_fingerprint: None,
        };
    }
    let existing = run_public_session(deps, environment.id, &user.token, by_id.clone()).await?;
    assert!(matches!(
        existing[2],
        PublicServerMessage::InvocationResult { .. }
    ));
    let missing_key = agent_key!("StreamingRpcTarget", format!("{agent_name}-missing"));
    let missing_key =
        golem_common::model::agent::AgentKey::new(missing_key.agent_type, missing_key.parameters)?;
    let missing = AgentId::keyed(environment.id, agent_id.type_id().unwrap(), &missing_key);
    if let PublicClientMessage::InvocationStart { selector, .. } = &mut by_id {
        selector.target = golem_common::model::invocation_session_public::PublicAgentTarget::Id {
            agent_id: missing,
            expected_fingerprint: None,
        };
    }
    let rejected = run_public_session(deps, environment.id, &user.token, by_id).await?;
    assert!(matches!(
        &rejected[..],
        [PublicServerMessage::InvocationRejected {
            code: PublicErrorCode::NotFound,
            ..
        }]
    ));
    let worker_service = deps.worker_service();
    let metadata = reqwest::Client::new()
        .get(format!(
            "http://{}:{}/v1/runtime/envs/{}/agents/{missing}",
            worker_service.http_host(),
            worker_service.http_port(),
            environment.id,
        ))
        .bearer_auth(user.token.secret())
        .send()
        .await?;
    assert_eq!(
        metadata.status(),
        reqwest::StatusCode::NOT_FOUND,
        "an ID session must not create an agent"
    );

    let produced = run_public_session(
        deps,
        environment.id,
        &user.token,
        public_start(
            application_name,
            environment_name,
            &agent_name,
            "produce",
            native_record([serde_json::json!({
                "kind": "list",
                "value": {"elements": [native_u32(3), native_u32(5), native_u32(8)]}
            })]),
        ),
    )
    .await?;
    assert_eq!(produced.len(), 8);
    assert!(matches!(
        produced[1],
        PublicServerMessage::InvocationReady { .. }
    ));
    let PublicServerMessage::InvocationResult {
        mappings, result, ..
    } = &produced[2]
    else {
        anyhow::bail!("streaming public invocation did not return an initial result")
    };
    let PublicInvocationResult::Value { value, .. } = result.as_ref() else {
        anyhow::bail!("streaming public invocation did not return a value")
    };
    let [output_mapping] = mappings.as_slice() else {
        anyhow::bail!("streaming result did not expose exactly one output stream")
    };
    assert_eq!(output_mapping.direction, PublicStreamDirection::Output);
    assert_eq!(
        value,
        &native_stream(serde_json::json!({
            "streamToken": output_mapping.stream_token.clone()
        }))
    );
    let items = produced[3..6]
        .iter()
        .enumerate()
        .map(|(expected_sequence, response)| match response {
            PublicServerMessage::OutputStreamItem {
                channel,
                sequence,
                value,
                ..
            } => {
                assert_eq!(*channel, output_mapping.channel);
                assert_eq!(*sequence, DecimalU64(expected_sequence as u64));
                value.clone()
            }
            other => panic!("expected output item, got {other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(items, vec![native_u32(3), native_u32(5), native_u32(8)]);
    assert!(matches!(
        produced[6],
        PublicServerMessage::StreamEnd {
            channel,
            direction: PublicStreamDirection::Output,
            outcome: PublicStreamOutcome::Finished,
            sequence: DecimalU64(3),
            ..
        } if channel == output_mapping.channel
    ));
    assert!(matches!(
        produced[7],
        PublicServerMessage::InvocationFinished {
            outcome: PublicInvocationOutcome::Success,
            ..
        }
    ));

    let input_reference = uuid::Uuid::new_v4();
    let start = public_start(
        application_name,
        environment_name,
        &agent_name,
        "consume",
        native_record([native_stream(serde_json::json!({
            "provisionalRef": input_reference
        }))]),
    );
    let mut socket =
        connect_public_invocation_socket(deps, environment.id, Some(&user.token)).await?;
    send_public_request(&mut socket, &start).await?;
    let accepted = receive_public_stream_readiness(&mut socket).await?;
    let input_channel = match accepted {
        PublicServerMessage::InvocationAccepted { mappings, .. }
        | PublicServerMessage::InvocationReady { mappings, .. } => mappings
            .iter()
            .find(|mapping| mapping.provisional_ref == Some(input_reference))
            .map(|mapping| mapping.channel)
            .ok_or_else(|| anyhow::anyhow!("acceptance omitted the input stream mapping"))?,
        other => anyhow::bail!("streaming input was not accepted: {other:?}"),
    };

    for (sequence, value) in [13_u32, 21].into_iter().enumerate() {
        let request = PublicClientMessage::InputStreamItem {
            channel: input_channel,
            sequence: DecimalU64(sequence as u64),
            value: native_u32(value),
            version: INVOCATION_SESSION_VERSION,
        };
        send_public_request(&mut socket, &request).await?;
        let ack = receive_public_response(&mut socket).await?;
        assert!(matches!(
            ack,
            PublicServerMessage::InputStreamAck {
                channel,
                highest_contiguous_sequence,
                terminal: false,
                ..
            } if channel == input_channel
                && highest_contiguous_sequence == DecimalU64(sequence as u64 + 1)
        ));
    }
    let end = PublicClientMessage::StreamEnd {
        channel: input_channel,
        direction: PublicStreamDirection::Input,
        outcome: PublicStreamOutcome::Finished,
        sequence: DecimalU64(2),
        version: INVOCATION_SESSION_VERSION,
    };
    send_public_request(&mut socket, &end).await?;
    let mut consumed = None;
    loop {
        let response = receive_public_response(&mut socket).await?;
        match response {
            PublicServerMessage::InputStreamAck {
                channel,
                highest_contiguous_sequence: DecimalU64(2),
                terminal: true,
                ..
            } => assert_eq!(channel, input_channel),
            PublicServerMessage::InvocationResult { result, .. } => {
                if let PublicInvocationResult::Value { value, .. } = *result {
                    consumed = Some(value);
                }
            }
            PublicServerMessage::InvocationFinished {
                outcome: PublicInvocationOutcome::Success,
                ..
            } => break,
            PublicServerMessage::InvocationRejected { code, message, .. } => {
                anyhow::bail!("streaming input was rejected ({code:?}): {message}")
            }
            _ => {}
        }
    }
    assert_eq!(
        consumed,
        Some(serde_json::json!({
            "kind": "list",
            "value": {"elements": [native_u32(13), native_u32(21)]}
        }))
    );

    let blocked_reference = uuid::Uuid::new_v4();
    let blocked = public_start(
        application_name,
        environment_name,
        &agent_name,
        "consume",
        native_record([native_stream(serde_json::json!({
            "provisionalRef": blocked_reference
        }))]),
    );
    let mut blocked_socket =
        connect_public_invocation_socket(deps, environment.id, Some(&user.token)).await?;
    send_public_request(&mut blocked_socket, &blocked).await?;
    let accepted = receive_public_stream_readiness(&mut blocked_socket).await?;
    let (blocked_session_token, blocked_channel) = match accepted {
        PublicServerMessage::InvocationAccepted {
            mappings,
            session_token,
            ..
        }
        | PublicServerMessage::InvocationReady {
            mappings,
            session_token,
            ..
        } => {
            let channel = mappings
                .iter()
                .find(|mapping| mapping.provisional_ref == Some(blocked_reference))
                .map(|mapping| mapping.channel)
                .ok_or_else(|| anyhow::anyhow!("blocked input mapping was omitted"))?;
            (session_token, channel)
        }
        other => anyhow::bail!("blocked public invocation was not accepted: {other:?}"),
    };
    blocked_socket.close(None).await?;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(message) = blocked_socket.next().await {
            match message {
                Ok(Message::Close(_)) | Err(_) => return Ok::<_, anyhow::Error>(()),
                Ok(_) => {}
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("blocked invocation close handshake timed out"))??;
    drop(blocked_socket);

    resume_public_input_with_end(
        deps,
        environment.id,
        &user.token,
        blocked_session_token,
        blocked_channel,
    )
    .await?;

    let subsequent = run_public_session(
        deps,
        environment.id,
        &user.token,
        public_start(
            application_name,
            environment_name,
            &agent_name,
            "ping",
            native_record([]),
        ),
    )
    .await?;
    assert!(subsequent.iter().any(|response| matches!(
        response,
        PublicServerMessage::InvocationFinished {
            outcome: PublicInvocationOutcome::Success,
            ..
        }
    )));

    let capability_reference = uuid::Uuid::new_v4();
    let mut capability_socket =
        connect_public_invocation_socket(deps, environment.id, Some(&user.token)).await?;
    send_public_request(
        &mut capability_socket,
        &public_start(
            application_name,
            environment_name,
            &agent_name,
            "consume",
            native_record([native_stream(serde_json::json!({
                "provisionalRef": capability_reference
            }))]),
        ),
    )
    .await?;
    let accepted = receive_public_stream_readiness(&mut capability_socket).await?;
    let (capability_session_token, capability_channel) = match accepted {
        PublicServerMessage::InvocationAccepted {
            mappings,
            session_token,
            ..
        }
        | PublicServerMessage::InvocationReady {
            mappings,
            session_token,
            ..
        } => {
            let channel = mappings
                .iter()
                .find(|mapping| mapping.provisional_ref == Some(capability_reference))
                .map(|mapping| mapping.channel)
                .ok_or_else(|| anyhow::anyhow!("capability input mapping was omitted"))?;
            (session_token, channel)
        }
        other => anyhow::bail!("capability invocation was not accepted: {other:?}"),
    };
    send_public_request(
        &mut capability_socket,
        &PublicClientMessage::InputStreamItem {
            channel: capability_channel,
            sequence: DecimalU64(0),
            value: serde_json::json!({"kind": "secret", "value": {"token": "forged"}}),
            version: INVOCATION_SESSION_VERSION,
        },
    )
    .await?;
    let close = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match capability_socket.next().await {
                Some(Ok(Message::Close(close))) => break Ok(close),
                Some(Ok(_)) => {}
                Some(Err(error)) => break Err(anyhow::Error::from(error)),
                None => anyhow::bail!("capability injection ended without a protocol close"),
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("capability injection did not close the public session"))??;
    assert!(matches!(
        close.map(|frame| frame.code),
        Some(tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Protocol)
    ));
    drop(capability_socket);

    resume_public_input_with_end(
        deps,
        environment.id,
        &user.token,
        capability_session_token,
        capability_channel,
    )
    .await?;
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        run_public_session(
            deps,
            environment.id,
            &user.token,
            public_start(
                application_name,
                environment_name,
                &agent_name,
                "ping",
                native_record([]),
            ),
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("resumed capability rejection did not finish"))??;
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn public_websocket_invocation_enforces_auth_frames_and_rejections(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let environment_id = EnvironmentId(uuid::Uuid::new_v4());
    let missing_auth = connect_public_invocation_socket(deps, environment_id, None)
        .await
        .expect_err("missing authentication must reject the WebSocket upgrade");
    assert!(matches!(
        missing_auth,
        WebSocketError::Http(response) if response.status().as_u16() == 401
    ));

    let invalid_token = TokenSecret::trusted("not-a-valid-token".to_string());
    let invalid_auth = connect_public_invocation_socket(deps, environment_id, Some(&invalid_token))
        .await
        .expect_err("invalid authentication must reject the WebSocket upgrade");
    assert!(matches!(
        invalid_auth,
        WebSocketError::Http(response) if response.status().as_u16() == 401
    ));

    let user = deps.user().await?;
    for subprotocol in [None, Some("unsupported.invocation.v1")] {
        let error = connect_public_invocation_socket_with_subprotocol(
            deps,
            environment_id,
            Some(&user.token),
            subprotocol,
        )
        .await
        .expect_err("missing or unsupported subprotocol must reject the WebSocket upgrade");
        assert!(matches!(
            error,
            WebSocketError::Http(response) if response.status().as_u16() == 400
        ));
    }

    for invalid_message in [
        Message::Text("not json".into()),
        Message::Binary(vec![0x0a, 0x00].into()),
    ] {
        let mut socket =
            connect_public_invocation_socket(deps, environment_id, Some(&user.token)).await?;
        socket.send(invalid_message).await?;
        let Some(Ok(Message::Close(Some(close)))) = socket.next().await else {
            anyhow::bail!("invalid public frame did not receive a close response")
        };
        assert!(matches!(
            close.code,
            tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Unsupported
                | tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Protocol
        ));
    }

    let rejected = run_public_session(
        deps,
        environment_id,
        &user.token,
        public_start(
            "application-that-does-not-exist",
            "environment-that-does-not-exist",
            "missing-agent",
            "ping",
            native_record([]),
        ),
    )
    .await?;
    assert_eq!(rejected.len(), 1);
    let PublicServerMessage::InvocationRejected { code, message, .. } = &rejected[0] else {
        anyhow::bail!("unresolved public selector did not produce invocation-rejected")
    };
    assert_eq!(
        *code,
        PublicErrorCode::NotFound,
        "unexpected public rejection: {message}"
    );
    Ok(())
}

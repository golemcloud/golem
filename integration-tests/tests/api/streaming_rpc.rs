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
use golem_api_grpc::proto::golem::worker::v1::worker_service_client::WorkerServiceClient;
use golem_api_grpc::proto::golem::worker::{
    AgentInvocationMode, InvocationAccepted, InvocationFailure, InvocationFailureKind,
    InvocationFreshnessDisposition, InvocationRejectionReason, InvocationRequest,
    InvocationResponse, InvocationSessionResult, ResumeAttach as PrivateResumeAttach,
    ResumeOperation as PrivateResumeOperation, StreamDirection, StreamEnd,
    StreamError as ProtoStreamError, invocation_response, invocation_session_completion,
    invocation_session_result, stream_error, stream_terminal,
};
use golem_client::model::ComponentDto;
use golem_common::base_model::durable_stream::{
    AttachmentId, StreamError, StreamSessionRecord, StreamTerminal, StreamTerminalAuthor,
    StreamTerminalOrigin,
};
use golem_common::model::agent::{
    AgentKey, AgentMode, AgentTypeName, OwnedAgentId, ParsedAgentKey,
};
use golem_common::model::application::Application;
use golem_common::model::auth::TokenSecret;
use golem_common::model::caller::Caller;
use golem_common::model::environment::{Environment, EnvironmentId};
use golem_common::model::invocation_session_public::{
    DecimalU64, INVOCATION_SESSION_VERSION, InvocationSelector, PublicAgentTarget,
    PublicClientMessage, PublicErrorCode, PublicInvocationOutcome, PublicInvocationResult,
    PublicResumeOperation, PublicServerMessage, PublicStreamDirection, PublicStreamOutcome,
};
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{
    AgentId, AgentStatus, IdempotencyKey, InvocationId, PromiseId, RoutingTable,
};
use golem_common::schema::{
    BinaryValuePayload, FromSchema, IntoSchema, SchemaValue, TypedSchemaValue,
    try_into_typed_schema_value,
};
use golem_common::{agent_key, data_value};
use golem_schema::proto::golem::common::Uuid as ProtoUuid;
use golem_schema::proto::golem::schema::{
    RecordValue, SchemaValue as ProtoSchemaValue, SchemaValueStreamReference,
    schema_value as proto_value,
};
use golem_service_base::model::auth::AuthCtx;
use golem_test_framework::config::dsl_impl::TestUserContext;
use golem_test_framework::config::{EnvBasedTestDependencies, TestDependencies};
use golem_test_framework::dsl::invocation_error::InvocationError;
use golem_test_framework::dsl::invocation_session::{
    InvocationSession, InvocationSessionResultExt, SessionTerminal, key_target,
};
use golem_test_framework::dsl::{SETTLE_TIMEOUT, TestDsl, TestDslExtended, schema_value};
use golem_test_framework::oplog::OplogView;
use integration_tests::agents::{agent_type_id, cross_executor_agents, keyed_agent_id};
use integration_tests::invocation_session::ReattachingSession;
use integration_tests::public_session::PublicInvocationSocket;
use integration_tests::rpc::RpcCallOutcome;
use test_r::{inherit_test_dep, tag, test, timeout};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as WebSocketError, Message};

use std::collections::{HashMap, HashSet};
use std::time::Duration;

inherit_test_dep!(EnvBasedTestDependencies);
inherit_test_dep!(
    #[tagged_as("postgres")]
    EnvBasedTestDependencies
);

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
            target: PublicAgentTarget::Key {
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
    let mut socket = PublicInvocationSocket::connect(deps, environment_id, Some(token)).await?;
    socket.send(&resume).await?;
    let resumed = socket.receive_stream_readiness().await?;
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
    socket.send(&end).await?;
    loop {
        let response = socket.receive().await?;
        if matches!(response, PublicServerMessage::InvocationFinished { .. }) {
            break;
        }
    }
    Ok(())
}

async fn invoke_agent_session(
    deps: &EnvBasedTestDependencies,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    method_name: &str,
    params: TypedSchemaValue,
) -> anyhow::Result<Result<SchemaValue, InvocationFailure>> {
    let user = deps.admin().await;
    let start = user
        .invocation(component, method_name)
        .target(key_target(agent_id)?)
        .input(params)?
        .allow_streams()
        .fresh_attempt()
        .with_component_id()
        .build()?;
    let outcome = user.open_session(start).await?.collect().await?;
    // A result frame must carry a method result whatever the terminal is.
    let value = outcome
        .result
        .map(|result| {
            result
                .method_result()
                .map_err(|_| anyhow::anyhow!("invocation session returned no method result"))
        })
        .transpose()?;
    match outcome.terminal {
        SessionTerminal::Succeeded => {
            let value = value
                .ok_or_else(|| anyhow::anyhow!("invocation session ended without a result"))?;
            Ok(Ok(value))
        }
        SessionTerminal::Failed(InvocationError::Failed { failure, .. }) => Ok(Err(failure)),
        SessionTerminal::Rejected(InvocationError::Rejected { rejected, .. }) => {
            anyhow::bail!("invocation session was rejected: {}", rejected.error)
        }
        other => anyhow::bail!("unexpected invocation session terminal: {other:?}"),
    }
}

/// How long a trusted streaming session may wait for its next response.
const TRUSTED_PROGRESS_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a completed trusted streaming session may take to close its endpoint.
const TRUSTED_CLOSE_TIMEOUT: Duration = Duration::from_secs(10);
/// The details of a stream that a test cancels.
const STREAM_CANCELLATION_DETAILS: &str = "integration test cancelled the stream";
/// How long the failure test waits for the producer terminal while the caller holds at its gate.
const PRODUCER_READY_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the failure test waits for the caller invocation after it opens the gate.
const CALLER_FINISH_TIMEOUT: Duration = Duration::from_secs(90);
/// How long a test waits for the producer of a detached session to finish before it resumes it.
const RESUME_BARRIER_TIMEOUT: Duration = Duration::from_secs(60);
/// The deadline of each attempt of a reattaching session.
const SESSION_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a test waits for the close of a public WebSocket.
const SOCKET_CLOSE_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the failure test reads the caller and target oplogs again.
const PRODUCER_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// A streaming session through the worker service that keeps the frames the RPC could not send,
/// bounds the wait for each response, and records what it read into a
/// [`TrustedInvocationReport`].
struct TrustedInvocationSession {
    method_name: String,
    session: InvocationSession,
    /// The acceptance, or for a queued invocation, its readiness.
    acceptance: InvocationAccepted,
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

    /// Starts an ephemeral invocation as [`Self::start`] does and reads it to completion.
    async fn run(
        deps: &EnvBasedTestDependencies,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        method_name: &str,
        input: ProtoSchemaValue,
    ) -> anyhow::Result<TrustedInvocationReport> {
        Self::start(deps, component, agent_id, method_name, input)
            .await?
            .finish(TrustedInvocationReport::default())
            .await
    }

    /// An ephemeral invocation runs on an instance of its own, whose ID derives from the
    /// invocation's owner key, and the executor creates it from the constructor.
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

    /// Starts an invocation as [`Self::start_with`] does. With `schedule`, the invocation is
    /// scheduled at the deadline, with the given immediate caller.
    async fn start_with_schedule(
        deps: &EnvBasedTestDependencies,
        component: &ComponentDto,
        agent_id: &ParsedAgentKey,
        method_name: &str,
        input: ProtoSchemaValue,
        ephemeral: bool,
        schedule: Option<(Caller, golem_common::model::Timestamp)>,
    ) -> anyhow::Result<Self> {
        let user = deps.admin().await;
        let mut start = user
            .invocation(component, method_name)
            .input_value(input)
            .allow_streams()
            .with_request_key()
            .fresh_attempt()
            .with_component_id();
        start = if ephemeral {
            let type_id = agent_type_id(&user, component, &agent_id.agent_type).await?;
            start
                .on_key(agent_id)
                .agent_type_id(type_id)
                .freshness(InvocationFreshnessDisposition::KnownFresh)
        } else {
            start.target(key_target(agent_id)?)
        };
        let scheduled = schedule.is_some();
        let schedule_at = match schedule {
            Some((caller, deadline)) => {
                start = start.caller(caller).mode(AgentInvocationMode::Schedule);
                Some(deadline.into())
            }
            None => None,
        };
        let mut start = start.build()?;
        start.schedule_at = schedule_at;
        anyhow::ensure!(
            !ephemeral || start.constructor.is_some(),
            "{} is not an ephemeral agent type",
            agent_id.agent_type
        );
        let mut session = user.open_session(start).await?;
        session.keep_unsent_frames();
        let mut session = Self {
            method_name: method_name.to_string(),
            session,
            acceptance: InvocationAccepted::default(),
        };
        let accepted = match session.receive().await?.response {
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

    fn is_complete(&self) -> bool {
        self.session.is_complete()
    }

    async fn receive(&mut self) -> anyhow::Result<InvocationResponse> {
        tokio::time::timeout(TRUSTED_PROGRESS_TIMEOUT, self.session.message())
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "trusted invocation session for {} made no progress for 30 seconds",
                    self.method_name
                )
            })??
            .ok_or_else(|| {
                anyhow::anyhow!("trusted invocation response ended before protocol completion")
            })
    }

    /// The durable stream ID of transport stream `transport_stream_id`. Fails when the session
    /// announced none, because every stream frame must carry it.
    fn stream_identity(&self, transport_stream_id: u64) -> anyhow::Result<ProtoUuid> {
        self.session
            .stream_mapping(transport_stream_id)
            .ok()
            .and_then(|mapping| mapping.handle.as_ref())
            .and_then(|handle| handle.stream_id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "stream {transport_stream_id} has no durable invocation-session mapping"
                )
            })
    }

    async fn send_input_value(
        &mut self,
        transport_stream_id: u64,
        sequence: u64,
        value: SchemaValue,
    ) -> anyhow::Result<()> {
        self.stream_identity(transport_stream_id)?;
        self.session
            .send_input(transport_stream_id, sequence, value)
            .await
    }

    /// Sends `values` as the items 0.. of the input stream, then the end of the stream.
    async fn send_items(
        &mut self,
        transport_stream_id: u64,
        values: impl IntoIterator<Item = SchemaValue>,
    ) -> anyhow::Result<()> {
        let mut count = 0;
        for value in values {
            self.send_input_value(transport_stream_id, count, value)
                .await?;
            count += 1;
        }
        self.end_input(transport_stream_id, count).await
    }

    async fn end_input(&mut self, transport_stream_id: u64, sequence: u64) -> anyhow::Result<()> {
        self.stream_identity(transport_stream_id)?;
        self.session
            .finish_input(transport_stream_id, sequence)
            .await
    }

    async fn cancel_stream(
        &mut self,
        transport_stream_id: u64,
        producer_sequence: u64,
        direction: StreamDirection,
    ) -> anyhow::Result<()> {
        let durable_stream_id = self.stream_identity(transport_stream_id)?;
        if direction == StreamDirection::Output {
            self.session
                .cancel_output(
                    transport_stream_id,
                    Some(durable_stream_id),
                    STREAM_CANCELLATION_DETAILS,
                )
                .await
        } else {
            self.session
                .end_input(
                    transport_stream_id,
                    producer_sequence,
                    StreamTerminal::Failed(StreamError::Interrupted(
                        STREAM_CANCELLATION_DETAILS.to_string(),
                    )),
                )
                .await
        }
    }

    async fn finish(
        mut self,
        mut report: TrustedInvocationReport,
    ) -> anyhow::Result<TrustedInvocationReport> {
        while !self.is_complete() {
            let response = self.receive().await.map_err(|error| {
                let error = error.context(format!(
                    "received result={}, output streams={}, stream cancellations={}",
                    report.result.is_some(),
                    report.outputs.len(),
                    report.stream_cancels.len()
                ));
                if self.session.unsent_frames().is_empty() {
                    error
                } else {
                    error.context(format!(
                        "the request channel closed before these frames were sent: {:#?}",
                        self.session.unsent_frames()
                    ))
                }
            })?;
            report.record(response)?;
        }
        report.unsent_requests = self.session.take_unsent_frames();
        let trailing = tokio::time::timeout(TRUSTED_CLOSE_TIMEOUT, self.session.message())
            .await
            .map_err(|_| {
                anyhow::anyhow!("completed trusted invocation did not close its endpoint")
            })?;
        if let Some(trailing) = trailing? {
            anyhow::bail!("trusted invocation emitted a frame after completion: {trailing:?}");
        }
        Ok(report)
    }
}

#[derive(Default)]
struct TrustedInvocationReport {
    result: Option<ProtoSchemaValue>,
    outputs: HashMap<u64, Vec<ProtoSchemaValue>>,
    output_ends: HashSet<u64>,
    output_errors: HashMap<u64, ProtoStreamError>,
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
            InvocationSessionResult {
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
        value: Some(proto_value::Value::RecordValue(RecordValue { fields })),
    }
}

fn proto_stream(stream_id: u64) -> ProtoSchemaValue {
    ProtoSchemaValue {
        value: Some(proto_value::Value::StreamReference(
            SchemaValueStreamReference { stream_id },
        )),
    }
}

fn proto_stream_id(value: &ProtoSchemaValue) -> anyhow::Result<u64> {
    match value.value.as_ref() {
        Some(proto_value::Value::StreamReference(stream)) => Ok(stream.stream_id),
        other => anyhow::bail!("expected a stream reference, got {other:?}"),
    }
}

fn proto_record_fields(value: &ProtoSchemaValue) -> anyhow::Result<&[ProtoSchemaValue]> {
    match value.value.as_ref() {
        Some(proto_value::Value::RecordValue(record)) => Ok(&record.fields),
        other => anyhow::bail!("expected a record value, got {other:?}"),
    }
}

fn proto_tuple_elements(value: &ProtoSchemaValue) -> anyhow::Result<&[ProtoSchemaValue]> {
    match value.value.as_ref() {
        Some(proto_value::Value::TupleValue(tuple)) => Ok(&tuple.elements),
        other => anyhow::bail!("expected a tuple value, got {other:?}"),
    }
}

fn decode_proto_value(value: &ProtoSchemaValue) -> anyhow::Result<SchemaValue> {
    value.clone().try_into().map_err(anyhow::Error::msg)
}

type User = TestUserContext<EnvBasedTestDependencies>;

/// The test component that a streaming RPC test deploys.
#[derive(Clone, Copy, Debug)]
enum RpcFixture {
    Rust,
    Moonbit,
    Go,
}

impl RpcFixture {
    fn wasm_name(self) -> &'static str {
        match self {
            RpcFixture::Rust => "golem_it_agent_rpc_rust_release",
            RpcFixture::Moonbit => "golem_it_agent_rpc_moonbit_release",
            RpcFixture::Go => "golem_it_agent_rpc_go",
        }
    }

    fn package_name(self) -> &'static str {
        match self {
            RpcFixture::Rust => "golem-it:agent-rpc-rust",
            RpcFixture::Moonbit => "golem-it:agent-rpc-moonbit",
            RpcFixture::Go => "golem-it:agent-rpc-go",
        }
    }
}

/// A new application and environment with a unique copy of a fixture's component.
struct RpcDeployment {
    application: Application,
    environment: Environment,
    component: ComponentDto,
}

async fn rpc_component(user: &User, fixture: RpcFixture) -> anyhow::Result<RpcDeployment> {
    let (application, environment) = user.app_and_env().await?;
    let component = user
        .component(&environment.id, fixture.wasm_name())
        .name(fixture.package_name())
        .unique()
        .store()
        .await?;
    Ok(RpcDeployment {
        application,
        environment,
        component,
    })
}

/// The result of `StreamingRpcCaller.run`, in the field order of the guest record.
#[derive(IntoSchema)]
struct StreamingReport {
    input_only: Vec<u32>,
    output_only: Vec<u32>,
    simultaneous: Vec<u32>,
    nested_labels: Vec<String>,
    nested_values: Vec<u32>,
    nested_item_labels: Vec<String>,
    nested_item_values: Vec<Vec<u32>>,
    first_sibling: Vec<String>,
    second_sibling: Vec<u32>,
    after_consumer_drop: u64,
}

fn assert_streaming_report(value: SchemaValue) {
    let expected = schema_value(&StreamingReport {
        input_only: vec![1, 2, 3],
        output_only: vec![4, 5, 6],
        simultaneous: vec![70, 80, 90],
        nested_labels: ["left", "right"].map(String::from).to_vec(),
        nested_values: vec![10, 11],
        nested_item_labels: ["first", "second"].map(String::from).to_vec(),
        nested_item_values: vec![vec![1, 2], vec![3, 4, 5]],
        first_sibling: ["a", "b"].map(String::from).to_vec(),
        second_sibling: (0..64).collect(),
        after_consumer_drop: 42,
    });
    assert_eq!(value, expected);
}

/// The result of the `run` method of the generated SDK callers, in the field order of the
/// guest record.
#[derive(IntoSchema)]
struct SdkStreamingReport {
    consumed: Vec<u32>,
    produced: Vec<u32>,
    transformed: Vec<u32>,
    scalar_label: String,
    scalar_values: Vec<u32>,
    nested_labels: Vec<String>,
    nested_values: Vec<u32>,
    nested_item_labels: Vec<String>,
    nested_item_values: Vec<Vec<u32>>,
    first_sibling: Vec<u32>,
    second_sibling: Vec<u32>,
    forwarded: Vec<u32>,
    recoverable: Vec<Result<u32, String>>,
    early_value: u32,
    ping: String,
    increment: u64,
}

fn assert_sdk_streaming_report(value: SchemaValue, scalar_label: &str, target_name: &str) {
    let expected = schema_value(&SdkStreamingReport {
        consumed: vec![1, 2, 3],
        produced: vec![3, 5, 8],
        transformed: vec![104, 105, 106],
        scalar_label: scalar_label.to_string(),
        scalar_values: vec![13, 21, 34],
        nested_labels: ["alpha", "beta", "gamma"].map(String::from).to_vec(),
        nested_values: vec![7, 8, 9],
        nested_item_labels: ["item-0", "item-1", "item-2"].map(String::from).to_vec(),
        nested_item_values: (0..3)
            .map(|index| (index * 10..index * 10 + 4).collect())
            .collect(),
        first_sibling: (0..192).collect(),
        second_sibling: (1000..1192).collect(),
        forwarded: (2000..2192).collect(),
        recoverable: vec![Ok(1), Err("recoverable".to_string()), Ok(2)],
        early_value: 0,
        ping: format!("pong:{target_name}"),
        increment: 1,
    });
    assert_eq!(value, expected);
}

#[test]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn grpc_invocation_session_rejects_resume_of_a_missing_agent(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    grpc_invocation_session_rejects_missing_agent(deps, PrivateResumeOperation::Resume).await
}

#[test]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn grpc_invocation_session_rejects_takeover_of_a_missing_agent(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    grpc_invocation_session_rejects_missing_agent(deps, PrivateResumeOperation::Takeover).await
}

/// The resume endpoint answers a `ResumeAttach` of an agent that does not exist with one
/// not-found rejection, and then ends the session.
async fn grpc_invocation_session_rejects_missing_agent(
    deps: &EnvBasedTestDependencies,
    operation: PrivateResumeOperation,
) -> anyhow::Result<()> {
    let environment_id = EnvironmentId(uuid::Uuid::new_v4());
    let agent_id = AgentId::from_parts(1, uuid::Uuid::new_v4().as_u128() >> 38);
    let user = deps.admin().await;

    let idempotency_key = InvocationId(uuid::Uuid::new_v4());
    let resume = PrivateResumeAttach {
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
        caller: Some(Caller::anonymous().into()),
    };
    let mut session = user.resume_session(resume).await?;
    session.close_requests();
    let response = session
        .message()
        .await?
        .ok_or_else(|| anyhow::anyhow!("resume endpoint returned no response"))?;
    let rejected = match response.response {
        Some(invocation_response::Response::Rejected(rejected)) => rejected,
        other => anyhow::bail!("resume endpoint returned an unexpected response: {other:?}"),
    };

    // The rejection names the missing agent.
    assert_eq!(
        rejected.reason,
        InvocationRejectionReason::NotFound as i32,
        "resume endpoint returned an unexpected rejection: {rejected:?}"
    );
    assert_eq!(rejected.error, format!("Worker not found: {agent_id}"));

    // The endpoint ends the session after the rejection.
    assert!(session.message().await?.is_none());
    assert!(session.is_complete());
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
    let component = rpc_component(&user, RpcFixture::Rust).await?.component;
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
    session
        .send_items(input_id, std::iter::repeat_n(SchemaValue::U32(1), 64))
        .await?;
    let report = session.finish(TrustedInvocationReport::default()).await?;

    // The invocation completes with the guest's result.
    let result = report
        .successful_result()
        .map_err(|error| anyhow::anyhow!("{error}; failure: {:?}", report.failure()))?;
    assert_eq!(decode_proto_value(result)?, SchemaValue::U64(42));

    // Only the dropped input is cancelled.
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
    let component = rpc_component(&user, RpcFixture::Rust).await?.component;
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
        if session.is_complete() {
            anyhow::bail!("invocation completed before cancelling its dropped durable input");
        }
    }

    session
        .send_items(input_id, std::iter::repeat_n(SchemaValue::U32(1), 64))
        .await?;
    let report = session.finish(report).await?;

    // The invocation completes with the guest's result.
    let result = report
        .successful_result()
        .map_err(|error| anyhow::anyhow!("{error}; failure: {:?}", report.failure()))?;
    assert_eq!(decode_proto_value(result)?, SchemaValue::U64(42));

    // Only the dropped input is cancelled.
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

/// Whether the caller crashes while it waits at its terminal-read gate, and whether the target
/// is deleted before the gate opens, so that the caller loses the source of the stream.
#[derive(Clone, Copy, Debug)]
struct FailureCase {
    crash: bool,
    lose_source: bool,
}

#[test]
#[tag(db_postgres)]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn streaming_rpc_failure_retains_callee_terminal_without_crash(
    #[tagged_as("postgres")] deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    streaming_rpc_failure_retains_callee_terminal(
        deps,
        FailureCase {
            crash: false,
            lose_source: false,
        },
    )
    .await
}

#[test]
#[tag(db_postgres)]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn streaming_rpc_failure_retains_callee_terminal_after_caller_crash(
    #[tagged_as("postgres")] deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    streaming_rpc_failure_retains_callee_terminal(
        deps,
        FailureCase {
            crash: true,
            lose_source: false,
        },
    )
    .await
}

#[test]
#[tag(db_postgres)]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn streaming_rpc_failure_retains_callee_terminal_after_caller_crash_and_source_loss(
    #[tagged_as("postgres")] deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    streaming_rpc_failure_retains_callee_terminal(
        deps,
        FailureCase {
            crash: true,
            lose_source: true,
        },
    )
    .await
}

async fn streaming_rpc_failure_retains_callee_terminal(
    deps: &EnvBasedTestDependencies,
    case: FailureCase,
) -> anyhow::Result<()> {
    let FailureCase { crash, lose_source } = case;
    let user = deps.user().await?;
    let component = rpc_component(&user, RpcFixture::Rust).await?.component;
    let routing = deps.shard_manager().get_routing_table().await?;
    let agents = cross_executor_agents(&user, &component, &routing, |index| {
        let name = format!("terminal-recovery-{crash}-{lose_source}-{index}");
        (
            agent_key!("StreamingRpcCaller", name.clone()),
            agent_key!("StreamingRpcTarget", name),
        )
    })
    .await?;
    let caller_key = agents.caller;
    let caller = agents.caller_id;
    let target = agents.target_id;

    let gate = user
        .invoke_and_await_agent(&component, &caller_key, "create_input_gate", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let key = IdempotencyKey::fresh();
    let invocation = user.invoke_and_await_agent_with_key(
        &component,
        &caller_key,
        &key,
        "call_producer_error_after_gate",
        data_value!(gate.clone()),
    );
    tokio::pin!(invocation);
    let producer_ready = tokio::time::timeout(PRODUCER_READY_TIMEOUT, async {
        loop {
            let caller_history = user.get_oplog(&caller, OplogIndex::INITIAL).await?;
            let observed = caller_history.stream_session_records()?;
            if observed
                .iter()
                .any(|(_, record)| matches!(record, StreamSessionRecord::ConsumerItemValue(_)))
            {
                let target_history = user.get_oplog(&target, OplogIndex::INITIAL).await?;
                let terminals = target_history.stream_terminal_records()?;
                if terminals.is_empty() {
                    tokio::time::sleep(PRODUCER_POLL_INTERVAL).await;
                    continue;
                }
                // The gate holds the caller before its terminal read, while the target
                // retains the guest's failure of the source as its only producer terminal.
                assert!(
                    !observed.iter().any(|(_, record)| matches!(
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
                        try_into_typed_schema_value(&73u32)?,
                    )))
                );
                return Ok::<_, anyhow::Error>(terminals);
            }
            tokio::time::sleep(PRODUCER_POLL_INTERVAL).await;
        }
    });
    let before = tokio::select! {
        result = &mut invocation => {
            anyhow::bail!("caller completed before its terminal-read gate: {result:?}");
        }
        before = producer_ready => before??,
    };

    // The target ran its producer once.
    let target_history = user.get_oplog(&target, OplogIndex::INITIAL).await?;
    assert_eq!(target_history.method_starts("produce_error").len(), 1);

    // Deleting the target makes the caller record one loss of the source at the offset of the
    // producer terminal, for its first read.
    let source_loss = if lose_source {
        user.delete_worker(&target).await?;
        let history = user.get_oplog(&caller, OplogIndex::INITIAL).await?;
        let losses = history
            .stream_session_records()?
            .into_iter()
            .filter_map(|(oplog_index, record)| match record {
                StreamSessionRecord::SourceUnavailable(record) => Some((oplog_index, record)),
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
            &caller_key,
            &key,
            "call_producer_error_after_gate",
            data_value!(gate.clone()),
        ));
    }
    user.complete_promise(&component.environment_id, &gate, vec![])
        .await?;
    let failure = tokio::time::timeout(CALLER_FINISH_TIMEOUT, invocation)
        .await?
        .expect_err("failed producer reached the reader as EOF");

    // The caller fails with the producer's failure, or with the loss of the source.
    let diagnostic = if lose_source {
        "durable stream source unavailable"
    } else {
        "U32(73)"
    };
    // The caller's error carries no typed worker error, so the check reads its text.
    assert!(format!("{failure:#}").contains(diagnostic), "{failure:?}");

    // The caller consumed one terminal: the retained producer terminal, or a protocol
    // interruption at the same offset after the loss of the source.
    let caller_history = user.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let consumed = caller_history
        .stream_session_records()?
        .into_iter()
        .filter_map(|(_, record)| match record {
            StreamSessionRecord::ConsumerTerminal(terminal) => Some(terminal),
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

    // The caller ran its invocation once, also across the crash.
    assert_eq!(
        caller_history
            .method_starts("call_producer_error_after_gate")
            .len(),
        1
    );

    // The recorded loss of the source, or the target's producer terminal, did not change.
    if let Some(before_loss) = source_loss {
        let after_loss = caller_history
            .stream_session_records()?
            .into_iter()
            .filter_map(|(oplog_index, record)| match record {
                StreamSessionRecord::SourceUnavailable(record) => Some((oplog_index, record)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(after_loss, before_loss);
    } else {
        let target_history = user.get_oplog(&target, OplogIndex::INITIAL).await?;
        assert_eq!(target_history.stream_terminal_records()?, before);
    }
    Ok(())
}

#[test]
#[tag(db_postgres)]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn internal_invocation_handle_scheduled_rpc_cross_executor(
    #[tagged_as("postgres")] deps: &EnvBasedTestDependencies,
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
    let agents = cross_executor_agents(&user, &component, &routing_table, |index| {
        let name = format!("internal-invocation-handle-cross-{index}");
        (
            agent_key!("StreamingRpcCaller", name.clone()),
            agent_key!("StreamingRpcTarget", name),
        )
    })
    .await?;
    let name = format!("internal-invocation-handle-cross-{}", agents.index);
    let caller_key = agents.caller;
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
        ancestors: None,
        known_contract_digests: Vec::new(),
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

/// The answer of one handle operation of the `HandleProbe` fixture agent.
#[derive(Debug, Clone, PartialEq, FromSchema)]
enum HandleAnswer {
    Status { status: String },
    Value { value: u64 },
    Unit,
    Cancel { cancelled: bool },
    Error { error: RpcCallOutcome },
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
/// handles there: the trigger returns while the target runs, a running invocation records a
/// cancel request, a pending one is withdrawn and awaits as cancelled, the running one delivers
/// its result and completes, and after the target is deleted the handle is not found.
#[test]
#[tag(db_postgres)]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn guest_invocation_handles_reach_a_target_on_another_executor(
    #[tagged_as("postgres")] deps: &EnvBasedTestDependencies,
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
    let agents = cross_executor_agents(&user, &component, &routing_table, |index| {
        let name = format!("guest-handle-cross-{index}");
        (
            agent_key!("HandleProbe", name.clone()),
            agent_key!("RpcBlockingCounter", name),
        )
    })
    .await?;
    let name = format!("guest-handle-cross-{}", agents.index);
    let probe_key = agents.caller;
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
    for _ in 0..2 {
        let requested =
            probe_answer(&user, &component, &probe_key, "held_cancel", data_value!()).await?;
        assert_eq!(requested, HandleAnswer::Cancel { cancelled: true });
    }
    let withdrawn = probe_answer(
        &user,
        &component,
        &probe_key,
        "cancel",
        data_value!(pending.clone()),
    )
    .await?;
    assert_eq!(withdrawn, HandleAnswer::Cancel { cancelled: true });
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
                error: RpcCallOutcome::Cancelled { .. }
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
    assert_eq!(repeated, HandleAnswer::Cancel { cancelled: false });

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
    assert_eq!(after_completion, HandleAnswer::Cancel { cancelled: false });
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
                    error: RpcCallOutcome::NotFound { .. }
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
#[tag(db_postgres)]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn suspended_rpc_caller_is_woken_by_a_target_on_another_executor(
    #[tagged_as("postgres")] deps: &EnvBasedTestDependencies,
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
    let agents = cross_executor_agents(&user, &component, &routing_table, |index| {
        let name = format!("wake-rpc-waiter-cross-{index}");
        (
            agent_key!("CancelTester", name.clone()),
            agent_key!("RpcBlockingCounter", name),
        )
    })
    .await?;
    let name = format!("wake-rpc-waiter-cross-{}", agents.index);
    let caller_key = agents.caller;
    let counter_key = agents.target;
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

/// A guest drops an awaited call to a target that another executor owns, while the target runs
/// it: the target receives the cancel request once, honours it and stops before its second
/// addition.
#[test]
#[tag(db_postgres)]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn a_dropped_call_cancels_its_running_target_on_another_executor(
    #[tagged_as("postgres")] deps: &EnvBasedTestDependencies,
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
    let agents = cross_executor_agents(&user, &component, &routing_table, |index| {
        let name = format!("dropped-call-cross-{index}");
        (
            agent_key!("CancelTester", name.clone()),
            agent_key!("RpcBlockingCounter", name),
        )
    })
    .await?;
    let name = format!("dropped-call-cross-{}", agents.index);
    let caller_key = agents.caller;
    let counter_key = agents.target;
    let caller = user.start_agent(&component.id, caller_key.clone()).await?;
    let counter = user.start_agent(&component.id, counter_key.clone()).await?;
    let promise = user
        .invoke_and_await_agent(&component, &counter_key, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let drop_after = user
        .invoke_and_await_agent(&component, &caller_key, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;

    user.invoke_agent(
        &component,
        &caller_key,
        "drop_cooperative_call_when_released",
        data_value!(name.clone(), promise, 4u64, drop_after.clone()),
    )
    .await?;
    wait_for_public_entry(&user, &counter, |entry| {
        starts_method(entry, "add_unless_cancelled")
    })
    .await?;
    user.complete_promise(&caller.environment_id, &drop_after, vec![1])
        .await?;

    wait_for_public_entry(&user, &counter, |entry| {
        matches!(entry, PublicOplogEntry::AgentInvocationFailed(_))
    })
    .await?;
    let requests = user
        .get_oplog(&counter, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::InvocationCancelRequested(_)))
        .count();
    assert_eq!(requests, 1, "the target records one cancel request");
    assert_eq!(
        user.invoke_and_await_agent(&component, &counter_key, "get_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        4,
        "the target stopped before its second addition"
    );
    Ok(())
}

/// Whether `entry` starts an invocation of `method`.
fn starts_method(entry: &PublicOplogEntry, method: &str) -> bool {
    matches!(
        entry,
        PublicOplogEntry::AgentInvocationStarted(parameters)
            if matches!(
                &parameters.invocation,
                PublicAgentInvocation::AgentMethodInvocation(invocation)
                    if invocation.method_name == method
            )
    )
}

async fn wait_for_public_entry(
    user: &TestUserContext<EnvBasedTestDependencies>,
    agent: &OwnedAgentId,
    matches: impl Fn(&PublicOplogEntry) -> bool,
) -> anyhow::Result<()> {
    tokio::time::timeout(HANDLE_START_TIMEOUT, async {
        loop {
            let oplog = user.get_oplog(agent, OplogIndex::INITIAL).await?;
            if oplog.iter().any(|entry| matches(&entry.entry)) {
                return anyhow::Ok(());
            }
            tokio::time::sleep(HANDLE_POLL_INTERVAL).await;
        }
    })
    .await?
}

#[test]
#[tag(db_postgres)]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn generated_rust_client_streaming_rpc_cross_executor(
    #[tagged_as("postgres")] deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let component = rpc_component(&user, RpcFixture::Rust).await?.component;
    let routing_table = deps.shard_manager().get_routing_table().await?;
    let caller_agent_id = cross_executor_agents(&user, &component, &routing_table, |index| {
        let name = format!("generated-rust-streaming-rpc-cross-{index}");
        (
            agent_key!("StreamingRpcCaller", name.clone()),
            agent_key!("StreamingRpcTarget", name),
        )
    })
    .await?
    .caller;

    // The generated client streams every shape through RPC.
    let result = invoke_agent_session(deps, &component, &caller_agent_id, "run", data_value!())
        .await?
        .map_err(|failure| anyhow::Error::msg(failure.message))?;
    assert_streaming_report(result);

    // A producer stream error fails the invocation session.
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

    // A caller without streams keeps its state across invocations.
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

/// A generated client SDK whose caller agents call target agents on another executor through
/// streaming RPC.
struct GeneratedSdk {
    fixture: RpcFixture,
    caller_type: &'static str,
    target_type: &'static str,
    /// The SDK's part of the agent names, and the scalar label of its streaming report.
    label: &'static str,
    /// The SDK's name in assertion messages.
    language: &'static str,
}

/// The deployed component of a generated SDK and the routing table that places its agents.
struct SdkDeployment<'a> {
    deps: &'a EnvBasedTestDependencies,
    user: User,
    component: ComponentDto,
    routing_table: RoutingTable,
    sdk: GeneratedSdk,
}

/// A caller and a target of a generated SDK on different executors, both with the name
/// `generated-{label}-{phase}-cross-{index}`.
struct SdkAgents {
    name: String,
    caller: ParsedAgentKey,
    target: ParsedAgentKey,
}

async fn sdk_agents(deployment: &SdkDeployment<'_>, phase: &str) -> anyhow::Result<SdkAgents> {
    let sdk = &deployment.sdk;
    let prefix = format!("generated-{}-{phase}-cross", sdk.label);
    let agents = cross_executor_agents(
        &deployment.user,
        &deployment.component,
        &deployment.routing_table,
        |index| {
            let name = format!("{prefix}-{index}");
            (
                agent_key!(sdk.caller_type, name.clone()),
                agent_key!(sdk.target_type, name),
            )
        },
    )
    .await?;
    Ok(SdkAgents {
        name: format!("{prefix}-{}", agents.index),
        caller: agents.caller,
        target: agents.target,
    })
}

#[test]
#[tag(db_postgres)]
#[timeout("8 minutes")]
#[tracing::instrument]
async fn generated_moonbit_client_streaming_rpc_cross_executor(
    #[tagged_as("postgres")] deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    generated_client_streaming_rpc(
        deps,
        GeneratedSdk {
            fixture: RpcFixture::Moonbit,
            caller_type: "MoonbitStreamingRpcCaller",
            target_type: "MoonbitStreamingRpcCrossTarget",
            label: "moonbit",
            language: "MoonBit",
        },
    )
    .await
}

#[test]
#[tag(db_postgres)]
#[timeout("8 minutes")]
#[tracing::instrument]
async fn generated_go_client_streaming_rpc_cross_executor(
    #[tagged_as("postgres")] deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    generated_client_streaming_rpc(
        deps,
        GeneratedSdk {
            fixture: RpcFixture::Go,
            caller_type: "GoStreamingRpcCaller",
            target_type: "GoStreamingRpcCrossTarget",
            label: "go",
            language: "Go",
        },
    )
    .await
}

async fn generated_client_streaming_rpc(
    deps: &EnvBasedTestDependencies,
    sdk: GeneratedSdk,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let component = rpc_component(&user, sdk.fixture).await?.component;
    let routing_table = deps.shard_manager().get_routing_table().await?;
    let deployment = SdkDeployment {
        deps,
        user,
        component,
        routing_table,
        sdk,
    };
    sdk_check_report(&deployment).await?;
    sdk_check_producer_failure(&deployment).await?;
    sdk_check_scalar_after_failure(&deployment).await?;
    sdk_check_producer_cancellation(&deployment).await?;
    sdk_check_server_cancellation(&deployment).await?;
    Ok(())
}

/// The generated client streams every shape through RPC, and the caller answers a scalar call
/// after it dropped a reader.
async fn sdk_check_report(deployment: &SdkDeployment<'_>) -> anyhow::Result<()> {
    let agents = sdk_agents(deployment, "streaming-rpc").await?;
    let report = invoke_agent_session(
        deployment.deps,
        &deployment.component,
        &agents.caller,
        "run",
        data_value!(),
    )
    .await?
    .map_err(|failure| anyhow::Error::msg(failure.message))?;
    assert_sdk_streaming_report(report, deployment.sdk.label, &agents.name);

    let after_reader_drop = invoke_agent_session(
        deployment.deps,
        &deployment.component,
        &agents.caller,
        "call_scalar",
        data_value!(),
    )
    .await?
    .map_err(|failure| anyhow::Error::msg(failure.message))?;
    assert_eq!(after_reader_drop, SchemaValue::U64(2));
    Ok(())
}

/// A failure of the remote producer fails the caller invocation with a diagnostic.
async fn sdk_check_producer_failure(deployment: &SdkDeployment<'_>) -> anyhow::Result<()> {
    let agents = sdk_agents(deployment, "producer-failure").await?;
    let failure = invoke_agent_session(
        deployment.deps,
        &deployment.component,
        &agents.caller,
        "call_producer_failure",
        data_value!(),
    )
    .await?
    .expect_err(&format!(
        "remote {} producer failure must fail the caller invocation",
        deployment.sdk.language
    ));
    assert_eq!(failure.kind(), InvocationFailureKind::Execution);
    assert!(
        !failure.message.is_empty(),
        "remote producer failure must retain an execution diagnostic"
    );
    Ok(())
}

/// A caller keeps its scalar state across invocations after another caller's producer failed.
async fn sdk_check_scalar_after_failure(deployment: &SdkDeployment<'_>) -> anyhow::Result<()> {
    let agents = sdk_agents(deployment, "after-failure").await?;
    for expected in [1, 2] {
        let value = invoke_agent_session(
            deployment.deps,
            &deployment.component,
            &agents.caller,
            "call_scalar",
            data_value!(),
        )
        .await?
        .map_err(|failure| anyhow::Error::msg(failure.message))?;
        assert_eq!(value, SchemaValue::U64(expected));
    }
    Ok(())
}

/// The caller cancels the remote producer and still gets the target's answer, and the target
/// serves its next invocation.
async fn sdk_check_producer_cancellation(deployment: &SdkDeployment<'_>) -> anyhow::Result<()> {
    let agents = sdk_agents(deployment, "cancellation").await?;
    let producer_cancellation = invoke_agent_session(
        deployment.deps,
        &deployment.component,
        &agents.caller,
        "call_producer_cancellation",
        data_value!(),
    )
    .await?
    .map_err(|failure| anyhow::Error::msg(failure.message))?;
    let expected = schema_value(&(43u32, format!("pong:{}", agents.name)));
    assert_eq!(producer_cancellation, expected);

    let target_after_cancellation = deployment
        .user
        .invoke_and_await_agent(
            &deployment.component,
            &agents.target,
            "increment",
            data_value!(),
        )
        .await?
        .into_typed::<u64>()?;
    assert_eq!(target_after_cancellation, 1);
    Ok(())
}

/// `call_server_cancellation` returns the caller's view of the cancellation, and the caller
/// serves its next scalar call.
async fn sdk_check_server_cancellation(deployment: &SdkDeployment<'_>) -> anyhow::Result<()> {
    let agents = sdk_agents(deployment, "server-cancellation").await?;
    let server_cancellation = invoke_agent_session(
        deployment.deps,
        &deployment.component,
        &agents.caller,
        "call_server_cancellation",
        data_value!(),
    )
    .await?
    .map_err(|failure| anyhow::Error::msg(failure.message))?;
    let expected = schema_value(&(50u32, true, format!("pong:{}", agents.name)));
    assert_eq!(server_cancellation, expected);

    let generated_after_server_cancellation = invoke_agent_session(
        deployment.deps,
        &deployment.component,
        &agents.caller,
        "call_scalar",
        data_value!(),
    )
    .await?
    .map_err(|failure| anyhow::Error::msg(failure.message))?;
    assert_eq!(generated_after_server_cancellation, SchemaValue::U64(1));
    Ok(())
}

/// The ephemeral MoonBit streaming target that the direct guest ABI test invokes.
struct DirectTarget {
    component: ComponentDto,
    name: String,
    agent: ParsedAgentKey,
}

#[test]
#[timeout("8 minutes")]
#[tracing::instrument]
async fn moonbit_direct_guest_abi_streaming_lifecycle(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let component = rpc_component(&user, RpcFixture::Moonbit).await?.component;
    let name = format!("moonbit-direct-streaming-{}", uuid::Uuid::new_v4());
    let agent = agent_key!("MoonbitStreamingRpcTarget", name.clone());
    assert_eq!(
        component
            .metadata
            .agent_types
            .iter()
            .map(|agent| &agent.declaration)
            .find(|declaration| declaration.type_name == agent.agent_type)
            .ok_or_else(|| anyhow::anyhow!("MoonBit streaming target metadata is missing"))?
            .mode,
        AgentMode::Ephemeral
    );
    let target = DirectTarget {
        component,
        name,
        agent,
    };

    check_consume(deps, &target).await?;
    check_produce(deps, &target).await?;
    check_transform(deps, &target).await?;
    check_scalar_and_stream(deps, &target).await?;
    check_consume_nested(deps, &target).await?;
    check_produce_nested_items(deps, &target).await?;
    check_produce_siblings(deps, &target).await?;
    check_forward_unread(deps, &target).await?;
    check_produce_recoverable_results(deps, &target).await?;
    check_produce_failure(deps, &target).await?;
    check_produce_cancellable(deps, &target).await?;
    check_cancelled_input(deps, &user, &target).await?;
    Ok(())
}

/// `consume` returns every input item, and the executor acknowledges each item and the end.
async fn check_consume(
    deps: &EnvBasedTestDependencies,
    target: &DirectTarget,
) -> anyhow::Result<()> {
    let consume_stream_id = 101;
    let mut consume = TrustedInvocationSession::start(
        deps,
        &target.component,
        &target.agent,
        "consume",
        proto_record_values(vec![proto_stream(consume_stream_id)]),
    )
    .await?;
    consume
        .send_items(consume_stream_id, [1_u32, 2, 3].map(SchemaValue::U32))
        .await?;
    let consume = consume.finish(TrustedInvocationReport::default()).await?;
    let expected = schema_value(&vec![1_u32, 2, 3]);
    assert_eq!(decode_proto_value(consume.successful_result()?)?, expected);
    assert_eq!(consume.input_acks.get(&consume_stream_id), Some(&4));
    Ok(())
}

/// `produce` returns an output stream that delivers its items and ends without an error.
async fn check_produce(
    deps: &EnvBasedTestDependencies,
    target: &DirectTarget,
) -> anyhow::Result<()> {
    let produce = TrustedInvocationSession::run(
        deps,
        &target.component,
        &target.agent,
        "produce",
        proto_record_values(Vec::new()),
    )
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
    Ok(())
}

/// `transform` maps each input item to an output item, acknowledges the input and ends the
/// output.
async fn check_transform(
    deps: &EnvBasedTestDependencies,
    target: &DirectTarget,
) -> anyhow::Result<()> {
    let transform_input_id = 102;
    let mut transform = TrustedInvocationSession::start(
        deps,
        &target.component,
        &target.agent,
        "transform",
        proto_record_values(vec![proto_stream(transform_input_id)]),
    )
    .await?;
    transform
        .send_items(transform_input_id, [4_u32, 5, 6].map(SchemaValue::U32))
        .await?;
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
    Ok(())
}

/// `scalar_and_stream` returns a scalar next to an output stream.
async fn check_scalar_and_stream(
    deps: &EnvBasedTestDependencies,
    target: &DirectTarget,
) -> anyhow::Result<()> {
    let scalar_and_stream = TrustedInvocationSession::run(
        deps,
        &target.component,
        &target.agent,
        "scalar_and_stream",
        proto_record_values(Vec::new()),
    )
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
    Ok(())
}

/// `consume_nested` reads two input streams nested in a record argument.
async fn check_consume_nested(
    deps: &EnvBasedTestDependencies,
    target: &DirectTarget,
) -> anyhow::Result<()> {
    let nested_labels_id = 103;
    let nested_values_id = 104;
    let mut nested_input = TrustedInvocationSession::start(
        deps,
        &target.component,
        &target.agent,
        "consume_nested",
        proto_record_values(vec![proto_record_values(vec![
            proto_stream(nested_labels_id),
            proto_stream(nested_values_id),
        ])]),
    )
    .await?;
    nested_input
        .send_items(
            nested_labels_id,
            ["alpha", "beta", "gamma"].map(|label| SchemaValue::String(label.to_string())),
        )
        .await?;
    nested_input
        .send_items(nested_values_id, [7_u32, 8, 9].map(SchemaValue::U32))
        .await?;
    let nested_input = nested_input
        .finish(TrustedInvocationReport::default())
        .await?;
    let nested_input_result = proto_tuple_elements(nested_input.successful_result()?)?;
    assert_eq!(nested_input_result.len(), 2);
    let expected_labels = schema_value(&["alpha", "beta", "gamma"].map(String::from).to_vec());
    assert_eq!(
        decode_proto_value(&nested_input_result[0])?,
        expected_labels
    );
    let expected_values = schema_value(&vec![7_u32, 8, 9]);
    assert_eq!(
        decode_proto_value(&nested_input_result[1])?,
        expected_values
    );
    assert_eq!(nested_input.input_acks.get(&nested_labels_id), Some(&4));
    assert_eq!(nested_input.input_acks.get(&nested_values_id), Some(&4));
    Ok(())
}

/// `produce_nested_items` returns an output stream whose items each carry a child output
/// stream, and every stream ends.
async fn check_produce_nested_items(
    deps: &EnvBasedTestDependencies,
    target: &DirectTarget,
) -> anyhow::Result<()> {
    let nested_output = TrustedInvocationSession::run(
        deps,
        &target.component,
        &target.agent,
        "produce_nested_items",
        proto_record_values(Vec::new()),
    )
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
    Ok(())
}

/// `produce_siblings` returns two output streams that deliver their items independently.
async fn check_produce_siblings(
    deps: &EnvBasedTestDependencies,
    target: &DirectTarget,
) -> anyhow::Result<()> {
    let siblings = TrustedInvocationSession::run(
        deps,
        &target.component,
        &target.agent,
        "produce_siblings",
        proto_record_values(Vec::new()),
    )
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
    Ok(())
}

/// `forward_unread` returns its unread input stream as its output.
async fn check_forward_unread(
    deps: &EnvBasedTestDependencies,
    target: &DirectTarget,
) -> anyhow::Result<()> {
    let forward_input_id = 105;
    let mut forward = TrustedInvocationSession::start(
        deps,
        &target.component,
        &target.agent,
        "forward_unread",
        proto_record_values(vec![proto_stream(forward_input_id)]),
    )
    .await?;
    forward
        .send_items(forward_input_id, [200_u32, 201, 202].map(SchemaValue::U32))
        .await?;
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
    Ok(())
}

/// `produce_recoverable_results` delivers error items as values, without failing the stream.
async fn check_produce_recoverable_results(
    deps: &EnvBasedTestDependencies,
    target: &DirectTarget,
) -> anyhow::Result<()> {
    let recoverable = TrustedInvocationSession::run(
        deps,
        &target.component,
        &target.agent,
        "produce_recoverable_results",
        proto_record_values(Vec::new()),
    )
    .await?;
    let recoverable_stream_id = proto_stream_id(recoverable.successful_result()?)?;
    let expected = [Ok(1_u32), Err("recoverable".to_string()), Ok(2)]
        .iter()
        .map(schema_value)
        .collect::<Vec<_>>();
    assert_eq!(recoverable.decoded_output(recoverable_stream_id)?, expected);
    assert!(recoverable.output_ends.contains(&recoverable_stream_id));
    Ok(())
}

/// A trap in `produce_failure` fails the invocation with a diagnostic, fails its output stream
/// when the result was sent, and leaves the target agent able to serve the next call.
async fn check_produce_failure(
    deps: &EnvBasedTestDependencies,
    target: &DirectTarget,
) -> anyhow::Result<()> {
    let failed_target = agent_key!(
        "MoonbitStreamingRpcTarget",
        format!("{}-failure", target.name)
    );
    let producer_failure = TrustedInvocationSession::run(
        deps,
        &target.component,
        &failed_target,
        "produce_failure",
        proto_record_values(Vec::new()),
    )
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
            Some(stream_error::Error::Trapped(_))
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
    assert_moonbit_target_ping(deps, &target.component, &target.agent, &target.name).await?;
    Ok(())
}

/// The client cancels the output of `produce_cancellable` after its first item; the invocation
/// still succeeds, the output ends with a consumer cancellation, and the target serves the next
/// call.
async fn check_produce_cancellable(
    deps: &EnvBasedTestDependencies,
    target: &DirectTarget,
) -> anyhow::Result<()> {
    let mut cancellable = TrustedInvocationSession::start(
        deps,
        &target.component,
        &target.agent,
        "produce_cancellable",
        proto_record_values(Vec::new()),
    )
    .await?;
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
    assert_moonbit_target_ping(deps, &target.component, &target.agent, &target.name).await?;
    Ok(())
}

/// The client cancels the input of `consume` after its first acknowledged item; the invocation
/// fails without a result, and the agent's oplog records the cancellation as the consumer
/// terminal of the input.
async fn check_cancelled_input(
    deps: &EnvBasedTestDependencies,
    user: &User,
    target: &DirectTarget,
) -> anyhow::Result<()> {
    let cancelled_input_id = 106;
    let mut cancelled_input = TrustedInvocationSession::start(
        deps,
        &target.component,
        &target.agent,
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
    let cancelled_agent: AgentId = cancelled_input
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
            &OwnedAgentId::new(target.component.environment_id, &cancelled_agent),
            OplogIndex::INITIAL,
        )
        .await?;
    assert!(
        history
            .stream_session_records()?
            .iter()
            .any(|(_, record)| matches!(record,
                StreamSessionRecord::ConsumerTerminal(terminal)
                    if terminal.terminal == StreamTerminal::Failed(StreamError::Interrupted(
                        "integration test cancelled the stream".into()))))
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn binary_transform_large_chunks(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let component = rpc_component(&user, RpcFixture::Rust).await?.component;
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
            SchemaValue::Binary(BinaryValuePayload {
                bytes: (0..size).map(|i| (i % 251) as u8).collect(),
                mime_type: None,
            })
        })
        .collect::<Vec<_>>();
    session.send_items(101, values.clone()).await?;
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
    let ping = TrustedInvocationSession::run(
        deps,
        component,
        target_agent_id,
        "ping",
        proto_record_values(Vec::new()),
    )
    .await?;
    let ping = decode_proto_value(ping.successful_result()?)?;
    assert_eq!(ping, SchemaValue::String(format!("pong:{name}")));
    Ok(())
}

#[test]
#[timeout("4 minutes")]
async fn streaming_rpc_disconnect_resume(deps: &EnvBasedTestDependencies) -> anyhow::Result<()> {
    let user = deps.user().await?;
    let component = rpc_component(&user, RpcFixture::Rust).await?.component;
    let agent = agent_key!("StreamingRpcTarget", uuid::Uuid::new_v4().to_string());
    let worker = keyed_agent_id(
        &component,
        agent_type_id(&user, &component, &agent.agent_type).await?,
        &agent,
    )?;
    let checkpoint = ReattachingSession::start(
        deps,
        &component,
        &agent,
        "benchmark_output",
        data_value!(16u32, 701u32),
        SESSION_TIMEOUT,
    )
    .await?
    .disconnect_after(4)
    .await?;
    assert_eq!(checkpoint.item_count(), 4);
    let accepted = checkpoint.acceptance.as_ref().unwrap();
    let key = InvocationId::from(*accepted.idempotency_key.as_ref().unwrap());
    let epoch = accepted.epoch;
    // A finished producer is also a deterministic detach barrier; do not race Resume against
    // the server observing a socket close, and do not use Takeover to hide that distinction.
    user.wait_for_oplog(
        &worker,
        RESUME_BARRIER_TIMEOUT,
        "the producer of the detached session to finish",
        |oplog| {
            oplog
                .stream_session_records()
                .expect("the stream session records must decode")
                .iter()
                .any(|(_, record)| {
                    matches!(record,
                    StreamSessionRecord::Finished(finished)
                        if *finished.session_key.idempotency_key() == key
                            && finished.result.is_ok())
                })
        },
    )
    .await?;
    let report = ReattachingSession::resume(
        deps,
        checkpoint,
        PrivateResumeOperation::Resume,
        SESSION_TIMEOUT,
    )
    .await?
    .finish()
    .await?;

    // The resumed attempt runs in the next epoch and delivers the whole output once.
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

    // The resumed attempt observes acceptance, result, first item and completion in order.
    let events = &report.attempts[1];
    assert!(events.sent <= events.accepted.unwrap());
    assert!(events.accepted.unwrap() <= events.result.unwrap());
    assert!(events.result.unwrap() <= events.first_item.unwrap());
    assert!(events.first_item.unwrap() <= events.completed.unwrap());

    // The agent started and finished the invocation once.
    let oplog = user.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.count_of(|entry| matches!(entry,
            PublicOplogEntry::AgentInvocationStarted(start)
                if matches!(&start.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.invocation_id == key))),
        1
    );
    assert_eq!(
        oplog.count_of(|entry| matches!(entry,
            PublicOplogEntry::AgentInvocationFinished(finish)
                if finish.method_name.as_deref() == Some("benchmark_output"))),
        1
    );
    Ok(())
}

/// A deployment of the Rust RPC component and the name of the `StreamingRpcTarget` that a public
/// WebSocket test invokes by key.
struct PublicSessionFixture {
    user: User,
    application_name: String,
    environment_name: String,
    environment_id: EnvironmentId,
    agent_name: String,
}

impl PublicSessionFixture {
    async fn new(deps: &EnvBasedTestDependencies) -> anyhow::Result<Self> {
        let user = deps.user().await?;
        let deployment = rpc_component(&user, RpcFixture::Rust).await?;
        Ok(Self {
            user,
            application_name: deployment.application.name.0,
            environment_name: deployment.environment.name.0,
            environment_id: deployment.environment.id,
            agent_name: format!("public-streaming-{}", uuid::Uuid::new_v4()),
        })
    }

    /// The start of `method_name` on the fixture's target agent.
    fn start(
        &self,
        method_name: &str,
        method_parameters: serde_json::Value,
    ) -> PublicClientMessage {
        public_start(
            &self.application_name,
            &self.environment_name,
            &self.agent_name,
            method_name,
            method_parameters,
        )
    }

    async fn run_to_terminal(
        &self,
        deps: &EnvBasedTestDependencies,
        start: PublicClientMessage,
    ) -> anyhow::Result<Vec<PublicServerMessage>> {
        PublicInvocationSocket::run_to_terminal(deps, self.environment_id, &self.user.token, start)
            .await
    }

    async fn connect(
        &self,
        deps: &EnvBasedTestDependencies,
    ) -> anyhow::Result<PublicInvocationSocket> {
        Ok(
            PublicInvocationSocket::connect(deps, self.environment_id, Some(&self.user.token))
                .await?,
        )
    }

    async fn resume_input_with_end(
        &self,
        deps: &EnvBasedTestDependencies,
        session_token: String,
        input_channel: u32,
    ) -> anyhow::Result<()> {
        resume_public_input_with_end(
            deps,
            self.environment_id,
            &self.user.token,
            session_token,
            input_channel,
        )
        .await
    }
}

#[test]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn public_websocket_invocation_returns_scalar_results_by_key_and_by_id(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = PublicSessionFixture::new(deps).await?;

    // A scalar invocation by key is accepted, becomes ready, returns its value and finishes.
    let scalar = fixture
        .run_to_terminal(deps, fixture.start("ping", native_record([])))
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

    // The ID of the existing agent addresses it.
    let PublicServerMessage::InvocationAccepted { agent_id, .. } = scalar[0] else {
        unreachable!()
    };
    let mut by_id = fixture.start("ping", native_record([]));
    if let PublicClientMessage::InvocationStart { selector, .. } = &mut by_id {
        selector.target = PublicAgentTarget::Id {
            agent_id,
            expected_fingerprint: None,
        };
    }
    let existing = fixture.run_to_terminal(deps, by_id.clone()).await?;
    assert!(matches!(
        existing[2],
        PublicServerMessage::InvocationResult { .. }
    ));

    // The ID of an agent that does not exist is rejected as not found, and does not create it.
    let missing_key = agent_key!(
        "StreamingRpcTarget",
        format!("{}-missing", fixture.agent_name)
    );
    let missing_key = AgentKey::new(missing_key.agent_type, missing_key.parameters)?;
    let missing = AgentId::keyed(
        fixture.environment_id,
        agent_id.type_id().unwrap(),
        &missing_key,
    );
    if let PublicClientMessage::InvocationStart { selector, .. } = &mut by_id {
        selector.target = PublicAgentTarget::Id {
            agent_id: missing,
            expected_fingerprint: None,
        };
    }
    let rejected = fixture.run_to_terminal(deps, by_id).await?;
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
            fixture.environment_id,
        ))
        .bearer_auth(fixture.user.token.secret())
        .send()
        .await?;
    assert_eq!(
        metadata.status(),
        reqwest::StatusCode::NOT_FOUND,
        "an ID session must not create an agent"
    );
    Ok(())
}

#[test]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn public_websocket_invocation_forwards_output_stream_items_and_end(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = PublicSessionFixture::new(deps).await?;
    let produced = fixture
        .run_to_terminal(
            deps,
            fixture.start(
                "produce",
                native_record([serde_json::json!({
                    "kind": "list",
                    "value": {"elements": [native_u32(3), native_u32(5), native_u32(8)]}
                })]),
            ),
        )
        .await?;

    // The result exposes exactly one output stream as a stream token.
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

    // The items arrive in sequence on the output channel, followed by its end and the finish.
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
    Ok(())
}

#[test]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn public_websocket_invocation_acknowledges_and_forwards_input_stream_items(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = PublicSessionFixture::new(deps).await?;
    let input_reference = uuid::Uuid::new_v4();
    let start = fixture.start(
        "consume",
        native_record([native_stream(serde_json::json!({
            "provisionalRef": input_reference
        }))]),
    );
    let mut socket = fixture.connect(deps).await?;
    socket.send(&start).await?;
    let accepted = socket.receive_stream_readiness().await?;
    let input_channel = match accepted {
        PublicServerMessage::InvocationAccepted { mappings, .. }
        | PublicServerMessage::InvocationReady { mappings, .. } => mappings
            .iter()
            .find(|mapping| mapping.provisional_ref == Some(input_reference))
            .map(|mapping| mapping.channel)
            .ok_or_else(|| anyhow::anyhow!("acceptance omitted the input stream mapping"))?,
        other => anyhow::bail!("streaming input was not accepted: {other:?}"),
    };

    // Each input item is acknowledged with the next contiguous sequence.
    for (sequence, value) in [13_u32, 21].into_iter().enumerate() {
        let request = PublicClientMessage::InputStreamItem {
            channel: input_channel,
            sequence: DecimalU64(sequence as u64),
            value: native_u32(value),
            version: INVOCATION_SESSION_VERSION,
        };
        socket.send(&request).await?;
        let ack = socket.receive().await?;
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

    // The end is acknowledged as terminal, and the guest returns every item it read.
    let end = PublicClientMessage::StreamEnd {
        channel: input_channel,
        direction: PublicStreamDirection::Input,
        outcome: PublicStreamOutcome::Finished,
        sequence: DecimalU64(2),
        version: INVOCATION_SESSION_VERSION,
    };
    socket.send(&end).await?;
    let mut consumed = None;
    loop {
        let response = socket.receive().await?;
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
    Ok(())
}

#[test]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn public_websocket_invocation_resumes_a_detached_input_stream(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = PublicSessionFixture::new(deps).await?;
    let blocked_reference = uuid::Uuid::new_v4();
    let blocked = fixture.start(
        "consume",
        native_record([native_stream(serde_json::json!({
            "provisionalRef": blocked_reference
        }))]),
    );
    let mut blocked_socket = fixture.connect(deps).await?;
    blocked_socket.send(&blocked).await?;
    let accepted = blocked_socket.receive_stream_readiness().await?;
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

    // The client closes the socket while the invocation waits for its input.
    blocked_socket.socket().close(None).await?;
    tokio::time::timeout(SOCKET_CLOSE_TIMEOUT, async {
        while let Some(message) = blocked_socket.socket().next().await {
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

    // A resume with the session token ends the input on a fresh channel, and the agent then
    // serves the next invocation.
    fixture
        .resume_input_with_end(deps, blocked_session_token, blocked_channel)
        .await?;
    let subsequent = fixture
        .run_to_terminal(deps, fixture.start("ping", native_record([])))
        .await?;
    assert!(subsequent.iter().any(|response| matches!(
        response,
        PublicServerMessage::InvocationFinished {
            outcome: PublicInvocationOutcome::Success,
            ..
        }
    )));
    Ok(())
}

#[test]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn public_websocket_invocation_closes_on_a_forged_capability_and_resumes(
    deps: &EnvBasedTestDependencies,
) -> anyhow::Result<()> {
    let fixture = PublicSessionFixture::new(deps).await?;
    let capability_reference = uuid::Uuid::new_v4();
    let mut capability_socket = fixture.connect(deps).await?;
    capability_socket
        .send(&fixture.start(
            "consume",
            native_record([native_stream(serde_json::json!({
                "provisionalRef": capability_reference
            }))]),
        ))
        .await?;
    let accepted = capability_socket.receive_stream_readiness().await?;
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

    // An input item that forges a secret capability closes the session with a protocol error.
    capability_socket
        .send(&PublicClientMessage::InputStreamItem {
            channel: capability_channel,
            sequence: DecimalU64(0),
            value: serde_json::json!({"kind": "secret", "value": {"token": "forged"}}),
            version: INVOCATION_SESSION_VERSION,
        })
        .await?;
    let close = tokio::time::timeout(SOCKET_CLOSE_TIMEOUT, async {
        loop {
            match capability_socket.socket().next().await {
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
        Some(CloseCode::Protocol)
    ));
    drop(capability_socket);

    // A resume with the session token ends the input, and the agent then serves the next
    // invocation.
    fixture
        .resume_input_with_end(deps, capability_session_token, capability_channel)
        .await?;
    tokio::time::timeout(
        SETTLE_TIMEOUT,
        fixture.run_to_terminal(deps, fixture.start("ping", native_record([]))),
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

    // A missing or invalid token rejects the upgrade as unauthorized.
    let missing_auth = PublicInvocationSocket::connect(deps, environment_id, None)
        .await
        .expect_err("missing authentication must reject the WebSocket upgrade");
    assert!(matches!(
        missing_auth,
        WebSocketError::Http(response) if response.status().as_u16() == 401
    ));

    let invalid_token = TokenSecret::trusted("not-a-valid-token".to_string());
    let invalid_auth = PublicInvocationSocket::connect(deps, environment_id, Some(&invalid_token))
        .await
        .expect_err("invalid authentication must reject the WebSocket upgrade");
    assert!(matches!(
        invalid_auth,
        WebSocketError::Http(response) if response.status().as_u16() == 401
    ));

    // A missing or unsupported subprotocol rejects the upgrade as a bad request.
    let user = deps.user().await?;
    for subprotocol in [None, Some("unsupported.invocation.v1")] {
        let error = PublicInvocationSocket::connect_with_subprotocol(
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

    // A frame that is not a session message closes the socket.
    for invalid_message in [
        Message::Text("not json".into()),
        Message::Binary(vec![0x0a, 0x00].into()),
    ] {
        let mut socket =
            PublicInvocationSocket::connect(deps, environment_id, Some(&user.token)).await?;
        socket.socket().send(invalid_message).await?;
        let Some(Ok(Message::Close(Some(close)))) = socket.socket().next().await else {
            anyhow::bail!("invalid public frame did not receive a close response")
        };
        assert!(matches!(
            close.code,
            CloseCode::Unsupported | CloseCode::Protocol
        ));
    }

    // A selector that resolves to nothing is rejected as not found.
    let rejected = PublicInvocationSocket::run_to_terminal(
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

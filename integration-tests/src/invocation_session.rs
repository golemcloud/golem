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

//! Trusted output invocations through worker-service, including exact-cursor reattachment.
//! Observations survive connections and are keyed by durable identity, never transport channel.

use anyhow::{Context, anyhow, bail, ensure};
use futures::{StreamExt, stream::BoxStream};
use golem_api_grpc::invocation_session_protocol::InvocationSessionState;
use golem_api_grpc::proto::golem::worker::v1::worker_service_client::WorkerServiceClient;
use golem_api_grpc::proto::golem::worker::{
    DurableStreamHandle, DurableStreamMapping, ExternalToolInvocation, InvocationAccepted,
    InvocationRejectionReason, InvocationRequest, InvocationResponse, InvocationSessionCompletion,
    InvocationSessionResult, OutputStreamItem, ResumeAttach, ResumeOperation,
    StreamConsumerCancelled, StreamCursor, StreamDirection, StreamEnd, StreamMappingRole,
    StreamTerminal, StreamTerminalAuthor, invocation_request, invocation_response,
    invocation_session_completion, invocation_session_result, stream_terminal,
};
use golem_client::model::ComponentDto;
use golem_common::model::agent::{OwnedAgentId, ParsedAgentKey};
use golem_common::model::tool::ToolName;
use golem_common::model::{AgentFingerprint, AgentId};
use golem_common::schema::{SchemaValue, TypedSchemaValue};
use golem_schema::proto::golem::common::Uuid;
use golem_schema::proto::golem::schema::{SchemaValue as ProtoValue, schema_value};
use golem_service_base::model::auth::AuthCtx;
use golem_test_framework::config::TestDependencies;
use golem_test_framework::dsl::invocation_session::{
    InvocationStartBuilder, id_target, key_target,
};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

pub type StreamId = (u64, u64);

fn stream_id(id: Uuid) -> StreamId {
    (id.high_bits, id.low_bits)
}

/// One request's timing boundaries. A resumed first item is timed from Resume/Takeover send,
/// including acceptance and the caller's subsequent gate release.
#[derive(Debug, Clone)]
pub struct SessionEvents {
    pub sent: Instant,
    pub accepted: Option<Instant>,
    pub result: Option<Instant>,
    pub first_item: Option<Instant>,
    pub first_items: BTreeMap<StreamId, Instant>,
    pub completed: Option<Instant>,
}

#[derive(Debug, Clone, Default)]
pub struct OutputObservation {
    pub handle: Option<DurableStreamHandle>,
    pub items: Vec<OutputStreamItem>,
    /// The complete terminal protobuf retains its offset, sequence, epoch and outcome.
    pub terminal: Option<InvocationResponse>,
    pub cursor: Option<Vec<u8>>,
    offsets: BTreeSet<Vec<u8>>,
}

impl OutputObservation {
    fn advance(&mut self, offset: &[u8]) -> anyhow::Result<()> {
        ensure!(self.terminal.is_none(), "output after terminal");
        ensure!(!offset.is_empty(), "output omitted its durable offset");
        ensure!(
            self.offsets.insert(offset.to_vec()),
            "duplicate durable offset"
        );
        self.cursor = Some(offset.to_vec());
        Ok(())
    }

    /// The bytes of a byte stream, such as tool stdout, in delivery order.
    pub fn bytes(&self) -> anyhow::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        for item in &self.items {
            ensure!(
                item.value.is_none(),
                "expected packed bytes, received a typed value"
            );
            bytes.extend_from_slice(&item.packed_u8);
        }
        Ok(bytes)
    }

    pub fn values(&self) -> anyhow::Result<Vec<ProtoValue>> {
        self.items
            .iter()
            .map(|item| {
                item.value
                    .clone()
                    .context("expected a typed value, received packed bytes")
            })
            .collect()
    }
}

/// The worker service rejected an invocation or resume request.
#[derive(Debug, Clone)]
pub struct SessionRejected {
    pub reason: InvocationRejectionReason,
    pub error: String,
}

impl std::fmt::Display for SessionRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invocation rejected ({:?}): {}", self.reason, self.error)
    }
}

impl std::error::Error for SessionRejected {}

/// A detached checkpoint is owned by the caller; dropping a connection never sends cancellation.
/// Keep this entire value, not just its cursors, to detect duplicate offsets across reconnects.
#[derive(Debug, Clone, Default)]
pub struct SessionCheckpoint {
    pub acceptance: Option<InvocationAccepted>,
    pub outputs: BTreeMap<StreamId, OutputObservation>,
    pub mappings: BTreeMap<u64, DurableStreamMapping>,
    pub result: Option<InvocationSessionResult>,
    pub completion: Option<InvocationSessionCompletion>,
    pub attempts: Vec<SessionEvents>,
}

impl SessionCheckpoint {
    pub fn cursors(&self) -> Vec<StreamCursor> {
        self.outputs
            .iter()
            .map(|(&(high_bits, low_bits), output)| StreamCursor {
                stream_id: Some(Uuid {
                    high_bits,
                    low_bits,
                }),
                last_observed_offset: output.cursor.clone(),
            })
            .collect()
    }

    /// The durable stream that the stream reference `value` names, through the session's
    /// stream mappings.
    pub fn stream_id_of(&self, value: &ProtoValue) -> anyhow::Result<StreamId> {
        let Some(schema_value::Value::StreamReference(reference)) = &value.value else {
            bail!("expected a stream reference: {value:?}");
        };
        let id = self
            .mappings
            .get(&reference.stream_id)
            .and_then(|mapping| mapping.handle.as_ref())
            .and_then(|handle| handle.stream_id)
            .context("the stream reference has no mapping")?;
        Ok(stream_id(id))
    }

    /// The durable streams of the method result: one for each element of a tuple result, or
    /// the one stream of any other result.
    pub fn result_streams(&self) -> anyhow::Result<Vec<StreamId>> {
        let Some(invocation_session_result::Result::MethodResult(value)) = self
            .result
            .as_ref()
            .and_then(|result| result.result.as_ref())
        else {
            bail!("expected a method result, got {:?}", self.result);
        };
        match &value.value {
            Some(schema_value::Value::TupleValue(tuple)) => tuple
                .elements
                .iter()
                .map(|value| self.stream_id_of(value))
                .collect(),
            _ => Ok(vec![self.stream_id_of(value)?]),
        }
    }

    pub fn item_count(&self) -> usize {
        self.outputs.values().map(|output| output.items.len()).sum()
    }

    pub fn ensure_success(&self) -> anyhow::Result<()> {
        ensure!(
            matches!(
                self.completion.as_ref().and_then(|c| c.outcome.as_ref()),
                Some(invocation_session_completion::Outcome::Success(_))
            ),
            "invocation did not succeed: {:?}",
            self.completion
        );
        ensure!(
            self.result.is_some(),
            "successful invocation omitted result"
        );
        ensure!(
            self.outputs.values().all(|output| matches!(
                output.terminal.as_ref().and_then(|t| t.response.as_ref()),
                Some(invocation_response::Response::StreamEnd(end))
                    if end.direction == StreamDirection::Output as i32
                        && matches!(end.outcome.as_ref().and_then(|outcome| outcome.terminal.as_ref()), Some(stream_terminal::Terminal::Finished(_)))
            )),
            "an output did not end successfully"
        );
        Ok(())
    }

    fn remember_mappings(&mut self, mappings: &[DurableStreamMapping]) -> anyhow::Result<()> {
        for mapping in mappings {
            ensure!(
                mapping.role == StreamMappingRole::Output as i32,
                "output-session driver does not support input streams"
            );
            let id = stream_id(
                mapping
                    .handle
                    .as_ref()
                    .and_then(|h| h.stream_id)
                    .context("mapping omitted durable stream identity")?,
            );
            let output = self.outputs.entry(id).or_default();
            if let Some(handle) = &output.handle {
                ensure!(
                    Some(handle) == mapping.handle.as_ref(),
                    "reattachment changed durable stream handle"
                );
            }
            output.handle = mapping.handle.clone();
            self.mappings
                .insert(mapping.transport_stream_id, mapping.clone());
        }
        Ok(())
    }

    fn record(&mut self, response: &InvocationResponse) -> anyhow::Result<()> {
        let now = Instant::now();
        match response
            .response
            .as_ref()
            .context("empty invocation response")?
        {
            invocation_response::Response::Accepted(accepted) => {
                if let Some(previous) = &self.acceptance {
                    ensure!(
                        accepted.epoch == previous.epoch + 1,
                        "reattachment must increment epoch"
                    );
                    ensure!(
                        accepted.attachment_id == previous.attachment_id
                            && accepted.callee_fingerprint == previous.callee_fingerprint
                            && accepted.agent_id == previous.agent_id
                            && accepted.idempotency_key == previous.idempotency_key,
                        "reattachment changed session identity"
                    );
                    ensure!(
                        accepted
                            .terminal_cursor_stream_ids
                            .iter()
                            .copied()
                            .map(stream_id)
                            .collect::<BTreeSet<_>>()
                            == self
                                .outputs
                                .iter()
                                .filter_map(|(id, output)| output.terminal.is_some().then_some(*id))
                                .collect(),
                        "acceptance terminal cursors differ from observed terminals"
                    );
                }
                self.remember_mappings(&accepted.stream_mappings)?;
                self.acceptance = Some(accepted.clone());
                self.attempts
                    .last_mut()
                    .context("no request timing")?
                    .accepted = Some(now);
            }
            invocation_response::Response::Ready(ready) => {
                let accepted = self
                    .acceptance
                    .as_ref()
                    .context("readiness before acceptance")?;
                ensure!(
                    ready.agent_id == accepted.agent_id
                        && ready.idempotency_key == accepted.idempotency_key
                        && ready.attachment_id == accepted.attachment_id
                        && ready.epoch == accepted.epoch,
                    "readiness changed session identity"
                );
                self.remember_mappings(&ready.stream_mappings)?;
                self.acceptance = Some(ready.clone());
            }
            invocation_response::Response::Result(result) => {
                self.remember_mappings(&result.new_stream_mappings)?;
                self.result = Some(result.clone());
                self.attempts
                    .last_mut()
                    .context("no request timing")?
                    .result = Some(now);
            }
            invocation_response::Response::OutputItem(item) => {
                self.remember_mappings(&item.new_stream_mappings)?;
                let output = self
                    .outputs
                    .get_mut(&stream_id(
                        item.durable_stream_id
                            .context("output item omitted durable identity")?,
                    ))
                    .context("output item has no mapping")?;
                output.advance(&item.durable_offset)?;
                output.items.push(item.clone());
                let events = self.attempts.last_mut().context("no request timing")?;
                events.first_item.get_or_insert(now);
                events
                    .first_items
                    .entry(stream_id(item.durable_stream_id.unwrap()))
                    .or_insert(now);
            }
            invocation_response::Response::StreamEnd(end) => {
                ensure!(
                    end.direction == StreamDirection::Output as i32,
                    "unexpected input terminal"
                );
                self.record_terminal(end.durable_stream_id, &end.durable_offset, response)?;
            }
            invocation_response::Response::Finished(finished) => {
                self.completion = Some(finished.clone());
                self.attempts
                    .last_mut()
                    .context("no request timing")?
                    .completed = Some(now);
            }
            invocation_response::Response::Rejected(rejected) => {
                return Err(SessionRejected {
                    reason: rejected.reason(),
                    error: rejected.error.clone(),
                }
                .into());
            }
            invocation_response::Response::AttachmentRevoked(revoked) => {
                bail!("attachment revoked: {revoked:?}")
            }
            invocation_response::Response::InputAck(_) => bail!("unexpected input acknowledgement"),
        }
        Ok(())
    }

    fn record_terminal(
        &mut self,
        id: Option<Uuid>,
        offset: &[u8],
        response: &InvocationResponse,
    ) -> anyhow::Result<()> {
        let output = self
            .outputs
            .get_mut(&stream_id(id.context("terminal omitted durable identity")?))
            .context("terminal has no mapping")?;
        output.advance(offset)?;
        output.terminal = Some(response.clone());
        Ok(())
    }
}

pub struct ReattachingSession {
    // Retain the request half until disconnect or completion, without sending cancellation.
    requests: mpsc::Sender<InvocationRequest>,
    responses: BoxStream<'static, anyhow::Result<InvocationResponse>>,
    state: InvocationSessionState,
    deadline: tokio::time::Instant,
    checkpoint: SessionCheckpoint,
}

impl ReattachingSession {
    /// Connect before the request timer starts; all remaining work shares one absolute deadline.
    pub async fn start(
        deps: &impl TestDependencies,
        component: &ComponentDto,
        agent: &ParsedAgentKey,
        method: &str,
        input: TypedSchemaValue,
        timeout: Duration,
    ) -> anyhow::Result<Self> {
        let start = InvocationStartBuilder::new(component, method, AuthCtx::System)
            .target(key_target(agent)?)
            .with_component_id()
            .input(input)?
            .allow_streams()
            .fresh_attempt()
            .build()?;
        let request = InvocationRequest {
            request: Some(invocation_request::Request::Start(start)),
        };
        Self::connect(deps, request, SessionCheckpoint::default(), timeout).await
    }

    /// Starts the command `command_path` of the tool `tool_name` on the existing agent `agent` of
    /// `component`, with its stdout as the only stream. The executor names the owner of an
    /// external tool invocation by its ID and requires the fingerprint of its incarnation.
    /// `input` gives the command's canonical input fields by name; a name matches a field
    /// regardless of case and of `-` and `_`, so one call fits the naming of every SDK.
    pub async fn start_tool(
        deps: &impl TestDependencies,
        component: &ComponentDto,
        agent: AgentId,
        fingerprint: AgentFingerprint,
        tool_name: &str,
        command_path: &[&str],
        input: Vec<(&str, SchemaValue)>,
        timeout: Duration,
    ) -> anyhow::Result<Self> {
        let tool = &component
            .metadata
            .tools
            .get(&ToolName::try_from(tool_name).map_err(anyhow::Error::msg)?)
            .with_context(|| format!("the component declares no tool {tool_name}"))?
            .declaration
            .definition;
        let command_path = command_path
            .iter()
            .map(|name| name.to_string())
            .collect::<Vec<_>>();
        let command = tool
            .command_index_by_path(&command_path)
            .with_context(|| format!("tool {tool_name} has no command {command_path:?}"))?;
        let model = tool
            .canonical_input_model(command)
            .map_err(|error| anyhow!("{error:?}"))?;
        let normalize = |name: &str| name.replace(['-', '_'], "").to_lowercase();
        let mut input = input
            .into_iter()
            .map(|(name, value)| (normalize(name), value))
            .collect::<BTreeMap<_, _>>();
        let fields = model
            .fields
            .iter()
            .map(|field| {
                input
                    .remove(&normalize(&field.name))
                    .with_context(|| format!("no input for field {}", field.name))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        ensure!(
            input.is_empty(),
            "the command has no fields {:?}",
            input.keys()
        );
        let input = TypedSchemaValue::new(model.record_schema, SchemaValue::Record { fields });
        let tool = ExternalToolInvocation {
            tool_name: tool_name.to_string(),
            command_path,
            input: Some(input.try_into().map_err(anyhow::Error::msg)?),
            stdin: false,
            stdout: true,
            stderr: false,
            fresh_owner: false,
            expected_deployment_revision: None,
            refuse_provisioned_files: false,
            env_overlay: Default::default(),
            admitted_activation: None,
        };
        let start = InvocationStartBuilder::for_tool(component, tool, AuthCtx::System)
            .target(id_target(&OwnedAgentId::new(
                component.environment_id,
                &agent,
            )))
            .expect_fingerprint(fingerprint.0)
            .allow_streams()
            .fresh_attempt()
            .build()?;
        let request = InvocationRequest {
            request: Some(invocation_request::Request::Start(start)),
        };
        Self::connect(deps, request, SessionCheckpoint::default(), timeout).await
    }

    /// Returns after validated acceptance. Release producer gates only after this returns.
    pub async fn resume(
        deps: &impl TestDependencies,
        checkpoint: SessionCheckpoint,
        operation: ResumeOperation,
        timeout: Duration,
    ) -> anyhow::Result<Self> {
        ensure!(
            matches!(
                operation,
                ResumeOperation::Resume | ResumeOperation::Takeover
            ),
            "invalid resume operation"
        );
        let accepted = checkpoint
            .acceptance
            .as_ref()
            .context("cannot resume before acceptance")?;
        let request = InvocationRequest {
            request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
                idempotency_key: accepted.idempotency_key,
                agent_id: accepted.agent_id,
                environment_id: accepted.environment_id,
                attachment_id: accepted.attachment_id,
                attempt_id: Some(uuid::Uuid::new_v4().into()),
                expected_callee_fingerprint: accepted.callee_fingerprint,
                expected_epoch: accepted.epoch,
                operation: operation as i32,
                cursors: checkpoint.cursors(),
                auth_ctx: Some(AuthCtx::System.into()),
                caller: Some(golem_common::model::caller::Caller::anonymous().into()),
            })),
        };
        Self::connect(deps, request, checkpoint, timeout).await
    }

    async fn connect(
        deps: &impl TestDependencies,
        request: InvocationRequest,
        mut checkpoint: SessionCheckpoint,
        timeout: Duration,
    ) -> anyhow::Result<Self> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut state = InvocationSessionState::default();
        state
            .validate_trusted_request(&request)
            .map_err(anyhow::Error::msg)?;
        let worker_service = deps.worker_service();
        let mut client = tokio::time::timeout_at(
            deadline,
            WorkerServiceClient::connect(format!(
                "http://{}:{}",
                worker_service.grpc_host(),
                worker_service.gprc_port()
            )),
        )
        .await
        .context("worker-service connection deadline")??;
        let (requests, receiver) = mpsc::channel(1);
        checkpoint.mappings.clear();
        checkpoint.completion = None;
        checkpoint.attempts.push(SessionEvents {
            sent: Instant::now(),
            accepted: None,
            result: None,
            first_item: None,
            first_items: BTreeMap::new(),
            completed: None,
        });
        requests.send(request).await?;
        let inbound = tokio::time::timeout_at(
            deadline,
            client.invoke_agent_session(ReceiverStream::new(receiver)),
        )
        .await
        .context("invocation open deadline")??
        .into_inner();
        let mut session = Self {
            requests,
            responses: inbound
                .map(|response| response.map_err(anyhow::Error::from))
                .boxed(),
            state,
            deadline,
            checkpoint,
        };
        let response = session.receive().await?;
        ensure!(
            matches!(
                response.response,
                Some(invocation_response::Response::Accepted(_))
            ),
            "expected acceptance"
        );
        Ok(session)
    }

    /// Reattaches the way a reconnecting client does. A detached session needs `Resume` and an
    /// attached one needs `Takeover`, and the executor can detach the old transport between the
    /// client's choice and the request, so an attachment-state rejection switches the operation,
    /// as the executor's own RPC client does. Returns the operation that was accepted.
    pub async fn reattach(
        deps: &impl TestDependencies,
        checkpoint: SessionCheckpoint,
        preferred: ResumeOperation,
        timeout: Duration,
    ) -> anyhow::Result<(Self, ResumeOperation)> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut operation = preferred;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match Self::resume(deps, checkpoint.clone(), operation, remaining).await {
                Ok(session) => return Ok((session, operation)),
                Err(error)
                    if tokio::time::Instant::now() < deadline
                        && error
                            .downcast_ref::<SessionRejected>()
                            .is_some_and(|rejected| {
                                rejected.reason == InvocationRejectionReason::InvalidAttachmentState
                            }) =>
                {
                    operation = match operation {
                        ResumeOperation::Resume => ResumeOperation::Takeover,
                        _ => ResumeOperation::Resume,
                    };
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    pub fn checkpoint(&self) -> &SessionCheckpoint {
        &self.checkpoint
    }

    pub async fn receive(&mut self) -> anyhow::Result<InvocationResponse> {
        let response = tokio::time::timeout_at(self.deadline, self.responses.next())
            .await
            .context("invocation phase deadline")?
            .context("connection ended before invocation completion")??;
        self.state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        self.checkpoint.record(&response)?;
        Ok(response)
    }

    /// Observe exactly this many additional item frames, then drop transport without cancellation.
    pub async fn disconnect_after(mut self, items: usize) -> anyhow::Result<SessionCheckpoint> {
        let target = self.checkpoint.item_count() + items;
        while self.checkpoint.item_count() < target {
            ensure!(
                !self.state.is_complete(),
                "invocation completed before checkpoint"
            );
            self.receive().await?;
        }
        Ok(self.disconnect())
    }

    pub fn disconnect(self) -> SessionCheckpoint {
        self.checkpoint
    }

    /// Cancels an output stream as its consumer.
    pub async fn cancel_output(&mut self, stream: StreamId) -> anyhow::Result<()> {
        let output = self
            .checkpoint
            .outputs
            .get(&stream)
            .context("cancelled output has no mapping")?;
        let transport_stream_id = self
            .checkpoint
            .mappings
            .values()
            .find(|mapping| mapping.handle == output.handle)
            .context("cancelled output has no transport channel")?
            .transport_stream_id;
        let request = InvocationRequest {
            request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                transport_stream_id,
                producer_sequence: 0,
                direction: StreamDirection::Output as i32,
                authored_by: StreamTerminalAuthor::Host as i32,
                outcome: Some(StreamTerminal {
                    terminal: Some(stream_terminal::Terminal::ConsumerCancelled(
                        StreamConsumerCancelled {
                            details: Some("the consumer cancelled the output".to_string()),
                        },
                    )),
                }),
                durable_stream_id: Some(Uuid {
                    high_bits: stream.0,
                    low_bits: stream.1,
                }),
                epoch: self
                    .checkpoint
                    .acceptance
                    .as_ref()
                    .context("cancel before acceptance")?
                    .epoch,
                durable_offset: Vec::new(),
            })),
        };
        self.state
            .validate_trusted_request(&request)
            .map_err(anyhow::Error::msg)?;
        self.requests.send(request).await?;
        Ok(())
    }

    /// Reads until the invocation completes, whether it succeeded or failed.
    pub async fn complete(mut self) -> anyhow::Result<SessionCheckpoint> {
        while !self.state.is_complete() {
            self.receive().await?;
        }
        ensure!(
            tokio::time::timeout_at(self.deadline, self.responses.next())
                .await
                .context("completed invocation did not close")?
                .is_none(),
            "frame after completion"
        );
        Ok(self.checkpoint)
    }

    pub async fn finish(self) -> anyhow::Result<SessionCheckpoint> {
        let checkpoint = self.complete().await?;
        checkpoint.ensure_success()?;
        Ok(checkpoint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    fn checkpoint() -> SessionCheckpoint {
        let mut checkpoint = SessionCheckpoint::default();
        checkpoint.attempts.push(SessionEvents {
            sent: Instant::now(),
            accepted: None,
            result: None,
            first_item: None,
            first_items: BTreeMap::new(),
            completed: None,
        });
        checkpoint
            .remember_mappings(
                &[(1, 9), (2, 5)]
                    .into_iter()
                    .enumerate()
                    .map(|(channel, (high_bits, low_bits))| DurableStreamMapping {
                        transport_stream_id: channel as u64 + 1,
                        handle: Some(DurableStreamHandle {
                            stream_id: Some(Uuid {
                                high_bits,
                                low_bits,
                            }),
                            ..Default::default()
                        }),
                        role: StreamMappingRole::Output as i32,
                        ..Default::default()
                    })
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        checkpoint
    }

    fn item(id: StreamId, offset: u8) -> InvocationResponse {
        InvocationResponse {
            response: Some(invocation_response::Response::OutputItem(
                OutputStreamItem {
                    durable_stream_id: Some(Uuid {
                        high_bits: id.0,
                        low_bits: id.1,
                    }),
                    durable_offset: vec![offset; 24],
                    value: Some(
                        ProtoValue::try_from(golem_common::schema::SchemaValue::U32(u32::from(
                            offset,
                        )))
                        .unwrap(),
                    ),
                    ..Default::default()
                },
            )),
        }
    }

    #[test]
    fn cursor_accumulation_keeps_each_stream_and_terminal() {
        let mut checkpoint = checkpoint();
        checkpoint.record(&item((1, 9), 3)).unwrap();
        checkpoint.record(&item((2, 5), 4)).unwrap();
        checkpoint.record(&item((1, 9), 7)).unwrap();
        let terminal = InvocationResponse {
            response: Some(invocation_response::Response::StreamEnd(StreamEnd {
                direction: StreamDirection::Output as i32,
                authored_by: StreamTerminalAuthor::Guest as i32,
                outcome: Some(StreamTerminal {
                    terminal: Some(stream_terminal::Terminal::Finished(Default::default())),
                }),
                durable_stream_id: Some(Uuid {
                    high_bits: 1,
                    low_bits: 9,
                }),
                durable_offset: vec![11; 24],
                ..Default::default()
            })),
        };
        checkpoint.record(&terminal).unwrap();
        assert_eq!(
            checkpoint.cursors(),
            vec![
                StreamCursor {
                    stream_id: Some(Uuid {
                        high_bits: 1,
                        low_bits: 9
                    }),
                    last_observed_offset: Some(vec![11; 24])
                },
                StreamCursor {
                    stream_id: Some(Uuid {
                        high_bits: 2,
                        low_bits: 5
                    }),
                    last_observed_offset: Some(vec![4; 24])
                },
            ]
        );
        assert_eq!(checkpoint.outputs[&(1, 9)].terminal, Some(terminal));
        assert_eq!(checkpoint.outputs[&(1, 9)].items.len(), 2);
        assert_eq!(checkpoint.outputs[&(2, 5)].items.len(), 1);
        assert!(checkpoint.record(&item((1, 9), 12)).is_err());
    }

    #[test]
    fn cursor_rejects_duplicate_offset_across_checkpoint_clone() {
        let mut checkpoint = checkpoint();
        checkpoint.record(&item((1, 9), 3)).unwrap();
        checkpoint.record(&item((1, 9), 4)).unwrap();
        let mut resumed = checkpoint.clone();
        assert!(resumed.record(&item((1, 9), 3)).is_err());
        assert_eq!(resumed.outputs[&(1, 9)].cursor, Some(vec![4; 24]));
        assert_eq!(resumed.outputs[&(1, 9)].items.len(), 2);
        // The same offset bytes in a different stream are not a duplicate.
        resumed.record(&item((2, 5), 3)).unwrap();
        resumed.record(&item((1, 9), 5)).unwrap();
    }
}

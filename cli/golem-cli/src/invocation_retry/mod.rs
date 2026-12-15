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

//! `golem invocation retry`: invokes the recorded request of a finished invocation again.
//!
//! The retry reads the invocation with the invocation API, which needs `invocation : read` on
//! it, and reads its recorded request from the `AgentInvocationStarted` entry in the oplog of the
//! agent that owns it, which needs `oplog : read` on the agent. It then sends the request with
//! the ordinary invoke, under the caller's own authority and the idempotency key that the caller
//! chose. The retry is a new invocation with its own ID; the original keeps its state and result.
//!
//! A tool invocation hosted by an agent is retried as a hosted exec of the same tool command.
//! The start of a tool that reads static `File` config must be decided as one operation with the
//! tool-wide `invoke : *` (`invoke-tool-with-files`), which the shared catalog does not have yet.
//! So the retry refuses a tool whose deployment provisions files, and a tool whose provisioning
//! the CLI cannot read from its component.

use crate::error::service::MapServiceError;
use golem_client::api::{
    AgentClient, ComponentClient, EnvironmentClient, InvocationClient, WorkerClient,
};
use golem_client::model::{
    AgentInvocationMode, AgentInvocationRequest, InvocationBackgroundFailure, InvocationKind,
    InvocationMethodResult, InvocationOutcome, InvocationState, InvocationToolResult,
    NativeToolInvocationMode, NativeToolInvocationRequest,
};
use golem_common::model::agent::{AgentTypeName, PublicMethodInput};
use golem_common::model::oplog::{PublicAgentInvocation, PublicOplogEntry, PublicOplogPageEntry};
use golem_common::model::tool::{ToolName, ToolProvisionConfig, ToolSource};
use golem_common::model::{AgentId, IdempotencyKey, InvocationId, OwnedInvocationId};
use golem_common::schema::{
    ExternalSchemaValue, ExternalTypedSchemaValue, FromSchema, HostManagedKind, ResultValuePayload,
    SchemaValue, TypedSchemaValue,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[cfg(test)]
mod tests;

/// Why the CLI does not retry an invocation. Each one stops the retry before it sends anything.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RetryError {
    #[error(
        "a standalone tool invocation cannot be retried; retry an invocation of an agent method or of a tool hosted by an agent"
    )]
    StandaloneTool,
    #[error("the run of an agent's constructor cannot be retried")]
    Constructor,
    #[error("invocation {invocation_id} is {state}; only a finished invocation can be retried")]
    NotFinished {
        invocation_id: String,
        state: InvocationState,
    },
    #[error(
        "the oplog of the agent has no start of invocation {invocation_id}: it was cancelled before it started, or its start expired"
    )]
    NotStarted { invocation_id: String },
    #[error("the recorded request of invocation {invocation_id} cannot be retried: {reason}")]
    RequestUnavailable {
        invocation_id: String,
        reason: String,
    },
    #[error(
        "the request of invocation {invocation_id} carried permission cards, which its record does not keep, so a retry cannot send them again"
    )]
    NeedsCards { invocation_id: String },
    #[error(
        "the request of invocation {invocation_id} carried secrets or quota tokens, which its record does not keep, so a retry cannot send them again"
    )]
    NeedsHostValues { invocation_id: String },
    #[error(
        "the request of invocation {invocation_id} has stream inputs, whose content is not part of its record, so a retry cannot send them again"
    )]
    NeedsStreamInput { invocation_id: String },
    #[error(
        "the idempotency key {idempotency_key} is the key of invocation {invocation_id}, so it would return the original; retry with another key"
    )]
    ReusesOriginalKey {
        invocation_id: String,
        idempotency_key: String,
    },
    #[error(
        "tool {tool_name} can read static `File` config: it provisions files, or the CLI cannot read its provisioning. Its retry must be decided as `invoke-tool-with-files`, which does not exist yet"
    )]
    ReadsToolFiles { tool_name: String },
}

impl RetryError {
    /// The error code that the MCP tool of the command reports.
    pub fn code(&self) -> &'static str {
        match self {
            RetryError::StandaloneTool => "retry-standalone-tool",
            RetryError::Constructor => "retry-constructor",
            RetryError::NotFinished { .. } => "retry-not-finished",
            RetryError::NotStarted { .. } => "retry-not-started",
            RetryError::RequestUnavailable { .. } => "retry-request-unavailable",
            RetryError::NeedsCards { .. } => "retry-needs-cards",
            RetryError::NeedsHostValues { .. } => "retry-needs-host-values",
            RetryError::NeedsStreamInput { .. } => "retry-needs-stream-input",
            RetryError::ReusesOriginalKey { .. } => "retry-reuses-original-key",
            RetryError::ReadsToolFiles { .. } => "retry-reads-tool-files",
        }
    }
}

/// The new invocation that a retry made.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetriedInvocation {
    pub original_invocation_id: String,
    /// The ID of the new invocation, `<agent ID>.<UUID>`.
    pub invocation_id: String,
    /// The idempotency key of the new invocation.
    pub idempotency_key: String,
    /// The result of the new invocation; absent for a method without a result.
    pub result: Option<InvocationOutcome>,
}

/// The requests of a retry in one environment.
pub struct InvocationRetry<'a, I, W, A, E, C> {
    pub invocations: &'a I,
    pub oplog_reads: &'a W,
    pub agents: &'a A,
    /// Reads the tool registrations of the environment's current deployment.
    pub environments: &'a E,
    /// Reads the provisioning of a tool from its component.
    pub components: &'a C,
    pub environment_id: Uuid,
    /// The number of oplog entries per page of the search for the recorded request.
    pub page_size: u64,
    /// The largest recorded request, in bytes, that the retry reads (`DEFAULT_MAX_ENTRY_BYTES`).
    pub max_entry_bytes: u64,
}

/// The request that a retry sends again.
#[derive(Debug, Clone, PartialEq)]
enum RetryRequest {
    Method {
        method: String,
        parameters: SchemaValue,
    },
    /// A command of a tool hosted by the agent.
    HostedTool {
        tool_name: String,
        command_path: Vec<String>,
        input: TypedSchemaValue,
    },
}

/// The incarnation of the agent that owns the original, from its `Create` entry.
struct Incarnation {
    fingerprint: Uuid,
    agent_type_name: AgentTypeName,
}

impl<I, W, A, E, C> InvocationRetry<'_, I, W, A, E, C>
where
    I: InvocationClient,
    W: WorkerClient,
    A: AgentClient,
    E: EnvironmentClient,
    C: ComponentClient,
{
    /// Invokes the recorded request of `original` again under `idempotency_key`.
    pub async fn retry(
        &self,
        original: &OwnedInvocationId,
        idempotency_key: &IdempotencyKey,
    ) -> anyhow::Result<RetriedInvocation> {
        let Some(agent_id) = original.agent_id() else {
            return Err(RetryError::StandaloneTool.into());
        };
        let invocation = self
            .invocations
            .get_invocation(&self.environment_id, &original.to_string(), None)
            .await
            .map_service_error()?;
        if invocation.summary.kind == Some(InvocationKind::Constructor) {
            return Err(RetryError::Constructor.into());
        }
        if !matches!(
            invocation.summary.state,
            InvocationState::Completed
                | InvocationState::BackgroundFailed
                | InvocationState::Failed
                | InvocationState::Cancelled
        ) {
            return Err(RetryError::NotFinished {
                invocation_id: original.to_string(),
                state: invocation.summary.state,
            }
            .into());
        }
        let incarnation = self.incarnation(agent_id).await?;
        let recorded = recorded_request(
            self.oplog_reads,
            &self.environment_id,
            agent_id,
            &incarnation.fingerprint,
            original,
            self.page_size,
            self.max_entry_bytes,
        )
        .await?;
        let invocation_id = original.to_string();
        let request = retry_request(&recorded).map_err(|reason| match reason {
            Unretryable::Constructor => RetryError::Constructor,
            Unretryable::Request(reason) => RetryError::RequestUnavailable {
                invocation_id,
                reason,
            },
            Unretryable::Cards => RetryError::NeedsCards { invocation_id },
            Unretryable::HostValues => RetryError::NeedsHostValues { invocation_id },
            Unretryable::StreamInput => RetryError::NeedsStreamInput { invocation_id },
        })?;
        match request {
            RetryRequest::Method { method, parameters } => {
                self.refuse_original_key(
                    original,
                    agent_id,
                    Operation::Method(&method),
                    idempotency_key,
                )
                .await?;
                self.retry_method(
                    original,
                    agent_id,
                    &incarnation,
                    method,
                    parameters,
                    idempotency_key,
                )
                .await
            }
            RetryRequest::HostedTool {
                tool_name,
                command_path,
                input,
            } => {
                self.refuse_original_key(
                    original,
                    agent_id,
                    Operation::Tool(&tool_name, &command_path),
                    idempotency_key,
                )
                .await?;
                if self
                    .tool_provision(&tool_name)
                    .await?
                    .is_none_or(|provision| !provision.files.is_empty())
                {
                    return Err(RetryError::ReadsToolFiles { tool_name }.into());
                }
                let response = self
                    .agents
                    .invoke_tool(
                        &self.environment_id,
                        Some(&idempotency_key.value),
                        &NativeToolInvocationRequest {
                            agent_id: Some(agent_id.0),
                            tool_name,
                            command_path,
                            input: Some(
                                ExternalTypedSchemaValue::try_from(input)
                                    .map_err(anyhow::Error::msg)?,
                            ),
                            mode: NativeToolInvocationMode::Await,
                            schedule_at: None,
                            env_overlay: Default::default(),
                        },
                    )
                    .await
                    .map_service_error()?;
                Ok(RetriedInvocation {
                    original_invocation_id: original.to_string(),
                    invocation_id: response.invocation_id,
                    idempotency_key: idempotency_key.value.clone(),
                    result: response
                        .result
                        .map(|result| InvocationOutcome::Tool(InvocationToolResult { result })),
                })
            }
        }
    }

    /// The provisioning of the tool in the environment's current deployment, from the component
    /// that defines it; `None` when the CLI cannot read it, such as for a tool of the host.
    async fn tool_provision(&self, tool_name: &str) -> anyhow::Result<Option<ToolProvisionConfig>> {
        let environment = self
            .environments
            .get_environment(&self.environment_id)
            .await
            .map_service_error()?;
        let Some(deployment) = environment.current_deployment else {
            return Ok(None);
        };
        let tool = self
            .environments
            .get_deployment_registered_tool(
                &self.environment_id,
                deployment.deployment_revision.get(),
                tool_name,
            )
            .await
            .map_service_error()?;
        let ToolSource::Component {
            component_id,
            component_revision,
            ..
        } = tool.source
        else {
            return Ok(None);
        };
        let component = self
            .components
            .get_component_revision(&component_id.0, component_revision.get())
            .await
            .map_service_error()?;
        let Ok(tool_name) = ToolName::try_from(tool_name) else {
            return Ok(None);
        };
        Ok(component
            .metadata
            .tools
            .get(&tool_name)
            .map(|tool| tool.declaration.configuration.provision.clone()))
    }

    async fn retry_method(
        &self,
        original: &OwnedInvocationId,
        agent_id: &AgentId,
        incarnation: &Incarnation,
        method: String,
        parameters: SchemaValue,
        idempotency_key: &IdempotencyKey,
    ) -> anyhow::Result<RetriedInvocation> {
        let result = self
            .agents
            .invoke_agent(
                &self.environment_id,
                &incarnation.agent_type_name.0,
                Some(&idempotency_key.value),
                &AgentInvocationRequest {
                    agent_id: Some(agent_id.0),
                    parameters: None,
                    method,
                    method_parameters: ExternalSchemaValue::try_from(parameters)
                        .map_err(anyhow::Error::msg)?,
                    mode: AgentInvocationMode::Await,
                    schedule_at: None,
                    expected_fingerprint: Some(incarnation.fingerprint),
                },
            )
            .await
            .map_service_error()?;
        let invocation_id = OwnedInvocationId::new(
            AgentId(result.agent_id),
            InvocationId(result.idempotency_key),
        );
        let result = match (result.result, result.background_failure) {
            (value, Some(failure)) => Some(InvocationOutcome::BackgroundFailure(
                InvocationBackgroundFailure {
                    value,
                    error: failure.error,
                },
            )),
            (Some(value), None) => {
                Some(InvocationOutcome::Method(InvocationMethodResult { value }))
            }
            (None, None) => None,
        };
        Ok(RetriedInvocation {
            original_invocation_id: original.to_string(),
            invocation_id: invocation_id.to_string(),
            idempotency_key: idempotency_key.value.clone(),
            result,
        })
    }

    /// Refuses a key that names the original among the caller's invocations of the operation: the
    /// invoke would return the original instead of making a new invocation.
    async fn refuse_original_key(
        &self,
        original: &OwnedInvocationId,
        agent_id: &AgentId,
        operation: Operation<'_>,
        idempotency_key: &IdempotencyKey,
    ) -> anyhow::Result<()> {
        let original_id = original.to_string();
        let (tool, command, method) = match operation {
            Operation::Method(method) => (None, None, Some(method)),
            Operation::Tool(tool, command_path) => (Some(tool), Some(command_path.join(" ")), None),
        };
        let reused = self
            .invocations
            .lookup_invocations(
                &self.environment_id,
                Some(&agent_id.0),
                tool,
                command.as_deref(),
                method,
                &idempotency_key.value,
            )
            .await
            .map_service_error_not_found_as_opt()?
            .is_some_and(|found| {
                found
                    .invocations
                    .iter()
                    .any(|invocation| invocation.invocation_id == original_id)
            });
        if reused {
            return Err(RetryError::ReusesOriginalKey {
                invocation_id: original_id,
                idempotency_key: idempotency_key.value.clone(),
            }
            .into());
        }
        Ok(())
    }

    async fn incarnation(&self, agent_id: &AgentId) -> anyhow::Result<Incarnation> {
        let first = self
            .oplog_reads
            .get_oplog_entry(
                &self.environment_id,
                &agent_id.0,
                1,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .map_service_error()?
            .into_entry()
            .map_err(anyhow::Error::msg)?;
        let PublicOplogEntry::Create(create) = first.entry else {
            anyhow::bail!("the oplog of agent {agent_id} has no Create entry at index 1");
        };
        let Some(agent_type_name) = create.agent_type_name else {
            anyhow::bail!("agent {agent_id} has no agent type");
        };
        Ok(Incarnation {
            fingerprint: create.instance_id,
            agent_type_name,
        })
    }
}

/// The recorded request of `original`, from its `AgentInvocationStarted` entry. The search ends at
/// the last entry of the oplog when it starts: the original had finished by then, so its start is
/// not later, and a log that keeps growing does not keep the search going.
async fn recorded_request<W: WorkerClient>(
    oplog_reads: &W,
    environment_id: &Uuid,
    agent_id: &AgentId,
    fingerprint: &Uuid,
    original: &OwnedInvocationId,
    page_size: u64,
    max_entry_bytes: u64,
) -> anyhow::Result<PublicAgentInvocation> {
    let query = format!("agent-invocation-started AND \"{}\"", original.uuid());
    let mut cursor = None;
    let mut too_large = None;
    let mut last_index = None;
    loop {
        let page = oplog_reads
            .get_oplog(
                environment_id,
                &agent_id.0,
                None,
                page_size,
                cursor.as_ref(),
                Some(&query),
                None,
                Some(fingerprint),
                None,
                None,
                None,
            )
            .await
            .map_service_error()?;
        let last_index = *last_index.get_or_insert(page.last_index);
        // The search matches its terms in any text of an entry, so the retry takes only the
        // start entry with the invocation's ID.
        for page_entry in page.entries {
            let entry = match page_entry {
                PublicOplogPageEntry::Included(entry) => entry,
                PublicOplogPageEntry::Omitted(omitted)
                    if omitted.entry_type != "AgentInvocationStarted" =>
                {
                    continue;
                }
                PublicOplogPageEntry::Omitted(omitted) if omitted.size > max_entry_bytes => {
                    // A start entry that the retry does not read can be the original's.
                    too_large = Some(omitted.size);
                    continue;
                }
                PublicOplogPageEntry::Omitted(omitted) => oplog_reads
                    .get_oplog_entry(
                        environment_id,
                        &agent_id.0,
                        omitted.oplog_index.as_u64(),
                        Some(omitted.component_revision.into()),
                        None,
                        Some(fingerprint),
                        None,
                        None,
                        None,
                    )
                    .await
                    .map_service_error()?
                    .into_entry()
                    .map_err(anyhow::Error::msg)?,
            };
            if let PublicOplogEntry::AgentInvocationStarted(params) = entry.entry
                && params.invocation_id == original.id()
            {
                return Ok(params.invocation);
            }
        }
        match page.next {
            Some(next) if next.next_oplog_index <= last_index => cursor = Some(next),
            _ => break,
        }
    }
    Err(match too_large {
        Some(size) => RetryError::RequestUnavailable {
            invocation_id: original.to_string(),
            reason: format!(
                "its start entry can be the one of {size} bytes, larger than {} bytes",
                max_entry_bytes
            ),
        },
        None => RetryError::NotStarted {
            invocation_id: original.to_string(),
        },
    }
    .into())
}

/// The operation of the original, which an idempotency key names together with the agent.
#[derive(Clone, Copy)]
enum Operation<'a> {
    Method(&'a str),
    Tool(&'a str, &'a [String]),
}

/// Why a recorded request is not one that a retry sends.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Unretryable {
    Constructor,
    Request(String),
    /// The request carried permission cards, which the record keeps only as placeholders.
    Cards,
    /// The request carried secrets or quota tokens, which the record keeps only as placeholders.
    HostValues,
    /// The request had stream inputs, whose content the record does not keep.
    StreamInput,
}

/// The request that a retry of the recorded invocation sends.
fn retry_request(recorded: &PublicAgentInvocation) -> Result<RetryRequest, Unretryable> {
    match recorded {
        PublicAgentInvocation::AgentMethodInvocation(params) => Ok(RetryRequest::Method {
            method: params.method_name.clone(),
            parameters: method_parameters(&params.function_input)?,
        }),
        PublicAgentInvocation::ExternalTool(params) => {
            check_values(params.input.value())?;
            Ok(RetryRequest::HostedTool {
                tool_name: params.tool_name.clone(),
                command_path: params.command_path.clone(),
                input: params.input.clone(),
            })
        }
        PublicAgentInvocation::AgentInitialization(_) => Err(Unretryable::Constructor),
        _ => Err(Unretryable::Request(
            "it is not an invocation of a method or a tool".to_string(),
        )),
    }
}

/// The method parameters of a recorded method input.
fn method_parameters(function_input: &TypedSchemaValue) -> Result<SchemaValue, Unretryable> {
    let input = PublicMethodInput::from_value(function_input.value())
        .map_err(|error| Unretryable::Request(error.to_string()))?;
    let (value, streamed) = match input {
        PublicMethodInput::Native {
            value,
            stream_paths,
            ..
        } => (value, !stream_paths.is_empty()),
        PublicMethodInput::PublicJson(raw) => {
            let json: serde_json::Value = serde_json::from_str(&raw)
                .map_err(|error| Unretryable::Request(error.to_string()))?;
            let streamed = has_stream_reference(&json);
            match serde_json::from_value::<ExternalSchemaValue>(json) {
                Ok(value) => (value.into_inner(), streamed),
                Err(_) if streamed => return Err(Unretryable::StreamInput),
                Err(error) => return Err(Unretryable::Request(error.to_string())),
            }
        }
    };
    check_values(&value)?;
    if streamed {
        return Err(Unretryable::StreamInput);
    }
    Ok(value)
}

/// Whether public JSON input refers to a stream, as `{"kind": "stream", ...}`.
fn has_stream_reference(json: &serde_json::Value) -> bool {
    match json {
        serde_json::Value::Object(object) => {
            object.get("kind").and_then(serde_json::Value::as_str) == Some("stream")
                || object.values().any(has_stream_reference)
        }
        serde_json::Value::Array(values) => values.iter().any(has_stream_reference),
        _ => false,
    }
}

/// Refuses a request with values that its record does not keep. The public oplog keeps a
/// host-managed value as the placeholder string of its kind
/// (`HostManagedKind::redacted_placeholder`) and rewrites its schema to a string, so the record
/// cannot tell an ordinary string equal to a placeholder from that value: such a string counts as
/// the value. Cards come first, also before stream inputs, because a request with cards needs a
/// decision about them in any case.
fn check_values(value: &SchemaValue) -> Result<(), Unretryable> {
    let mut found = Found::default();
    found.visit(value);
    if found.cards {
        Err(Unretryable::Cards)
    } else if found.host_values {
        Err(Unretryable::HostValues)
    } else if found.streams {
        Err(Unretryable::StreamInput)
    } else {
        Ok(())
    }
}

#[derive(Default)]
struct Found {
    cards: bool,
    host_values: bool,
    streams: bool,
}

impl Found {
    fn kind(&mut self, kind: HostManagedKind) {
        match kind {
            HostManagedKind::PermissionCard => self.cards = true,
            HostManagedKind::Secret | HostManagedKind::QuotaToken => self.host_values = true,
        }
    }

    fn visit(&mut self, value: &SchemaValue) {
        if let Some(kind) = HostManagedKind::from_value(value) {
            self.kind(kind);
            return;
        }
        match value {
            SchemaValue::String(text) => {
                for kind in [
                    HostManagedKind::PermissionCard,
                    HostManagedKind::Secret,
                    HostManagedKind::QuotaToken,
                ] {
                    if text == kind.redacted_placeholder() {
                        self.kind(kind);
                    }
                }
            }
            SchemaValue::Stream(_) => self.streams = true,
            SchemaValue::Record { fields } => fields.iter().for_each(|field| self.visit(field)),
            SchemaValue::Tuple { elements }
            | SchemaValue::List { elements }
            | SchemaValue::FixedList { elements } => {
                elements.iter().for_each(|element| self.visit(element))
            }
            SchemaValue::Map { entries } => entries.iter().for_each(|(key, value)| {
                self.visit(key);
                self.visit(value);
            }),
            SchemaValue::Variant(variant) => {
                if let Some(payload) = &variant.payload {
                    self.visit(payload);
                }
            }
            SchemaValue::Option { inner: Some(inner) } => self.visit(inner),
            SchemaValue::Result(
                ResultValuePayload::Ok { value } | ResultValuePayload::Err { value },
            ) => {
                if let Some(value) = value {
                    self.visit(value);
                }
            }
            SchemaValue::Union(union) => self.visit(&union.body),
            _ => {}
        }
    }
}

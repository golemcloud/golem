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
//! A tool invocation hosted by an agent is retried as a hosted exec of the same tool command, on
//! the incarnation of the agent that ran the original: another incarnation with the same ID is
//! not found. The retry describes the tool for the agent, which needs `agent : view` and, on the
//! 2.0 card model, `tool : view`, and sends the deployment revision of the description: a
//! deployment that changes before admission gives the server's revision mismatch. The server
//! refuses a tool that provisions files before it accepts anything.
//!
//! An ephemeral agent runs one invocation only, and GOL-1085 removes ephemeral agents, so the
//! retry refuses every invocation of an ephemeral agent before it describes or starts anything.
//!
//! The retry sends the request with the scalar invoke, which cannot receive a stream. So before it
//! sends anything, it reads the agent type that the retry runs on, and refuses a method whose
//! result contains a stream. This is the agent type of the component revision that the
//! incarnation runs.

use crate::error::HintError;
use crate::error::service::MapServiceError;
use anyhow::bail;
use async_trait::async_trait;
use golem_client::ErrorInfo;
use golem_client::api::{
    AgentClient, ComponentClient, EnvironmentClient, InvocationClient, WorkerClient,
};
use golem_client::model::{
    AgentInvocationMode, AgentInvocationRequest, InvocationBackgroundFailure, InvocationKind,
    InvocationMethodResult, InvocationOutcome, InvocationState, InvocationToolResult,
    NativeToolDescribeRequest, NativeToolInvocationMode, NativeToolInvocationRequest,
};
use golem_common::base_model::api::error_code;
use golem_common::model::agent::{AgentMode, AgentTypeName, PublicMethodInput};
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicEntityInvocation, PublicEntityInvocationOperation,
    PublicOplogEntry, PublicOplogEntryAttribution, PublicOplogPageEntry,
};
use golem_common::model::{AgentId, IdempotencyKey, InvocationId, OwnedInvocationId};
use golem_common::schema::AgentTypeSchema;
use golem_common::schema::agent::contains_stream_in_graph;
use golem_common::schema::{
    ExternalSchemaValue, ExternalTypedSchemaValue, FromSchema, HostManagedKind, ResultValuePayload,
    SchemaValue, TypedSchemaValue,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uuid::Uuid;

#[cfg(test)]
mod tests;

/// Why the CLI does not retry an invocation. Each one stops the retry before it sends anything.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RetryError {
    #[error(
        "a standalone tool invocation cannot be retried yet (GOL-1417); retry an invocation of an agent method"
    )]
    StandaloneTool,
    #[error("the run of an agent's constructor cannot be retried")]
    Constructor,
    #[error(
        "invocation {invocation_id} belongs to an ephemeral agent, which runs one invocation only, so it cannot be retried (GOL-1085 removes ephemeral agents)"
    )]
    EphemeralUnsupported { invocation_id: String },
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
        "invocation {invocation_id} had its stdout or stderr attached, which a retry cannot attach again, so the retry would lose that output"
    )]
    NeedsStreamOutput { invocation_id: String },
    #[error(
        "the method of invocation {invocation_id} returns a stream, which a retry cannot receive yet (GOL-2387)"
    )]
    NeedsStreamResult { invocation_id: String },
    #[error(
        "the idempotency key {idempotency_key} is the key of invocation {invocation_id}, so it would return the original; retry with another key"
    )]
    ReusesOriginalKey {
        invocation_id: String,
        idempotency_key: String,
    },
    #[error(
        "tool {tool_name} or a middleware in its chain provisions files, so the start of its retry must be decided as `invoke-tool-with-files`, which does not exist yet"
    )]
    ReadsToolFiles { tool_name: String },
}

impl RetryError {
    /// The error code that the MCP tool of the command reports.
    pub fn code(&self) -> &'static str {
        match self {
            RetryError::StandaloneTool => "retry-standalone-tool",
            RetryError::Constructor => "retry-constructor",
            RetryError::EphemeralUnsupported { .. } => "retry-ephemeral-unsupported",
            RetryError::NotFinished { .. } => "retry-not-finished",
            RetryError::NotStarted { .. } => "retry-not-started",
            RetryError::RequestUnavailable { .. } => "retry-request-unavailable",
            RetryError::NeedsCards { .. } => "retry-needs-cards",
            RetryError::NeedsHostValues { .. } => "retry-needs-host-values",
            RetryError::NeedsStreamInput { .. } => "retry-needs-stream-input",
            RetryError::NeedsStreamOutput { .. } => "retry-needs-stream-output",
            RetryError::NeedsStreamResult { .. } => "retry-needs-stream-result",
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

/// The reads that find the agent type a retry runs on. An error of a read, such as a missing
/// agent type or a missing permission, stops the retry, so that its checks are never skipped.
#[async_trait]
pub trait RetryAgentTypes {
    /// The component that implements `agent_type` in the current deployment.
    async fn implementer(&self, agent_type: &AgentTypeName) -> anyhow::Result<ComponentId>;
    /// The component revision that the incarnation `fingerprint` of `agent_id` runs.
    async fn agent_revision(
        &self,
        agent_id: &AgentId,
        fingerprint: Uuid,
    ) -> anyhow::Result<ComponentRevision>;
    /// The agent types of `revision` of `component_id`.
    async fn component_revision(
        &self,
        component_id: &ComponentId,
        revision: ComponentRevision,
    ) -> anyhow::Result<Vec<AgentTypeSchema>>;
}

/// The registry and agent reads of [`RetryAgentTypes`] in one environment.
pub struct ServiceAgentTypes<'a, E, C, W> {
    pub environments: &'a E,
    pub components: &'a C,
    pub agents: &'a W,
    pub environment_id: Uuid,
    /// The current deployment of the environment; an environment without one has no agent types,
    /// so the read of an agent type fails.
    pub deployment_revision: Option<DeploymentRevision>,
}

#[async_trait]
impl<E, C, W> RetryAgentTypes for ServiceAgentTypes<'_, E, C, W>
where
    E: EnvironmentClient + Sync,
    C: ComponentClient + Sync,
    W: WorkerClient + Sync,
{
    async fn implementer(&self, agent_type: &AgentTypeName) -> anyhow::Result<ComponentId> {
        let Some(deployment_revision) = self.deployment_revision else {
            bail!(HintError::EnvironmentHasNoDeployment);
        };
        Ok(self
            .environments
            .get_deployment_agent_type(
                &self.environment_id,
                deployment_revision.into(),
                &agent_type.0,
            )
            .await
            .map_service_error()?
            .implemented_by
            .component_id)
    }

    async fn agent_revision(
        &self,
        agent_id: &AgentId,
        fingerprint: Uuid,
    ) -> anyhow::Result<ComponentRevision> {
        Ok(self
            .agents
            .get_worker_metadata(&self.environment_id, &agent_id.0, Some(&fingerprint))
            .await
            .map_service_error()?
            .component_revision)
    }

    async fn component_revision(
        &self,
        component_id: &ComponentId,
        revision: ComponentRevision,
    ) -> anyhow::Result<Vec<AgentTypeSchema>> {
        Ok(self
            .components
            .get_component_revision(&component_id.0, revision.into())
            .await
            .map_service_error()?
            .metadata
            .agent_types
            .into_iter()
            .map(|agent_type| agent_type.declaration)
            .collect())
    }
}

/// The requests of a retry in one environment.
pub struct InvocationRetry<'a, I, W, A, T> {
    pub invocations: &'a I,
    pub oplog_reads: &'a W,
    pub agents: &'a A,
    pub agent_types: &'a T,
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
        input: Box<TypedSchemaValue>,
    },
}

/// The operation whose invocations under a key the key check reads.
enum Operation<'a> {
    Method(&'a str),
    Tool(&'a str, &'a [String]),
}

/// The incarnation of the agent that owns the original, from its `Create` entry.
struct Incarnation {
    fingerprint: Uuid,
    agent_type_name: AgentTypeName,
    ephemeral: bool,
}

impl<I: InvocationClient, W: WorkerClient, A: AgentClient, T: RetryAgentTypes>
    InvocationRetry<'_, I, W, A, T>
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
        let incarnation = self.incarnation(agent_id).await?;
        if incarnation.ephemeral {
            return Err(RetryError::EphemeralUnsupported {
                invocation_id: original.to_string(),
            }
            .into());
        }
        // The end of the oplog before the state read: the attempt that the state read describes
        // started at or before it. See `recorded_request`. The page starts at the retained start,
        // because a page from an index that the oplog no longer retains is expired.
        let fence = self
            .oplog_reads
            .get_oplog(
                &self.environment_id,
                &agent_id.0,
                None,
                1,
                None,
                None,
                None,
                Some(&incarnation.fingerprint),
                None,
                None,
                None,
            )
            .await
            .map_service_error()?
            .last_index;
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
        let (start_index, recorded) = recorded_request(
            self.oplog_reads,
            &self.environment_id,
            agent_id,
            &incarnation.fingerprint,
            original,
            fence,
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
                let agent_type = self.agent_type(original, agent_id, &incarnation).await?;
                if returns_stream(&agent_type, &method) {
                    return Err(RetryError::NeedsStreamResult {
                        invocation_id: original.to_string(),
                    }
                    .into());
                }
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
                let root = root_tool_invocation(
                    self.oplog_reads,
                    &self.environment_id,
                    agent_id,
                    &incarnation.fingerprint,
                    original,
                    start_index,
                    self.page_size,
                    self.max_entry_bytes,
                )
                .await?
                .ok_or_else(|| RetryError::RequestUnavailable {
                    invocation_id: original.to_string(),
                    reason: "the oplog has no start of its tool command".to_string(),
                })?;
                if let Some(PublicEntityInvocationOperation::Tool(operation)) = &root.operation {
                    // The record does not keep the bytes that a live stdin attachment fed the
                    // original, so a retry cannot send them again.
                    if operation.has_stdin {
                        return Err(RetryError::NeedsStreamInput {
                            invocation_id: original.to_string(),
                        }
                        .into());
                    }
                    // A retry attaches no output streams: a command that requires one fails,
                    // and the output of an optional one is lost.
                    if operation.has_stdout || operation.has_stderr {
                        return Err(RetryError::NeedsStreamOutput {
                            invocation_id: original.to_string(),
                        }
                        .into());
                    }
                }
                self.refuse_original_key(
                    original,
                    agent_id,
                    Operation::Tool(&tool_name, &command_path),
                    idempotency_key,
                )
                .await?;
                self.retry_hosted_tool(
                    original,
                    agent_id,
                    &incarnation,
                    tool_name,
                    command_path,
                    *input,
                    root.env_overlay
                        .map(|overlay| overlay.into_iter().collect()),
                    idempotency_key,
                )
                .await
            }
        }
    }

    /// Starts the recorded tool command again on the incarnation that ran the original, on the
    /// deployment that the description of the tool names: the files check below holds for that
    /// deployment, and another deployment can have another implementation of the command. A
    /// deployment that changes between the description and admission gives
    /// `DEPLOYMENT_REVISION_MISMATCH`. The server refuses a tool that provisions files, itself
    /// or through a middleware in its chain, before it accepts anything: such a start must be
    /// decided as `invoke-tool-with-files`, which does not exist yet.
    #[allow(clippy::too_many_arguments)]
    async fn retry_hosted_tool(
        &self,
        original: &OwnedInvocationId,
        agent_id: &AgentId,
        incarnation: &Incarnation,
        tool_name: String,
        command_path: Vec<String>,
        input: TypedSchemaValue,
        env_overlay: Option<HashMap<String, String>>,
        idempotency_key: &IdempotencyKey,
    ) -> anyhow::Result<RetriedInvocation> {
        let described = self
            .agents
            .describe_tool(
                &self.environment_id,
                &NativeToolDescribeRequest {
                    agent_id: Some(agent_id.0),
                    tool_name: tool_name.clone(),
                },
            )
            .await
            .map_service_error()?;
        // The recorded path is canonical. The server resolves an alias of a command, so a
        // deployment that made a recorded name an alias would start another command.
        if let Some(canonical) = described.definition.canonical_command_path(&command_path)
            && canonical != command_path
        {
            return Err(RetryError::RequestUnavailable {
                invocation_id: original.to_string(),
                reason: format!(
                    "the current deployment of tool {tool_name} resolves its command `{}` to the command `{}`",
                    command_path.join(" "),
                    canonical.join(" ")
                ),
            }
            .into());
        }
        let response = self
            .agents
            .invoke_tool(
                &self.environment_id,
                Some(&idempotency_key.value),
                &NativeToolInvocationRequest {
                    agent_id: Some(agent_id.0),
                    tool_name: tool_name.clone(),
                    command_path,
                    input: Some(
                        ExternalTypedSchemaValue::try_from(input).map_err(anyhow::Error::msg)?,
                    ),
                    mode: NativeToolInvocationMode::Await,
                    schedule_at: None,
                    expected_fingerprint: Some(incarnation.fingerprint),
                    expected_deployment_revision: Some(described.deployment_revision),
                    refuse_provisioned_files: Some(true),
                    env_overlay,
                },
            )
            .await;
        let response = match response {
            Err(golem_client::Error::Item(error))
                if error.code() == Some(error_code::TOOL_PROVISIONS_FILES) =>
            {
                return Err(RetryError::ReadsToolFiles { tool_name }.into());
            }
            other => other.map_service_error()?,
        };
        Ok(RetriedInvocation {
            original_invocation_id: original.to_string(),
            invocation_id: response.invocation_id,
            idempotency_key: idempotency_key.value.clone(),
            result: response
                .result
                .map(|result| InvocationOutcome::Tool(InvocationToolResult { result })),
        })
    }

    /// The agent type that the retry runs on. The agent runs the component revision of its
    /// incarnation, which can be older than the current deployment.
    async fn agent_type(
        &self,
        original: &OwnedInvocationId,
        agent_id: &AgentId,
        incarnation: &Incarnation,
    ) -> anyhow::Result<AgentTypeSchema> {
        let name = &incarnation.agent_type_name;
        let component_id = self.agent_types.implementer(name).await?;
        let unavailable = |reason: String| RetryError::RequestUnavailable {
            invocation_id: original.to_string(),
            reason,
        };
        let revision = self
            .agent_types
            .agent_revision(agent_id, incarnation.fingerprint)
            .await?;
        self.agent_types
            .component_revision(&component_id, revision)
            .await?
            .into_iter()
            .find(|agent_type| &agent_type.type_name == name)
            .ok_or_else(|| {
                unavailable(format!(
                    "revision {revision} of the component that implements the agent type {name} does not declare it"
                ))
                .into()
            })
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
            ephemeral: create.agent_mode == AgentMode::Ephemeral,
        })
    }
}

/// The recorded request of `original`, and the index of the `AgentInvocationStarted` entry that
/// the history of the agent keeps. The search ends at the last entry of the oplog when it starts:
/// the original had finished by then, so its start is not later, and a log that keeps growing
/// does not keep the search going. The retry ignores the entries after that end, also when a page
/// holds them.
///
/// A revert drops a region of the oplog but leaves its entries in the oplog, and the key of a
/// reverted invocation gives a later invocation the same ID. So the search also reads the `Revert`
/// entries, and takes the start that no revert dropped. A revert drops only entries before it, so
/// the search drops a start when it reads the `Revert` entry, and keeps only the latest start.
///
/// `fence` is the last index of the oplog before the retry read the state of the original. A
/// key starts its invocation ID again only after a revert dropped the earlier start, so a kept
/// start after `fence` is a later attempt than the one whose state the retry checked, and the
/// retry is refused.
async fn recorded_request<W: WorkerClient>(
    oplog_reads: &W,
    environment_id: &Uuid,
    agent_id: &AgentId,
    fingerprint: &Uuid,
    original: &OwnedInvocationId,
    fence: u64,
    page_size: u64,
    max_entry_bytes: u64,
) -> anyhow::Result<(OplogIndex, PublicAgentInvocation)> {
    let query = format!(
        "revert OR (agent-invocation-started AND \"{}\")",
        original.uuid()
    );
    let mut cursor = None;
    let mut last_index = None;
    let mut kept = None;
    // The start entries that the retry does not read, which can be the original's.
    let mut too_large = Vec::new();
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
        // start entries with the invocation's ID and the `Revert` entries.
        for page_entry in page.entries {
            let entry = match page_entry {
                PublicOplogPageEntry::Included(entry)
                    if entry.oplog_index.as_u64() > last_index =>
                {
                    continue;
                }
                PublicOplogPageEntry::Included(entry) => entry,
                PublicOplogPageEntry::Omitted(omitted) => {
                    let start = omitted.entry_type == "AgentInvocationStarted";
                    if omitted.oplog_index.as_u64() > last_index
                        || !start && omitted.entry_type != "Revert"
                    {
                        continue;
                    }
                    if start && omitted.size > max_entry_bytes {
                        too_large.push((omitted.oplog_index, omitted.size));
                        continue;
                    }
                    oplog_reads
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
                        .map_err(anyhow::Error::msg)?
                }
            };
            match entry.entry {
                PublicOplogEntry::AgentInvocationStarted(params)
                    if params.invocation_id == original.id() =>
                {
                    kept = Some((entry.oplog_index, params.invocation));
                }
                PublicOplogEntry::Revert(params) => {
                    let region = params.dropped_region;
                    if kept
                        .as_ref()
                        .is_some_and(|(index, _)| region.contains(*index))
                    {
                        kept = None;
                    }
                    too_large.retain(|(index, _)| !region.contains(*index));
                }
                _ => {}
            }
        }
        match page.next {
            Some(next) if next.next_oplog_index <= last_index => cursor = Some(next),
            _ => break,
        }
    }
    if let Some((start_index, invocation)) = kept {
        if start_index.as_u64() > fence {
            return Err(RetryError::RequestUnavailable {
                invocation_id: original.to_string(),
                reason: "it started again after the retry read its state, as when a revert starts its key again; retry it again".to_string(),
            }
            .into());
        }
        return Ok((start_index, invocation));
    }
    Err(match too_large.first() {
        Some((_, size)) => RetryError::RequestUnavailable {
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

/// Whether the result of `method` of `agent_type` contains a stream, which the scalar invoke cannot
/// receive. A method that the agent type does not declare returns no stream here: the invoke then
/// refuses the request itself.
fn returns_stream(agent_type: &AgentTypeSchema, method: &str) -> bool {
    agent_type
        .methods
        .iter()
        .find(|declared| declared.name == method)
        .and_then(|declared| declared.output_schema.schema())
        .is_some_and(|output| contains_stream_in_graph(&agent_type.schema, output))
}

/// The root entity invocation of the hosted tool command that the `AgentInvocationStarted` entry
/// at `start_index` started: the `golem::entity::invoke` start with no ancestors whose enclosing
/// scope is this entry. It records the env overlay and the stream attachments of the original. The search
/// ends at the last entry of the oplog when it starts, as in [`recorded_request`].
async fn root_tool_invocation<W: WorkerClient>(
    oplog_reads: &W,
    environment_id: &Uuid,
    agent_id: &AgentId,
    fingerprint: &Uuid,
    original: &OwnedInvocationId,
    start_index: OplogIndex,
    page_size: u64,
    max_entry_bytes: u64,
) -> anyhow::Result<Option<PublicEntityInvocation>> {
    // Only the first read starts at an index: a read from an index scans the oplog prefix for
    // the component revision there, so the next pages follow the cursor.
    let mut from = Some(start_index.as_u64() + 1);
    let mut cursor = None;
    let mut too_large = None;
    let mut last_index = None;
    loop {
        let page = oplog_reads
            .get_oplog(
                environment_id,
                &agent_id.0,
                from.take(),
                page_size,
                cursor.as_ref(),
                None,
                None,
                Some(fingerprint),
                None,
                None,
                None,
            )
            .await
            .map_service_error()?;
        let last_index = *last_index.get_or_insert(page.last_index);
        for page_entry in page.entries {
            let (index, attribution, is_start) = match &page_entry {
                PublicOplogPageEntry::Included(entry) => (
                    entry.oplog_index,
                    &entry.attribution,
                    matches!(entry.entry, PublicOplogEntry::Start(_)),
                ),
                PublicOplogPageEntry::Omitted(omitted) => (
                    omitted.oplog_index,
                    &omitted.attribution,
                    omitted.entry_type == "Start",
                ),
            };
            let PublicOplogEntryAttribution::Entity(context) = attribution else {
                continue;
            };
            if !is_start || !context.ancestors.is_empty() || context.invocation.start_index != index
            {
                continue;
            }
            let entry = match page_entry {
                PublicOplogPageEntry::Included(entry) => entry,
                PublicOplogPageEntry::Omitted(omitted) if omitted.size > max_entry_bytes => {
                    // A start that the retry does not read can be the original's.
                    too_large = Some(omitted.size);
                    continue;
                }
                PublicOplogPageEntry::Omitted(omitted) => oplog_reads
                    .get_oplog_entry(
                        environment_id,
                        &agent_id.0,
                        index.as_u64(),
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
            if let PublicOplogEntry::Start(start) = &entry.entry
                && start.parent_start_index == Some(start_index)
                && let PublicOplogEntryAttribution::Entity(context) = entry.attribution
            {
                return Ok(Some(context.invocation));
            }
        }
        match page.next {
            Some(next) if next.next_oplog_index <= last_index => cursor = Some(next),
            _ => break,
        }
    }
    match too_large {
        Some(size) => Err(RetryError::RequestUnavailable {
            invocation_id: original.to_string(),
            reason: format!(
                "the start of its tool command can be the one of {size} bytes, larger than {max_entry_bytes} bytes"
            ),
        }
        .into()),
        None => Ok(None),
    }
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
        PublicAgentInvocation::AgentInitialization(_) => Err(Unretryable::Constructor),
        PublicAgentInvocation::ExternalTool(params) => {
            check_values(params.input.value())?;
            Ok(RetryRequest::HostedTool {
                tool_name: params.tool_name.clone(),
                command_path: params.command_path.clone(),
                input: Box::new(params.input.clone()),
            })
        }
        _ => Err(Unretryable::Request(
            "it is not an invocation of a method".to_string(),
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
            let mut found = Found::default();
            found.visit_json(&json);
            match serde_json::from_value::<ExternalSchemaValue>(json) {
                Ok(value) => (value.into_inner(), found.streams),
                // A stream reference fails the decoding before it reaches the other values, so
                // the refusal comes from the values in the JSON.
                Err(error) => {
                    return Err(found
                        .refusal()
                        .unwrap_or_else(|| Unretryable::Request(error.to_string())));
                }
            }
        }
    };
    check_values(&value)?;
    if streamed {
        return Err(Unretryable::StreamInput);
    }
    Ok(value)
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
    found.refusal().map_or(Ok(()), Err)
}

#[derive(Default)]
struct Found {
    cards: bool,
    host_values: bool,
    streams: bool,
}

impl Found {
    fn refusal(&self) -> Option<Unretryable> {
        if self.cards {
            Some(Unretryable::Cards)
        } else if self.host_values {
            Some(Unretryable::HostValues)
        } else if self.streams {
            Some(Unretryable::StreamInput)
        } else {
            None
        }
    }

    fn kind(&mut self, kind: HostManagedKind) {
        match kind {
            HostManagedKind::PermissionCard => self.cards = true,
            HostManagedKind::Secret | HostManagedKind::QuotaToken => self.host_values = true,
        }
    }

    fn placeholder(&mut self, text: &str) {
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

    /// Visits public JSON input, which refers to a stream as `{"kind": "stream", ...}`.
    fn visit_json(&mut self, json: &serde_json::Value) {
        match json {
            serde_json::Value::String(text) => self.placeholder(text),
            serde_json::Value::Object(object) => {
                if object.get("kind").and_then(serde_json::Value::as_str) == Some("stream") {
                    self.streams = true;
                }
                object.values().for_each(|value| self.visit_json(value));
            }
            serde_json::Value::Array(values) => {
                values.iter().for_each(|value| self.visit_json(value))
            }
            _ => {}
        }
    }

    fn visit(&mut self, value: &SchemaValue) {
        if let Some(kind) = HostManagedKind::from_value(value) {
            self.kind(kind);
            return;
        }
        match value {
            SchemaValue::String(text) => self.placeholder(text),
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

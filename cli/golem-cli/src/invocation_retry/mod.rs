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

use crate::error::service::MapServiceError;
use golem_client::api::{AgentClient, InvocationClient, WorkerClient};
use golem_client::model::{
    AgentInvocationMode, AgentInvocationRequest, InvocationBackgroundFailure, InvocationKind,
    InvocationMethodResult, InvocationOutcome, InvocationState,
};
use golem_common::model::agent::{AgentTypeName, PublicMethodInput};
use golem_common::model::oplog::{PublicAgentInvocation, PublicOplogEntry, PublicOplogPageEntry};
use golem_common::model::{AgentId, IdempotencyKey, InvocationId, OwnedInvocationId};
use golem_common::schema::{ExternalSchemaValue, FromSchema, SchemaValue, TypedSchemaValue};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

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
pub struct InvocationRetry<'a, I, W, A> {
    pub invocations: &'a I,
    pub oplog_reads: &'a W,
    pub agents: &'a A,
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
}

/// The incarnation of the agent that owns the original, from its `Create` entry.
struct Incarnation {
    fingerprint: Uuid,
    agent_type_name: AgentTypeName,
}

impl<I: InvocationClient, W: WorkerClient, A: AgentClient> InvocationRetry<'_, I, W, A> {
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
        let recorded = self
            .recorded_request(agent_id, &incarnation, original)
            .await?;
        let request = retry_request(&recorded).map_err(|reason| match reason {
            Unretryable::Constructor => RetryError::Constructor,
            Unretryable::Request(reason) => RetryError::RequestUnavailable {
                invocation_id: original.to_string(),
                reason,
            },
        })?;
        match request {
            RetryRequest::Method { method, parameters } => {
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
        }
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

    /// The recorded request of `original`, from its `AgentInvocationStarted` entry.
    async fn recorded_request(
        &self,
        agent_id: &AgentId,
        incarnation: &Incarnation,
        original: &OwnedInvocationId,
    ) -> anyhow::Result<PublicAgentInvocation> {
        let query = format!("agent-invocation-started AND \"{}\"", original.uuid());
        let mut cursor = None;
        let mut too_large = None;
        loop {
            let page = self
                .oplog_reads
                .get_oplog(
                    &self.environment_id,
                    &agent_id.0,
                    None,
                    self.page_size,
                    cursor.as_ref(),
                    Some(&query),
                    None,
                    Some(&incarnation.fingerprint),
                    None,
                    None,
                    None,
                )
                .await
                .map_service_error()?;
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
                    PublicOplogPageEntry::Omitted(omitted)
                        if omitted.size > self.max_entry_bytes =>
                    {
                        // A start entry that the retry does not read can be the original's.
                        too_large = Some(omitted.size);
                        continue;
                    }
                    PublicOplogPageEntry::Omitted(omitted) => self
                        .oplog_reads
                        .get_oplog_entry(
                            &self.environment_id,
                            &agent_id.0,
                            omitted.oplog_index.as_u64(),
                            Some(omitted.component_revision.into()),
                            None,
                            Some(&incarnation.fingerprint),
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
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        Err(match too_large {
            Some(size) => RetryError::RequestUnavailable {
                invocation_id: original.to_string(),
                reason: format!(
                    "its start entry can be the one of {size} bytes, larger than {} bytes",
                    self.max_entry_bytes
                ),
            },
            None => RetryError::NotStarted {
                invocation_id: original.to_string(),
            },
        }
        .into())
    }
}

/// Why a recorded request is not one that a retry sends.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Unretryable {
    Constructor,
    Request(String),
}

/// The request that a retry of the recorded invocation sends.
fn retry_request(recorded: &PublicAgentInvocation) -> Result<RetryRequest, Unretryable> {
    match recorded {
        PublicAgentInvocation::AgentMethodInvocation(params) => Ok(RetryRequest::Method {
            method: params.method_name.clone(),
            parameters: method_parameters(&params.function_input)?,
        }),
        PublicAgentInvocation::AgentInitialization(_) => Err(Unretryable::Constructor),
        _ => Err(Unretryable::Request(
            "it is not an invocation of a method".to_string(),
        )),
    }
}

/// The method parameters of a recorded method input.
fn method_parameters(function_input: &TypedSchemaValue) -> Result<SchemaValue, Unretryable> {
    let input = PublicMethodInput::from_value(function_input.value())
        .map_err(|error| Unretryable::Request(error.to_string()))?;
    match input {
        PublicMethodInput::Native { value, .. } => Ok(value),
        PublicMethodInput::PublicJson(raw) => {
            let json: serde_json::Value = serde_json::from_str(&raw)
                .map_err(|error| Unretryable::Request(error.to_string()))?;
            serde_json::from_value::<ExternalSchemaValue>(json)
                .map(ExternalSchemaValue::into_inner)
                .map_err(|error| Unretryable::Request(error.to_string()))
        }
    }
}

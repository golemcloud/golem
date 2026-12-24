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
use golem_common::schema::{
    ExternalSchemaValue, FromSchema, HostManagedKind, ResultValuePayload, SchemaValue,
    TypedSchemaValue,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[cfg(test)]
mod tests;

/// Why the CLI does not retry an invocation. Each one stops the retry before it sends anything.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RetryError {
    #[error(
        "a standalone tool invocation cannot be retried; retry an invocation of an agent method"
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
        "invocation {invocation_id} is a tool invocation hosted by an agent, which cannot be retried yet: the server does not bind a retry to the deployment revision and the agent incarnation that the CLI checked (GOL-2297), and a tool that reads static `File` config needs `invoke-tool-with-files` (GOL-1086)"
    )]
    HostedToolUnsupported { invocation_id: String },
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
            RetryError::HostedToolUnsupported { .. } => "retry-hosted-tool-unsupported",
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
struct RetryRequest {
    method: String,
    parameters: SchemaValue,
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
            Unretryable::HostedTool => RetryError::HostedToolUnsupported { invocation_id },
        })?;
        self.refuse_original_key(original, agent_id, &request.method, idempotency_key)
            .await?;
        self.retry_method(
            original,
            agent_id,
            &incarnation,
            request.method,
            request.parameters,
            idempotency_key,
        )
        .await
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
        method: &str,
        idempotency_key: &IdempotencyKey,
    ) -> anyhow::Result<()> {
        let original_id = original.to_string();
        let reused = self
            .invocations
            .lookup_invocations(
                &self.environment_id,
                Some(&agent_id.0),
                None,
                None,
                Some(method),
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

/// The recorded request of `original`, from the `AgentInvocationStarted` entry that the history
/// of the agent keeps. The search ends at the last entry of the oplog when it starts: the original
/// had finished by then, so its start is not later, and a log that keeps growing does not keep the
/// search going. The retry ignores the entries after that end, also when a page holds them.
///
/// A revert drops a region of the oplog but leaves its entries in the oplog, and the key of a
/// reverted invocation gives a later invocation the same ID. So the search also reads the `Revert`
/// entries, and takes the start that no revert dropped. A revert drops only entries before it, so
/// the search drops a start when it reads the `Revert` entry, and keeps only the latest start.
async fn recorded_request<W: WorkerClient>(
    oplog_reads: &W,
    environment_id: &Uuid,
    agent_id: &AgentId,
    fingerprint: &Uuid,
    original: &OwnedInvocationId,
    page_size: u64,
    max_entry_bytes: u64,
) -> anyhow::Result<PublicAgentInvocation> {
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
    if let Some((_, invocation)) = kept {
        return Ok(invocation);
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
    /// The request is a command of a tool hosted by the agent.
    HostedTool,
}

/// The request that a retry of the recorded invocation sends.
fn retry_request(recorded: &PublicAgentInvocation) -> Result<RetryRequest, Unretryable> {
    match recorded {
        PublicAgentInvocation::AgentMethodInvocation(params) => Ok(RetryRequest {
            method: params.method_name.clone(),
            parameters: method_parameters(&params.function_input)?,
        }),
        PublicAgentInvocation::AgentInitialization(_) => Err(Unretryable::Constructor),
        PublicAgentInvocation::ExternalTool(_) => Err(Unretryable::HostedTool),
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

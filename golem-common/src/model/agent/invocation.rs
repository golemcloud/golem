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

use desert_rust::BinaryCodec;

use super::{AgentMethodInput, InvocationOperation, InvocationStatus, TypedAgentConfigEntry};
use crate::base_model::caller::Caller;
use crate::base_model::{InvocationAncestors, LocalAncestors};
use crate::model::account::AccountId;
use crate::model::card::{RequestAuthority, ScopeCard};
use crate::model::component::ComponentRevision;
use crate::model::entity::EnvOverlay;
use crate::model::invocation_context::InvocationContextStack;
use crate::model::oplog::payload::types::{
    SerializableToolError, SerializableToolInvocationResult, SerializableToolRpcError,
};
use crate::model::oplog::types::AgentMetadataForGuests;
use crate::model::oplog::{OplogEntry, OplogIndex, RawSnapshotData};
use crate::model::tool::{ToolActivationSnapshot, ToolName};
use crate::model::webhook::WebhookRequest;
use crate::model::{AgentFingerprint, AgentId, InvocationId, Timestamp};
use crate::schema::{ResultValuePayload, SchemaGraph, SchemaValue, TypedSchemaValue};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentInvocationKind {
    AgentInitialization,
    AgentMethod,
    ManualUpdate,
    LoadSnapshot,
    SaveSnapshot,
    ProcessOplogEntries,
    ExternalTool,
    WebhookDelivery,
}

/// How a manual update waits for the agent to become idle.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct ManualUpdateDrain {
    /// The update fails when the agent is not idle within this time.
    pub timeout_nanos: u64,
    /// Request the cancellation of the running invocations and their background work.
    pub cancel_in_flight: bool,
    /// The end of the timeout. `None` for an update that was accepted without waking an agent
    /// that did not run: its timeout starts when the agent runs next.
    pub deadline: Option<Timestamp>,
}

impl Default for ManualUpdateDrain {
    fn default() -> Self {
        Self {
            timeout_nanos: 60_000_000_000,
            cancel_in_flight: false,
            deadline: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub enum AgentInvocation {
    ManualUpdate {
        /// Identifies this request; [`crate::model::ScheduledAction::ExpireUpdateDrain`] names it.
        idempotency_key: InvocationId,
        target_revision: ComponentRevision,
        /// Who asked for the update. It is not a caller: the update's snapshot save runs as the
        /// agent itself, never as the requester.
        requester: Caller,
        drain: ManualUpdateDrain,
    },
    AgentInitialization {
        idempotency_key: InvocationId,
        input: SchemaValue,
        invocation_context: InvocationContextStack,
        /// The call-tree ancestry of the invocation (see [`InvocationAncestors`]).
        ancestors: InvocationAncestors,
        caller: Caller,
    },
    AgentMethod {
        idempotency_key: InvocationId,
        method_name: String,
        input: AgentMethodInput,
        allow_streams: bool,
        invocation_context: InvocationContextStack,
        /// The call-tree ancestry of the invocation (see [`InvocationAncestors`]).
        ancestors: InvocationAncestors,
        caller: Caller,
        scope_card: Option<ScopeCard>,
        /// The authority of the request that starts the invocation. The recorded payload does not
        /// hold it, so an invocation that is read back has none. A read-only invocation without
        /// it neither uses nor fills the result cache, so `None` is also correct on a path that
        /// never reads the cache.
        authority: Option<RequestAuthority>,
    },
    ExternalTool {
        idempotency_key: InvocationId,
        tool_name: ToolName,
        command_path: Vec<String>,
        input: Box<TypedSchemaValue>,
        stdin: bool,
        stdout: bool,
        stderr: bool,
        activation: Box<ToolActivationSnapshot>,
        invocation_context: InvocationContextStack,
        /// The call-tree ancestry of the invocation (see [`InvocationAncestors`]).
        ancestors: InvocationAncestors,
        caller: Caller,
        scope_card: Option<ScopeCard>,
        env_overlay: EnvOverlay,
        /// The authority of the request that starts the invocation. The recorded payload holds it,
        /// because the tool can start after a restart. Without it no tool result is reused or
        /// stored.
        authority: Option<RequestAuthority>,
    },
    LoadSnapshot {
        idempotency_key: InvocationId,
        snapshot: RawSnapshotData, // TODO
        caller: Caller,
    },
    SaveSnapshot {
        idempotency_key: InvocationId,
        caller: Caller,
    },
    ProcessOplogEntries {
        idempotency_key: InvocationId,
        account_id: AccountId,
        config: Vec<TypedAgentConfigEntry>,
        metadata: AgentMetadataForGuests,
        first_entry_index: OplogIndex,
        entries: Vec<OplogEntry>,
        caller: Caller,
    },
    /// Delivers an accepted request of the owner's webhook `webhook_number`. The owner starts
    /// it; `caller` is the provenance of the sender.
    WebhookDelivery {
        idempotency_key: InvocationId,
        webhook_number: u64,
        accepted_at: Timestamp,
        request: Box<WebhookRequest>,
        caller: Caller,
    },
}

#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub enum AgentInvocationPayload {
    ManualUpdate {
        target_revision: ComponentRevision,
        /// Who asked for the update.
        requester: Caller,
        drain: ManualUpdateDrain,
    },
    AgentInitialization {
        input: SchemaValue,
        caller: Caller,
    },
    AgentMethod {
        method_name: String,
        input: AgentMethodInput,
        allow_streams: bool,
        caller: Caller,
        scope_card: Option<ScopeCard>,
    },
    ExternalTool {
        tool_name: ToolName,
        command_path: Vec<String>,
        input: Box<TypedSchemaValue>,
        stdin: bool,
        stdout: bool,
        stderr: bool,
        activation: Box<ToolActivationSnapshot>,
        caller: Caller,
        scope_card: Option<ScopeCard>,
        env_overlay: EnvOverlay,
        /// The authority of the first request with this invocation ID. A later request with the
        /// same ID can have another one.
        authority: Option<RequestAuthority>,
    },
    LoadSnapshot {
        snapshot: RawSnapshotData,
        caller: Caller,
    },
    SaveSnapshot {
        caller: Caller,
    },
    ProcessOplogEntries {
        account_id: AccountId,
        config: Vec<TypedAgentConfigEntry>,
        metadata: AgentMetadataForGuests,
        first_entry_index: OplogIndex,
        entries: Vec<crate::model::oplog::OplogEntry>,
        caller: Caller,
    },
    WebhookDelivery {
        webhook_number: u64,
        accepted_at: Timestamp,
        request: Box<WebhookRequest>,
        caller: Caller,
    },
}

/// What an accepted request runs. The request entries of the oplog hold it next to the
/// [`StoredAgentInvocationPayload`], so a reader learns it without decoding or downloading the
/// payload. Each variant names the [`AgentInvocationPayload`] variant it rebuilds.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub enum InvocationRequestOperation {
    ManualUpdate {
        target_revision: ComponentRevision,
    },
    AgentInitialization,
    AgentMethod {
        method_name: String,
    },
    ExternalTool {
        tool_name: ToolName,
        command_path: Vec<String>,
    },
    LoadSnapshot,
    SaveSnapshot,
    ProcessOplogEntries,
    /// A delivery of the webhook `webhook_number`, with the size of its request in bytes
    /// ([`WebhookRequest::size_bytes`]), so that the queued bytes of the webhook are known
    /// without its payload.
    WebhookDelivery {
        webhook_number: u64,
        request_bytes: u64,
    },
}

impl InvocationRequestOperation {
    /// What this invocation runs. `None` for a manual update, which is not an invocation of the
    /// agent.
    pub fn operation(&self) -> Option<InvocationOperation> {
        match self {
            Self::ManualUpdate { .. } => None,
            Self::AgentInitialization => Some(InvocationOperation::Constructor),
            Self::AgentMethod { method_name } => {
                Some(InvocationOperation::Method(method_name.clone()))
            }
            Self::ExternalTool {
                tool_name,
                command_path,
            } => Some(InvocationOperation::tool(tool_name, command_path)),
            Self::LoadSnapshot
            | Self::SaveSnapshot
            | Self::ProcessOplogEntries
            | Self::WebhookDelivery { .. } => Some(InvocationOperation::Internal),
        }
    }

    pub fn manual_update_target(&self) -> Option<ComponentRevision> {
        match self {
            Self::ManualUpdate { target_revision } => Some(*target_revision),
            _ => None,
        }
    }
}

/// An [`AgentInvocationPayload`] without its [`InvocationRequestOperation`], as the request
/// entries of the oplog store it.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub enum StoredAgentInvocationPayload {
    ManualUpdate {
        /// Who asked for the update.
        requester: Caller,
        drain: ManualUpdateDrain,
    },
    AgentInitialization {
        input: SchemaValue,
        caller: Caller,
    },
    AgentMethod {
        input: AgentMethodInput,
        allow_streams: bool,
        caller: Caller,
        scope_card: Option<ScopeCard>,
    },
    ExternalTool {
        input: Box<TypedSchemaValue>,
        stdin: bool,
        stdout: bool,
        stderr: bool,
        activation: Box<ToolActivationSnapshot>,
        caller: Caller,
        scope_card: Option<ScopeCard>,
        env_overlay: EnvOverlay,
        /// The authority of the first request with this invocation ID. A later request with the
        /// same ID can have another one.
        authority: Option<RequestAuthority>,
    },
    LoadSnapshot {
        snapshot: RawSnapshotData,
        caller: Caller,
    },
    SaveSnapshot {
        caller: Caller,
    },
    ProcessOplogEntries {
        account_id: AccountId,
        config: Vec<TypedAgentConfigEntry>,
        metadata: AgentMetadataForGuests,
        first_entry_index: OplogIndex,
        entries: Vec<crate::model::oplog::OplogEntry>,
        caller: Caller,
    },
    WebhookDelivery {
        accepted_at: Timestamp,
        request: Box<WebhookRequest>,
        caller: Caller,
    },
}

impl StoredAgentInvocationPayload {
    /// The full payload of the request whose entry holds `operation`.
    pub fn with_operation(
        self,
        operation: InvocationRequestOperation,
    ) -> Result<AgentInvocationPayload, String> {
        type Op = InvocationRequestOperation;
        Ok(match (self, operation) {
            (Self::ManualUpdate { requester, drain }, Op::ManualUpdate { target_revision }) => {
                AgentInvocationPayload::ManualUpdate {
                    target_revision,
                    requester,
                    drain,
                }
            }
            (Self::AgentInitialization { input, caller }, Op::AgentInitialization) => {
                AgentInvocationPayload::AgentInitialization { input, caller }
            }
            (
                Self::AgentMethod {
                    input,
                    allow_streams,
                    caller,
                    scope_card,
                },
                Op::AgentMethod { method_name },
            ) => AgentInvocationPayload::AgentMethod {
                method_name,
                input,
                allow_streams,
                caller,
                scope_card,
            },
            (
                Self::ExternalTool {
                    input,
                    stdin,
                    stdout,
                    stderr,
                    activation,
                    caller,
                    scope_card,
                    env_overlay,
                    authority,
                },
                Op::ExternalTool {
                    tool_name,
                    command_path,
                },
            ) => AgentInvocationPayload::ExternalTool {
                tool_name,
                command_path,
                input,
                stdin,
                stdout,
                stderr,
                activation,
                caller,
                scope_card,
                env_overlay,
                authority,
            },
            (Self::LoadSnapshot { snapshot, caller }, Op::LoadSnapshot) => {
                AgentInvocationPayload::LoadSnapshot { snapshot, caller }
            }
            (Self::SaveSnapshot { caller }, Op::SaveSnapshot) => {
                AgentInvocationPayload::SaveSnapshot { caller }
            }
            (
                Self::ProcessOplogEntries {
                    account_id,
                    config,
                    metadata,
                    first_entry_index,
                    entries,
                    caller,
                },
                Op::ProcessOplogEntries,
            ) => AgentInvocationPayload::ProcessOplogEntries {
                account_id,
                config,
                metadata,
                first_entry_index,
                entries,
                caller,
            },
            (
                Self::WebhookDelivery {
                    accepted_at,
                    request,
                    caller,
                },
                Op::WebhookDelivery {
                    webhook_number,
                    request_bytes,
                },
            ) if request.size_bytes() == request_bytes => AgentInvocationPayload::WebhookDelivery {
                webhook_number,
                accepted_at,
                request,
                caller,
            },
            (payload, operation) => {
                return Err(format!(
                    "the stored invocation payload {} does not match the operation {operation:?}",
                    payload.variant_name()
                ));
            }
        })
    }

    fn variant_name(&self) -> &'static str {
        match self {
            Self::ManualUpdate { .. } => "ManualUpdate",
            Self::AgentInitialization { .. } => "AgentInitialization",
            Self::AgentMethod { .. } => "AgentMethod",
            Self::ExternalTool { .. } => "ExternalTool",
            Self::LoadSnapshot { .. } => "LoadSnapshot",
            Self::SaveSnapshot { .. } => "SaveSnapshot",
            Self::ProcessOplogEntries { .. } => "ProcessOplogEntries",
            Self::WebhookDelivery { .. } => "WebhookDelivery",
        }
    }
}

impl AgentInvocationPayload {
    /// What this invocation runs. `None` for a manual update, which is not an invocation of the
    /// agent.
    pub fn operation(&self) -> Option<InvocationOperation> {
        self.request_operation().operation()
    }

    pub fn request_operation(&self) -> InvocationRequestOperation {
        match self {
            Self::ManualUpdate {
                target_revision, ..
            } => InvocationRequestOperation::ManualUpdate {
                target_revision: *target_revision,
            },
            Self::AgentInitialization { .. } => InvocationRequestOperation::AgentInitialization,
            Self::AgentMethod { method_name, .. } => InvocationRequestOperation::AgentMethod {
                method_name: method_name.clone(),
            },
            Self::ExternalTool {
                tool_name,
                command_path,
                ..
            } => InvocationRequestOperation::ExternalTool {
                tool_name: tool_name.clone(),
                command_path: command_path.clone(),
            },
            Self::LoadSnapshot { .. } => InvocationRequestOperation::LoadSnapshot,
            Self::SaveSnapshot { .. } => InvocationRequestOperation::SaveSnapshot,
            Self::ProcessOplogEntries { .. } => InvocationRequestOperation::ProcessOplogEntries,
            Self::WebhookDelivery {
                webhook_number,
                request,
                ..
            } => InvocationRequestOperation::WebhookDelivery {
                webhook_number: *webhook_number,
                request_bytes: request.size_bytes(),
            },
        }
    }

    /// Splits the payload into the operation its request entry holds and the payload it stores.
    pub fn into_stored(self) -> (InvocationRequestOperation, StoredAgentInvocationPayload) {
        type Op = InvocationRequestOperation;
        type Stored = StoredAgentInvocationPayload;
        match self {
            Self::ManualUpdate {
                target_revision,
                requester,
                drain,
            } => (
                Op::ManualUpdate { target_revision },
                Stored::ManualUpdate { requester, drain },
            ),
            Self::AgentInitialization { input, caller } => (
                Op::AgentInitialization,
                Stored::AgentInitialization { input, caller },
            ),
            Self::AgentMethod {
                method_name,
                input,
                allow_streams,
                caller,
                scope_card,
            } => (
                Op::AgentMethod { method_name },
                Stored::AgentMethod {
                    input,
                    allow_streams,
                    caller,
                    scope_card,
                },
            ),
            Self::ExternalTool {
                tool_name,
                command_path,
                input,
                stdin,
                stdout,
                stderr,
                activation,
                caller,
                scope_card,
                env_overlay,
                authority,
            } => (
                Op::ExternalTool {
                    tool_name,
                    command_path,
                },
                Stored::ExternalTool {
                    input,
                    stdin,
                    stdout,
                    stderr,
                    activation,
                    caller,
                    scope_card,
                    env_overlay,
                    authority,
                },
            ),
            Self::LoadSnapshot { snapshot, caller } => {
                (Op::LoadSnapshot, Stored::LoadSnapshot { snapshot, caller })
            }
            Self::SaveSnapshot { caller } => (Op::SaveSnapshot, Stored::SaveSnapshot { caller }),
            Self::ProcessOplogEntries {
                account_id,
                config,
                metadata,
                first_entry_index,
                entries,
                caller,
            } => (
                Op::ProcessOplogEntries,
                Stored::ProcessOplogEntries {
                    account_id,
                    config,
                    metadata,
                    first_entry_index,
                    entries,
                    caller,
                },
            ),
            Self::WebhookDelivery {
                webhook_number,
                accepted_at,
                request,
                caller,
            } => (
                Op::WebhookDelivery {
                    webhook_number,
                    request_bytes: request.size_bytes(),
                },
                Stored::WebhookDelivery {
                    accepted_at,
                    request,
                    caller,
                },
            ),
        }
    }

    /// Compares the caller's execution contract, not deployment-time tool resolution.
    /// Tracing and scheduling metadata are stored outside the payload.
    pub fn same_caller_request(&self, other: &Self) -> bool {
        self.same_caller_request_decoding(other, |_| None, false)
    }

    /// Like [`Self::same_caller_request`], but compares method inputs captured in different
    /// representations, such as native REST input and public session JSON, by the values
    /// `decode` gives for them. The stream permission of a request belongs to its transport,
    /// not to its identity, so a trigger and a later awaited call with one key match.
    ///
    /// `self` is the accepted request and `other` the repeated one. External REST input forbids
    /// host-managed capabilities in the result, so a repeated external REST request matches by
    /// value an accepted request of another representation only when `result_admits_external_rest`
    /// says that the method's result type has no host-managed capability.
    pub fn same_caller_request_decoding(
        &self,
        other: &Self,
        decode: impl Fn(&AgentMethodInput) -> Option<SchemaValue>,
        result_admits_external_rest: bool,
    ) -> bool {
        self.same_request_decoding(other, decode, result_admits_external_rest, true)
    }

    /// Like [`Self::same_caller_request_decoding`], for a route session: every client of a route
    /// shares its sessions, so an agent method request is the same request from any caller. The
    /// method, the input and the attached card are still compared.
    pub fn same_route_session_request_decoding(
        &self,
        other: &Self,
        decode: impl Fn(&AgentMethodInput) -> Option<SchemaValue>,
        result_admits_external_rest: bool,
    ) -> bool {
        self.same_request_decoding(other, decode, result_admits_external_rest, false)
    }

    fn same_request_decoding(
        &self,
        other: &Self,
        decode: impl Fn(&AgentMethodInput) -> Option<SchemaValue>,
        result_admits_external_rest: bool,
        compare_method_caller: bool,
    ) -> bool {
        match (self, other) {
            (
                Self::AgentInitialization { input, caller },
                Self::AgentInitialization {
                    input: other_input,
                    caller: other_caller,
                },
            ) => caller == other_caller && schema_value_same_request(input, other_input),
            (
                Self::AgentMethod {
                    method_name,
                    input,
                    caller,
                    scope_card,
                    ..
                },
                Self::AgentMethod {
                    method_name: other_method,
                    input: other_input,
                    caller: other_caller,
                    scope_card: other_card,
                    ..
                },
            ) => {
                method_name == other_method
                    && (!compare_method_caller || caller == other_caller)
                    && scope_card == other_card
                    && (input == other_input
                        || (input.is_external_rest()
                            || !other_input.is_external_rest()
                            || result_admits_external_rest)
                            && decode(input).zip(decode(other_input)).is_some_and(
                                |(input, other_input)| {
                                    schema_value_same_request(&input, &other_input)
                                },
                            ))
            }
            (
                Self::ExternalTool {
                    tool_name,
                    command_path,
                    input,
                    stdin,
                    stdout,
                    stderr,
                    caller,
                    scope_card,
                    env_overlay,
                    ..
                },
                Self::ExternalTool {
                    tool_name: other_tool,
                    command_path: other_path,
                    input: other_input,
                    stdin: other_stdin,
                    stdout: other_stdout,
                    stderr: other_stderr,
                    caller: other_caller,
                    scope_card: other_card,
                    env_overlay: other_env_overlay,
                    ..
                },
            ) => {
                tool_name == other_tool
                    && env_overlay == other_env_overlay
                    && command_path == other_path
                    && input.graph() == other_input.graph()
                    && schema_value_same_request(input.value(), other_input.value())
                    && stdin == other_stdin
                    && stdout == other_stdout
                    && stderr == other_stderr
                    && caller == other_caller
                    && scope_card == other_card
            }
            // The acceptance time is the executor's, not the sender's.
            (
                Self::WebhookDelivery {
                    webhook_number,
                    request,
                    caller,
                    ..
                },
                Self::WebhookDelivery {
                    webhook_number: other_number,
                    request: other_request,
                    caller: other_caller,
                    ..
                },
            ) => {
                webhook_number == other_number && request == other_request && caller == other_caller
            }
            _ => self == other,
        }
    }
}

/// Compares stored request values without losing NaN payloads or the sign of zero.
/// Non-float leaves, including stream identities and capabilities, retain their equality.
fn schema_value_same_request(a: &SchemaValue, b: &SchemaValue) -> bool {
    fn opt_same(a: &Option<Box<SchemaValue>>, b: &Option<Box<SchemaValue>>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => schema_value_same_request(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    match (a, b) {
        (SchemaValue::F32(a), SchemaValue::F32(b)) => a.to_bits() == b.to_bits(),
        (SchemaValue::F64(a), SchemaValue::F64(b)) => a.to_bits() == b.to_bits(),
        (SchemaValue::Record { fields: a }, SchemaValue::Record { fields: b })
        | (SchemaValue::Tuple { elements: a }, SchemaValue::Tuple { elements: b })
        | (SchemaValue::List { elements: a }, SchemaValue::List { elements: b })
        | (SchemaValue::FixedList { elements: a }, SchemaValue::FixedList { elements: b }) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|(a, b)| schema_value_same_request(a, b))
        }
        (SchemaValue::Map { entries: a }, SchemaValue::Map { entries: b }) => {
            a.len() == b.len()
                && a.iter().zip(b).all(|((ak, av), (bk, bv))| {
                    schema_value_same_request(ak, bk) && schema_value_same_request(av, bv)
                })
        }
        (SchemaValue::Variant(a), SchemaValue::Variant(b)) => {
            a.case == b.case && opt_same(&a.payload, &b.payload)
        }
        (SchemaValue::Option { inner: a }, SchemaValue::Option { inner: b }) => opt_same(a, b),
        (SchemaValue::Result(a), SchemaValue::Result(b)) => match (a, b) {
            (ResultValuePayload::Ok { value: a }, ResultValuePayload::Ok { value: b })
            | (ResultValuePayload::Err { value: a }, ResultValuePayload::Err { value: b }) => {
                opt_same(a, b)
            }
            _ => false,
        },
        (SchemaValue::Union(a), SchemaValue::Union(b)) => {
            a.tag == b.tag && schema_value_same_request(&a.body, &b.body)
        }
        _ => a == b,
    }
}

#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub enum AgentInvocationResult {
    AgentInitialization,
    AgentMethod {
        output: SchemaValue,
    },
    ManualUpdate,
    LoadSnapshot {
        error: Option<String>,
    },
    SaveSnapshot {
        snapshot: Result<RawSnapshotData, String>,
    },
    ProcessOplogEntries {
        error: Option<String>,
    },
    ExternalTool {
        result: Result<SerializableToolInvocationResult, SerializableToolRpcError>,
    },
}

/// An [`AgentInvocationResult`] as `AgentInvocationFinished` holds it. The `ToolResultContract`
/// entry that `AgentInvocationFinished` names holds the schema of a tool value.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub enum RecordedInvocationResult {
    Other(AgentInvocationResult),
    /// The value is `None` when the command declares no result.
    ExternalTool(Result<Option<SchemaValue>, SerializableToolRpcError>),
}

impl From<AgentInvocationResult> for RecordedInvocationResult {
    fn from(result: AgentInvocationResult) -> Self {
        match result {
            AgentInvocationResult::ExternalTool { result } => Self::ExternalTool(
                result.map(|result| result.result.map(|value| value.into_parts().1)),
            ),
            result => Self::Other(result),
        }
    }
}

impl RecordedInvocationResult {
    /// Whether the result is a tool value whose schema the record leaves out.
    pub fn has_declared_schema(&self) -> bool {
        matches!(self, Self::ExternalTool(Ok(Some(_))))
    }

    /// The typed result, with `declared` as the schema of a tool value.
    pub fn into_result(
        self,
        declared: Option<SchemaGraph>,
    ) -> Result<AgentInvocationResult, String> {
        Ok(match self {
            Self::Other(result) => result,
            Self::ExternalTool(result) => AgentInvocationResult::ExternalTool {
                result: match result {
                    Ok(value) => Ok(SerializableToolInvocationResult {
                        result: match value {
                            Some(value) => Some(Box::new(TypedSchemaValue::new(
                                declared.ok_or("recorded tool result has no declared schema")?,
                                value,
                            ))),
                            None => None,
                        },
                    }),
                    Err(error) => Err(error),
                },
            },
        })
    }
}

#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub struct AgentInvocationOutput {
    pub result: AgentInvocationResult,
    pub consumed_fuel: Option<u64>,
    pub invocation_status: Option<InvocationStatus>,
    pub component_revision: Option<ComponentRevision>,
    /// Final target of this invocation. Ephemeral invocations include their
    /// generated one-shot phantom ID. `None` when produced by a legacy executor
    /// or within the worker runtime before transport metadata is attached.
    pub agent_id: Option<AgentId>,
    /// Final idempotency key for this invocation. `None` when produced by a
    /// legacy executor or within the worker runtime before transport metadata
    /// is attached.
    pub idempotency_key: Option<InvocationId>,
    /// Oplog index of the agent right after this invocation completed. `None`
    /// for synthetic outputs (e.g. lookup-only status responses) or for legacy
    /// executors that did not report it.
    pub oplog_index: Option<OplogIndex>,
    /// Per-instance fingerprint of the agent that produced this invocation
    /// result. `None` for synthetic outputs (e.g. lookup-only status responses)
    /// or for legacy executors that did not report it.
    pub agent_fingerprint: Option<AgentFingerprint>,
    /// The failure that made the agent give up during the background work of this invocation,
    /// after its result was recorded. Only a result lookup sets it.
    pub background_failure: Option<BackgroundFailure>,
}

/// How the agent gave up during the background work of an invocation whose result it had
/// recorded.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub enum BackgroundFailure {
    /// The background work trapped and the retry policy gave up.
    Trapped {
        error: crate::model::oplog::AgentError,
        stderr: String,
    },
    /// The background work exited the agent.
    Exited,
}

/// Compares two schema-native values for replay equivalence. This is the same
/// as structural equality except that `NaN` floats compare equal (so that a
/// replayed invocation result carrying a `NaN` is not spuriously reported as
/// diverging).
fn schema_value_replay_equivalent(a: &SchemaValue, b: &SchemaValue) -> bool {
    fn opt_box_equiv(a: &Option<Box<SchemaValue>>, b: &Option<Box<SchemaValue>>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => schema_value_replay_equivalent(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    fn slice_equiv(xs: &[SchemaValue], ys: &[SchemaValue]) -> bool {
        xs.len() == ys.len()
            && xs
                .iter()
                .zip(ys.iter())
                .all(|(x, y)| schema_value_replay_equivalent(x, y))
    }

    match (a, b) {
        (SchemaValue::F32(x), SchemaValue::F32(y)) => (x.is_nan() && y.is_nan()) || x == y,
        (SchemaValue::F64(x), SchemaValue::F64(y)) => (x.is_nan() && y.is_nan()) || x == y,
        (SchemaValue::Record { fields: xs }, SchemaValue::Record { fields: ys })
        | (SchemaValue::Tuple { elements: xs }, SchemaValue::Tuple { elements: ys })
        | (SchemaValue::List { elements: xs }, SchemaValue::List { elements: ys })
        | (SchemaValue::FixedList { elements: xs }, SchemaValue::FixedList { elements: ys }) => {
            slice_equiv(xs, ys)
        }
        (SchemaValue::Map { entries: xs }, SchemaValue::Map { entries: ys }) => {
            xs.len() == ys.len()
                && xs.iter().zip(ys.iter()).all(|((xk, xv), (yk, yv))| {
                    schema_value_replay_equivalent(xk, yk) && schema_value_replay_equivalent(xv, yv)
                })
        }
        (SchemaValue::Variant(a), SchemaValue::Variant(b)) => {
            a.case == b.case && opt_box_equiv(&a.payload, &b.payload)
        }
        (SchemaValue::Option { inner: a }, SchemaValue::Option { inner: b }) => opt_box_equiv(a, b),
        (SchemaValue::Result(a), SchemaValue::Result(b)) => match (a, b) {
            (ResultValuePayload::Ok { value: a }, ResultValuePayload::Ok { value: b })
            | (ResultValuePayload::Err { value: a }, ResultValuePayload::Err { value: b }) => {
                opt_box_equiv(a, b)
            }
            _ => false,
        },
        (SchemaValue::Union(a), SchemaValue::Union(b)) => {
            a.tag == b.tag && schema_value_replay_equivalent(&a.body, &b.body)
        }
        _ => a == b,
    }
}

impl AgentInvocationResult {
    pub fn replay_equivalent(&self, other: &AgentInvocationResult) -> bool {
        match (self, other) {
            (
                AgentInvocationResult::AgentInitialization,
                AgentInvocationResult::AgentInitialization,
            ) => true,
            (
                AgentInvocationResult::AgentMethod { output: a },
                AgentInvocationResult::AgentMethod { output: b },
            ) => schema_value_replay_equivalent(a, b),
            (AgentInvocationResult::ManualUpdate, AgentInvocationResult::ManualUpdate) => true,
            (
                AgentInvocationResult::LoadSnapshot { error: a },
                AgentInvocationResult::LoadSnapshot { error: b },
            ) => a == b,
            (
                AgentInvocationResult::SaveSnapshot { snapshot: a },
                AgentInvocationResult::SaveSnapshot { snapshot: b },
            ) => a == b,
            (
                AgentInvocationResult::ProcessOplogEntries { error: a },
                AgentInvocationResult::ProcessOplogEntries { error: b },
            ) => a == b,
            (
                AgentInvocationResult::ExternalTool { result: a },
                AgentInvocationResult::ExternalTool { result: b },
            ) => match (a, b) {
                (Ok(a), Ok(b)) => match (&a.result, &b.result) {
                    (Some(a), Some(b)) => {
                        a.graph() == b.graph()
                            && schema_value_replay_equivalent(a.value(), b.value())
                    }
                    (None, None) => true,
                    _ => false,
                },
                (
                    Err(SerializableToolRpcError::RemoteToolError(a)),
                    Err(SerializableToolRpcError::RemoteToolError(b)),
                ) => match (a.as_ref(), b.as_ref()) {
                    (
                        SerializableToolError::CustomError(a),
                        SerializableToolError::CustomError(b),
                    ) => {
                        a.name == b.name
                            && a.payload.graph() == b.payload.graph()
                            && schema_value_replay_equivalent(a.payload.value(), b.payload.value())
                    }
                    _ => a == b,
                },
                (Err(a), Err(b)) => a == b,
                _ => false,
            },
            _ => false,
        }
    }

    /// The schema of a tool value.
    pub fn tool_schema(&self) -> Option<&SchemaGraph> {
        match self {
            Self::ExternalTool { result: Ok(result) } => {
                result.result.as_ref().map(|value| value.graph())
            }
            _ => None,
        }
    }

    /// Wraps this result for `Debug` rendering that redacts any host-managed
    /// capability material (`Secret` / `QuotaToken`) in the embedded
    /// invocation output. Use at tracing / diagnostic / error-formatting
    /// boundaries instead of the derived `Debug`.
    pub fn redacted_debug(&self) -> RedactedAgentInvocationResult<'_> {
        RedactedAgentInvocationResult(self)
    }
}

/// `Debug` wrapper produced by [`AgentInvocationResult::redacted_debug`].
pub struct RedactedAgentInvocationResult<'a>(&'a AgentInvocationResult);

impl std::fmt::Debug for RedactedAgentInvocationResult<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            AgentInvocationResult::AgentMethod { output } => f
                .debug_struct("AgentMethod")
                .field(
                    "output",
                    &crate::schema::redacted_schema_value_debug(output),
                )
                .finish(),
            AgentInvocationResult::ExternalTool { result } => {
                let mut debug = f.debug_struct("ExternalTool");
                match result {
                    Ok(result) => match &result.result {
                        Some(value) => debug.field(
                            "result",
                            &format_args!(
                                "Ok({:?})",
                                crate::schema::redact_host_managed_typed_value((**value).clone())
                            ),
                        ),
                        None => debug.field("result", &"Ok(None)"),
                    },
                    Err(SerializableToolRpcError::RemoteToolError(error)) => match error.as_ref() {
                        crate::base_model::tool::SerializableToolError::CustomError(value) => debug
                            .field(
                                "result",
                                &format_args!(
                                    "Err(RemoteToolError(CustomError {{ name: {:?}, payload: {:?} }}))",
                                    value.name,
                                    crate::schema::redact_host_managed_typed_value(value.payload.clone())
                                ),
                            ),
                        error => {
                            debug.field("result", &format_args!("Err(RemoteToolError({error:?}))"))
                        }
                    },
                    Err(error) => debug.field("result", &format_args!("Err({error:?})")),
                };
                debug.finish()
            }
            other => std::fmt::Debug::fmt(other, f),
        }
    }
}

impl AgentInvocation {
    pub fn from_parts(
        idempotency_key: InvocationId,
        payload: AgentInvocationPayload,
        invocation_context: InvocationContextStack,
        ancestors: InvocationAncestors,
    ) -> Self {
        match payload {
            AgentInvocationPayload::ManualUpdate {
                target_revision,
                requester,
                drain,
            } => Self::ManualUpdate {
                idempotency_key,
                target_revision,
                requester,
                drain,
            },
            AgentInvocationPayload::AgentInitialization { input, caller } => {
                Self::AgentInitialization {
                    idempotency_key,
                    input,
                    invocation_context,
                    ancestors,
                    caller,
                }
            }
            AgentInvocationPayload::AgentMethod {
                method_name,
                input,
                allow_streams,
                caller,
                scope_card,
            } => Self::AgentMethod {
                idempotency_key,
                method_name,
                input,
                allow_streams,
                invocation_context,
                ancestors,
                caller,
                scope_card,
                authority: None,
            },
            AgentInvocationPayload::ExternalTool {
                tool_name,
                command_path,
                input,
                stdin,
                stdout,
                stderr,
                activation,
                caller,
                scope_card,
                env_overlay,
                authority,
            } => Self::ExternalTool {
                idempotency_key,
                tool_name,
                command_path,
                input,
                stdin,
                stdout,
                stderr,
                activation,
                invocation_context,
                ancestors,
                caller,
                scope_card,
                env_overlay,
                authority,
            },
            AgentInvocationPayload::LoadSnapshot { snapshot, caller } => Self::LoadSnapshot {
                idempotency_key,
                snapshot,
                caller,
            },
            AgentInvocationPayload::SaveSnapshot { caller } => Self::SaveSnapshot {
                idempotency_key,
                caller,
            },
            AgentInvocationPayload::ProcessOplogEntries {
                account_id,
                config,
                metadata,
                first_entry_index,
                entries,
                caller,
            } => Self::ProcessOplogEntries {
                idempotency_key,
                account_id,
                config,
                metadata,
                first_entry_index,
                entries,
                caller,
            },
            AgentInvocationPayload::WebhookDelivery {
                webhook_number,
                accepted_at,
                request,
                caller,
            } => Self::WebhookDelivery {
                idempotency_key,
                webhook_number,
                accepted_at,
                request,
                caller,
            },
        }
    }

    pub fn into_parts(
        self,
    ) -> (
        InvocationId,
        AgentInvocationPayload,
        InvocationContextStack,
        InvocationAncestors,
    ) {
        match self {
            Self::ManualUpdate {
                idempotency_key,
                target_revision,
                requester,
                drain,
            } => (
                idempotency_key,
                AgentInvocationPayload::ManualUpdate {
                    target_revision,
                    requester,
                    drain,
                },
                InvocationContextStack::fresh(),
                InvocationAncestors::default(),
            ),
            Self::AgentInitialization {
                idempotency_key,
                input,
                invocation_context,
                ancestors,
                caller,
            } => (
                idempotency_key,
                AgentInvocationPayload::AgentInitialization { input, caller },
                invocation_context,
                ancestors,
            ),
            Self::AgentMethod {
                idempotency_key,
                method_name,
                input,
                allow_streams,
                invocation_context,
                ancestors,
                caller,
                scope_card,
                authority: _,
            } => (
                idempotency_key,
                AgentInvocationPayload::AgentMethod {
                    method_name,
                    input,
                    allow_streams,
                    caller,
                    scope_card,
                },
                invocation_context,
                ancestors,
            ),
            Self::ExternalTool {
                idempotency_key,
                tool_name,
                command_path,
                input,
                stdin,
                stdout,
                stderr,
                activation,
                invocation_context,
                ancestors,
                caller,
                scope_card,
                env_overlay,
                authority,
            } => (
                idempotency_key,
                AgentInvocationPayload::ExternalTool {
                    tool_name,
                    command_path,
                    input,
                    stdin,
                    stdout,
                    stderr,
                    activation,
                    caller,
                    scope_card,
                    env_overlay,
                    authority,
                },
                invocation_context,
                ancestors,
            ),
            Self::LoadSnapshot {
                idempotency_key,
                snapshot,
                caller,
            } => (
                idempotency_key,
                AgentInvocationPayload::LoadSnapshot { snapshot, caller },
                InvocationContextStack::fresh(),
                InvocationAncestors::default(),
            ),
            Self::SaveSnapshot {
                idempotency_key,
                caller,
            } => (
                idempotency_key,
                AgentInvocationPayload::SaveSnapshot { caller },
                InvocationContextStack::fresh(),
                InvocationAncestors::default(),
            ),
            Self::ProcessOplogEntries {
                idempotency_key,
                account_id,
                config,
                metadata,
                first_entry_index,
                entries,
                caller,
            } => (
                idempotency_key,
                AgentInvocationPayload::ProcessOplogEntries {
                    account_id,
                    config,
                    metadata,
                    first_entry_index,
                    entries,
                    caller,
                },
                InvocationContextStack::fresh(),
                InvocationAncestors::default(),
            ),
            Self::WebhookDelivery {
                idempotency_key,
                webhook_number,
                accepted_at,
                request,
                caller,
            } => (
                idempotency_key,
                AgentInvocationPayload::WebhookDelivery {
                    webhook_number,
                    accepted_at,
                    request,
                    caller,
                },
                InvocationContextStack::fresh(),
                InvocationAncestors::default(),
            ),
        }
    }

    pub fn has_idempotency_key(&self, key: &InvocationId) -> bool {
        self.idempotency_key() == Some(key)
    }

    pub fn idempotency_key(&self) -> Option<&InvocationId> {
        match self {
            Self::AgentMethod {
                idempotency_key, ..
            } => Some(idempotency_key),
            Self::ExternalTool {
                idempotency_key, ..
            } => Some(idempotency_key),
            Self::AgentInitialization {
                idempotency_key, ..
            } => Some(idempotency_key),
            Self::ProcessOplogEntries {
                idempotency_key, ..
            } => Some(idempotency_key),
            Self::SaveSnapshot {
                idempotency_key, ..
            } => Some(idempotency_key),
            Self::LoadSnapshot {
                idempotency_key, ..
            } => Some(idempotency_key),
            Self::WebhookDelivery {
                idempotency_key, ..
            } => Some(idempotency_key),
            _ => None,
        }
    }

    pub fn invocation_context(&self) -> InvocationContextStack {
        match self {
            Self::AgentInitialization {
                invocation_context, ..
            } => invocation_context.clone(),
            Self::AgentMethod {
                invocation_context, ..
            } => invocation_context.clone(),
            Self::ExternalTool {
                invocation_context, ..
            } => invocation_context.clone(),
            _ => InvocationContextStack::fresh(),
        }
    }

    /// The call-tree ancestry of the invocation. Work that Golem starts itself has none.
    pub fn ancestors(&self) -> InvocationAncestors {
        match self {
            Self::AgentInitialization { ancestors, .. }
            | Self::AgentMethod { ancestors, .. }
            | Self::ExternalTool { ancestors, .. } => ancestors.clone(),
            _ => InvocationAncestors::default(),
        }
    }

    pub fn kind(&self) -> AgentInvocationKind {
        match self {
            Self::ManualUpdate { .. } => AgentInvocationKind::ManualUpdate,
            Self::AgentInitialization { .. } => AgentInvocationKind::AgentInitialization,
            Self::AgentMethod { .. } => AgentInvocationKind::AgentMethod,
            Self::ExternalTool { .. } => AgentInvocationKind::ExternalTool,
            Self::LoadSnapshot { .. } => AgentInvocationKind::LoadSnapshot,
            Self::SaveSnapshot { .. } => AgentInvocationKind::SaveSnapshot,
            Self::ProcessOplogEntries { .. } => AgentInvocationKind::ProcessOplogEntries,
            Self::WebhookDelivery { .. } => AgentInvocationKind::WebhookDelivery,
        }
    }

    pub fn display_name(&self) -> String {
        match self {
            Self::ManualUpdate { .. } => String::new(),
            Self::AgentInitialization { .. } => "initialize".to_string(),
            Self::AgentMethod { method_name, .. } => method_name.clone(),
            Self::ExternalTool {
                tool_name,
                command_path,
                ..
            } => format!("{tool_name}:{}", command_path.join("/")),
            Self::LoadSnapshot { .. } => "load-snapshot".to_string(),
            Self::SaveSnapshot { .. } => "save-snapshot".to_string(),
            Self::ProcessOplogEntries { .. } => "process-oplog-entries".to_string(),
            Self::WebhookDelivery { webhook_number, .. } => {
                format!("webhook-delivery:{webhook_number}")
            }
        }
    }

    pub fn caller(&self) -> Option<&Caller> {
        match self {
            Self::AgentInitialization { caller, .. }
            | Self::AgentMethod { caller, .. }
            | Self::ExternalTool { caller, .. }
            | Self::LoadSnapshot { caller, .. }
            | Self::SaveSnapshot { caller, .. }
            | Self::ProcessOplogEntries { caller, .. }
            | Self::WebhookDelivery { caller, .. } => Some(caller),
            _ => None,
        }
    }

    pub fn scope_card(&self) -> Option<&ScopeCard> {
        match self {
            Self::AgentMethod { scope_card, .. } | Self::ExternalTool { scope_card, .. } => {
                scope_card.as_ref()
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub struct TimestampedAgentInvocation {
    pub timestamp: Timestamp,
    pub invocation: AgentInvocation,
}

/// A lightweight reference to a pending agent invocation whose full payload is stored in the
/// oplog.
///
/// The complete invocation (input parameters, snapshot data, oplog entry batches, ...) lives
/// in the `PendingAgentInvocation` oplog entry at `oplog_index`. The status record only keeps
/// the minimal routing metadata that consumers need without executing the invocation. Paths
/// that actually run the invocation hydrate the full [`TimestampedAgentInvocation`] from the
/// oplog on demand.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub struct PendingInvocationRef {
    pub timestamp: Timestamp,
    pub not_before: Option<Timestamp>,
    /// Index of the `PendingAgentInvocation` oplog entry holding the full payload.
    pub oplog_index: OplogIndex,
    /// Semantic idempotency key of the invocation. `None` for manual updates.
    pub idempotency_key: Option<InvocationId>,
    /// Target revision of the manual update. `Some` only for manual update invocations.
    pub manual_update_target_revision: Option<ComponentRevision>,
    /// What the invocation runs. `None` for a manual update.
    pub operation: Option<InvocationOperation>,
    /// The invocations of this agent that the request's call tree lists: the entry of its
    /// [`InvocationAncestors`] that names the agent holding the pending entry.
    pub ancestors_here: LocalAncestors,
    /// Whether the caller that appended the entry waits for its result. A trigger does not.
    pub caller_waits: bool,
    /// The creation record of the entry, when it has one.
    pub creation_record: Option<crate::base_model::InvocationCreationRecord>,
    /// The deadline of the drain of a manual update, when an `UpdateDrainStarted` entry started
    /// it. `None` for a drain that started with its admission: the request holds its deadline.
    pub drain_deadline: Option<Timestamp>,
}

impl PendingInvocationRef {
    pub fn is_due(&self, now: Timestamp) -> bool {
        self.not_before.is_none_or(|deadline| deadline <= now)
    }

    pub fn idempotency_key(&self) -> Option<&InvocationId> {
        self.idempotency_key.as_ref()
    }

    pub fn has_idempotency_key(&self, key: &InvocationId) -> bool {
        self.idempotency_key.as_ref() == Some(key)
    }

    pub fn is_manual_update(&self) -> bool {
        self.manual_update_target_revision.is_some()
    }
}

/// The pending invocations of an agent, in arrival order.
///
/// Admission reads the list on every new request and on every pass of the invocation loop. So
/// that those reads do not scan the list, which holds every scheduled invocation that is not
/// due yet, it keeps a summary beside the list: the entries due without a deadline, the sorted
/// deadlines of the scheduled entries, how many entries list invocations of their own agent, and
/// how many are manual updates. Manual updates do not count in the pending bound. The summary is
/// derived from the list: every change goes through this type, and the stored form is the list
/// alone, encoded as a plain list.
#[derive(Clone, Default)]
pub struct PendingInvocations {
    list: Vec<PendingInvocationRef>,
    summary: PendingSummary,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct PendingSummary {
    /// Entries without a deadline, not counting manual updates.
    unscheduled: usize,
    /// The deadlines of the scheduled entries, not counting manual updates.
    deadlines: Deadlines,
    /// Entries whose call tree lists an invocation of their own agent.
    listing_own_agent: usize,
    manual_updates: usize,
}

/// The deadlines of the scheduled entries. They are in ascending order, except after a
/// [`PendingBatch`] that added some, until [`PendingInvocations::order_deadlines`].
#[derive(Clone, Debug, Default, PartialEq)]
struct Deadlines {
    values: Vec<Timestamp>,
    unordered: bool,
}

impl Deadlines {
    fn insert(&mut self, deadline: Timestamp) {
        if self.unordered {
            self.values.push(deadline);
        } else {
            let at = self.values.partition_point(|other| *other <= deadline);
            self.values.insert(at, deadline);
        }
    }

    fn push_unordered(&mut self, deadline: Timestamp) {
        self.unordered |= self.values.last().is_some_and(|last| *last > deadline);
        self.values.push(deadline);
    }

    fn remove(&mut self, deadline: Timestamp) {
        if self.unordered {
            let at = self.values.iter().position(|other| *other == deadline);
            debug_assert!(at.is_some(), "removed a deadline the summary does not hold");
            if let Some(at) = at {
                self.values.swap_remove(at);
            }
        } else {
            let at = self.values.partition_point(|other| *other < deadline);
            debug_assert_eq!(self.values.get(at), Some(&deadline));
            self.values.remove(at);
        }
    }

    /// Sorts the deadlines when a batch left them unordered. The stable sort finds the runs that
    /// are already in order, such as the deadlines before the batch, and merges them.
    fn order(&mut self) {
        if std::mem::take(&mut self.unordered) {
            self.values.sort();
        }
    }

    /// How many deadlines are at or before `now`.
    fn due(&self, now: Timestamp) -> usize {
        if self.unordered {
            self.values
                .iter()
                .filter(|deadline| **deadline <= now)
                .count()
        } else {
            self.values.partition_point(|deadline| *deadline <= now)
        }
    }
}

impl PendingSummary {
    /// Collects the deadlines in one pass and sorts them once: an insertion per entry would
    /// shift the whole list for each earlier deadline.
    fn of(list: &[PendingInvocationRef]) -> Self {
        let mut summary = Self::default();
        for pending in list {
            if let Some(deadline) = summary.count(pending, true) {
                summary.deadlines.push_unordered(deadline);
            }
        }
        summary.deadlines.order();
        summary
    }

    /// Counts `pending` into the totals, or out of them when `counted` is false, and gives its
    /// deadline, which the caller adds to or removes from the deadlines.
    fn count(&mut self, pending: &PendingInvocationRef, counted: bool) -> Option<Timestamp> {
        let change = |total: &mut usize| {
            if counted { *total += 1 } else { *total -= 1 }
        };
        if !pending.ancestors_here.is_empty() {
            change(&mut self.listing_own_agent);
        }
        if pending.is_manual_update() {
            change(&mut self.manual_updates);
            return None;
        }
        if pending.not_before.is_none() {
            change(&mut self.unscheduled);
        }
        pending.not_before
    }

    fn add(&mut self, pending: &PendingInvocationRef) {
        if let Some(deadline) = self.count(pending, true) {
            self.deadlines.insert(deadline);
        }
    }

    fn remove(&mut self, pending: &PendingInvocationRef) {
        if let Some(deadline) = self.count(pending, false) {
            self.deadlines.remove(deadline);
        }
    }
}

impl PendingInvocations {
    pub fn push(&mut self, pending: PendingInvocationRef) {
        self.summary.add(&pending);
        self.list.push(pending);
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&PendingInvocationRef) -> bool) {
        let summary = &mut self.summary;
        self.list.retain(|pending| {
            let kept = keep(pending);
            if !kept {
                summary.remove(pending);
            }
            kept
        });
    }

    /// Stores the deadline of the drain of the manual update admitted at `admission_index`.
    pub fn start_update_drain(&mut self, admission_index: OplogIndex, deadline: Timestamp) {
        if let Some(update) = self
            .list
            .iter_mut()
            .find(|pending| pending.oplog_index == admission_index)
        {
            update.drain_deadline = Some(deadline);
        }
    }

    pub fn remove(&mut self, index: usize) -> PendingInvocationRef {
        let removed = self.list.remove(index);
        self.summary.remove(&removed);
        removed
    }

    pub fn clear(&mut self) {
        self.list.clear();
        self.summary = PendingSummary::default();
    }

    /// Applies `change` through a [`PendingBatch`], which appends the deadlines of the entries it
    /// pushes without an ordered insertion. For a change that pushes many scheduled entries,
    /// such as a fold of an oplog region: each [`Self::push`] inserts its deadline in order and
    /// shifts the later ones. The deadlines stay unordered until [`Self::order_deadlines`], so a
    /// reconstruction that folds many regions in turn sorts them once, after the last region.
    pub fn batch(&mut self, change: impl FnOnce(&mut PendingBatch<'_>)) {
        change(&mut PendingBatch { pending: self });
    }

    /// Puts the deadlines in order after a [`Self::batch`]. Every answer is correct without it,
    /// but [`Self::due_count_reaches`] scans unordered deadlines.
    pub fn order_deadlines(&mut self) {
        self.summary.deadlines.order();
    }

    /// Whether the deadlines are in order: no batch left them unordered since the last
    /// [`Self::order_deadlines`].
    pub fn deadlines_in_order(&self) -> bool {
        !self.summary.deadlines.unordered
    }

    /// The pending invocation `key`.
    pub fn get(&self, key: &InvocationId) -> Option<&PendingInvocationRef> {
        self.list
            .iter()
            .find(|pending| pending.has_idempotency_key(key))
    }

    /// Whether at least `bound` entries, not counting manual updates, are due at `now`.
    pub fn due_count_reaches(&self, bound: usize, now: Timestamp) -> bool {
        let PendingSummary {
            unscheduled,
            deadlines,
            ..
        } = &self.summary;
        *unscheduled >= bound || *unscheduled + deadlines.due(now) >= bound
    }

    /// The first manual update, in arrival order. It reads the list only when there is one.
    pub fn first_manual_update(&self) -> Option<&PendingInvocationRef> {
        (self.summary.manual_updates > 0)
            .then(|| self.list.iter().find(|pending| pending.is_manual_update()))
            .flatten()
    }

    /// Whether an entry's call tree lists an invocation of its own agent. Only such an entry can
    /// wait for its own call tree.
    pub fn any_lists_own_agent(&self) -> bool {
        self.summary.listing_own_agent > 0
    }
}

/// A change of [`PendingInvocations`] that appends the deadlines of the entries it pushes
/// without an ordered insertion. It keeps the counts of the summary up to date.
pub struct PendingBatch<'a> {
    pending: &'a mut PendingInvocations,
}

impl PendingBatch<'_> {
    pub fn push(&mut self, pending: PendingInvocationRef) {
        let PendingInvocations { list, summary } = &mut *self.pending;
        if let Some(deadline) = summary.count(&pending, true) {
            summary.deadlines.push_unordered(deadline);
        }
        list.push(pending);
    }

    pub fn retain(&mut self, keep: impl FnMut(&PendingInvocationRef) -> bool) {
        self.pending.retain(keep)
    }

    pub fn start_update_drain(&mut self, admission_index: OplogIndex, deadline: Timestamp) {
        self.pending.start_update_drain(admission_index, deadline)
    }
}

impl std::ops::Deref for PendingInvocations {
    type Target = [PendingInvocationRef];

    fn deref(&self) -> &[PendingInvocationRef] {
        &self.list
    }
}

impl From<Vec<PendingInvocationRef>> for PendingInvocations {
    fn from(list: Vec<PendingInvocationRef>) -> Self {
        Self {
            summary: PendingSummary::of(&list),
            list,
        }
    }
}

impl<'a> IntoIterator for &'a PendingInvocations {
    type Item = &'a PendingInvocationRef;
    type IntoIter = std::slice::Iter<'a, PendingInvocationRef>;

    fn into_iter(self) -> Self::IntoIter {
        self.list.iter()
    }
}

impl PartialEq for PendingInvocations {
    fn eq(&self, other: &Self) -> bool {
        self.list == other.list
    }
}

impl std::fmt::Debug for PendingInvocations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.list.fmt(f)
    }
}

impl desert_rust::BinarySerializer for PendingInvocations {
    fn serialize<Output: desert_rust::BinaryOutput>(
        &self,
        context: &mut desert_rust::SerializationContext<Output>,
    ) -> desert_rust::Result<()> {
        desert_rust::BinarySerializer::serialize(&self.list, context)
    }
}

impl desert_rust::BinaryDeserializer for PendingInvocations {
    fn deserialize<'a, 'b>(
        context: &'a mut desert_rust::DeserializationContext<'b>,
    ) -> desert_rust::Result<Self> {
        let list: Vec<PendingInvocationRef> =
            desert_rust::BinaryDeserializer::deserialize(context)?;
        Ok(list.into())
    }
}

#[cfg(test)]
mod request_equality_tests {
    use super::*;
    use crate::model::deployment::DeploymentRevision;
    use crate::model::entity::FilesystemCapability;
    use crate::model::json::NormalizedJsonValue;
    use crate::model::tool::{
        CompiledToolBinding, ToolBindingOwner, ToolDeclarationConfig, ToolFilesystemAccess,
        ToolRegistration, ToolSource,
    };
    use crate::schema::tool::{CommandTree, Tool};
    use crate::schema::{SchemaGraph, SchemaType, UnionValuePayload, VariantValuePayload};
    use test_r::test;
    use uuid::Uuid;

    fn tool_request(input: TypedSchemaValue) -> AgentInvocationPayload {
        let source = ToolSource::Component {
            component_id: Default::default(),
            component_revision: ComponentRevision::INITIAL,
            component_name: "test:tool".try_into().unwrap(),
        };
        let tool_name = ToolName::try_from("test").unwrap();
        AgentInvocationPayload::ExternalTool {
            tool_name: tool_name.clone(),
            command_path: vec!["run".to_string()],
            input: Box::new(input),
            stdin: false,
            stdout: false,
            stderr: false,
            activation: Box::new(ToolActivationSnapshot {
                declaration_revision: crate::model::tool::ToolDeclarationRevision::INITIAL,
                registered_tool: ToolRegistration {
                    shell: false,
                    name: tool_name.clone(),
                    deployment_revision: DeploymentRevision::INITIAL,
                    release_id: None,
                    definition: Tool {
                        version: "1.0.0".to_string(),
                        requires_filesystem: false,
                        http_mount: None,
                        commands: CommandTree { nodes: Vec::new() },
                        schema: SchemaGraph::empty(),
                    },
                    configuration: ToolDeclarationConfig {
                        tools: Default::default(),
                        provision: Default::default(),
                        binding: Default::default(),
                        initial_permissions: Default::default(),
                    },
                    source: source.clone(),
                    owner_account_id: Default::default(),
                    owner_account_email: "owner@example.com".into(),
                    metadata_version: String::new(),
                    metadata_digest: Default::default(),
                    initial_card: None,
                },
                binding: CompiledToolBinding {
                    deployment_revision: DeploymentRevision::INITIAL,
                    release_id: None,
                    owner: ToolBindingOwner::AgentType {
                        agent_type_name: "Test".parse().unwrap(),
                    },
                    tool_name,
                    version: "1.0.0".to_string(),
                    metadata_version: String::new(),
                    metadata_digest: Default::default(),
                    account_id: Default::default(),
                    account_email: "owner@example.com".into(),
                    parameters: NormalizedJsonValue::new(serde_json::Value::Null),
                    config_keys_readable: Default::default(),
                    secret_keys_readable: Default::default(),
                    secret_keys_revealable: Default::default(),
                    filesystem_access: ToolFilesystemAccess::Denied,
                    source,
                    shell: false,
                },
                filesystem: FilesystemCapability::Incapable,
                middleware_chain: None,
                mcp_import: None,
            }),
            caller: Caller::anonymous(),
            scope_card: None,
            env_overlay: Default::default(),
            authority: None,
        }
    }

    fn requests(value: SchemaValue, schema: SchemaType) -> Vec<AgentInvocationPayload> {
        vec![
            AgentInvocationPayload::AgentInitialization {
                input: value.clone(),
                caller: Caller::anonymous(),
            },
            AgentInvocationPayload::AgentMethod {
                method_name: "run".to_string(),
                input: value.clone().try_into().unwrap(),
                allow_streams: true,
                caller: Caller::anonymous(),
                scope_card: None,
            },
            tool_request(TypedSchemaValue::new(SchemaGraph::anonymous(schema), value)),
        ]
    }

    #[test]
    fn same_caller_request_compares_the_whole_caller() {
        use crate::base_model::caller::test_support::sample_caller;

        let mut other_tokens = sample_caller();
        other_tokens.tokens.clear();
        let callers = [Caller::anonymous(), sample_caller(), other_tokens];
        for (index, caller) in callers.iter().enumerate() {
            let payloads = |caller: &Caller| {
                vec![
                    AgentInvocationPayload::AgentInitialization {
                        input: SchemaValue::Tuple {
                            elements: Vec::new(),
                        },
                        caller: caller.clone(),
                    },
                    AgentInvocationPayload::AgentMethod {
                        method_name: "run".to_string(),
                        allow_streams: false,
                        input: SchemaValue::Tuple {
                            elements: Vec::new(),
                        }
                        .try_into()
                        .unwrap(),
                        caller: caller.clone(),
                        scope_card: None,
                    },
                    AgentInvocationPayload::SaveSnapshot {
                        caller: caller.clone(),
                    },
                ]
            };
            for (other_index, other) in callers.iter().enumerate() {
                for (a, b) in payloads(caller).iter().zip(payloads(other)) {
                    assert_eq!(a.same_caller_request(&b), index == other_index, "{a:?}");
                }
            }
        }
    }

    #[test]
    fn stored_method_request_retains_original_input_and_stream_policy() {
        for input in [
            SchemaValue::Record {
                fields: vec![SchemaValue::U32(7)],
            }
            .try_into()
            .unwrap(),
            AgentMethodInput::PublicJson(
                crate::model::invocation_session_public::JsonMethodInput::capture(
                    br#"{"amount": 7}"#,
                )
                .unwrap(),
            ),
        ] {
            for allow_streams in [false, true] {
                let request = AgentInvocationPayload::AgentMethod {
                    method_name: "increment".into(),
                    input: input.clone(),
                    allow_streams,
                    caller: Caller::anonymous(),
                    scope_card: None,
                };
                let (operation, payload) = request.clone().into_stored();
                let bytes = desert_rust::serialize_to_byte_vec(&payload).unwrap();
                let stored: super::StoredAgentInvocationPayload =
                    desert_rust::deserialize(&bytes).unwrap();
                assert_eq!(stored.with_operation(operation).unwrap(), request);
            }
        }
    }

    #[test]
    fn a_route_session_request_matches_from_another_caller_but_not_with_another_input_method_or_card()
     {
        use crate::base_model::caller::{Principal, TokenProvenance};
        use crate::model::card::CardId;
        let input = |amount| -> AgentMethodInput {
            SchemaValue::Record {
                fields: vec![SchemaValue::U32(amount)],
            }
            .try_into()
            .unwrap()
        };
        let card = |id| ScopeCard {
            scope_card_id: CardId(Uuid::from_u128(id)),
            root_card_ids: vec![],
            lower_positive: vec![],
            lower_negative: vec![],
            upper_positive: vec![],
            upper_negative: vec![],
            expires_at: None,
        };
        let request = |method: &str, amount, caller: Caller, scope_card| {
            AgentInvocationPayload::AgentMethod {
                method_name: method.into(),
                input: input(amount),
                allow_streams: true,
                caller,
                scope_card,
            }
        };
        let other_caller = Caller {
            original: Principal::Anonymous,
            immediate: Principal::Anonymous,
            tokens: vec![TokenProvenance {
                id: Uuid::from_u128(9),
                maker: None,
            }],
        };
        let accepted = request("start", 7, Caller::anonymous(), Some(card(1)));
        let from_other_caller = request("start", 7, other_caller, Some(card(1)));
        assert!(accepted.same_route_session_request_decoding(&from_other_caller, |_| None, false));
        assert!(!accepted.same_caller_request_decoding(&from_other_caller, |_| None, false));
        for changed in [
            request("start", 8, Caller::anonymous(), Some(card(1))),
            request("stop", 7, Caller::anonymous(), Some(card(1))),
            request("start", 7, Caller::anonymous(), Some(card(2))),
            request("start", 7, Caller::anonymous(), None),
        ] {
            assert!(
                !accepted.same_route_session_request_decoding(&changed, |_| None, false),
                "{changed:?}"
            );
        }
    }

    #[test]
    fn same_caller_request_decoding_matches_representations_but_keeps_the_rest_restriction() {
        let value = || SchemaValue::Record {
            fields: vec![SchemaValue::U32(7)],
        };
        let internal: AgentMethodInput = value().try_into().unwrap();
        let AgentMethodInput::Native(native) = internal.clone() else {
            unreachable!()
        };
        let rest = AgentMethodInput::Native(native.for_external_rest());
        let json = AgentMethodInput::PublicJson(
            crate::model::invocation_session_public::JsonMethodInput::capture(br#"{"amount": 7}"#)
                .unwrap(),
        );
        let request =
            |input: &AgentMethodInput, allow_streams| AgentInvocationPayload::AgentMethod {
                method_name: "start".into(),
                input: input.clone(),
                allow_streams,
                caller: Caller::anonymous(),
                scope_card: None,
            };
        let decode = |amount| {
            move |_: &AgentMethodInput| {
                Some(SchemaValue::Record {
                    fields: vec![SchemaValue::U32(amount)],
                })
            }
        };
        for (accepted, repeated, result_admits_external_rest, matches) in [
            (&rest, &json, false, true),
            (&rest, &internal, false, true),
            (&json, &internal, false, true),
            (&internal, &json, false, true),
            (&json, &rest, false, false),
            (&internal, &rest, false, false),
            (&json, &rest, true, true),
            (&internal, &rest, true, true),
        ] {
            assert_eq!(
                request(accepted, false).same_caller_request_decoding(
                    &request(repeated, true),
                    decode(7),
                    result_admits_external_rest
                ),
                matches,
                "{accepted:?} then {repeated:?}, result admits REST: {result_admits_external_rest}"
            );
        }
        assert!(request(&rest, false).same_caller_request_decoding(
            &request(&rest, true),
            |_| None,
            false
        ));
        for result_admits_external_rest in [false, true] {
            assert!(!request(&json, false).same_caller_request_decoding(
                &request(&rest, true),
                |input| {
                    decode(if matches!(input, AgentMethodInput::PublicJson(_)) {
                        8
                    } else {
                        7
                    })(input)
                },
                result_admits_external_rest
            ));
        }
        assert!(!request(&rest, false).same_caller_request_decoding(
            &request(&json, true),
            |input| {
                decode(if matches!(input, AgentMethodInput::PublicJson(_)) {
                    8
                } else {
                    7
                })(input)
            },
            false
        ));
    }

    #[test]
    fn same_caller_request_float_bits() {
        for (a, b, schema) in [
            (
                SchemaValue::F32(f32::from_bits(0x7fc0_0001)),
                SchemaValue::F32(f32::from_bits(0x7fc0_0002)),
                SchemaType::f32(),
            ),
            (
                SchemaValue::F64(f64::from_bits(0x7ff8_0000_0000_0001)),
                SchemaValue::F64(f64::from_bits(0x7ff8_0000_0000_0002)),
                SchemaType::f64(),
            ),
            (
                SchemaValue::F32(0.0),
                SchemaValue::F32(-0.0),
                SchemaType::f32(),
            ),
            (
                SchemaValue::F64(0.0),
                SchemaValue::F64(-0.0),
                SchemaType::f64(),
            ),
        ] {
            for (a, b) in requests(a, schema.clone()).iter().zip(requests(b, schema)) {
                assert!(a.same_caller_request(&a.clone()), "{a:?}");
                assert!(!a.same_caller_request(&b), "{a:?} vs {b:?}");
                assert!(!b.same_caller_request(a), "{b:?} vs {a:?}");
                let bytes = desert_rust::serialize_to_byte_vec(a).unwrap();
                let stored: AgentInvocationPayload = desert_rust::deserialize(&bytes).unwrap();
                assert!(stored.same_caller_request(a));
                assert!(!stored.same_caller_request(&b));
            }
        }
    }

    #[test]
    fn same_caller_request_nested_float_bits() {
        fn containers(value: SchemaValue) -> Vec<SchemaValue> {
            vec![
                SchemaValue::Record {
                    fields: vec![value.clone()],
                },
                SchemaValue::Tuple {
                    elements: vec![value.clone()],
                },
                SchemaValue::List {
                    elements: vec![value.clone()],
                },
                SchemaValue::FixedList {
                    elements: vec![value.clone()],
                },
                SchemaValue::Map {
                    entries: vec![(value.clone(), SchemaValue::Bool(true))],
                },
                SchemaValue::Map {
                    entries: vec![(SchemaValue::Bool(true), value.clone())],
                },
                SchemaValue::Variant(VariantValuePayload {
                    case: 1,
                    payload: Some(Box::new(value.clone())),
                }),
                SchemaValue::Option {
                    inner: Some(Box::new(value.clone())),
                },
                SchemaValue::Result(ResultValuePayload::Ok {
                    value: Some(Box::new(value.clone())),
                }),
                SchemaValue::Result(ResultValuePayload::Err {
                    value: Some(Box::new(value.clone())),
                }),
                SchemaValue::Union(UnionValuePayload {
                    tag: "float".to_string(),
                    body: Box::new(value),
                }),
            ]
        }

        for (a, b) in [
            (
                SchemaValue::F32(f32::from_bits(0x7fc0_0001)),
                SchemaValue::F32(f32::from_bits(0x7fc0_0002)),
            ),
            (
                SchemaValue::F64(f64::from_bits(0x7ff8_0000_0000_0001)),
                SchemaValue::F64(f64::from_bits(0x7ff8_0000_0000_0002)),
            ),
            (SchemaValue::F32(0.0), SchemaValue::F32(-0.0)),
            (SchemaValue::F64(0.0), SchemaValue::F64(-0.0)),
        ] {
            for (a, b) in containers(a).into_iter().zip(containers(b)) {
                let a = SchemaValue::Option {
                    inner: Some(Box::new(a)),
                };
                let b = SchemaValue::Option {
                    inner: Some(Box::new(b)),
                };
                assert!(schema_value_same_request(&a, &a.clone()), "{a:?}");
                assert!(!schema_value_same_request(&a, &b), "{a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn same_caller_request_nested_typed_inputs() {
        let schema = SchemaType::option(SchemaType::list(SchemaType::tuple(vec![
            SchemaType::f32(),
            SchemaType::f64(),
        ])));
        let nested = |a, b| SchemaValue::Option {
            inner: Some(Box::new(SchemaValue::List {
                elements: vec![SchemaValue::Tuple {
                    elements: vec![SchemaValue::F32(a), SchemaValue::F64(b)],
                }],
            })),
        };
        for (a, b, changed_a, changed_b) in [
            (
                f32::from_bits(0x7fc0_0001),
                f64::from_bits(0x7ff8_0000_0000_0001),
                f32::from_bits(0x7fc0_0002),
                f64::from_bits(0x7ff8_0000_0000_0002),
            ),
            (0.0, 0.0, -0.0, -0.0),
        ] {
            let original = requests(nested(a, b), schema.clone());
            for changed in [nested(changed_a, b), nested(a, changed_b)] {
                for (original, changed) in original.iter().zip(requests(changed, schema.clone())) {
                    assert!(original.same_caller_request(&original.clone()));
                    assert!(!original.same_caller_request(&changed));
                }
            }
        }
    }

    #[test]
    fn same_caller_request_tool_env_overlay_is_part_of_identity() {
        let request = |overlay: &[(&str, &str)]| {
            let mut request = tool_request(TypedSchemaValue::new(
                SchemaGraph::anonymous(SchemaType::u8()),
                SchemaValue::U8(1),
            ));
            let AgentInvocationPayload::ExternalTool { env_overlay, .. } = &mut request else {
                unreachable!()
            };
            *env_overlay = overlay
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            request
        };
        let original = request(&[("COLUMNS", "80"), ("TERM", "xterm")]);
        assert!(original.same_caller_request(&request(&[("TERM", "xterm"), ("COLUMNS", "80")])));
        for changed in [
            request(&[("COLUMNS", "132"), ("TERM", "xterm")]),
            request(&[("TERM", "xterm")]),
            request(&[]),
        ] {
            assert!(!original.same_caller_request(&changed), "{changed:?}");
            assert!(!changed.same_caller_request(&original), "{changed:?}");
        }
    }

    #[test]
    fn same_caller_request_tool_schema_is_part_of_identity() {
        let a = tool_request(TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::f32()),
            SchemaValue::F32(0.0),
        ));
        let b = tool_request(TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::f64()),
            SchemaValue::F32(0.0),
        ));
        assert!(!a.same_caller_request(&b));
    }
}

#[cfg(test)]
mod pending_invocations_tests {
    use super::*;
    use crate::base_model::AncestorInvocation;
    use proptest::prelude::*;
    use test_r::test;
    use uuid::Uuid;

    #[derive(Debug, Clone)]
    enum Change {
        Push {
            not_before: Option<u64>,
            manual_update: bool,
            lists_own_agent: bool,
        },
        Remove(usize),
        RetainScheduledAfter(u64),
        Clear,
        /// Pushes and retains through one [`PendingInvocations::batch`].
        Batch(Vec<Change>),
        Order,
    }

    fn push() -> impl Strategy<Value = Change> {
        (proptest::option::of(0..8u64), any::<bool>(), any::<bool>()).prop_map(
            |(not_before, manual_update, lists_own_agent)| Change::Push {
                not_before,
                manual_update,
                lists_own_agent,
            },
        )
    }

    fn change() -> impl Strategy<Value = Change> {
        prop_oneof![
            6 => push(),
            2 => any::<usize>().prop_map(Change::Remove),
            1 => (0..8u64).prop_map(Change::RetainScheduledAfter),
            1 => Just(Change::Clear),
            2 => proptest::collection::vec(
                prop_oneof![4 => push(), 1 => (0..8u64).prop_map(Change::RetainScheduledAfter)],
                0..12,
            )
            .prop_map(Change::Batch),
            1 => Just(Change::Order),
        ]
    }

    fn scheduled_after(deadline: u64) -> impl Fn(&PendingInvocationRef) -> bool {
        move |entry| {
            entry
                .not_before
                .is_none_or(|at| at > Timestamp::from(deadline))
        }
    }

    fn entry(
        index: u64,
        not_before: Option<u64>,
        manual_update: bool,
        lists_own_agent: bool,
    ) -> PendingInvocationRef {
        PendingInvocationRef {
            timestamp: Timestamp::from(0),
            not_before: not_before.map(Timestamp::from),
            oplog_index: OplogIndex::from_u64(index),
            idempotency_key: (!manual_update).then(|| InvocationId(Uuid::from_u128(index as u128))),
            manual_update_target_revision: manual_update.then_some(ComponentRevision::INITIAL),
            operation: None,
            ancestors_here: if lists_own_agent {
                [AncestorInvocation::Invocation(InvocationId(
                    Uuid::from_u128(1),
                ))]
                .into_iter()
                .collect()
            } else {
                LocalAncestors::default()
            },
            caller_waits: true,
            creation_record: None,
            drain_deadline: None,
        }
    }

    proptest! {
        /// The summary answers every question as a scan of the list does, after every change,
        /// with its deadlines in order or left unordered by a batch.
        /// Equal deadlines and a deadline at exactly `now` are frequent, so an off-by-one at the
        /// deadline or a removal of the wrong deadline shows.
        #[test]
        fn the_summary_agrees_with_a_scan_of_the_list(changes in proptest::collection::vec(change(), 0..64)) {
            let mut pending = PendingInvocations::default();
            let mut indexes = 2..;
            for change in changes {
                match change {
                    Change::Push { not_before, manual_update, lists_own_agent } => pending.push(
                        entry(indexes.next().unwrap(), not_before, manual_update, lists_own_agent),
                    ),
                    Change::Remove(at) if !pending.is_empty() => {
                        pending.remove(at % pending.len());
                    }
                    Change::Remove(_) => {}
                    Change::RetainScheduledAfter(deadline) => {
                        pending.retain(scheduled_after(deadline))
                    }
                    Change::Clear => pending.clear(),
                    Change::Batch(changes) => pending.batch(|batch| {
                        for change in changes {
                            match change {
                                Change::Push { not_before, manual_update, lists_own_agent } => {
                                    batch.push(entry(
                                        indexes.next().unwrap(),
                                        not_before,
                                        manual_update,
                                        lists_own_agent,
                                    ))
                                }
                                Change::RetainScheduledAfter(deadline) => {
                                    batch.retain(scheduled_after(deadline))
                                }
                                _ => unreachable!("a batch only pushes and retains"),
                            }
                        }
                    }),
                    Change::Order => pending.order_deadlines(),
                }
                let mut ordered = pending.clone();
                ordered.order_deadlines();
                prop_assert_eq!(&ordered.summary, &PendingSummary::of(&pending));
                for now in 0..9u64 {
                    let now = Timestamp::from(now);
                    let due = pending
                        .iter()
                        .filter(|entry| entry.is_due(now) && !entry.is_manual_update())
                        .count();
                    for bound in 1..=pending.len() + 1 {
                        prop_assert_eq!(pending.due_count_reaches(bound, now), due >= bound);
                    }
                }
                prop_assert_eq!(
                    pending.any_lists_own_agent(),
                    pending.iter().any(|entry| !entry.ancestors_here.is_empty())
                );
                prop_assert_eq!(
                    pending.first_manual_update(),
                    pending.iter().find(|entry| entry.is_manual_update())
                );
            }
        }
    }

    /// The stored form is the plain list, so a decoded list rebuilds its summary.
    #[test]
    fn pending_invocations_are_stored_as_a_plain_list() {
        let list = vec![
            entry(2, None, false, true),
            entry(3, Some(5), false, false),
            entry(4, None, true, false),
        ];
        let pending = PendingInvocations::from(list.clone());
        let bytes = crate::serialization::serialize(&pending).unwrap();
        assert_eq!(bytes, crate::serialization::serialize(&list).unwrap());
        let decoded: PendingInvocations = crate::serialization::deserialize(&bytes).unwrap();
        assert_eq!(decoded.summary, pending.summary);
        assert!(decoded.due_count_reaches(2, Timestamp::from(5)));
        assert!(!decoded.due_count_reaches(2, Timestamp::from(4)));
    }
}

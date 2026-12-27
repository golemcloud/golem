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

use crate::base_model::caller::PublicCaller;
use crate::base_model::card::{CardHolder, CardId, PublicCardHolder, StoredCard};
use crate::base_model::component::PluginInstallationId;
use crate::base_model::component::{ComponentRevision, PluginPriority};
use crate::base_model::invocation_context::{SpanId, TraceId};
use crate::base_model::oplog::PublicOplogEntry;
use crate::base_model::oplog::public_oplog_entry::{Deserialize, Serialize};
use crate::base_model::retry_policy::{ApiPredicate, ApiRetryPolicy};
use crate::base_model::tool::{SerializableToolInvocationResult, SerializableToolRpcError};
use crate::base_model::{AgentFingerprint, InvocationId, OplogIndex, Timestamp};
use crate::schema::TypedSchemaValue;
use crate::{declare_structs, declare_unions};
use golem_schema::Empty;
use golem_schema_derive::{FromSchema, IntoSchema};
use std::collections::BTreeMap;
use std::fmt;
use std::fmt::{Display, Formatter};

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct PublicStandaloneToolInvocation {
    pub tool_name: crate::base_model::tool::ToolName,
    pub command_path: Vec<String>,
    pub invocation_id: InvocationId,
    pub caller: PublicCaller,
}

#[cfg(feature = "full")]
impl desert_rust::BinarySerializer for PublicStandaloneToolInvocation {
    fn serialize<Output: desert_rust::BinaryOutput>(
        &self,
        context: &mut desert_rust::SerializationContext<Output>,
    ) -> desert_rust::Result<()> {
        let json = serde_json::to_string(self)
            .map_err(|error| desert_rust::Error::SerializationFailure(error.to_string()))?;
        desert_rust::BinarySerializer::serialize(&json, context)
    }
}

#[cfg(feature = "full")]
impl desert_rust::BinaryDeserializer for PublicStandaloneToolInvocation {
    fn deserialize(
        context: &mut desert_rust::DeserializationContext<'_>,
    ) -> desert_rust::Result<Self> {
        let json: String = desert_rust::BinaryDeserializer::deserialize(context)?;
        serde_json::from_str(&json)
            .map_err(|error| desert_rust::Error::DeserializationFailure(error.to_string()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct LogTraceContext {
    pub trace_id: TraceId,
    pub span_id: SpanId,
}

/// Identifies a durable call by its place in a call order.
///
/// `anchor` is the oplog index of the record that numbers the call: the agent invocation, the
/// entity invocation or the parent custom durable invocation that made it. `ordinal` is the place
/// of the call among the calls numbered under `anchor`, starting at 0. Replay makes the calls in
/// the same order, so a call gets the same id in every run.
#[derive(
    Debug,
    Copy,
    Clone,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    IntoSchema,
    FromSchema,
)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct DurableInvocationId {
    pub anchor: OplogIndex,
    pub ordinal: u64,
}

impl DurableInvocationId {
    pub fn new(anchor: OplogIndex, ordinal: u64) -> Self {
        Self { anchor, ordinal }
    }
}

impl Display for DurableInvocationId {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.anchor, self.ordinal)
    }
}

// The binary form writes both numbers as variable-length integers, so a typical id takes 3 to 5
// bytes.
#[cfg(feature = "full")]
fn write_var_u64<Output: desert_rust::BinaryOutput>(output: &mut Output, mut value: u64) {
    while value >= 0x80 {
        output.write_u8((value as u8 & 0x7F) | 0x80);
        value >>= 7;
    }
    output.write_u8(value as u8);
}

#[cfg(feature = "full")]
fn read_var_u64(input: &mut impl desert_rust::BinaryInput) -> desert_rust::Result<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = input.read_u8()?;
        let bits = (byte & 0x7F) as u64;
        if shift == 63 && bits > 1 {
            break;
        }
        value |= bits << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(desert_rust::Error::DeserializationFailure(
        "variable-length u64 is too long".to_string(),
    ))
}

#[cfg(feature = "full")]
impl desert_rust::BinarySerializer for DurableInvocationId {
    fn serialize<Output: desert_rust::BinaryOutput>(
        &self,
        context: &mut desert_rust::SerializationContext<Output>,
    ) -> desert_rust::Result<()> {
        write_var_u64(context, self.anchor.as_u64());
        write_var_u64(context, self.ordinal);
        Ok(())
    }
}

#[cfg(feature = "full")]
impl desert_rust::BinaryDeserializer for DurableInvocationId {
    fn deserialize(
        context: &mut desert_rust::DeserializationContext<'_>,
    ) -> desert_rust::Result<Self> {
        let anchor = OplogIndex::from_u64(read_var_u64(context)?);
        let ordinal = read_var_u64(context)?;
        Ok(Self { anchor, ordinal })
    }
}

/// Public-oplog-local counterpart of `TypedAgentConfigEntry`. Both now carry a
/// schema-native `TypedSchemaValue`; this type exists as the public-oplog DTO
/// (poem/serde shape) and is produced at the public-oplog render edge.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct PublicTypedAgentConfigEntry {
    pub path: Vec<String>,
    pub value: TypedSchemaValue,
}

fn redact_typed_value(value: &mut TypedSchemaValue) {
    *value = crate::schema::redact_host_managed_typed_value(value.clone());
}

impl PublicAgentInvocation {
    /// The caller of the invocation. A manual update has none: it has a requester instead.
    pub fn caller(&self) -> Option<&PublicCaller> {
        match self {
            Self::AgentInitialization(params) => Some(&params.caller),
            Self::AgentMethodInvocation(params) => Some(&params.caller),
            Self::ExternalTool(params) => Some(&params.caller),
            Self::SaveSnapshot(params) => Some(&params.caller),
            Self::LoadSnapshot(params) => Some(&params.caller),
            Self::ProcessOplogEntries(params) => Some(&params.caller),
            Self::WebhookDelivery(params) => Some(&params.caller),
            Self::ManualUpdate(_) => None,
        }
    }

    fn redact_host_managed_values_for_external(&mut self) {
        match self {
            Self::AgentInitialization(params) => {
                redact_typed_value(&mut params.constructor_parameters)
            }
            Self::AgentMethodInvocation(params) => redact_typed_value(&mut params.function_input),
            Self::ExternalTool(params) => redact_typed_value(&mut params.input),
            _ => {}
        }
    }
}

impl PublicAgentInvocationResult {
    fn redact_host_managed_values_for_external(&mut self) {
        match self {
            Self::AgentInitialization(params) | Self::AgentMethod(params) => {
                redact_typed_value(&mut params.output)
            }
            Self::ExternalTool(params) => match &mut params.result {
                PublicExternalToolResult::Success(result) => {
                    if let Some(value) = &mut result.result {
                        redact_typed_value(value);
                    }
                }
                PublicExternalToolResult::Failure(SerializableToolRpcError::RemoteToolError(
                    error,
                )) => {
                    if let crate::base_model::tool::SerializableToolError::CustomError(value) =
                        error.as_mut()
                    {
                        redact_typed_value(&mut value.payload);
                    }
                }
                PublicExternalToolResult::Failure(_) => {}
            },
            _ => {}
        }
    }
}

impl PublicOplogEntry {
    pub fn redact_host_managed_values_for_external(&mut self) {
        match self {
            Self::Create(params) => {
                for entry in &mut params.local_agent_config {
                    redact_typed_value(&mut entry.value);
                }
            }
            Self::Start(params) => {
                if let Some(value) = &mut params.request {
                    redact_typed_value(value);
                }
            }
            Self::End(params) => {
                if let Some(value) = &mut params.response {
                    redact_typed_value(value);
                }
            }
            Self::Cancelled(params) => {
                if let Some(value) = &mut params.partial {
                    redact_typed_value(value);
                }
            }
            Self::AgentInvocationStarted(params) => {
                params.invocation.redact_host_managed_values_for_external()
            }
            Self::AgentInvocationFinished(params) => {
                params.result.redact_host_managed_values_for_external()
            }
            Self::HostStreamFrame(params) => redact_typed_value(&mut params.payload),
            Self::StreamRegistered(params) => redact_typed_value(&mut params.record),
            Self::StreamItems(params) => redact_typed_value(&mut params.record),
            Self::StreamTerminal(params) => redact_typed_value(&mut params.record),
            Self::StreamSession(params) => redact_typed_value(&mut params.record),
            Self::PromiseCompleted(params) => redact_typed_value(&mut params.value),
            Self::FailedUpdate(params) => {
                if let Some(divergence) = &mut params.divergence {
                    divergence.redact_host_managed_values_for_external();
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod host_managed_redaction_tests {
    use super::*;
    use crate::base_model::oplog::public_oplog_entry::{
        AgentInvocationFinishedParams, HostStreamFrameParams,
    };
    use crate::base_model::tool::{
        SerializableCustomToolError, SerializableToolError, SerializableToolRpcError,
    };
    use crate::schema::{
        SchemaGraph, SchemaType, SchemaValue, SecretValuePayload, find_host_managed_value,
    };
    use jiff::Timestamp as JiffTimestamp;
    use test_r::test;

    fn secret() -> TypedSchemaValue {
        TypedSchemaValue::new(
            SchemaGraph::anonymous(SchemaType::secret(Default::default())),
            SchemaValue::Secret(SecretValuePayload {
                secret_id: uuid::Uuid::nil(),
                environment_id: uuid::Uuid::nil().into(),
                owner: golem_schema::schema::schema_value::SecretOwner::Environment,
                config_key: Some(vec!["credential".to_string()]),
                resolved_at: JiffTimestamp::UNIX_EPOCH,
                category: None,
            }),
        )
    }

    #[test]
    fn public_oplog_redacts_host_managed_stream_payloads() {
        let mut entry = PublicOplogEntry::HostStreamFrame(HostStreamFrameParams {
            timestamp: Timestamp::now_utc(),
            parent_start_index: OplogIndex::INITIAL,
            kind: HostStreamKind::P3HttpRequestBody,
            payload: secret(),
        });

        entry.redact_host_managed_values_for_external();

        let PublicOplogEntry::HostStreamFrame(parameters) = entry else {
            unreachable!()
        };
        assert!(find_host_managed_value(parameters.payload.value()).is_none());
        assert!(matches!(
            parameters.payload.value(),
            SchemaValue::String(value) if value == "<redacted: secret>"
        ));
        assert!(matches!(
            parameters.payload.root_type(),
            SchemaType::String { .. }
        ));
    }

    #[test]
    fn public_oplog_redacts_external_tool_custom_error() {
        let mut entry = PublicOplogEntry::AgentInvocationFinished(AgentInvocationFinishedParams {
            timestamp: Timestamp::now_utc(),
            invocation_id: InvocationId(uuid::Uuid::from_u128(0x0123456789abcdef_fedcba9876543210)),
            result: PublicAgentInvocationResult::ExternalTool(ExternalToolResultParameters {
                result: PublicExternalToolResult::Failure(
                    SerializableToolRpcError::RemoteToolError(Box::new(
                        SerializableToolError::CustomError(Box::new(SerializableCustomToolError {
                            name: "secret-error".to_string(),
                            payload: secret(),
                        })),
                    )),
                ),
            }),
            method_name: None,
            consumed_fuel: 0,
            component_revision: ComponentRevision::INITIAL,
            awaits_settlement: false,
        });

        entry.redact_host_managed_values_for_external();

        let PublicOplogEntry::AgentInvocationFinished(params) = entry else {
            unreachable!()
        };
        let PublicAgentInvocationResult::ExternalTool(params) = params.result else {
            unreachable!()
        };
        let PublicExternalToolResult::Failure(SerializableToolRpcError::RemoteToolError(error)) =
            params.result
        else {
            unreachable!()
        };
        let SerializableToolError::CustomError(value) = *error else {
            unreachable!()
        };
        assert_eq!(value.name, "secret-error");
        assert!(find_host_managed_value(value.payload.value()).is_none());
    }
}

#[cfg(feature = "full")]
impl TryFrom<PublicTypedAgentConfigEntry> for crate::base_model::worker::UntypedAgentConfigEntry {
    type Error = String;

    fn try_from(value: PublicTypedAgentConfigEntry) -> Result<Self, Self::Error> {
        let (_graph, schema_value) = value.value.into_parts();
        Ok(Self {
            path: value.path,
            value: schema_value,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct OplogCursor {
    pub next_oplog_index: u64,
    pub current_component_revision: u64,
    /// The hash of the incarnation of the agent and of the search query of the pages that gave
    /// the cursor. A read refuses a cursor of another query or of another incarnation.
    pub query_hash: String,
}

impl OplogCursor {
    /// The query hash of the pages of `query` of the incarnation `fingerprint`: the first 8 bytes
    /// of the SHA-256 of the fingerprint, followed by the query as the caller sent it, in
    /// lowercase hex. A marker byte before the query keeps a read without a query apart from a
    /// search of the empty query.
    pub fn query_hash(fingerprint: AgentFingerprint, query: Option<&str>) -> String {
        use sha2::Digest as _;
        let mut hash = sha2::Sha256::new();
        hash.update(fingerprint.0.as_bytes());
        match query {
            None => hash.update([0]),
            Some(query) => {
                hash.update([1]);
                hash.update(query.as_bytes());
            }
        }
        hash.finalize()[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

impl Display for OplogCursor {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}-{}-{}",
            self.next_oplog_index, self.current_component_revision, self.query_hash
        )
    }
}

/// The scan allowance of an oplog range read: the number of oplog entries that it may read, and
/// how long it may read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct OplogScanAllowance {
    pub entries: u64,
    pub millis: u64,
}

impl OplogScanAllowance {
    /// The allowance that is left of `self` after `scan` charged it.
    pub fn after(self, scan: &OplogScan) -> Self {
        Self {
            entries: self.entries.saturating_sub(scan.charged_entries),
            millis: self.millis.saturating_sub(scan.charged_millis),
        }
    }

    pub fn is_spent(&self) -> bool {
        self.entries == 0 || self.millis == 0
    }
}

/// The scan accounting of an oplog range read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct OplogScan {
    // The allowance that the read applied: the requested allowance, or the configured allowance
    // of the server without one, clamped to the configured allowance.
    pub limit: OplogScanAllowance,
    /// The oplog entries that the read charged: the entries that it read to find the component
    /// revision at the start of the range, and the entries that it read for the page, also those
    /// that the byte limit of the page left out.
    pub charged_entries: u64,
    /// The time that the read charged, rounded up to a millisecond.
    pub charged_millis: u64,
    /// The read stopped before the end of the range because it spent the allowance.
    pub exhausted: bool,
}

/// A point of a component revision scan of an oplog: the next entry that the scan reads, and the
/// component revision after the entries before it, which decodes that entry. A later scan of the
/// same oplog continues from the point. Its string form is `<index>-<revision>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct OplogRevisionScan {
    pub next_oplog_index: OplogIndex,
    pub component_revision: ComponentRevision,
}

impl Display for OplogRevisionScan {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.next_oplog_index, self.component_revision)
    }
}

impl std::str::FromStr for OplogRevisionScan {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (index, revision) = value
            .split_once('-')
            .ok_or_else(|| "Invalid revision scan".to_string())?;
        Ok(Self {
            next_oplog_index: OplogIndex::from_u64(
                index
                    .parse()
                    .map_err(|_| "Invalid index in the revision scan".to_string())?,
            ),
            component_revision: revision
                .parse()
                .map_err(|_| "Invalid component revision in the revision scan".to_string())?,
        })
    }
}

/// A single-entry oplog read. Without the component revision of the entry, the read scans the
/// oplog for it within its scan allowance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct PublicOplogEntryRead {
    /// The entry; absent when the scan for its component revision spent the allowance.
    pub entry: Option<PublicOplogEntryWithIndex>,
    /// The entry and the component revision that decodes it, or else the point where the scan
    /// stopped. A later read of the same oplog continues the scan from the point, also a read of
    /// a later entry.
    pub revision_scan: OplogRevisionScan,
    /// The scan accounting of the read. `exhausted` is set when the read has no entry.
    pub scan: OplogScan,
}

impl PublicOplogEntryRead {
    /// The entry, or an error that names where the scan for its component revision stopped. A
    /// read with the component revision of the entry always has the entry.
    pub fn into_entry(self) -> Result<PublicOplogEntryWithIndex, String> {
        self.entry.ok_or_else(|| {
            format!(
                "the scan for the component revision stopped at oplog index {}",
                self.revision_scan.next_oplog_index
            )
        })
    }
}

/// Parses the string form `<index>-<revision>-<query hash>` of `Display`.
impl std::str::FromStr for OplogCursor {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let [index, revision, query_hash] = value.split('-').collect::<Vec<_>>()[..] else {
            return Err("Invalid oplog cursor".to_string());
        };
        let next_oplog_index = index
            .parse()
            .map_err(|_| "Invalid index in the oplog cursor".to_string())?;
        let current_component_revision = revision
            .parse()
            .map_err(|_| "Invalid component revision in the oplog cursor".to_string())?;
        let is_hash = query_hash.len() == 16
            && query_hash
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
        if !query_hash.is_empty() && !is_hash {
            return Err("Invalid query hash in the oplog cursor".to_string());
        }
        Ok(OplogCursor {
            next_oplog_index,
            current_component_revision,
            query_hash: query_hash.to_string(),
        })
    }
}

declare_structs! {
    pub struct PublicOplogEntryWithIndex {
        pub oplog_index: OplogIndex,
        pub attribution: PublicOplogEntryAttribution,
        pub entry: PublicOplogEntry,
    }

    /// An oplog entry that an oplog page leaves out because its encoded form is larger than the
    /// limit of the server. The oplog entry endpoint returns the full entry for the oplog index.
    pub struct OmittedOplogEntry {
        pub oplog_index: OplogIndex,
        pub attribution: PublicOplogEntryAttribution,
        pub timestamp: Timestamp,
        /// The type of the entry, the `type` field of its `PublicOplogEntry` form.
        pub entry_type: String,
        /// The size of the encoded entry in bytes.
        pub size: u64,
        /// The component revision the server decodes the entry with. Passing it to the oplog
        /// entry endpoint saves the server from scanning the oplog for it.
        pub component_revision: ComponentRevision,
    }

    pub struct PublicAgentEntity {
        pub kind: PublicAgentEntityKind,
        pub name: String,
    }

    /// One entity invocation in an owner-oplog execution chain.
    pub struct PublicEntityInvocation {
        pub entity: PublicAgentEntity,
        pub start_index: OplogIndex,
        pub call_mode: PublicEntityCallMode,
        pub operation: Option<PublicEntityInvocationOperation>,
        /// The env overlay its starter supplied; absent when the overlay is empty.
        pub env_overlay: Option<BTreeMap<String, String>>,
    }

    /// Attribution for an entry executed by an entity. Ancestors are ordered from the root entity
    /// invocation to the immediate parent of `invocation`.
    pub struct PublicEntityInvocationContext {
        pub invocation: PublicEntityInvocation,
        pub ancestors: Vec<PublicEntityInvocation>,
    }

    pub struct PublicToolInvocationOperation {
        pub command_path: Vec<String>,
        /// Whether a live stdin attachment was requested.
        pub has_stdin: bool,
        /// Whether a live stdout attachment was requested. Stdout bytes are not recorded in the
        /// oplog.
        pub has_stdout: bool,
        /// Whether the tool declares stdout support. Stdout bytes are not recorded in the oplog.
        pub declares_stdout: bool,
        /// Whether a live stderr attachment was requested. Stderr bytes are not recorded in the
        /// oplog.
        pub has_stderr: bool,
        /// Whether the tool declares stderr support. Stderr bytes are not recorded in the oplog.
        pub declares_stderr: bool,
    }
}

declare_unions! {
    /// An item of an oplog page: a full oplog entry, or an entry that the page leaves out
    /// because it is too large.
    #[allow(clippy::large_enum_variant)]
    pub enum PublicOplogPageEntry {
        Included(PublicOplogEntryWithIndex),
        Omitted(OmittedOplogEntry),
    }

    pub enum PublicOplogEntryAttribution {
        Agent(Empty),
        Entity(PublicEntityInvocationContext),
    }

    pub enum PublicEntityInvocationOperation {
        Tool(PublicToolInvocationOperation),
    }

    /// An item of a page of an agent's recorded output: a line, or a line that the page leaves
    /// out because its `Log` oplog entry is too large.
    pub enum AgentLogPageEntry {
        Line(AgentLogLine),
        Omitted(OmittedAgentLogLine),
    }
}

declare_structs! {
    /// A write of an agent to stdout, stderr or `wasi:logging`, from one `Log` oplog entry. It has
    /// the output and the invocation that wrote it, and not the attribution or the trace context
    /// of the oplog entry, which need an oplog read.
    pub struct AgentLogLine {
        pub oplog_index: OplogIndex,
        pub timestamp: Timestamp,
        pub invocation_id: Option<InvocationId>,
        pub level: LogLevel,
        pub context: String,
        pub message: String,
    }

    /// A line that a page of recorded output leaves out because its encoded `Log` oplog entry is
    /// larger than the limit of the server.
    pub struct OmittedAgentLogLine {
        pub oplog_index: OplogIndex,
        pub timestamp: Timestamp,
        /// The size of the encoded entry in bytes.
        pub size: u64,
    }
}

impl AgentLogLine {
    /// The line of a `Log` oplog entry; `None` for another entry.
    pub fn from_oplog_entry(entry: PublicOplogEntryWithIndex) -> Option<Self> {
        let PublicOplogEntry::Log(log) = entry.entry else {
            return None;
        };
        Some(Self {
            oplog_index: entry.oplog_index,
            timestamp: log.timestamp,
            invocation_id: log.invocation_id,
            level: log.level,
            context: log.context,
            message: log.message,
        })
    }
}

impl AgentLogPageEntry {
    /// The output of an item of an oplog page of `Log` entries; `None` for an included entry
    /// that is not a `Log` entry.
    pub fn from_oplog_page_entry(entry: PublicOplogPageEntry) -> Option<Self> {
        match entry {
            PublicOplogPageEntry::Included(entry) => {
                AgentLogLine::from_oplog_entry(entry).map(Self::Line)
            }
            PublicOplogPageEntry::Omitted(entry) => Some(Self::Omitted(OmittedAgentLogLine {
                oplog_index: entry.oplog_index,
                timestamp: entry.timestamp,
                size: entry.size,
            })),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Enum))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub enum PublicAgentEntityKind {
    Tool,
    ToolMiddleware,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Enum))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub enum PublicEntityCallMode {
    Synchronous,
    Asynchronous,
    FireAndForget,
}

impl PublicOplogPageEntry {
    pub fn oplog_index(&self) -> OplogIndex {
        match self {
            Self::Included(entry) => entry.oplog_index,
            Self::Omitted(omitted) => omitted.oplog_index,
        }
    }
}

impl PublicOplogEntryAttribution {
    pub fn agent() -> Self {
        Self::Agent(Empty {})
    }

    pub fn entity(context: PublicEntityInvocationContext) -> Self {
        Self::Entity(context)
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct PluginInstallationDescription {
    pub installation_id: PluginInstallationId,
    pub installation_name: String,
    pub plugin_priority: PluginPriority,
    pub plugin_name: String,
    pub plugin_version: String,
    pub parameters: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq, Hash, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Union)
)]
#[cfg_attr(feature = "full", oai(discriminator_name = "type", one_of = true))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(tag = "type")]
pub enum PublicDurableFunctionType {
    /// The side-effect reads from the worker's local state (for example local file system,
    /// random generator, etc.)
    ReadLocal(Empty),
    /// The side-effect writes to the worker's local state (for example local file system)
    WriteLocal(Empty),
    /// The side-effect reads from external state (for example a key-value store)
    ReadRemote(Empty),
    /// The side-effect manipulates external state (for example an RPC call)
    WriteRemote(Empty),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", desert(transparent))]
pub struct StringAttributeValue {
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Union)
)]
#[cfg_attr(feature = "full", oai(discriminator_name = "type", one_of = true))]
#[serde(tag = "type")]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum PublicAttributeValue {
    String(StringAttributeValue),
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct PublicLocalSpanData {
    pub span_id: SpanId,
    pub start: Timestamp,
    pub parent_id: Option<SpanId>,
    pub linked_context: Option<u64>,
    pub attributes: Vec<PublicAttribute>,
    pub inherited: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct PublicAttribute {
    pub key: String,
    pub value: PublicAttributeValue,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec, poem_openapi::Enum))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum PublicSpanKind {
    Internal,
    Client,
    Server,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec, poem_openapi::Enum))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum PublicSpanOutcome {
    Completed,
    Failed,
    Cancelled,
    Abandoned,
    Denied,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct PublicSpanLink {
    pub trace_id: TraceId,
    pub span_id: SpanId,
    pub trace_states: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct PublicSpanStarted {
    pub span_id: SpanId,
    pub trace_id: TraceId,
    pub trace_states: Vec<String>,
    pub parent_span_id: Option<SpanId>,
    pub links: Vec<PublicSpanLink>,
    pub started_at: Timestamp,
    pub attributes: Vec<PublicAttribute>,
    pub kind: PublicSpanKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct PublicSpanFinished {
    pub span_id: SpanId,
    pub finished_at: Timestamp,
    pub outcome: PublicSpanOutcome,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct PublicSpanAttributes {
    pub span_id: SpanId,
    pub attributes: Vec<PublicAttribute>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct PublicExternalSpanData {
    pub span_id: SpanId,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Union)
)]
#[cfg_attr(feature = "full", oai(discriminator_name = "type", one_of = true))]
#[serde(tag = "type")]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum PublicSpanData {
    LocalSpan(PublicLocalSpanData),
    ExternalSpan(PublicExternalSpanData),
}

impl PublicSpanData {
    pub fn span_id(&self) -> &SpanId {
        match self {
            PublicSpanData::LocalSpan(data) => &data.span_id,
            PublicSpanData::ExternalSpan(data) => &data.span_id,
        }
    }
}

/// API-facing representation of a named retry policy for public oplog entries.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct PublicNamedRetryPolicy {
    /// Human-readable identifier for this policy.
    pub name: String,
    /// Selection priority — higher values are evaluated first.
    pub priority: u32,
    /// The predicate that determines when this retry policy applies.
    pub predicate: ApiPredicate,
    /// The retry policy to use when the predicate matches.
    pub policy: ApiRetryPolicy,
}

#[cfg(feature = "full")]
impl From<crate::model::retry_policy::NamedRetryPolicy> for PublicNamedRetryPolicy {
    fn from(value: crate::model::retry_policy::NamedRetryPolicy) -> Self {
        Self {
            name: value.name,
            priority: value.priority,
            predicate: value.predicate.into(),
            policy: value.policy.into(),
        }
    }
}

#[cfg(feature = "full")]
impl From<PublicNamedRetryPolicy> for crate::model::retry_policy::NamedRetryPolicy {
    fn from(value: PublicNamedRetryPolicy) -> Self {
        Self {
            name: value.name,
            priority: value.priority,
            predicate: value.predicate.into(),
            policy: value.policy.into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct AgentInitializationParameters {
    pub invocation_id: InvocationId,
    pub constructor_parameters: TypedSchemaValue,
    pub trace_id: TraceId,
    pub trace_states: Vec<String>,
    pub invocation_context: Vec<Vec<PublicSpanData>>,
    pub caller: PublicCaller,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct AgentMethodInvocationParameters {
    pub invocation_id: InvocationId,
    pub method_name: String,
    /// Component-independent original-method-input diagnostic envelope, not the executed
    /// method's input schema. Captured JSON fields include rejected values; native
    /// host capabilities are redacted before encoding.
    pub function_input: TypedSchemaValue,
    pub trace_id: TraceId,
    pub trace_states: Vec<String>,
    pub invocation_context: Vec<Vec<PublicSpanData>>,
    pub caller: PublicCaller,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct LoadSnapshotParameters {
    pub snapshot: PublicSnapshotData,
    pub caller: PublicCaller,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct SaveSnapshotParameters {
    pub caller: PublicCaller,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct ProcessOplogEntriesParameters {
    pub invocation_id: InvocationId,
    pub caller: PublicCaller,
    // TODO
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct ManualUpdateParameters {
    pub target_revision: ComponentRevision,
    /// Who asked for the update. It is not the caller of the update's snapshot save.
    pub requester: PublicCaller,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct ExternalToolInvocationParameters {
    pub invocation_id: InvocationId,
    pub tool_name: String,
    pub command_path: Vec<String>,
    pub input: TypedSchemaValue,
    pub trace_id: TraceId,
    pub trace_states: Vec<String>,
    pub invocation_context: Vec<Vec<PublicSpanData>>,
    pub caller: PublicCaller,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct WebhookDeliveryParameters {
    pub invocation_id: InvocationId,
    pub webhook_number: u64,
    pub accepted_at: Timestamp,
    pub request: crate::base_model::webhook::WebhookRequest,
    /// The provenance of the sender.
    pub caller: PublicCaller,
}

/// The invocations on one agent that an invocation descends from: one agent of its call-tree
/// ancestry.
#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct PublicAgentAncestors {
    pub agent_id: crate::base_model::AgentId,
    pub invocation_ids: Vec<InvocationId>,
    /// A snapshot save, a snapshot load or one of their hooks of the agent is listed.
    pub agent_work: bool,
}

/// `<agent id>: <invocation id>, ..., agent work`.
impl std::fmt::Display for PublicAgentAncestors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let invocations = self
            .invocation_ids
            .iter()
            .map(ToString::to_string)
            .chain(self.agent_work.then(|| "agent work".to_string()))
            .collect::<Vec<_>>();
        write!(f, "{}: {}", self.agent_id, invocations.join(", "))
    }
}

impl crate::base_model::InvocationAncestors {
    pub fn to_public(&self) -> Vec<PublicAgentAncestors> {
        self.iter()
            .map(|(agent_id, invocations)| PublicAgentAncestors {
                agent_id: *agent_id,
                invocation_ids: invocations
                    .iter()
                    .filter_map(|invocation| match invocation {
                        crate::base_model::AncestorInvocation::Invocation(id) => Some(*id),
                        crate::base_model::AncestorInvocation::AgentWork => None,
                    })
                    .collect(),
                agent_work: invocations.contains(&crate::base_model::AncestorInvocation::AgentWork),
            })
            .collect()
    }
}

/// What a reader of an oplog asks to include beyond the default public form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, derive_more::Display)]
#[cfg_attr(feature = "full", derive(poem_openapi::Enum))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
#[display(rename_all = "camelCase")]
pub enum OplogInclude {
    /// The verified claims of the users among the callers. Only a reader that may read the oplog
    /// gets them.
    Claims,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Union))]
#[cfg_attr(feature = "full", oai(discriminator_name = "type", one_of = true))]
#[serde(tag = "type")]
pub enum PublicAgentInvocation {
    AgentInitialization(AgentInitializationParameters),
    AgentMethodInvocation(AgentMethodInvocationParameters),
    ExternalTool(ExternalToolInvocationParameters),
    SaveSnapshot(SaveSnapshotParameters),
    LoadSnapshot(LoadSnapshotParameters),
    ProcessOplogEntries(ProcessOplogEntriesParameters),
    ManualUpdate(ManualUpdateParameters),
    WebhookDelivery(WebhookDeliveryParameters),
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct AgentInvocationOutputParameters {
    pub output: TypedSchemaValue,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct FallibleResultParameters {
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct SaveSnapshotResultParameters {
    pub snapshot: PublicSnapshotData,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct ProcessOplogEntriesResultParameters {
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct ExternalToolResultParameters {
    pub result: PublicExternalToolResult,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Union))]
#[cfg_attr(feature = "full", oai(discriminator_name = "type", one_of = true))]
#[serde(tag = "type")]
pub enum PublicExternalToolResult {
    Success(SerializableToolInvocationResult),
    Failure(SerializableToolRpcError),
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Union))]
#[cfg_attr(feature = "full", oai(discriminator_name = "type", one_of = true))]
#[serde(tag = "type")]
pub enum PublicAgentInvocationResult {
    AgentInitialization(AgentInvocationOutputParameters),
    AgentMethod(AgentInvocationOutputParameters),
    ExternalTool(ExternalToolResultParameters),
    ManualUpdate(Empty),
    LoadSnapshot(FallibleResultParameters),
    SaveSnapshot(SaveSnapshotResultParameters),
    ProcessOplogEntries(ProcessOplogEntriesResultParameters),
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct SnapshotBasedUpdateParameters {
    pub payload: Vec<u8>,
    pub mime_type: String,
    pub filesystem_snapshot: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
pub struct SnapshotAssistedAutomaticUpdateParameters {}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Union))]
#[cfg_attr(feature = "full", oai(discriminator_name = "type", one_of = true))]
#[serde(tag = "type")]
pub enum PublicUpdateDescription {
    Automatic(Empty),
    SnapshotAssistedAutomatic(SnapshotAssistedAutomaticUpdateParameters),
    SnapshotBased(SnapshotBasedUpdateParameters),
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct PublicSnapshotAssistedUpdateDetails {
    pub pending_update_index: OplogIndex,
    pub source_component_revision: ComponentRevision,
    pub source_revision_start_index: OplogIndex,
    pub snapshot_index: OplogIndex,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct PublicFailedSnapshotAssistedUpdateDetails {
    pub pending_update_index: OplogIndex,
    pub source_component_revision: ComponentRevision,
    pub source_revision_start_index: OplogIndex,
    pub snapshot_index: OplogIndex,
}

#[derive(Debug, Clone, Copy, PartialOrd, Ord, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::NewType)
)]
#[cfg_attr(feature = "full", desert(transparent))]
pub struct AgentResourceId(pub u64);

impl AgentResourceId {
    pub const INITIAL: AgentResourceId = AgentResourceId(0);

    pub fn next(&self) -> AgentResourceId {
        AgentResourceId(self.0 + 1)
    }
}

impl Display for AgentResourceId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Worker log levels including the special stdout and stderr channels
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec, poem_openapi::Enum))]
#[repr(u8)]
pub enum LogLevel {
    #[cfg_attr(feature = "full", desert(transparent))]
    Stdout,
    #[cfg_attr(feature = "full", desert(transparent))]
    Stderr,
    #[cfg_attr(feature = "full", desert(transparent))]
    Trace,
    #[cfg_attr(feature = "full", desert(transparent))]
    Debug,
    #[cfg_attr(feature = "full", desert(transparent))]
    Info,
    #[cfg_attr(feature = "full", desert(transparent))]
    Warn,
    #[cfg_attr(feature = "full", desert(transparent))]
    Error,
    #[cfg_attr(feature = "full", desert(transparent))]
    Critical,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec, poem_openapi::Enum))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub enum OplogErrorKind {
    Invocation,
    Recovery,
}

/// Identifies which host-owned stream a `HostStreamFrame` oplog entry belongs
/// to. The kind determines how the entry's payload is interpreted.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec, poem_openapi::Enum))]
pub enum HostStreamKind {
    /// A frame of the outgoing request body of a P3 HTTP `client::send`; the
    /// payload is a `SerializableP3HttpRequestBodyFrame`.
    P3HttpRequestBody,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(desert_rust::BinaryCodec, poem_openapi::Object)
)]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct RawSnapshotData {
    pub data: Vec<u8>,
    pub mime_type: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct JsonSnapshotData {
    pub data: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Union))]
#[cfg_attr(feature = "full", oai(discriminator_name = "type", one_of = true))]
#[serde(tag = "type")]
pub enum MultipartPartData {
    Json(JsonSnapshotData),
    Raw(RawSnapshotData),
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct MultipartSnapshotPart {
    pub name: String,
    pub content_type: String,
    pub data: MultipartPartData,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct MultipartSnapshotData {
    pub mime_type: String,
    pub parts: Vec<MultipartSnapshotPart>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Union))]
#[cfg_attr(feature = "full", oai(discriminator_name = "type", one_of = true))]
#[serde(tag = "type")]
pub enum PublicSnapshotData {
    Raw(RawSnapshotData),
    Json(JsonSnapshotData),
    Multipart(MultipartSnapshotData),
}

/// What a `Snapshot` entry holds, as oplog queries show it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Union))]
#[cfg_attr(feature = "full", oai(discriminator_name = "kind", one_of = true))]
#[serde(tag = "kind")]
pub enum PublicSnapshotState {
    /// The state that the agent's `save-snapshot` hook returned.
    Application(PublicApplicationSnapshot),
    /// An image of the agent's Wasm runtime state. Queries show its description, never its
    /// bytes.
    RuntimeImage(PublicRuntimeImage),
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct PublicApplicationSnapshot {
    pub data: PublicSnapshotData,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct PublicRuntimeImage {
    pub binding: RuntimeImageBinding,
    pub base: RuntimeImageBase,
    /// The size of the stored image payload, in bytes.
    pub size: u64,
    /// The BLAKE3 hash of the image bytes in the payload.
    pub digest: crate::base_model::diff::Hash,
    /// The earlier entries that were still open at the image.
    pub open_entries: RuntimeImageOpenEntries,
}

/// The entries before a runtime image that were still open when it was taken. The record holds
/// them so that they can be read without the image. Both lists are empty for an image of an idle
/// agent.
#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(poem_openapi::Object, desert_rust::BinaryCodec)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct RuntimeImageOpenEntries {
    /// The `AgentInvocationStarted` entry of each invocation in flight, and the entry of its result
    /// if its export returned before the image, in ascending order.
    pub invocations: Vec<OplogIndex>,
    /// The entries of the durable calls in flight that the guest had not received, in ascending
    /// order.
    pub calls: Vec<OplogIndex>,
}

/// What a runtime image belongs to: an image restores only into the same component revision
/// and Wasm, with a decoder of the same image format.
#[derive(Clone, Debug, Serialize, PartialEq, Eq, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(poem_openapi::Object, desert_rust::BinaryCodec)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct RuntimeImageBinding {
    pub component_revision: ComponentRevision,
    pub wasm_hash: crate::base_model::diff::Hash,
    pub format_version: u32,
}

/// What a runtime image is stored against: a full image stands alone, and a link holds the
/// changes since the image of the `Snapshot` entry at `base`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(poem_openapi::Union, desert_rust::BinaryCodec)
)]
#[cfg_attr(feature = "full", oai(discriminator_name = "type", one_of = true))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(tag = "type")]
pub enum RuntimeImageBase {
    Full(Empty),
    Link(RuntimeImageLink),
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq, Deserialize)]
#[cfg_attr(
    feature = "full",
    derive(poem_openapi::Object, desert_rust::BinaryCodec)
)]
#[cfg_attr(feature = "full", desert(evolution()))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct RuntimeImageLink {
    /// The index of the `Snapshot` entry that holds the base image.
    pub base: OplogIndex,
}

impl RuntimeImageBase {
    /// The index of the base image of a link; `None` for a full image.
    pub fn link_base(&self) -> Option<OplogIndex> {
        match self {
            Self::Full(_) => None,
            Self::Link(link) => Some(link.base),
        }
    }
}

/// API-facing counter state for a retry policy.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[serde(rename_all = "camelCase")]
pub struct PublicRetryPolicyStateCounter {
    /// Number of retry attempts recorded so far.
    pub count: u32,
}

/// API-facing wrapper state that delegates to an inner retry policy state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[serde(rename_all = "camelCase")]
pub struct PublicRetryPolicyStateWrapper {
    /// The wrapped inner retry policy state.
    pub inner: Box<PublicRetryPolicyState>,
}

/// API-facing count-box state that tracks both an attempt count and an inner state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[serde(rename_all = "camelCase")]
pub struct PublicRetryPolicyStateCountBox {
    /// Number of attempts consumed so far.
    pub attempts: u32,
    /// The inner retry policy state.
    pub inner: Box<PublicRetryPolicyState>,
}

/// API-facing and-then state tracking left/right sub-states and which side is active.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
pub struct PublicRetryPolicyStateAndThen {
    /// State of the first (left) policy.
    pub left: Box<PublicRetryPolicyState>,
    /// State of the second (right) policy.
    pub right: Box<PublicRetryPolicyState>,
    /// Whether execution has moved to the right policy.
    pub on_right: bool,
}

/// API-facing pair state tracking two independent sub-states (for union/intersect).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[serde(rename_all = "camelCase")]
pub struct PublicRetryPolicyStatePair {
    /// State of the first sub-policy.
    pub first: Box<PublicRetryPolicyState>,
    /// State of the second sub-policy.
    pub second: Box<PublicRetryPolicyState>,
}

/// API-facing representation of a [`RetryPolicyState`](crate::model::retry_policy::RetryPolicyState),
/// exposed through the public REST/OpenAPI interface.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Union))]
#[cfg_attr(feature = "full", oai(discriminator_name = "type", one_of = true))]
#[serde(tag = "type")]
pub enum PublicRetryPolicyState {
    /// Counter-based state (e.g. periodic, exponential).
    Counter(PublicRetryPolicyStateCounter),
    /// Terminal state — policy has given up.
    Terminal(Empty),
    /// Wrapper state delegating to an inner policy.
    Wrapper(PublicRetryPolicyStateWrapper),
    /// Count-box state with attempt tracking.
    CountBox(PublicRetryPolicyStateCountBox),
    /// And-then sequential composition state.
    AndThen(PublicRetryPolicyStateAndThen),
    /// Pair state for union/intersect composition.
    Pair(PublicRetryPolicyStatePair),
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct QueuedCardEventCard {
    pub card_id: CardId,
    pub card: Option<StoredCard>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct PublicQueuedCardEventCard {
    pub card_id: CardId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct QueuedCardEventTransfer {
    pub transfer_id: uuid::Uuid,
    pub card_id: CardId,
    pub card: Option<StoredCard>,
    pub target_holder: CardHolder,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct PublicQueuedCardEventTransfer {
    pub transfer_id: uuid::Uuid,
    pub card_id: CardId,
    pub target_holder: PublicCardHolder,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct QueuedCardEventTransferReceived {
    pub transfer_id: uuid::Uuid,
    pub source_card_id: CardId,
    pub card_id: CardId,
    pub card: Option<StoredCard>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Object))]
#[cfg_attr(feature = "full", oai(rename_all = "camelCase"))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct PublicQueuedCardEventTransferReceived {
    pub transfer_id: uuid::Uuid,
    pub card_id: CardId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum QueuedCardEvent {
    Install(QueuedCardEventCard),
    Revoke(QueuedCardEventCard),
    TransferStarted(QueuedCardEventTransfer),
    TransferReceived(QueuedCardEventTransferReceived),
}

impl QueuedCardEvent {
    pub fn card_id(&self) -> CardId {
        match self {
            Self::Install(event) | Self::Revoke(event) => event.card_id,
            Self::TransferStarted(event) => event.card_id,
            Self::TransferReceived(event) => event.card_id,
        }
    }

    pub fn install(card: impl Into<StoredCard>) -> Self {
        let card = card.into();
        Self::Install(QueuedCardEventCard {
            card_id: card.card_id(),
            card: Some(card),
        })
    }

    pub fn revoke(card_id: CardId) -> Self {
        Self::Revoke(QueuedCardEventCard {
            card_id,
            card: None,
        })
    }

    pub fn transfer_started(
        transfer_id: uuid::Uuid,
        card: impl Into<StoredCard>,
        target_holder: CardHolder,
    ) -> Self {
        let card = card.into();
        Self::transfer_started_with_source(transfer_id, card.card_id(), card, target_holder)
    }

    pub fn transfer_started_with_source(
        transfer_id: uuid::Uuid,
        source_card_id: CardId,
        installed_card: impl Into<StoredCard>,
        target_holder: CardHolder,
    ) -> Self {
        let installed_card = installed_card.into();
        Self::TransferStarted(QueuedCardEventTransfer {
            transfer_id,
            card_id: source_card_id,
            card: Some(installed_card),
            target_holder,
        })
    }

    pub fn transfer_received(
        transfer_id: uuid::Uuid,
        source_card_id: CardId,
        card: impl Into<StoredCard>,
    ) -> Self {
        let card = card.into();
        Self::TransferReceived(QueuedCardEventTransferReceived {
            transfer_id,
            source_card_id,
            card_id: card.card_id(),
            card: Some(card),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(poem_openapi::Union))]
#[cfg_attr(feature = "full", oai(discriminator_name = "type", one_of = true))]
#[serde(tag = "type")]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum PublicQueuedCardEvent {
    Install(PublicQueuedCardEventCard),
    Revoke(PublicQueuedCardEventCard),
    TransferStarted(PublicQueuedCardEventTransfer),
    TransferReceived(PublicQueuedCardEventTransferReceived),
}

impl PublicQueuedCardEvent {
    pub fn card_id(&self) -> CardId {
        match self {
            Self::Install(event) | Self::Revoke(event) => event.card_id,
            Self::TransferStarted(event) => event.card_id,
            Self::TransferReceived(event) => event.card_id,
        }
    }
}

impl From<QueuedCardEvent> for PublicQueuedCardEvent {
    fn from(value: QueuedCardEvent) -> Self {
        match value {
            QueuedCardEvent::Install(event) => Self::Install(PublicQueuedCardEventCard {
                card_id: event.card_id,
            }),
            QueuedCardEvent::Revoke(event) => Self::Revoke(PublicQueuedCardEventCard {
                card_id: event.card_id,
            }),
            QueuedCardEvent::TransferStarted(event) => {
                Self::TransferStarted(PublicQueuedCardEventTransfer {
                    transfer_id: event.transfer_id,
                    card_id: event.card_id,
                    target_holder: event.target_holder,
                })
            }
            QueuedCardEvent::TransferReceived(event) => {
                Self::TransferReceived(PublicQueuedCardEventTransferReceived {
                    transfer_id: event.transfer_id,
                    card_id: event.card_id,
                })
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(poem_openapi::Enum))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum CardInstallFailure {
    CardRevoked,
    NotFound,
    RecipientMismatch,
    NotPermitted,
}

#[cfg(feature = "full")]
impl From<crate::model::retry_policy::RetryPolicyState> for PublicRetryPolicyState {
    fn from(value: crate::model::retry_policy::RetryPolicyState) -> Self {
        use crate::model::retry_policy::RetryPolicyState;
        match value {
            RetryPolicyState::Counter(n) => {
                PublicRetryPolicyState::Counter(PublicRetryPolicyStateCounter { count: n })
            }
            RetryPolicyState::Terminal => PublicRetryPolicyState::Terminal(Empty {}),
            RetryPolicyState::Wrapper(inner) => {
                PublicRetryPolicyState::Wrapper(PublicRetryPolicyStateWrapper {
                    inner: Box::new((*inner).into()),
                })
            }
            RetryPolicyState::CountBox { attempts, inner } => {
                PublicRetryPolicyState::CountBox(PublicRetryPolicyStateCountBox {
                    attempts,
                    inner: Box::new((*inner).into()),
                })
            }
            RetryPolicyState::TimeBox { inner, .. } => {
                PublicRetryPolicyState::Wrapper(PublicRetryPolicyStateWrapper {
                    inner: Box::new((*inner).into()),
                })
            }
            RetryPolicyState::AndThen {
                left,
                right,
                on_right,
            } => PublicRetryPolicyState::AndThen(PublicRetryPolicyStateAndThen {
                left: Box::new((*left).into()),
                right: Box::new((*right).into()),
                on_right,
            }),
            RetryPolicyState::Pair(first, second) => {
                PublicRetryPolicyState::Pair(PublicRetryPolicyStatePair {
                    first: Box::new((*first).into()),
                    second: Box::new((*second).into()),
                })
            }
        }
    }
}

#[cfg(feature = "full")]
impl From<PublicRetryPolicyState> for crate::model::retry_policy::RetryPolicyState {
    fn from(value: PublicRetryPolicyState) -> Self {
        use crate::model::retry_policy::RetryPolicyState;
        match value {
            PublicRetryPolicyState::Counter(c) => RetryPolicyState::Counter(c.count),
            PublicRetryPolicyState::Terminal(_) => RetryPolicyState::Terminal,
            PublicRetryPolicyState::Wrapper(w) => {
                RetryPolicyState::Wrapper(Box::new((*w.inner).into()))
            }
            PublicRetryPolicyState::CountBox(cb) => RetryPolicyState::CountBox {
                attempts: cb.attempts,
                inner: Box::new((*cb.inner).into()),
            },
            PublicRetryPolicyState::AndThen(at) => RetryPolicyState::AndThen {
                left: Box::new((*at.left).into()),
                right: Box::new((*at.right).into()),
                on_right: at.on_right,
            },
            PublicRetryPolicyState::Pair(p) => {
                RetryPolicyState::Pair(Box::new((*p.first).into()), Box::new((*p.second).into()))
            }
        }
    }
}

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

use crate::base_model::component::ComponentRevision;
use crate::base_model::environment::EnvironmentId;
use crate::base_model::regions::OplogRegion;
use crate::base_model::{AgentFingerprint, AgentId, InterruptKind, InvocationId, OplogIndex};
use golem_schema::schema::{
    FromSchema as FromSchemaTrait, FromSchemaError, IntoSchema as IntoSchemaTrait, SchemaBuilder,
    SchemaFingerprintV1, SchemaType, SchemaValue, TypeId,
};
use golem_schema_derive::{FromSchema, IntoSchema};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt::{Display, Formatter};
use uuid::Uuid;

pub use golem_schema::{StreamError, StreamOutcome};

pub const DURABLE_STREAM_FORMAT_VERSION: u8 = 1;
/// Canonical route identity. JSON tuple encoding preserves all field boundaries.
pub fn durable_stream_route_scope(environment: &str, revision: &str, route: &str) -> String {
    serde_json::to_string(&(environment, revision, route)).expect("string tuple is serializable")
}

pub fn validate_durable_stream_route_scope(scope: &str) -> Result<(), String> {
    let (environment, revision, route): (String, String, String) = serde_json::from_str(scope)
        .map_err(|_| "invalid durable stream route scope".to_string())?;
    if environment.is_empty()
        || revision.is_empty()
        || route.is_empty()
        || durable_stream_route_scope(&environment, &revision, &route) != scope
    {
        return Err("invalid durable stream route scope".to_string());
    }
    Ok(())
}

pub const STREAM_ID_NAMESPACE_V1: Uuid = Uuid::from_u128(0x7125b775_3cb6_58b6_82c8_e7584ae91b2a);
pub const ATTACHMENT_ID_NAMESPACE_V1: Uuid =
    Uuid::from_u128(0xde596c85_8f1b_55ab_9430_63aced239572);

pub const MAX_DURABLE_STREAM_ITEM_SIZE: usize = 16 * 1024 * 1024;
pub const MAX_PACKED_U8_STREAM_ITEM_SIZE: usize = 1024 * 1024;
pub const MAX_DURABLE_STREAMS_PER_SESSION: usize = 1024;
pub const MAX_NEW_STREAM_HANDLES_PER_VALUE: usize = 256;
pub const MAX_STREAM_VALUE_TRAVERSAL_DEPTH: usize = 128;
pub const MAX_LIVE_READERS_PER_STREAM: usize = 16;
pub const DEFAULT_LIVE_JOIN_BUFFER_SIZE: usize = 32;
pub const MIN_LIVE_JOIN_BUFFER_SIZE: usize = 1;
pub const MAX_LIVE_JOIN_BUFFER_SIZE: usize = 1024;
pub const STREAM_ATTACHMENT_LEASE_TTL_MILLIS: u64 = 60_000;
pub const STREAM_ATTACHMENT_RECONCILIATION_INTERVAL_MILLIS: u64 = 30_000;
pub const STREAM_ATTACHMENT_RECONCILIATION_BATCH_SIZE: usize = 256;
pub const STREAM_ATTACHMENT_ABANDONED_PREPARE_MILLIS: u64 = 5 * 60_000;

#[derive(
    Clone,
    Copy,
    Debug,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
    Deserialize,
    IntoSchema,
    FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(transparent))]
#[serde(transparent)]
#[schema(transparent)]
pub struct StreamId(pub Uuid);

impl StreamId {
    pub fn derive(
        environment_id: EnvironmentId,
        producer: &AgentId,
        expected_producer_fingerprint: AgentFingerprint,
        registration_oplog_index: OplogIndex,
    ) -> Self {
        let mut name = Vec::with_capacity(57);
        name.push(DURABLE_STREAM_FORMAT_VERSION);
        name.extend_from_slice(environment_id.0.as_bytes());
        name.extend_from_slice(producer.as_uuid().as_bytes());
        name.extend_from_slice(expected_producer_fingerprint.0.as_bytes());
        name.extend_from_slice(&registration_oplog_index.as_u64().to_be_bytes());
        Self(Uuid::new_v5(&STREAM_ID_NAMESPACE_V1, &name))
    }
}

impl Display for StreamId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, f)
    }
}

#[derive(
    Clone,
    Copy,
    Debug,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
    Deserialize,
    IntoSchema,
    FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(transparent))]
#[serde(transparent)]
#[schema(transparent)]
pub struct AttachmentId(pub Uuid);

impl AttachmentId {
    pub fn primary(
        callee_environment_id: EnvironmentId,
        callee: &AgentId,
        invocation_key: &InvocationId,
    ) -> Result<Self, DurableStreamIdentityError> {
        let invocation_key = invocation_key.to_string();
        let invocation_key = invocation_key.as_bytes();
        let invocation_key_length: u32 = invocation_key
            .len()
            .try_into()
            .map_err(|_| DurableStreamIdentityError::InvocationKeyTooLong)?;
        let mut name = Vec::with_capacity(41 + invocation_key.len());
        name.push(DURABLE_STREAM_FORMAT_VERSION);
        name.extend_from_slice(callee_environment_id.0.as_bytes());
        name.extend_from_slice(callee.as_uuid().as_bytes());
        name.extend_from_slice(&invocation_key_length.to_be_bytes());
        name.extend_from_slice(invocation_key);
        name.extend_from_slice(&0u32.to_be_bytes());
        Ok(Self(Uuid::new_v5(&ATTACHMENT_ID_NAMESPACE_V1, &name)))
    }
}

impl Display for AttachmentId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, f)
    }
}

#[derive(
    Clone,
    Copy,
    Debug,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
    Deserialize,
    IntoSchema,
    FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(transparent))]
#[serde(transparent)]
#[schema(transparent)]
pub struct AttemptId(pub Uuid);

impl AttemptId {
    pub fn fresh() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Display for AttemptId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, f)
    }
}

/// Opaque v1 stream position. Raw-byte ordering is the protocol ordering.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(transparent))]
#[serde(transparent)]
pub struct StreamOffset(pub [u8; 24]);

impl IntoSchemaTrait for StreamOffset {
    fn type_id() -> TypeId {
        TypeId::new("golem_common.base_model.StreamOffset")
    }

    fn register_in(builder: &mut SchemaBuilder) -> SchemaType {
        <Vec<u8> as IntoSchemaTrait>::register_in(builder)
    }

    fn to_value(&self) -> SchemaValue {
        self.0.to_vec().to_value()
    }
}

impl FromSchemaTrait for StreamOffset {
    fn from_value(value: &SchemaValue) -> Result<Self, FromSchemaError> {
        let bytes = Vec::<u8>::from_value(value)?;
        let bytes: [u8; 24] = bytes.try_into().map_err(|bytes: Vec<u8>| {
            FromSchemaError::custom(format!(
                "stream offset must have 24 bytes, got {}",
                bytes.len()
            ))
        })?;
        Self::from_bytes(bytes).map_err(|error| FromSchemaError::custom(error.to_string()))
    }
}

impl StreamOffset {
    pub const FORMAT_VERSION: u8 = 1;

    pub fn new(producer_oplog_index: OplogIndex, sub_index: u32) -> Self {
        let mut bytes = [0u8; 24];
        bytes[0] = Self::FORMAT_VERSION;
        bytes[8..16].copy_from_slice(&producer_oplog_index.as_u64().to_be_bytes());
        bytes[16..20].copy_from_slice(&sub_index.to_be_bytes());
        Self(bytes)
    }

    pub fn from_bytes(bytes: [u8; 24]) -> Result<Self, StreamOffsetError> {
        if bytes[0] != Self::FORMAT_VERSION {
            return Err(StreamOffsetError::UnsupportedVersion(bytes[0]));
        }
        if bytes[1..8].iter().any(|byte| *byte != 0) || bytes[20..24].iter().any(|byte| *byte != 0)
        {
            return Err(StreamOffsetError::ReservedBitsSet);
        }
        Ok(Self(bytes))
    }

    pub fn as_bytes(&self) -> &[u8; 24] {
        &self.0
    }

    pub fn producer_oplog_index(self) -> OplogIndex {
        OplogIndex::from_u64(u64::from_be_bytes(
            self.0[8..16]
                .try_into()
                .expect("stream offset oplog index has fixed width"),
        ))
    }

    pub fn sub_index(self) -> u32 {
        u32::from_be_bytes(
            self.0[16..20]
                .try_into()
                .expect("stream offset sub-index has fixed width"),
        )
    }
}

impl Display for StreamOffset {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl std::str::FromStr for StreamOffset {
    type Err = StreamOffsetError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.len() != 48 {
            return Err(StreamOffsetError::InvalidTextLength(value.len()));
        }

        let mut bytes = [0u8; 24];
        for (index, pair) in value.as_bytes().as_chunks::<2>().0.iter().enumerate() {
            let high = decode_lowercase_hex_digit(pair[0])?;
            let low = decode_lowercase_hex_digit(pair[1])?;
            bytes[index] = (high << 4) | low;
        }
        Self::from_bytes(bytes)
    }
}

fn decode_lowercase_hex_digit(byte: u8) -> Result<u8, StreamOffsetError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Err(StreamOffsetError::NonCanonicalHex),
        _ => Err(StreamOffsetError::InvalidHexCharacter(byte)),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum StreamOffsetError {
    #[error("stream offset text must have 48 characters, got {0}")]
    InvalidTextLength(usize),
    #[error("stream offset text must use lowercase hexadecimal characters")]
    NonCanonicalHex,
    #[error("invalid stream offset hexadecimal character {0:?}")]
    InvalidHexCharacter(u8),
    #[error("unsupported stream offset format version {0}")]
    UnsupportedVersion(u8),
    #[error("stream offset reserved bits are set")]
    ReservedBitsSet,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum DurableStreamIdentityError {
    #[error("idempotency key is too long for a durable stream identity")]
    InvocationKeyTooLong,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(rename_all = "camelCase")]
pub struct StreamInvocationId {
    pub callee_environment_id: EnvironmentId,
    pub callee: AgentId,
    pub callee_fingerprint: AgentFingerprint,
    pub idempotency_key: InvocationId,
}

pub type StreamSessionKey = StreamInvocationId;

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(rename_all = "camelCase")]
pub struct DurableStreamHandle {
    pub format_version: u8,
    pub stream_id: StreamId,
    pub producer_environment_id: EnvironmentId,
    pub producer: AgentId,
    pub expected_producer_fingerprint: AgentFingerprint,
    pub producer_generation: OplogIndex,
    pub source_invocation: StreamInvocationId,
    pub component_revision: ComponentRevision,
    pub element_schema_fingerprint: SchemaFingerprintV1,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(rename_all = "camelCase")]
pub enum StreamRegistrationCoordinate {
    Root {
        invocation_id: StreamInvocationId,
        root_kind: StreamRootKind,
        recursive_value_path: Vec<StreamValuePathStep>,
    },
    Nested {
        parent_stream_id: StreamId,
        parent_producer_sequence: u64,
        recursive_value_path: Vec<StreamValuePathStep>,
    },
}

#[derive(
    Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamRootKind {
    MethodInput,
    MethodResult,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum StreamValuePathStep {
    RecordField(u32),
    VariantCasePayload(u32),
    TupleElement(u32),
    ListElement(u32),
    FixedListElement(u32),
    MapEntry { index: u32, side: StreamMapSide },
    OptionSome,
    ResultOk,
    ResultErr,
    UnionBranch(u32),
}

#[derive(
    Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamMapSide {
    Key,
    Value,
}

#[derive(
    Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamSourceKind {
    ExternalInlineInput,
    AgentHostedInput,
    InvocationOutput,
    Nested,
    Forwarded,
}

#[derive(
    Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum SessionStreamRole {
    Input,
    Output,
    ToolStdin,
    ToolStdout,
    ToolStderr,
}

impl SessionStreamRole {
    pub fn direction(self) -> Self {
        match self {
            Self::ToolStdin => Self::Input,
            Self::ToolStdout | Self::ToolStderr => Self::Output,
            role => role,
        }
    }

    pub fn tool_byte_stream_role(self) -> Option<ToolByteStreamRole> {
        match self {
            Self::ToolStdin => Some(ToolByteStreamRole::Stdin),
            Self::ToolStdout => Some(ToolByteStreamRole::Stdout),
            Self::ToolStderr => Some(ToolByteStreamRole::Stderr),
            Self::Input | Self::Output => None,
        }
    }
}

#[derive(
    Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum ToolByteStreamRole {
    Stdin,
    Stdout,
    Stderr,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(rename_all = "camelCase")]
pub struct StreamSessionMapping {
    pub session_key: StreamSessionKey,
    pub attachment_id: AttachmentId,
    pub role: SessionStreamRole,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamRegistrationInvocation {
    Local(InvocationId),
    Remote(StreamInvocationId),
}

impl StreamRegistrationInvocation {
    pub fn idempotency_key(&self) -> &InvocationId {
        match self {
            Self::Local(idempotency_key) => idempotency_key,
            Self::Remote(invocation) => &invocation.idempotency_key,
        }
    }

    pub fn qualify(
        &self,
        owner_environment_id: EnvironmentId,
        owner: &AgentId,
        owner_fingerprint: AgentFingerprint,
    ) -> StreamSessionKey {
        match self {
            Self::Local(idempotency_key) => StreamSessionKey {
                callee_environment_id: owner_environment_id,
                callee: *owner,
                callee_fingerprint: owner_fingerprint,
                idempotency_key: *idempotency_key,
            },
            Self::Remote(invocation) => invocation.clone(),
        }
    }
}

#[derive(
    Clone,
    Copy,
    Debug,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
    Deserialize,
    IntoSchema,
    FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(transparent))]
pub struct LocalStreamId(pub OplogIndex);

/// One reader introduced by a binding table in this agent's oplog.
#[derive(
    Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub struct LocalStreamReaderId {
    pub introducing_oplog_index: OplogIndex,
    pub binding_slot: u32,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[allow(clippy::large_enum_variant)]
pub enum StreamRecordReference {
    Local(LocalStreamId),
    Foreign(DurableStreamHandle),
}

impl StreamRecordReference {
    pub fn has_supported_format(&self) -> bool {
        match self {
            Self::Local(id) => id.0.is_defined(),
            Self::Foreign(handle) => handle.format_version == DURABLE_STREAM_FORMAT_VERSION,
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamRegistrationRecordCoordinate {
    Root {
        invocation: StreamRegistrationInvocation,
        root_kind: StreamRootKind,
        recursive_value_path: Vec<StreamValuePathStep>,
    },
    Nested {
        parent_stream: StreamRecordReference,
        parent_producer_sequence: u64,
        recursive_value_path: Vec<StreamValuePathStep>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamRegisteredRecord {
    pub format_version: u8,
    pub coordinate: StreamRegistrationRecordCoordinate,
    pub source_invocation: StreamRegistrationInvocation,
    pub component_revision: ComponentRevision,
    pub element_schema_fingerprint: SchemaFingerprintV1,
    pub source_kind: StreamSourceKind,
    pub session_role: Option<SessionStreamRole>,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamItemsRecord {
    pub format_version: u8,
    pub stream_id: LocalStreamId,
    pub first_sequence: u64,
    pub nested_stream_ids: Vec<StreamRecordReference>,
    pub newly_registered_stream_ids: Vec<LocalStreamId>,
    pub payload: StreamItemsPayload,
    pub offsets: Vec<StreamOffset>,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamItemsPayload {
    /// Canonically encoded complete durable values. V1 normally stores one value per entry.
    Values(Vec<Vec<u8>>),
    PackedU8(Vec<u8>),
}

impl StreamItemsPayload {
    pub fn logical_item_count(&self) -> usize {
        match self {
            Self::Values(values) => values.len(),
            Self::PackedU8(bytes) => bytes.len(),
        }
    }
}

#[derive(
    Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamTerminalAuthor {
    Guest,
    Host,
    Protocol,
}

#[derive(
    Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamTerminalOrigin {
    /// The source must reproduce this terminal during strict replay.
    Source,
    /// Control selected this terminal independently of the source.
    Control,
}

#[derive(Clone, Debug, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamTerminalRecord {
    pub format_version: u8,
    pub stream_id: LocalStreamId,
    pub sequence: u64,
    pub offset: StreamOffset,
    pub authored_by: StreamTerminalAuthor,
    pub origin: StreamTerminalOrigin,
    pub terminal: StreamTerminal,
}

/// The first terminal wins, whether authored by the producer or its consumer.
#[derive(Clone, Debug, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamTerminal {
    Finished,
    Failed(StreamError),
    ConsumerCancelled { details: Option<String> },
}

impl PartialEq for StreamTerminal {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            // Terminal identity must survive retries and cancellation receipts,
            // including declared failures containing NaNs or signed zero.
            (Self::Failed(StreamError::Failed(a)), Self::Failed(StreamError::Failed(b))) => {
                a.graph() == b.graph() && a.value().bitwise_eq(b.value())
            }
            (Self::Finished, Self::Finished) => true,
            (Self::Failed(a), Self::Failed(b)) => a == b,
            (Self::ConsumerCancelled { details: a }, Self::ConsumerCancelled { details: b }) => {
                a == b
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamCancellationRequest {
    pub direction: SessionStreamRole,
    pub side: StreamEndpointSide,
    pub authored_by: StreamTerminalAuthor,
    pub terminal: StreamTerminal,
}

#[derive(
    Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamEndpointSide {
    Producer,
    Consumer,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct PersistedStreamInvocationDescriptor {
    pub format_version: u8,
    pub session_key: StreamSessionKey,
    pub target_component_revision: ComponentRevision,
    pub target: PersistedInvocationTarget,
    /// Canonical serialization of the complete recursive invocation value after replacing each
    /// stream leaf with its corresponding durable handle in `stream_handles`. The typed-value
    /// bytes contain both the schema graph and value.
    pub invocation_value: Vec<u8>,
    pub stream_handles: Vec<DurableStreamHandle>,
    /// Canonical execution-mode and configuration bytes that affect the call.
    pub execution_config: Vec<u8>,
    /// Canonical effective principal and grant identity. Credential bytes and expiry are excluded.
    pub effective_identity: Vec<u8>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum PersistedInvocationTarget {
    AgentMethod {
        method_name: String,
    },
    ExternalTool {
        tool_name: String,
        command_path: Vec<String>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StartAttemptDescriptor {
    pub format_version: u8,
    pub session_key: StreamSessionKey,
    pub attachment_id: AttachmentId,
    pub expected_callee_fingerprint: AgentFingerprint,
    pub attempt_id: AttemptId,
    pub invocation: PersistedStreamInvocationDescriptor,
    pub effective_identity: Vec<u8>,
    pub live_join_buffer_events: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamSessionExpiryPolicy {
    #[default]
    None,
    Sliding {
        ttl_seconds: u64,
    },
    Absolute {
        expires_at_millis: u64,
    },
}

impl StreamSessionExpiryPolicy {
    pub fn accepts_deadline(self, deadline_millis: Option<u64>) -> bool {
        match (self, deadline_millis) {
            (Self::None, None) => true,
            (Self::Sliding { .. }, Some(_)) => true,
            (Self::Absolute { expires_at_millis }, Some(deadline_millis)) => {
                expires_at_millis == deadline_millis
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamSessionPreparedRecord {
    pub format_version: u8,
    pub session_key: InvocationId,
    pub public_session_id: String,
    pub route_scope: Option<String>,
    pub expiry_policy: StreamSessionExpiryPolicy,
    pub expiry_deadline_millis: Option<u64>,
    /// The input streams end as interrupted when a lost attachment is not replaced in time.
    pub input_ends_with_connection: bool,
    pub attempt: StartAttemptDescriptor,
    pub stream_mappings: Vec<StreamBindingRecord>,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamSessionExpiryRefreshedRecord {
    pub format_version: u8,
    pub session_key: InvocationId,
    pub public_session_id: String,
    pub route_scope: String,
    pub expected_deadline_millis: u64,
    pub refreshed_at_millis: u64,
    pub deadline_millis: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamSessionExpiredRecord {
    pub format_version: u8,
    pub session_key: InvocationId,
    pub public_session_id: String,
    pub route_scope: String,
    pub expected_deadline_millis: u64,
    pub expired_at_millis: u64,
}

/// Owner-relative source bound to a transport slot in an oplog record.
#[derive(Clone, Debug, Eq, Hash, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamBindingRecord {
    pub transport_stream_id: u64,
    pub source: StreamRecordReference,
    pub role: SessionStreamRole,
}

impl StreamBindingRecord {
    /// A received mapping remains foreign even when its handle names the oplog owner.
    pub fn foreign(mapping: &StreamSessionMappingRecord) -> Self {
        Self {
            transport_stream_id: mapping.transport_stream_id,
            source: StreamRecordReference::Foreign(mapping.handle.clone()),
            role: mapping.role,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamSessionMappingRecord {
    /// Transport-local source reference used only to route frames within this attachment.
    pub transport_stream_id: u64,
    pub handle: DurableStreamHandle,
    pub role: SessionStreamRole,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamSessionMappingUpdateRecord {
    pub format_version: u8,
    pub session_key: StreamRegistrationInvocation,
    pub mapping: StreamBindingRecord,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamAttachmentKey {
    pub attachment_id: AttachmentId,
    pub stream_id: StreamId,
    pub epoch: u64,
    pub session_key: StreamSessionKey,
    pub producer_environment_id: EnvironmentId,
    pub producer: AgentId,
    pub expected_producer_fingerprint: AgentFingerprint,
    pub consumer_environment_id: EnvironmentId,
    pub consumer: AgentId,
    pub expected_consumer_fingerprint: AgentFingerprint,
    pub consumer_invocation: StreamInvocationId,
}

impl StreamAttachmentKey {
    fn is_well_formed(&self) -> bool {
        self.epoch > 0
            && self.consumer_invocation.callee_environment_id == self.consumer_environment_id
            && self.consumer_invocation.callee == self.consumer
            && self.consumer_invocation.callee_fingerprint == self.expected_consumer_fingerprint
            && AttachmentId::primary(
                self.session_key.callee_environment_id,
                &self.session_key.callee,
                &self.session_key.idempotency_key,
            )
            .is_ok_and(|attachment_id| attachment_id == self.attachment_id)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamAttachmentPreparedRecord {
    pub format_version: u8,
    pub key: StreamAttachmentKey,
    pub prepared_at_millis: u64,
    pub lease_expires_at_millis: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamAttachmentActivatedRecord {
    pub format_version: u8,
    pub key: StreamAttachmentKey,
    pub activated_at_millis: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamAttachmentFinalizationReason {
    ConsumerFinalized,
    ConsumerDeleted,
    ConsumerIncarnationChanged,
    PrepareAbandoned,
    Reconciled,
}

#[derive(Clone, Debug, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamAttachmentControlRequest {
    pub format_version: u8,
    pub mapping: Option<StreamSessionMappingRecord>,
    pub operation: StreamAttachmentControlOperation,
}

impl StreamAttachmentControlRequest {
    pub fn is_well_formed(&self) -> bool {
        self.format_version == DURABLE_STREAM_FORMAT_VERSION
            && self.operation.key().is_well_formed()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(
    feature = "full",
    desert(evolution(FieldAdded("wait_for_events", false)))
)]
pub struct AttachedStreamSegmentRequest {
    pub format_version: u8,
    pub attachment: StreamAttachmentKey,
    pub mapping: StreamSessionMappingRecord,
    pub after: Option<StreamOffset>,
    pub through: Option<StreamOffset>,
    pub wait_for_events: bool,
}

impl AttachedStreamSegmentRequest {
    pub fn is_well_formed(&self) -> bool {
        self.format_version == DURABLE_STREAM_FORMAT_VERSION
            && self.attachment.is_well_formed()
            && topology_mapping_matches(&self.attachment, &self.mapping)
            && (!self.wait_for_events || self.through.is_none())
    }
}

/// Internal delegation after the exporting worker has authorized and resolved a slot.
#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub struct StreamHandleReadRequest {
    pub handle: DurableStreamHandle,
    pub after: Option<StreamOffset>,
    pub max_items: u32,
    pub max_bytes: u64,
    pub wait_millis: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum DurableStreamReadRequest {
    AttachedConsumer(Box<AttachedStreamSegmentRequest>),
    AuthorizedExport(Box<StreamHandleReadRequest>),
}

#[derive(Clone, Debug, PartialEq, IntoSchema, FromSchema)]
#[allow(clippy::large_enum_variant)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamAttachmentControlOperation {
    Prepare {
        key: StreamAttachmentKey,
        now_millis: u64,
    },
    Activate {
        key: StreamAttachmentKey,
        now_millis: u64,
    },
    Detach {
        key: StreamAttachmentKey,
    },
    Cancel {
        key: StreamAttachmentKey,
        cancellation: StreamCancellationRequest,
    },
    Finalize {
        key: StreamAttachmentKey,
        reason: StreamAttachmentFinalizationReason,
        now_millis: u64,
    },
    SourceUnavailable {
        key: StreamAttachmentKey,
        reader_id: LocalStreamReaderId,
        source_offset: StreamOffset,
        consumer_read_ordinal: u64,
    },
}

impl StreamAttachmentControlOperation {
    pub fn key(&self) -> &StreamAttachmentKey {
        match self {
            Self::Prepare { key, .. }
            | Self::Activate { key, .. }
            | Self::Detach { key }
            | Self::Cancel { key, .. }
            | Self::Finalize { key, .. }
            | Self::SourceUnavailable { key, .. } => key,
        }
    }

    pub fn targets_consumer(&self) -> bool {
        matches!(self, Self::SourceUnavailable { .. })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamAttachmentFinalizedRecord {
    pub format_version: u8,
    pub key: StreamAttachmentKey,
    pub finalized_at_millis: u64,
    pub reason: StreamAttachmentFinalizationReason,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamProducerDeletingRecord {
    pub format_version: u8,
    pub producer_environment_id: EnvironmentId,
    pub producer: AgentId,
    pub producer_fingerprint: AgentFingerprint,
    pub deleting_at_millis: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamCascadeDependentResult {
    ConsumerJournalComplete,
    SourceUnavailable {
        first_unjournaled_offset: StreamOffset,
    },
    ConsumerDeleted,
    ConsumerIncarnationChanged,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamCascadeOutboxRecord {
    pub format_version: u8,
    pub key: StreamAttachmentKey,
    pub completed_at_millis: u64,
    pub result: StreamCascadeDependentResult,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamConsumerDeletingRecord {
    pub format_version: u8,
    pub consumer_environment_id: EnvironmentId,
    pub consumer: AgentId,
    pub consumer_fingerprint: AgentFingerprint,
    pub deleting_at_millis: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamSourceUnavailableRecord {
    pub format_version: u8,
    pub session_key: StreamRegistrationInvocation,
    pub reader_id: LocalStreamReaderId,
    pub source_offset: StreamOffset,
    pub consumer_read_ordinal: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamTopologyPreparedRecord {
    pub format_version: u8,
    pub session_key: StreamSessionKey,
    pub attachment: StreamAttachmentKey,
    pub mapping: StreamSessionMappingRecord,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamTopologyActivatedRecord {
    pub format_version: u8,
    pub session_key: StreamSessionKey,
    pub attachment: StreamAttachmentKey,
    pub mapping: StreamSessionMappingRecord,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamSessionAttachedRecord {
    pub format_version: u8,
    pub session_key: InvocationId,
    pub attachment_id: AttachmentId,
    pub attempt_id: AttemptId,
    pub epoch: u64,
    pub pending_invocation_oplog_index: OplogIndex,
    pub acceptance: StreamSessionAcceptance,
}

/// Schema-independent attachment identity retained before execution chooses a revision.
#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamSessionAcceptance {
    pub public_session_id: String,
    pub route_scope: Option<String>,
    pub expiry_policy: StreamSessionExpiryPolicy,
    pub expiry_deadline_millis: Option<u64>,
    /// The input streams end as interrupted when a lost attachment is not replaced in time.
    pub input_ends_with_connection: bool,
    pub effective_identity: Vec<u8>,
    pub execution_config: Vec<u8>,
    pub live_join_buffer_events: u32,
    /// Native request ordinal to transport stream ID. Foreign identities remain in Pending.
    pub transport_stream_ids: Vec<u64>,
}

impl StreamSessionPreparedRecord {
    pub fn acceptance(&self) -> StreamSessionAcceptance {
        StreamSessionAcceptance {
            public_session_id: self.public_session_id.clone(),
            route_scope: self.route_scope.clone(),
            expiry_policy: self.expiry_policy,
            expiry_deadline_millis: self.expiry_deadline_millis,
            input_ends_with_connection: self.input_ends_with_connection,
            effective_identity: self.attempt.effective_identity.clone(),
            execution_config: self.attempt.invocation.execution_config.clone(),
            live_join_buffer_events: self.attempt.live_join_buffer_events,
            transport_stream_ids: self
                .stream_mappings
                .iter()
                .filter(|binding| binding.role.direction() == SessionStreamRole::Input)
                .map(|binding| binding.transport_stream_id)
                .collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamResumeOperation {
    Resume,
    Takeover,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamResumeCursor {
    pub stream_id: StreamId,
    pub last_observed_offset: Option<StreamOffset>,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct ResumeAttemptDescriptor {
    pub format_version: u8,
    pub operation: StreamResumeOperation,
    pub session_key: StreamSessionKey,
    pub attachment_id: AttachmentId,
    pub expected_callee_fingerprint: AgentFingerprint,
    pub attempt_id: AttemptId,
    pub expected_epoch: u64,
    pub effective_identity: Vec<u8>,
    pub cursors: Vec<StreamResumeCursor>,
    pub live_join_buffer_events: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamSessionResumeAttemptRecord {
    pub format_version: u8,
    pub session_key: InvocationId,
    pub attempt: ResumeAttemptDescriptor,
    pub accepted_epoch: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamSessionDetachedRecord {
    pub format_version: u8,
    pub session_key: InvocationId,
    pub attachment_id: AttachmentId,
    pub owner_attempt_id: AttemptId,
    pub epoch: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct InputStreamHighWater {
    pub highest_contiguous_sequence: u64,
    pub resulting_offset: StreamOffset,
    pub terminal: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamSessionInputHighWaterRecord {
    pub format_version: u8,
    pub session_key: StreamSessionKey,
    pub stream_id: StreamId,
    pub epoch: u64,
    pub first_sequence: u64,
    pub payload: StreamItemsPayload,
    pub high_water: InputStreamHighWater,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamExternalProducerStateRecord {
    pub format_version: u8,
    pub session_key: StreamSessionKey,
    pub stream_id: StreamId,
    pub producer_id: ExternalProducerId,
    pub epoch: u64,
    pub sequence: u64,
    pub next_sequence: u64,
    pub resulting_offset: StreamOffset,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum ExternalProducerId {
    Client(String),
    Attached,
}

/// The boundary that authored a consumer journal record. A reader binding identifies its source,
/// not whether a projection or the guest consumes it.
#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamConsumerObservation {
    Host,
    /// A read of the guest. `parent_start_index` is the entity, custom or batched scope `Start`
    /// that encloses the read. `invocation` is the `AgentInvocationStarted` of the agent
    /// invocation that made a read of the primary Store with no enclosing `Start`: invocations
    /// that overlap in one Store read through the same cursor, and replay hands each read to its
    /// own invocation.
    Guest {
        parent_start_index: Option<OplogIndex>,
        invocation: Option<OplogIndex>,
    },
}

impl StreamConsumerObservation {
    /// Whether two observations name the same consumer: the host, or a guest read in the same
    /// enclosing scope. The invocation is not compared: a read the guest starts in one invocation
    /// and finishes in a later one keeps its boundary.
    pub fn same_read_boundary(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Host, Self::Host) => true,
            (
                Self::Guest {
                    parent_start_index: this,
                    ..
                },
                Self::Guest {
                    parent_start_index: other,
                    ..
                },
            ) => this == other,
            _ => false,
        }
    }
}

pub const STREAM_CONSUMER_RECORD_FORMAT_VERSION: u8 = 3;

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamConsumerItemValueRecord {
    pub format_version: u8,
    pub observation: StreamConsumerObservation,
    pub reobserves: Option<OplogIndex>,
    pub session_key: StreamRegistrationInvocation,
    pub reader_id: LocalStreamReaderId,
    pub source_offset: StreamOffset,
    pub consumer_read_ordinal: u64,
    pub value: Vec<u8>,
    pub packed_u8: bool,
    pub recursive_mappings: Vec<StreamBindingRecord>,
}

impl StreamConsumerItemValueRecord {
    pub fn logical_item_count(&self) -> usize {
        if self.packed_u8 { self.value.len() } else { 1 }
    }

    pub fn source_offset_at(&self, index: usize) -> Option<StreamOffset> {
        if index >= self.logical_item_count() {
            return None;
        }
        if !self.packed_u8 {
            return Some(self.source_offset);
        }
        let index = u32::try_from(index).ok()?;
        let sub_index = self.source_offset.sub_index().checked_add(index)?;
        Some(StreamOffset::new(
            self.source_offset.producer_oplog_index(),
            sub_index,
        ))
    }
}

#[derive(Clone, Debug, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamConsumerTerminalRecord {
    pub format_version: u8,
    pub observation: StreamConsumerObservation,
    pub reobserves: Option<OplogIndex>,
    pub session_key: StreamRegistrationInvocation,
    pub reader_id: LocalStreamReaderId,
    pub source_offset: StreamOffset,
    pub consumer_read_ordinal: u64,
    pub authored_by: StreamTerminalAuthor,
    pub terminal: StreamTerminal,
}

/// The containing record that must publish an owner-journal forwarding destination.
#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamReaderForwardPublication {
    InvocationInput,
    InvocationResult {
        handle_index: u64,
    },
    ProducerItem {
        parent_stream: LocalStreamId,
        sequence: u64,
        handle_index: u64,
    },
}

/// The exact binding that must accept an unread reader before its ownership is transferred.
#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamReaderForwardDestination {
    /// A session journal in this oplog, including caller-side journals for remote invocations.
    SessionBinding {
        session_key: StreamRegistrationInvocation,
        binding: StreamBindingRecord,
        publication: StreamReaderForwardPublication,
    },
    InvocationInput {
        invocation: StreamInvocationId,
        mapping: StreamSessionMappingRecord,
    },
}

impl StreamReaderForwardDestination {
    pub fn session_key(
        &self,
        owner_environment_id: EnvironmentId,
        owner: &AgentId,
        owner_fingerprint: AgentFingerprint,
    ) -> StreamSessionKey {
        match self {
            Self::SessionBinding { session_key, .. } => {
                session_key.qualify(owner_environment_id, owner, owner_fingerprint)
            }
            Self::InvocationInput { invocation, .. } => invocation.clone(),
        }
    }

    pub fn transport_stream_id(&self) -> u64 {
        match self {
            Self::SessionBinding { binding, .. } => binding.transport_stream_id,
            Self::InvocationInput { mapping, .. } => mapping.transport_stream_id,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamReaderForwardIntentRecord {
    pub format_version: u8,
    pub session_key: StreamRegistrationInvocation,
    pub reader_id: LocalStreamReaderId,
    pub destination: StreamReaderForwardDestination,
}

#[derive(Clone, Debug, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamConsumerCancelIntentRecord {
    pub format_version: u8,
    pub session_key: StreamRegistrationInvocation,
    /// The consumer's invocation, relative to the oplog owner.
    pub consumer_invocation: InvocationId,
    pub source: StreamRecordReference,
    pub epoch: u64,
    pub cancellation: StreamCancellationRequest,
}

#[derive(Clone, Debug, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamConsumerCancelAppliedRecord {
    pub format_version: u8,
    pub intent: StreamConsumerCancelIntentRecord,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamSessionRemoteResultRecord {
    pub format_version: u8,
    pub session_key: StreamRegistrationInvocation,
    pub result: Vec<u8>,
    pub stream_mappings: Vec<StreamBindingRecord>,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamSessionFinishedRecord {
    pub format_version: u8,
    pub session_key: StreamRegistrationInvocation,
    pub result: Result<(), SessionFailure>,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub enum SessionFailure {
    Invocation,
    Interrupted(InterruptKind),
    Protocol(String),
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamSlotTombstonedRecord {
    pub format_version: u8,
    pub session_key: StreamRegistrationInvocation,
    pub slot: String,
    pub role: SessionStreamRole,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamSessionCancelRequestedRecord {
    pub format_version: u8,
    pub session_key: StreamRegistrationInvocation,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamCallerAttemptRecord {
    pub format_version: u8,
    pub session_key: StreamRegistrationInvocation,
    pub attempt_id: AttemptId,
}

/// A cut of the owner-local journal, with optional sub-item clipping and an HTTP creation receipt.
#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamForkCutRecord {
    pub format_version: u8,
    /// Hash of the creation request, including the requested source generation and cut.
    pub request_hash: Vec<u8>,
    /// Binds the creation receipt to its target incarnation, not to a copied ancestor's receipt.
    pub creation_fingerprint: AgentFingerprint,
    pub export: Option<StreamExportFork>,
    pub cut_index: OplogIndex,
    /// Present only for a self-revert marker. The marker follows the physical `Revert` entry
    /// immediately after this deleted region.
    pub revert: Option<OplogRegion>,
    /// Minimum epoch for attachments issued by the continuation. A self-revert advances
    /// beyond epochs issued in the discarded history; a new agent starts at one.
    pub epoch_floor: u64,
    pub selected_stream_id: Option<LocalStreamId>,
    pub retained_through: Option<StreamOffset>,
}

/// Immutable public creation configuration, distinct from the resolved physical cut.
#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub struct StreamExportFork {
    pub source: AgentId,
    pub source_environment_id: EnvironmentId,
    pub source_fingerprint: AgentFingerprint,
    pub source_path: String,
    pub session: String,
    pub route_scope: String,
    pub slot: String,
    pub expected_method: String,
    pub requested_offset: Option<StreamOffset>,
    pub anchor: Option<StreamOffset>,
    pub sub_offset: u64,
    pub content_type: String,
    pub initial_content_hash: Vec<u8>,
    pub closed: bool,
    pub target_expiry_policy: StreamSessionExpiryPolicy,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub struct StreamExportForkCandidate {
    pub export: StreamExportFork,
    pub horizon: OplogIndex,
    pub cut: OplogIndex,
    pub selected: StreamId,
    pub source_invocation: StreamInvocationId,
    pub target_session_key: InvocationId,
    pub expiry_policy: StreamSessionExpiryPolicy,
    pub expiry_deadline_millis: Option<u64>,
    pub retained_through: Option<StreamOffset>,
    pub initial: Option<StreamItemsPayload>,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamExportForkAdmittedRecord {
    pub format_version: u8,
    pub target: AgentId,
    pub request_hash: Vec<u8>,
    pub candidate: StreamExportForkCandidate,
    pub updated_millis: u64,
    pub credit_millis: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
pub struct StreamExportForkInitializedRecord {
    pub format_version: u8,
    pub public_session_id: String,
    pub route_scope: String,
    pub session_key: InvocationId,
    pub source_invocation: StreamInvocationId,
    pub request_hash: Vec<u8>,
    pub expiry_policy: StreamSessionExpiryPolicy,
    pub expiry_deadline_millis: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, IntoSchema, FromSchema)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum StreamSessionRecord {
    CallerAttempt(StreamCallerAttemptRecord),
    Prepared(StreamSessionPreparedRecord),
    ExpiryRefreshed(StreamSessionExpiryRefreshedRecord),
    Expired(StreamSessionExpiredRecord),
    Attached(StreamSessionAttachedRecord),
    ResumeAttempt(StreamSessionResumeAttemptRecord),
    Detached(StreamSessionDetachedRecord),
    Mapping(StreamSessionMappingUpdateRecord),
    AttachmentPrepared(StreamAttachmentPreparedRecord),
    AttachmentActivated(StreamAttachmentActivatedRecord),
    AttachmentFinalized(StreamAttachmentFinalizedRecord),
    ProducerDeleting(StreamProducerDeletingRecord),
    CascadeOutbox(StreamCascadeOutboxRecord),
    ConsumerDeleting(StreamConsumerDeletingRecord),
    SourceUnavailable(StreamSourceUnavailableRecord),
    TopologyPrepared(StreamTopologyPreparedRecord),
    TopologyActivated(StreamTopologyActivatedRecord),
    InputHighWater(StreamSessionInputHighWaterRecord),
    ExternalProducerState(StreamExternalProducerStateRecord),
    ConsumerItemValue(StreamConsumerItemValueRecord),
    ConsumerCancelIntent(StreamConsumerCancelIntentRecord),
    ConsumerCancelApplied(StreamConsumerCancelAppliedRecord),
    ConsumerTerminal(StreamConsumerTerminalRecord),
    /// Consumption of the completion future, independently of the item stream's EOF.
    ConsumerOutcome(StreamConsumerTerminalRecord),
    ReaderForwardIntent(StreamReaderForwardIntentRecord),
    RemoteResult(StreamSessionRemoteResultRecord),
    Finished(StreamSessionFinishedRecord),
    Tombstoned(StreamSlotTombstonedRecord),
    CancelRequested(StreamSessionCancelRequestedRecord),
    ExportForkAdmitted(StreamExportForkAdmittedRecord),
    ExportForkInitialized(StreamExportForkInitializedRecord),
    ForkCut(StreamForkCutRecord),
}

impl StreamSessionRecord {
    /// A replacement physical observation of an existing logical consumer record.
    pub fn reobserves(&self) -> Option<OplogIndex> {
        match self {
            Self::ConsumerItemValue(record) => record.reobserves,
            Self::ConsumerTerminal(record) | Self::ConsumerOutcome(record) => record.reobserves,
            _ => None,
        }
    }

    /// Checks the complete logical content while allowing a replacement guest owner.
    pub fn matches_reobserved(&self, original: &Self) -> bool {
        match (self, original) {
            (Self::ConsumerItemValue(record), Self::ConsumerItemValue(original)) => {
                let mut record = record.clone();
                record.reobserves = None;
                record.observation = original.observation.clone();
                record == *original
                    && matches!(
                        original.observation,
                        StreamConsumerObservation::Guest { .. }
                    )
            }
            (Self::ConsumerTerminal(record), Self::ConsumerTerminal(original))
            | (Self::ConsumerOutcome(record), Self::ConsumerOutcome(original)) => {
                let mut record = record.clone();
                record.reobserves = None;
                record.observation = original.observation.clone();
                record == *original
                    && matches!(
                        original.observation,
                        StreamConsumerObservation::Guest { .. }
                    )
            }
            _ => false,
        }
    }

    /// Identifies records that can change this owner's callee-side session lifecycle.
    pub fn local_session_key(&self) -> Option<&InvocationId> {
        let reference = match self {
            Self::Prepared(record) => return Some(&record.session_key),
            Self::ExpiryRefreshed(record) => return Some(&record.session_key),
            Self::Expired(record) => return Some(&record.session_key),
            Self::Attached(record) => return Some(&record.session_key),
            Self::ResumeAttempt(record) => return Some(&record.session_key),
            Self::Detached(record) => return Some(&record.session_key),
            Self::RemoteResult(record) => &record.session_key,
            Self::Finished(record) => &record.session_key,
            Self::Tombstoned(record) => &record.session_key,
            Self::CancelRequested(record) => &record.session_key,
            Self::ExportForkInitialized(record) => return Some(&record.session_key),
            Self::ConsumerCancelApplied(record) => &record.intent.session_key,
            _ => return None,
        };
        match reference {
            StreamRegistrationInvocation::Local(key) => Some(key),
            StreamRegistrationInvocation::Remote(_) => None,
        }
    }

    pub fn format_version(&self) -> u8 {
        match self {
            Self::CallerAttempt(record) => record.format_version,
            Self::Prepared(record) => record.format_version,
            Self::ExpiryRefreshed(record) => record.format_version,
            Self::Expired(record) => record.format_version,
            Self::Attached(record) => record.format_version,
            Self::ResumeAttempt(record) => record.format_version,
            Self::Detached(record) => record.format_version,
            Self::Mapping(record) => record.format_version,
            Self::AttachmentPrepared(record) => record.format_version,
            Self::AttachmentActivated(record) => record.format_version,
            Self::AttachmentFinalized(record) => record.format_version,
            Self::ProducerDeleting(record) => record.format_version,
            Self::CascadeOutbox(record) => record.format_version,
            Self::ConsumerDeleting(record) => record.format_version,
            Self::SourceUnavailable(record) => record.format_version,
            Self::TopologyPrepared(record) => record.format_version,
            Self::TopologyActivated(record) => record.format_version,
            Self::InputHighWater(record) => record.format_version,
            Self::ExternalProducerState(record) => record.format_version,
            Self::ConsumerItemValue(record) => record.format_version,
            Self::ConsumerCancelIntent(record) => record.format_version,
            Self::ConsumerCancelApplied(record) => record.format_version,
            Self::ConsumerTerminal(record) => record.format_version,
            Self::ConsumerOutcome(record) => record.format_version,
            Self::ReaderForwardIntent(record) => record.format_version,
            Self::RemoteResult(record) => record.format_version,
            Self::Finished(record) => record.format_version,
            Self::Tombstoned(record) => record.format_version,
            Self::CancelRequested(record) => record.format_version,
            Self::ExportForkAdmitted(record) => record.format_version,
            Self::ExportForkInitialized(record) => record.format_version,
            Self::ForkCut(record) => record.format_version,
        }
    }

    pub fn has_supported_format(&self) -> bool {
        fn supported_handle(handle: &DurableStreamHandle) -> bool {
            handle.format_version == DURABLE_STREAM_FORMAT_VERSION
        }

        fn supported_attempt(attempt: &StartAttemptDescriptor) -> bool {
            attempt.format_version == DURABLE_STREAM_FORMAT_VERSION
                && attempt.attempt_id.0.get_version() == Some(uuid::Version::Random)
                && !attempt.attempt_id.0.is_nil()
                && attempt.expected_callee_fingerprint == attempt.session_key.callee_fingerprint
                && attempt.invocation.format_version == DURABLE_STREAM_FORMAT_VERSION
                && attempt.invocation.session_key == attempt.session_key
                && attempt.invocation.effective_identity == attempt.effective_identity
                && usize::try_from(attempt.live_join_buffer_events).is_ok_and(|capacity| {
                    (MIN_LIVE_JOIN_BUFFER_SIZE..=MAX_LIVE_JOIN_BUFFER_SIZE).contains(&capacity)
                })
                && AttachmentId::primary(
                    attempt.session_key.callee_environment_id,
                    &attempt.session_key.callee,
                    &attempt.session_key.idempotency_key,
                )
                .is_ok_and(|attachment_id| attachment_id == attempt.attachment_id)
        }

        let expected_version = match self {
            Self::ConsumerItemValue(_) | Self::ConsumerTerminal(_) | Self::ConsumerOutcome(_) => {
                STREAM_CONSUMER_RECORD_FORMAT_VERSION
            }
            _ => DURABLE_STREAM_FORMAT_VERSION,
        };
        if self.format_version() != expected_version {
            return false;
        }
        if let Some(index) = self.reobserves() {
            let guest = match self {
                Self::ConsumerItemValue(record) => &record.observation,
                Self::ConsumerTerminal(record) | Self::ConsumerOutcome(record) => {
                    &record.observation
                }
                _ => unreachable!(),
            };
            if !index.is_defined() || !matches!(guest, StreamConsumerObservation::Guest { .. }) {
                return false;
            }
        }
        match self {
            Self::Prepared(record) => {
                let unique_transport_ids = record
                    .stream_mappings
                    .iter()
                    .map(|mapping| mapping.transport_stream_id)
                    .collect::<HashSet<_>>();
                let unique_mappings = record
                    .stream_mappings
                    .iter()
                    .map(|mapping| (&mapping.source, mapping.role))
                    .collect::<HashSet<_>>();
                !record.public_session_id.is_empty()
                    && record
                        .route_scope
                        .as_deref()
                        .is_none_or(|scope| validate_durable_stream_route_scope(scope).is_ok())
                    && record
                        .expiry_policy
                        .accepts_deadline(record.expiry_deadline_millis)
                    && supported_attempt(&record.attempt)
                    && record.session_key == record.attempt.session_key.idempotency_key
                    && record
                        .attempt
                        .invocation
                        .stream_handles
                        .iter()
                        .all(supported_handle)
                    && record.stream_mappings.len() <= MAX_NEW_STREAM_HANDLES_PER_VALUE
                    && record.stream_mappings.len() == unique_transport_ids.len()
                    && record.stream_mappings.len() == unique_mappings.len()
                    && record
                        .stream_mappings
                        .iter()
                        .all(|mapping| mapping.source.has_supported_format())
                    && record
                        .stream_mappings
                        .iter()
                        .filter(|mapping| mapping.role.direction() == SessionStreamRole::Input)
                        .count()
                        == record.attempt.invocation.stream_handles.len()
                    && record
                        .stream_mappings
                        .iter()
                        .filter(|mapping| mapping.role.direction() == SessionStreamRole::Input)
                        .zip(&record.attempt.invocation.stream_handles)
                        .all(|(binding, original)| match &binding.source {
                            StreamRecordReference::Local(_) => true,
                            StreamRecordReference::Foreign(handle) => handle == original,
                        })
            }
            Self::ExpiryRefreshed(record) => {
                !record.public_session_id.is_empty()
                    && validate_durable_stream_route_scope(&record.route_scope).is_ok()
                    && record.refreshed_at_millis <= record.deadline_millis
            }
            Self::Expired(record) => {
                !record.public_session_id.is_empty()
                    && validate_durable_stream_route_scope(&record.route_scope).is_ok()
                    && record.expired_at_millis >= record.expected_deadline_millis
            }
            Self::Mapping(record) => record.mapping.source.has_supported_format(),
            Self::AttachmentPrepared(record) => {
                record.key.is_well_formed()
                    && record.lease_expires_at_millis > record.prepared_at_millis
            }
            Self::AttachmentActivated(record) => record.key.is_well_formed(),
            Self::AttachmentFinalized(record) => record.key.is_well_formed(),
            Self::ProducerDeleting(record) => !record.producer_fingerprint.0.is_nil(),
            Self::CascadeOutbox(record) => record.key.is_well_formed(),
            Self::ConsumerDeleting(record) => !record.consumer_fingerprint.0.is_nil(),
            Self::SourceUnavailable(record) => {
                StreamOffset::from_bytes(record.source_offset.0).is_ok()
            }
            Self::TopologyPrepared(record) => {
                record.attachment.is_well_formed()
                    && record.session_key == record.attachment.session_key
                    && topology_mapping_matches(&record.attachment, &record.mapping)
            }
            Self::TopologyActivated(record) => {
                record.attachment.is_well_formed()
                    && record.session_key == record.attachment.session_key
                    && topology_mapping_matches(&record.attachment, &record.mapping)
            }
            Self::InputHighWater(record) => {
                StreamOffset::from_bytes(record.high_water.resulting_offset.0).is_ok()
            }
            Self::ExternalProducerState(record) => {
                !matches!(&record.producer_id, ExternalProducerId::Client(id) if id.is_empty())
                    && record.next_sequence > record.sequence
                    && StreamOffset::from_bytes(record.resulting_offset.0).is_ok()
            }
            Self::ConsumerItemValue(record) => {
                let unique_transport_ids = record
                    .recursive_mappings
                    .iter()
                    .map(|mapping| mapping.transport_stream_id)
                    .collect::<HashSet<_>>();
                let unique_mappings = record
                    .recursive_mappings
                    .iter()
                    .map(|mapping| (&mapping.source, mapping.role))
                    .collect::<HashSet<_>>();
                StreamOffset::from_bytes(record.source_offset.0).is_ok()
                    && record.value.len() <= MAX_DURABLE_STREAM_ITEM_SIZE
                    && record.recursive_mappings.len() <= MAX_NEW_STREAM_HANDLES_PER_VALUE
                    && record.recursive_mappings.len() == unique_transport_ids.len()
                    && record.recursive_mappings.len() == unique_mappings.len()
                    && record
                        .recursive_mappings
                        .iter()
                        .all(|mapping| mapping.source.has_supported_format())
                    && if record.packed_u8 {
                        !record.value.is_empty()
                            && record
                                .source_offset_at(record.value.len().saturating_sub(1))
                                .is_some()
                            && record.recursive_mappings.is_empty()
                    } else {
                        true
                    }
            }
            Self::ConsumerCancelIntent(record) => {
                record.epoch > 0 && record.source.has_supported_format()
            }
            Self::ConsumerCancelApplied(record) => {
                record.intent.format_version == DURABLE_STREAM_FORMAT_VERSION
                    && record.intent.epoch > 0
                    && record.intent.source.has_supported_format()
            }
            Self::ConsumerTerminal(record) => {
                StreamOffset::from_bytes(record.source_offset.0).is_ok()
            }
            Self::ConsumerOutcome(record) => {
                matches!(record.observation, StreamConsumerObservation::Guest { .. })
                    && StreamOffset::from_bytes(record.source_offset.0).is_ok()
            }
            Self::ReaderForwardIntent(record) => {
                record.reader_id.introducing_oplog_index.is_defined()
                    && match &record.destination {
                        StreamReaderForwardDestination::SessionBinding {
                            binding,
                            publication,
                            ..
                        } => {
                            binding.source.has_supported_format()
                                && match publication {
                                    StreamReaderForwardPublication::InvocationInput => {
                                        binding.role == SessionStreamRole::Input
                                    }
                                    StreamReaderForwardPublication::InvocationResult { .. } => {
                                        binding.role == SessionStreamRole::Output
                                    }
                                    StreamReaderForwardPublication::ProducerItem {
                                        parent_stream,
                                        ..
                                    } => parent_stream.0.is_defined(),
                                }
                        }
                        StreamReaderForwardDestination::InvocationInput {
                            invocation,
                            mapping,
                        } => {
                            !invocation.callee_fingerprint.0.is_nil()
                                && mapping.role == SessionStreamRole::Input
                                && supported_handle(&mapping.handle)
                        }
                    }
            }
            Self::RemoteResult(record) => {
                let unique_transport_ids = record
                    .stream_mappings
                    .iter()
                    .map(|mapping| mapping.transport_stream_id)
                    .collect::<HashSet<_>>();
                let unique_mappings = record
                    .stream_mappings
                    .iter()
                    .map(|mapping| (&mapping.source, mapping.role))
                    .collect::<HashSet<_>>();
                record.stream_mappings.len() <= MAX_NEW_STREAM_HANDLES_PER_VALUE
                    && record.stream_mappings.len() == unique_transport_ids.len()
                    && record.stream_mappings.len() == unique_mappings.len()
                    && record.stream_mappings.iter().all(|mapping| {
                        mapping.role.direction() == SessionStreamRole::Output
                            && mapping.source.has_supported_format()
                    })
            }
            Self::CallerAttempt(record) => {
                record.attempt_id.0.get_version() == Some(uuid::Version::Random)
                    && !record.attempt_id.0.is_nil()
            }
            Self::Attached(record) => {
                record.epoch > 0
                    && record.attempt_id.0.get_version() == Some(uuid::Version::Random)
                    && !record.attempt_id.0.is_nil()
                    && record.pending_invocation_oplog_index.is_defined()
            }
            Self::ResumeAttempt(record) => {
                let attempt = &record.attempt;
                let unique_cursors = attempt
                    .cursors
                    .iter()
                    .map(|cursor| cursor.stream_id)
                    .collect::<HashSet<_>>();
                record.accepted_epoch == attempt.expected_epoch.checked_add(1).unwrap_or_default()
                    && record.session_key == attempt.session_key.idempotency_key
                    && attempt.format_version == DURABLE_STREAM_FORMAT_VERSION
                    && attempt.expected_epoch > 0
                    && attempt.attempt_id.0.get_version() == Some(uuid::Version::Random)
                    && !attempt.attempt_id.0.is_nil()
                    && attempt.expected_callee_fingerprint == attempt.session_key.callee_fingerprint
                    && attempt.cursors.len() == unique_cursors.len()
                    && attempt
                        .cursors
                        .windows(2)
                        .all(|pair| pair[0].stream_id.0.as_bytes() < pair[1].stream_id.0.as_bytes())
                    && usize::try_from(attempt.live_join_buffer_events).is_ok_and(|capacity| {
                        (MIN_LIVE_JOIN_BUFFER_SIZE..=MAX_LIVE_JOIN_BUFFER_SIZE).contains(&capacity)
                    })
                    && AttachmentId::primary(
                        attempt.session_key.callee_environment_id,
                        &attempt.session_key.callee,
                        &attempt.session_key.idempotency_key,
                    )
                    .is_ok_and(|attachment_id| attachment_id == attempt.attachment_id)
            }
            Self::Detached(record) => {
                record.epoch > 0
                    && record.owner_attempt_id.0.get_version() == Some(uuid::Version::Random)
                    && !record.owner_attempt_id.0.is_nil()
            }
            Self::Finished(_) => true,
            Self::Tombstoned(record) => !record.slot.is_empty(),
            Self::CancelRequested(_) => true,
            Self::ExportForkAdmitted(record) => {
                record.request_hash.len() == 32
                    && record.candidate.selected.0.get_version().is_some()
                    && !record.candidate.selected.0.is_nil()
                    && record.candidate.cut > OplogIndex::NONE
                    && record.candidate.cut <= record.candidate.horizon
            }
            Self::ExportForkInitialized(record) => {
                !record.public_session_id.is_empty()
                    && validate_durable_stream_route_scope(&record.route_scope).is_ok()
                    && record.request_hash.len() == 32
                    && record
                        .expiry_policy
                        .accepts_deadline(record.expiry_deadline_millis)
            }
            Self::ForkCut(record) => {
                let valid_revert = record.revert.as_ref().is_none_or(|region| {
                    record.cut_index.as_u64().checked_add(1) == Some(region.start.as_u64())
                        && region.start <= region.end
                        && record.selected_stream_id.is_none()
                        && record.retained_through.is_none()
                });
                record.request_hash.len() == 32
                    && record.epoch_floor > 0
                    && record.cut_index > OplogIndex::NONE
                    && valid_revert
                    && record
                        .selected_stream_id
                        .is_none_or(|id| id.0.is_defined() && id.0 <= record.cut_index)
                    && record.retained_through.is_none_or(|offset| {
                        record.selected_stream_id.is_some()
                            && StreamOffset::from_bytes(offset.0).is_ok()
                            && offset.producer_oplog_index() > OplogIndex::NONE
                            && offset.producer_oplog_index() <= record.cut_index
                    })
            }
        }
    }
}

fn topology_mapping_matches(
    attachment: &StreamAttachmentKey,
    mapping: &StreamSessionMappingRecord,
) -> bool {
    mapping.handle.format_version == DURABLE_STREAM_FORMAT_VERSION
        && mapping.handle.stream_id == attachment.stream_id
        && mapping.handle.producer_environment_id == attachment.producer_environment_id
        && mapping.handle.producer == attachment.producer
        && mapping.handle.expected_producer_fingerprint == attachment.expected_producer_fingerprint
}

#[cfg(test)]
mod tests {
    use super::{
        AttachmentId, AttemptId, DurableStreamHandle, LocalStreamId, LocalStreamReaderId,
        PersistedInvocationTarget, PersistedStreamInvocationDescriptor,
        STREAM_CONSUMER_RECORD_FORMAT_VERSION, SessionStreamRole, StartAttemptDescriptor,
        StreamAttachmentKey, StreamBindingRecord, StreamConsumerItemValueRecord,
        StreamConsumerObservation, StreamConsumerTerminalRecord, StreamError, StreamId,
        StreamInvocationId, StreamOffset, StreamOffsetError, StreamRecordReference,
        StreamRegistrationInvocation, StreamSessionExpiryPolicy, StreamSessionPreparedRecord,
        StreamSessionRecord, StreamSessionRemoteResultRecord, StreamTerminal, StreamTerminalAuthor,
        StreamTerminalOrigin, StreamTerminalRecord,
    };
    use crate::base_model::component::ComponentRevision;
    use crate::base_model::environment::EnvironmentId;
    use crate::base_model::{AgentFingerprint, AgentId, InvocationId, OplogIndex};
    use golem_schema::schema::{FromSchema, IntoSchema, IntoTypedSchemaValue, SchemaFingerprintV1};
    use proptest::prelude::*;
    use test_r::test;
    use uuid::Uuid;

    #[test]
    fn stream_terminal_preserves_outcome_and_author_in_schema_and_binary() {
        let declared = (73u32, "producer rejected input".to_string())
            .into_typed_schema_value()
            .unwrap();
        let terminals = [
            StreamTerminal::Finished,
            StreamTerminal::Failed(StreamError::Failed(Box::new(declared))),
            StreamTerminal::Failed(StreamError::Failed(
                vec![Some((
                    f32::from_bits(0x7fc0_0001),
                    f64::from_bits(0x7ff8_0000_0000_0001),
                ))]
                .into_typed_schema_value()
                .unwrap()
                .into(),
            )),
            StreamTerminal::Failed(StreamError::Trapped("producer trapped".into())),
            StreamTerminal::Failed(StreamError::Cancelled),
            StreamTerminal::Failed(StreamError::Abandoned),
            StreamTerminal::Failed(StreamError::Interrupted("source unavailable".into())),
            StreamTerminal::Failed(StreamError::ResourceExhausted("retained bytes".into())),
            StreamTerminal::ConsumerCancelled {
                details: Some("reader dropped".into()),
            },
            StreamTerminal::ConsumerCancelled { details: None },
        ];
        for authored_by in [
            StreamTerminalAuthor::Guest,
            StreamTerminalAuthor::Host,
            StreamTerminalAuthor::Protocol,
        ] {
            for (origin, terminal) in [StreamTerminalOrigin::Source, StreamTerminalOrigin::Control]
                .into_iter()
                .flat_map(|origin| terminals.iter().map(move |terminal| (origin, terminal)))
            {
                let record = StreamTerminalRecord {
                    format_version: 1,
                    stream_id: LocalStreamId(OplogIndex::from_u64(19)),
                    sequence: 7,
                    offset: StreamOffset::new(OplogIndex::from_u64(31), 0),
                    authored_by,
                    origin,
                    terminal: terminal.clone(),
                };
                let other_origin = StreamTerminalRecord {
                    origin: match origin {
                        StreamTerminalOrigin::Source => StreamTerminalOrigin::Control,
                        StreamTerminalOrigin::Control => StreamTerminalOrigin::Source,
                    },
                    ..record.clone()
                };
                assert_ne!(record, other_origin);
                assert_ne!(record.to_value(), other_origin.to_value());
                #[cfg(feature = "full")]
                assert_ne!(
                    crate::serialization::serialize(&record).unwrap(),
                    crate::serialization::serialize(&other_origin).unwrap()
                );
                assert_eq!(
                    StreamTerminalRecord::from_value(&record.to_value()).unwrap(),
                    record
                );
                #[cfg(feature = "full")]
                assert_eq!(
                    crate::serialization::deserialize::<StreamTerminalRecord>(
                        &crate::serialization::serialize(&record).unwrap()
                    )
                    .unwrap(),
                    record
                );
                let consumer = StreamConsumerTerminalRecord {
                    format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
                    observation: StreamConsumerObservation::Guest {
                        parent_start_index: None,
                        invocation: None,
                    },
                    reobserves: None,
                    session_key: StreamRegistrationInvocation::Local(InvocationId(
                        Uuid::from_u128(0xc0),
                    )),
                    reader_id: LocalStreamReaderId {
                        introducing_oplog_index: OplogIndex::from_u64(17),
                        binding_slot: 0,
                    },
                    source_offset: record.offset,
                    consumer_read_ordinal: record.sequence,
                    authored_by,
                    terminal: terminal.clone(),
                };
                assert_eq!(
                    StreamConsumerTerminalRecord::from_value(&consumer.to_value()).unwrap(),
                    consumer
                );
                #[cfg(feature = "full")]
                assert_eq!(
                    crate::serialization::deserialize::<StreamConsumerTerminalRecord>(
                        &crate::serialization::serialize(&consumer).unwrap(),
                    )
                    .unwrap(),
                    consumer
                );
                let other_author = StreamConsumerTerminalRecord {
                    authored_by: match authored_by {
                        StreamTerminalAuthor::Guest => StreamTerminalAuthor::Host,
                        _ => StreamTerminalAuthor::Guest,
                    },
                    ..consumer.clone()
                };
                assert_ne!(consumer, other_author);
                assert_ne!(consumer.to_value(), other_author.to_value());
                #[cfg(feature = "full")]
                assert_ne!(
                    crate::serialization::serialize(&consumer).unwrap(),
                    crate::serialization::serialize(&other_author).unwrap()
                );
                let eof = StreamSessionRecord::ConsumerTerminal(consumer.clone());
                let outcome = StreamSessionRecord::ConsumerOutcome(consumer.clone());
                assert_ne!(eof, outcome);
                assert_ne!(eof.to_value(), outcome.to_value());
                assert!(!outcome.matches_reobserved(&eof));
                assert!(!eof.matches_reobserved(&outcome));
                for session in [eof, outcome] {
                    assert!(session.has_supported_format());
                    assert_eq!(
                        StreamSessionRecord::from_value(&session.to_value()).unwrap(),
                        session
                    );
                    #[cfg(feature = "full")]
                    assert_eq!(
                        crate::serialization::deserialize::<StreamSessionRecord>(
                            &crate::serialization::serialize(&session).unwrap(),
                        )
                        .unwrap(),
                        session
                    );
                }
                assert!(
                    !StreamSessionRecord::ConsumerTerminal(other_author)
                        .matches_reobserved(&StreamSessionRecord::ConsumerTerminal(consumer),)
                );
            }
        }
    }

    #[test]
    fn stream_terminal_declared_failure_equality_uses_float_bits_and_schema() {
        let terminal = |a, b| {
            StreamTerminal::Failed(StreamError::Failed(
                vec![Some((a, b))].into_typed_schema_value().unwrap().into(),
            ))
        };
        let nan32 = f32::from_bits(0x7fc0_0001);
        let nan64 = f64::from_bits(0x7ff8_0000_0000_0001);
        let failure = terminal(nan32, nan64);
        assert_eq!(failure, failure.clone());
        assert_ne!(failure, terminal(f32::from_bits(0x7fc0_0002), nan64));
        assert_ne!(
            failure,
            terminal(nan32, f64::from_bits(0x7ff8_0000_0000_0002))
        );
        assert_ne!(terminal(0.0, nan64), terminal(-0.0, nan64));
        assert_ne!(terminal(nan32, 0.0), terminal(nan32, -0.0));

        let positive = vec![Some((0.0f32, 0.0f64))]
            .into_typed_schema_value()
            .unwrap();
        let negative = vec![Some((-0.0f32, -0.0f64))]
            .into_typed_schema_value()
            .unwrap();
        assert_eq!(positive, negative);
        if let StreamTerminal::Failed(StreamError::Failed(value)) = &failure {
            assert_ne!(value, &value.clone());
        }

        use golem_schema::schema::schema_type::{NumericBound, NumericRestrictions};
        use golem_schema::schema::{SchemaType, TypedSchemaValue};
        // Both integer schemas accept the same value tree, but differ in constraints.
        let plain = 7u32.into_typed_schema_value().unwrap();
        let mut constrained_graph = plain.graph().clone();
        if let SchemaType::U32 { restrictions, .. } = &mut constrained_graph.root {
            *restrictions = Some(NumericRestrictions {
                min: Some(NumericBound::Unsigned(1)),
                ..Default::default()
            });
        } else {
            panic!("expected u32 schema");
        }
        let constrained = TypedSchemaValue::new(constrained_graph, plain.value().clone());
        assert_ne!(
            StreamTerminal::Failed(StreamError::Failed(Box::new(plain))),
            StreamTerminal::Failed(StreamError::Failed(Box::new(constrained)))
        );
    }

    #[test]
    fn cancellation_request_preserves_endpoint_authority_independently_of_terminal() {
        for direction in [SessionStreamRole::Input, SessionStreamRole::Output] {
            for side in [
                super::StreamEndpointSide::Producer,
                super::StreamEndpointSide::Consumer,
            ] {
                for authored_by in [
                    StreamTerminalAuthor::Guest,
                    StreamTerminalAuthor::Host,
                    StreamTerminalAuthor::Protocol,
                ] {
                    for terminal in [
                        StreamTerminal::Failed(StreamError::Interrupted("session deleted".into())),
                        StreamTerminal::Failed(StreamError::Failed(
                            vec![Some((f32::NAN, f64::NAN))]
                                .into_typed_schema_value()
                                .unwrap()
                                .into(),
                        )),
                        StreamTerminal::ConsumerCancelled {
                            details: Some("reader dropped".into()),
                        },
                    ] {
                        let request = super::StreamCancellationRequest {
                            direction,
                            side,
                            authored_by,
                            terminal,
                        };
                        assert_eq!(
                            super::StreamCancellationRequest::from_value(&request.to_value())
                                .unwrap(),
                            request
                        );
                        #[cfg(feature = "full")]
                        assert_eq!(
                            crate::serialization::deserialize::<super::StreamCancellationRequest>(
                                &crate::serialization::serialize(&request).unwrap()
                            )
                            .unwrap(),
                            request
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn stream_and_attachment_id_golden_vectors() {
        let environment_id =
            EnvironmentId(Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap());
        let agent_id = AgentId::from_parts(7, 1);
        let fingerprint =
            AgentFingerprint(Uuid::parse_str("00000000-0000-0000-0000-000000000003").unwrap());
        assert_eq!(
            StreamId::derive(
                environment_id,
                &agent_id,
                fingerprint,
                OplogIndex::from_u64(42),
            )
            .to_string(),
            "8b8ee808-5fab-5ca7-8b5d-ca23e4bf053e"
        );
        assert_eq!(
            AttachmentId::primary(
                environment_id,
                &agent_id,
                &InvocationId(uuid::uuid!("550e8400-e29b-41d4-a716-446655440000")),
            )
            .unwrap()
            .to_string(),
            "313e6251-d3ad-53f0-9661-2a968e543014"
        );
        let attempt_id = AttemptId::fresh();
        assert_eq!(attempt_id.0.get_version(), Some(uuid::Version::Random));
        assert!(!attempt_id.0.is_nil());
    }

    #[test]
    fn stream_offset_layout_and_validation() {
        let offset = StreamOffset::new(OplogIndex::from_u64(0x0102_0304_0506_0708), 0x090a0b0c);
        assert_eq!(offset.as_bytes()[0], 1);
        assert_eq!(&offset.as_bytes()[1..8], &[0; 7]);
        assert_eq!(
            offset.producer_oplog_index().as_u64(),
            0x0102_0304_0506_0708
        );
        assert_eq!(offset.sub_index(), 0x090a0b0c);
        assert_eq!(&offset.as_bytes()[20..24], &[0; 4]);

        let mut invalid = *offset.as_bytes();
        invalid[23] = 1;
        assert_eq!(
            StreamOffset::from_bytes(invalid),
            Err(StreamOffsetError::ReservedBitsSet)
        );
    }

    proptest! {
        #[test]
        fn stream_offset_display_from_str_roundtrip(oplog_index: u64, sub_index: u32) {
            let offset = StreamOffset::new(OplogIndex::from_u64(oplog_index), sub_index);
            let displayed = offset.to_string();

            prop_assert_eq!(displayed.len(), 48);
            prop_assert!(displayed.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')));
            prop_assert_eq!(displayed.parse::<StreamOffset>()?, offset);
        }

        #[test]
        fn stream_offset_display_preserves_lexical_order(
            left_oplog_index: u64,
            left_sub_index: u32,
            right_oplog_index: u64,
            right_sub_index: u32,
        ) {
            let left = StreamOffset::new(OplogIndex::from_u64(left_oplog_index), left_sub_index);
            let right = StreamOffset::new(OplogIndex::from_u64(right_oplog_index), right_sub_index);

            prop_assert_eq!(left.cmp(&right), left.to_string().cmp(&right.to_string()));
        }
    }

    #[test]
    fn stream_offset_from_str_rejects_invalid_text() {
        let canonical = StreamOffset::new(OplogIndex::from_u64(42), 7).to_string();

        assert_eq!(
            canonical[..47].parse::<StreamOffset>(),
            Err(StreamOffsetError::InvalidTextLength(47))
        );
        assert_eq!(
            format!("{canonical}0").parse::<StreamOffset>(),
            Err(StreamOffsetError::InvalidTextLength(49))
        );

        let mut uppercase = canonical.clone().into_bytes();
        uppercase[31] = b'A';
        assert_eq!(
            String::from_utf8(uppercase)
                .unwrap()
                .parse::<StreamOffset>(),
            Err(StreamOffsetError::NonCanonicalHex)
        );

        let mut nonhex = canonical.clone().into_bytes();
        nonhex[31] = b'g';
        assert_eq!(
            String::from_utf8(nonhex).unwrap().parse::<StreamOffset>(),
            Err(StreamOffsetError::InvalidHexCharacter(b'g'))
        );

        let unsupported_version = format!("02{}", &canonical[2..]);
        assert_eq!(
            unsupported_version.parse::<StreamOffset>(),
            Err(StreamOffsetError::UnsupportedVersion(2))
        );

        let reserved_bits = format!("0101{}", &canonical[4..]);
        assert_eq!(
            reserved_bits.parse::<StreamOffset>(),
            Err(StreamOffsetError::ReservedBitsSet)
        );
    }

    #[test]
    fn packed_consumer_journal_record_derives_logical_offsets() {
        let environment_id = EnvironmentId(Uuid::from_u128(1));
        let session_key = StreamInvocationId {
            callee_environment_id: environment_id,
            callee: AgentId::from_parts(7, 2),
            callee_fingerprint: AgentFingerprint(Uuid::from_u128(3)),
            idempotency_key: InvocationId(Uuid::from_u128(0x0123456789abcdef_fedcba9876543210)),
        };
        let mut record = StreamConsumerItemValueRecord {
            format_version: STREAM_CONSUMER_RECORD_FORMAT_VERSION,
            observation: StreamConsumerObservation::Host,
            reobserves: None,
            session_key: super::StreamRegistrationInvocation::Remote(session_key),
            reader_id: LocalStreamReaderId {
                introducing_oplog_index: OplogIndex::from_u64(4),
                binding_slot: 0,
            },
            source_offset: StreamOffset::new(OplogIndex::from_u64(5), 7),
            consumer_read_ordinal: 0,
            value: vec![10, 11, 12],
            packed_u8: true,
            recursive_mappings: Vec::new(),
        };

        assert_eq!(record.logical_item_count(), 3);
        assert_eq!(record.source_offset_at(0).unwrap().sub_index(), 7);
        assert_eq!(record.source_offset_at(2).unwrap().sub_index(), 9);
        assert!(record.source_offset_at(3).is_none());
        assert!(StreamSessionRecord::ConsumerItemValue(record.clone()).has_supported_format());

        record.value.clear();
        assert!(!StreamSessionRecord::ConsumerItemValue(record.clone()).has_supported_format());

        record.value = vec![10, 11, 12];
        record.source_offset = StreamOffset::new(OplogIndex::from_u64(5), u32::MAX - 1);
        assert!(!StreamSessionRecord::ConsumerItemValue(record).has_supported_format());
    }

    #[test]
    fn attachment_identity_uses_session_authority_independently_of_consumer_identity() {
        let producer_environment_id = EnvironmentId(Uuid::from_u128(1));
        let producer = AgentId::from_parts(7, 3);
        let producer_fingerprint = AgentFingerprint(Uuid::from_u128(3));
        let session_environment_id = EnvironmentId(Uuid::from_u128(11));
        let session_authority = AgentId::from_parts(7, 4);
        let session_key = StreamInvocationId {
            callee_environment_id: session_environment_id,
            callee: session_authority,
            callee_fingerprint: AgentFingerprint(Uuid::from_u128(13)),
            idempotency_key: InvocationId(Uuid::from_u128(0x0123456789abcdef_fedcba9876543211)),
        };
        let consumer_environment_id = EnvironmentId(Uuid::from_u128(21));
        let consumer = AgentId::from_parts(7, 5);
        let consumer_fingerprint = AgentFingerprint(Uuid::from_u128(23));
        let consumer_invocation = StreamInvocationId {
            callee_environment_id: consumer_environment_id,
            callee: consumer,
            callee_fingerprint: consumer_fingerprint,
            idempotency_key: InvocationId(Uuid::from_u128(0x0123456789abcdef_fedcba9876543212)),
        };
        let attachment_id = AttachmentId::primary(
            session_environment_id,
            &session_authority,
            &session_key.idempotency_key,
        )
        .unwrap();
        let key = StreamAttachmentKey {
            attachment_id,
            stream_id: StreamId(Uuid::from_u128(4)),
            epoch: 1,
            session_key,
            producer_environment_id,
            producer,
            expected_producer_fingerprint: producer_fingerprint,
            consumer_environment_id,
            consumer,
            expected_consumer_fingerprint: consumer_fingerprint,
            consumer_invocation,
        };

        assert!(key.is_well_formed());
        assert_ne!(
            attachment_id,
            AttachmentId::primary(
                consumer_environment_id,
                &consumer,
                &InvocationId(Uuid::from_u128(0x0123456789abcdef_fedcba9876543212)),
            )
            .unwrap()
        );

        let mut relabelled_consumer = key.clone();
        relabelled_consumer.consumer_invocation.callee_fingerprint =
            AgentFingerprint(Uuid::from_u128(24));
        assert!(!relabelled_consumer.is_well_formed());

        let mut relabelled_session = key;
        relabelled_session.session_key.idempotency_key =
            InvocationId(Uuid::from_u128(0x0123456789abcdef_fedcba9876543213));
        assert!(!relabelled_session.is_well_formed());
    }

    // PROVISIONAL bug_finder reproducer — remove if the finding is rejected.
    #[test]
    fn prepared_record_rejects_unsupported_invocation_handle_version() {
        let environment_id = EnvironmentId(Uuid::from_u128(1));
        let agent_id = AgentId::from_parts(7, 6);
        let fingerprint = AgentFingerprint(Uuid::from_u128(3));
        let idempotency_key = InvocationId(Uuid::from_u128(0x0123456789abcdef_fedcba9876543210));
        let session_key = StreamInvocationId {
            callee_environment_id: environment_id,
            callee: agent_id,
            callee_fingerprint: fingerprint,
            idempotency_key,
        };
        let unsupported_handle = DurableStreamHandle {
            format_version: 2,
            stream_id: StreamId(Uuid::from_u128(4)),
            producer_environment_id: environment_id,
            producer: agent_id,
            expected_producer_fingerprint: fingerprint,
            producer_generation: OplogIndex::NONE,
            source_invocation: session_key.clone(),
            component_revision: ComponentRevision::new(1).unwrap(),
            element_schema_fingerprint: SchemaFingerprintV1([0; 32]),
        };
        let record = StreamSessionRecord::Prepared(StreamSessionPreparedRecord {
            format_version: 1,
            session_key: session_key.idempotency_key,
            public_session_id: session_key.idempotency_key.to_string(),
            route_scope: None,
            expiry_policy: StreamSessionExpiryPolicy::None,
            expiry_deadline_millis: None,
            input_ends_with_connection: false,
            attempt: StartAttemptDescriptor {
                format_version: 1,
                session_key: session_key.clone(),
                attachment_id: AttachmentId(Uuid::from_u128(5)),
                expected_callee_fingerprint: fingerprint,
                attempt_id: AttemptId(Uuid::from_u128(6)),
                invocation: PersistedStreamInvocationDescriptor {
                    format_version: 1,
                    session_key,
                    target_component_revision: ComponentRevision::new(1).unwrap(),
                    target: PersistedInvocationTarget::AgentMethod {
                        method_name: "method".to_string(),
                    },
                    invocation_value: Vec::new(),
                    stream_handles: vec![unsupported_handle],
                    execution_config: Vec::new(),
                    effective_identity: Vec::new(),
                },
                effective_identity: Vec::new(),
                live_join_buffer_events: 32,
            },
            stream_mappings: Vec::new(),
        });

        assert!(
            !record.has_supported_format(),
            "a prepared v1 record must reject a non-v1 handle in its persisted invocation descriptor"
        );
    }

    #[test]
    fn prepared_record_validates_input_handles_and_allows_early_outputs_for_any_target() {
        let environment_id = EnvironmentId(Uuid::from_u128(1));
        let agent_id = AgentId::from_parts(7, 7);
        let fingerprint = AgentFingerprint(Uuid::from_u128(3));
        let session_key = StreamInvocationId {
            callee_environment_id: environment_id,
            callee: agent_id,
            callee_fingerprint: fingerprint,
            idempotency_key: InvocationId(Uuid::from_u128(0x0123456789abcdef_fedcba9876543214)),
        };
        let attachment_id =
            AttachmentId::primary(environment_id, &agent_id, &session_key.idempotency_key).unwrap();
        let handle = |id| DurableStreamHandle {
            format_version: 1,
            stream_id: StreamId(Uuid::from_u128(id)),
            producer_generation: OplogIndex::NONE,
            producer_environment_id: environment_id,
            producer: agent_id,
            expected_producer_fingerprint: fingerprint,
            source_invocation: session_key.clone(),
            component_revision: ComponentRevision::INITIAL,
            element_schema_fingerprint: SchemaFingerprintV1([0; 32]),
        };
        let stdin = handle(4);
        let stdout = handle(5);
        let argument = handle(6);
        let mut prepared = StreamSessionPreparedRecord {
            format_version: 1,
            session_key: session_key.idempotency_key,
            public_session_id: session_key.idempotency_key.to_string(),
            route_scope: None,
            expiry_policy: StreamSessionExpiryPolicy::None,
            expiry_deadline_millis: None,
            input_ends_with_connection: false,
            attempt: StartAttemptDescriptor {
                format_version: 1,
                session_key: session_key.clone(),
                attachment_id,
                expected_callee_fingerprint: fingerprint,
                attempt_id: AttemptId::fresh(),
                invocation: PersistedStreamInvocationDescriptor {
                    format_version: 1,
                    session_key,
                    target_component_revision: ComponentRevision::INITIAL,
                    target: PersistedInvocationTarget::ExternalTool {
                        tool_name: "cat".to_string(),
                        command_path: vec!["/bin/cat".to_string()],
                    },
                    invocation_value: vec![],
                    stream_handles: vec![stdin.clone(), argument.clone()],
                    execution_config: vec![],
                    effective_identity: vec![],
                },
                effective_identity: vec![],
                live_join_buffer_events: 1,
            },
            stream_mappings: vec![
                StreamBindingRecord {
                    transport_stream_id: 10,
                    source: StreamRecordReference::Foreign(stdin),
                    role: SessionStreamRole::ToolStdin,
                },
                StreamBindingRecord {
                    transport_stream_id: 11,
                    source: StreamRecordReference::Foreign(stdout),
                    role: SessionStreamRole::ToolStdout,
                },
                StreamBindingRecord {
                    transport_stream_id: 12,
                    source: StreamRecordReference::Foreign(argument),
                    role: SessionStreamRole::Input,
                },
            ],
        };

        assert!(StreamSessionRecord::Prepared(prepared.clone()).has_supported_format());
        let mut stderr_mapping = prepared.stream_mappings[1].clone();
        stderr_mapping.transport_stream_id = 13;
        stderr_mapping.role = SessionStreamRole::ToolStderr;
        assert!(
            StreamSessionRecord::RemoteResult(StreamSessionRemoteResultRecord {
                format_version: 1,
                session_key: StreamRegistrationInvocation::Remote(
                    prepared.attempt.invocation.session_key.clone(),
                ),
                result: Vec::new(),
                stream_mappings: vec![prepared.stream_mappings[1].clone(), stderr_mapping],
            })
            .has_supported_format()
        );

        prepared.stream_mappings[0].role = SessionStreamRole::Output;
        assert!(!StreamSessionRecord::Prepared(prepared.clone()).has_supported_format());
        prepared.stream_mappings[0].role = SessionStreamRole::ToolStdin;
        prepared.stream_mappings[1].transport_stream_id = 10;
        assert!(!StreamSessionRecord::Prepared(prepared.clone()).has_supported_format());
        prepared.stream_mappings[1].transport_stream_id = 11;
        prepared.stream_mappings[2].role = SessionStreamRole::Output;
        assert!(!StreamSessionRecord::Prepared(prepared.clone()).has_supported_format());
        prepared.stream_mappings[2].role = SessionStreamRole::Input;
        prepared.attempt.invocation.target = PersistedInvocationTarget::AgentMethod {
            method_name: "run".to_string(),
        };
        assert!(StreamSessionRecord::Prepared(prepared).has_supported_format());
    }
}

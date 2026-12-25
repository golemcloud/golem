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

use crate::base_model::account::AccountId;
use crate::base_model::agent::{AgentMode, OwnerKind};
use crate::base_model::caller::Caller;
use crate::base_model::component::PluginInstallationId;
use crate::base_model::regions::OplogRegion;
use crate::base_model::{AgentId, IdempotencyKey, OplogIndex};
use crate::model::Timestamp;
use crate::model::agent::UntypedAgentConfigEntry;
use crate::model::component::ComponentRevision;
use crate::model::environment::EnvironmentId;
use crate::model::invocation_context::{
    AttributeValue, InvocationContextSpan, InvocationContextStack, SpanId, TraceId,
};
use crate::model::oplog::{OplogEntry, OplogPayload};
use crate::model::quota::ResourceName;
use desert_rust::{
    BinaryCodec, BinaryDeserializer, BinaryOutput, BinarySerializer, DeserializationContext,
    SerializationContext,
};
use nonempty_collections::NEVec;
use std::collections::{BTreeMap, HashSet};
use std::fmt::{Display, Formatter};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use uuid::Uuid;

/// The value returned before an invocation's output streams end.
#[derive(
    Clone,
    Debug,
    PartialEq,
    BinaryCodec,
    golem_schema_derive::IntoSchema,
    golem_schema_derive::FromSchema,
)]
pub struct ReturnedValue {
    pub value: Vec<u8>,
    pub stream_bindings: Vec<crate::model::durable_stream::StreamBindingRecord>,
}

/// A completed invocation owns its scalar payload or refers to its stream-bearing return.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
pub enum FinishedResult {
    Payload(OplogPayload<crate::model::AgentInvocationResult>),
    Returned(OplogIndex),
}

#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub struct CreateParameters {
    pub component_id: Option<crate::model::component::ComponentId>,
    pub agent_type_name: Option<crate::model::agent::AgentTypeName>,
    /// Full structural `Type(params)` text of the key that the agent owns. Only a keyed
    /// durable agent owns its key; agents created without a key, ephemeral agents, forks
    /// and other owners have none.
    pub canonical_key: Option<String>,
    /// The canonical constructor parameter text of a component agent, without its type
    /// name. Every component agent has it, keyed or not.
    pub constructor_parameters: Option<String>,
    pub agent_id: AgentId,
    pub owner_kind: OwnerKind,
    pub agent_mode: AgentMode,
    pub component_revision: ComponentRevision,
    pub env: Vec<(String, String)>,
    pub environment_id: EnvironmentId,
    pub created_by: AccountId,
    pub parent: Option<AgentId>,
    pub component_size: u64,
    pub initial_total_linear_memory_size: u64,
    pub initial_active_plugins: HashSet<PluginInstallationId>,
    pub local_agent_config: Vec<UntypedAgentConfigEntry>,
    pub instance_id: Uuid,
    pub create_request: CreateRequest,
    pub standalone_tool: Option<Box<StandaloneToolInvocation>>,
    /// Whether the owner is a never-live sandbox. A marked owner reports the `Sandboxed` status.
    /// The mark never changes after the `Create` entry.
    pub never_live: bool,
}

/// The identity of the standalone invocation that owns this oplog.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub struct StandaloneToolInvocation {
    pub consumer: crate::model::environment::EnvironmentIdentity,
    pub tool_name: crate::model::tool::ToolName,
    pub command_path: Vec<String>,
    pub invocation_id: crate::model::InvocationId,
    pub caller: Caller,
    pub activation: crate::model::tool::ToolActivationSnapshot,
}

impl StandaloneToolInvocation {
    pub fn executable_component(
        &self,
    ) -> Option<(crate::model::component::ComponentId, ComponentRevision)> {
        match &self.activation.binding.source {
            crate::model::tool::ToolSource::Component {
                component_id,
                component_revision,
                ..
            } => Some((*component_id, *component_revision)),
            crate::model::tool::ToolSource::Host { .. } => None,
        }
    }

    pub fn validate_owner(
        &self,
        agent_id: AgentId,
        environment_id: EnvironmentId,
        component_id: Option<crate::model::component::ComponentId>,
    ) -> Result<(), String> {
        let type_id = agent_id
            .type_id()
            .ok_or_else(|| "standalone owner requires a tool type ID".to_string())?;
        if self.consumer.environment_id != environment_id
            || agent_id
                != AgentId::standalone_tool_invocation(environment_id, type_id, self.invocation_id)
            || component_id != self.executable_component().map(|(id, _)| id)
            || self.tool_name != self.activation.registered_tool.name
            || self.tool_name != self.activation.binding.tool_name
            || self.activation.binding.owner != crate::model::tool::ToolBindingOwner::Declaration
            || self.activation.binding.source != self.activation.registered_tool.source
        {
            return Err("standalone tool owner does not match its accepted activation".into());
        }
        Ok(())
    }

    pub fn public(
        &self,
        claims: crate::model::caller::ClaimVisibility,
    ) -> crate::model::oplog::PublicStandaloneToolInvocation {
        crate::model::oplog::PublicStandaloneToolInvocation {
            tool_name: self.tool_name.clone(),
            command_path: self.command_path.clone(),
            invocation_id: self.invocation_id,
            caller: crate::model::caller::PublicCaller::new(&self.caller, claims),
        }
    }
}

/// The request that created an owner: its kind, its idempotency key, and the caller, invocation
/// context and call-tree ancestry of its creator. The constructor runs with that ancestry.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub struct CreateRequest {
    pub kind: CreateRequestKind,
    pub idempotency_key: Option<IdempotencyKey>,
    pub caller: Caller,
    pub trace_id: TraceId,
    pub trace_states: Vec<String>,
    pub invocation_context: Vec<SpanData>,
    pub ancestors: crate::base_model::InvocationAncestors,
}

impl CreateRequest {
    pub fn new(
        kind: CreateRequestKind,
        idempotency_key: Option<IdempotencyKey>,
        caller: Caller,
        invocation_context: &InvocationContextStack,
    ) -> Self {
        Self {
            kind,
            idempotency_key,
            caller,
            trace_id: invocation_context.trace_id.clone(),
            trace_states: invocation_context.trace_states.clone(),
            invocation_context: invocation_context.to_oplog_data(),
            ancestors: crate::base_model::InvocationAncestors::default(),
        }
    }

    /// The request with the call-tree ancestry of the call that creates the owner.
    pub fn with_ancestors(self, ancestors: crate::base_model::InvocationAncestors) -> Self {
        Self { ancestors, ..self }
    }

    pub fn invocation_context(&self) -> InvocationContextStack {
        InvocationContextStack::from_oplog_data(
            self.trace_id.clone(),
            self.trace_states.clone(),
            self.invocation_context.clone(),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub enum CreateRequestKind {
    /// Creates the owner unless it exists, and otherwise joins it.
    GetOrCreate,
    /// Creates the owner only if it does not exist yet.
    Exclusive,
    /// Creates an owner without a key.
    Unkeyed,
    /// Copies another owner's history.
    Fork,
}

/// Supplied oplog observations do not establish ownership of a canonical key.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub enum OplogEnrichmentEntry {
    CreateProjection {
        timestamp: Timestamp,
        parameters: Box<CreateProjectionParameters>,
    },
    Other(OplogEntry),
}

#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub struct CreateProjectionParameters {
    pub agent_id: AgentId,
    pub agent_type_name: Option<crate::model::agent::AgentTypeName>,
    pub owner_kind: OwnerKind,
    pub agent_mode: AgentMode,
    pub component_revision: ComponentRevision,
    pub env: Vec<(String, String)>,
    pub environment_id: EnvironmentId,
    pub created_by: AccountId,
    pub parent: Option<AgentId>,
    pub component_size: u64,
    pub initial_total_linear_memory_size: u64,
    pub initial_active_plugins: HashSet<PluginInstallationId>,
    pub local_agent_config: Vec<UntypedAgentConfigEntry>,
    pub instance_id: Uuid,
    pub never_live: bool,
    pub standalone_tool: Option<crate::model::oplog::PublicStandaloneToolInvocation>,
}

impl From<CreateParameters> for CreateProjectionParameters {
    fn from(value: CreateParameters) -> Self {
        let CreateParameters {
            component_id: _,
            agent_type_name,
            canonical_key: _,
            constructor_parameters: _,
            agent_id,
            owner_kind,
            agent_mode,
            component_revision,
            env,
            environment_id,
            created_by,
            parent,
            component_size,
            initial_total_linear_memory_size,
            initial_active_plugins,
            local_agent_config,
            instance_id,
            create_request: _,
            standalone_tool,
            never_live,
        } = value;
        Self {
            agent_id,
            agent_type_name,
            owner_kind,
            agent_mode,
            component_revision,
            env,
            environment_id,
            created_by,
            parent,
            component_size,
            initial_total_linear_memory_size,
            initial_active_plugins,
            local_agent_config,
            instance_id,
            never_live,
            standalone_tool: standalone_tool
                .map(|tool| tool.public(crate::model::caller::ClaimVisibility::Shown)),
        }
    }
}

impl From<OplogEntry> for OplogEnrichmentEntry {
    fn from(value: OplogEntry) -> Self {
        match value {
            OplogEntry::Create {
                timestamp,
                parameters,
            } => Self::CreateProjection {
                timestamp,
                parameters: Box::new((*parameters).into()),
            },
            other => Self::Other(other),
        }
    }
}

/// A map of attributes, serialized as WIT `list<attribute>` where attribute is a record `{ key: string, value: attribute-value }`
#[derive(Debug, Clone, PartialEq, BinaryCodec)]
#[desert(transparent)]
pub struct AttributeMap(pub BTreeMap<String, AttributeValue>);

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub enum DurableStreamEventSummary {
    Registered,
    Items {
        item_count: u64,
    },
    Terminal {
        outcome: DurableStreamTerminalOutcome,
        origin: crate::model::durable_stream::StreamTerminalOrigin,
    },
    SessionResult,
    SessionFinished {
        outcome: DurableStreamOutcome,
    },
    SessionCancellation,
    SessionExpired,
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub enum DurableStreamOutcome {
    Success,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub enum DurableStreamTerminalOutcome {
    Finished,
    Failed,
    ConsumerCancelled,
}

impl DurableStreamEventSummary {
    pub fn items(record: &crate::model::durable_stream::StreamItemsRecord) -> Self {
        Self::Items {
            item_count: record.payload.logical_item_count() as u64,
        }
    }

    pub fn terminal(record: &crate::model::durable_stream::StreamTerminalRecord) -> Self {
        use crate::model::durable_stream::StreamTerminal;
        Self::Terminal {
            origin: record.origin,
            outcome: match &record.terminal {
                StreamTerminal::Finished => DurableStreamTerminalOutcome::Finished,
                StreamTerminal::Failed(_) => DurableStreamTerminalOutcome::Failed,
                StreamTerminal::ConsumerCancelled { .. } => {
                    DurableStreamTerminalOutcome::ConsumerCancelled
                }
            },
        }
    }

    pub fn session(record: &crate::model::durable_stream::StreamSessionRecord) -> Option<Self> {
        use crate::model::durable_stream::StreamSessionRecord;
        match record {
            StreamSessionRecord::RemoteResult(_) => Some(Self::SessionResult),
            StreamSessionRecord::Finished(record) => Some(Self::SessionFinished {
                outcome: if record.result.is_ok() {
                    DurableStreamOutcome::Success
                } else {
                    DurableStreamOutcome::Error
                },
            }),
            StreamSessionRecord::CancelRequested(_)
            | StreamSessionRecord::ConsumerCancelIntent(_)
            | StreamSessionRecord::ConsumerCancelApplied(_) => Some(Self::SessionCancellation),
            StreamSessionRecord::Expired(_) => Some(Self::SessionExpired),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub enum SpanKind {
    Internal,
    Client,
    Server,
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub enum SpanOutcome {
    Completed,
    Failed,
    Cancelled,
    Abandoned,
    Denied,
}

#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub struct SpanLink {
    pub trace_id: TraceId,
    pub span_id: SpanId,
    pub trace_states: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub struct SpanStarted {
    pub span_id: SpanId,
    pub trace_id: TraceId,
    pub trace_states: Vec<String>,
    pub parent_span_id: Option<SpanId>,
    pub links: Vec<SpanLink>,
    pub started_at: Timestamp,
    pub attributes: AttributeMap,
    pub kind: SpanKind,
}

#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub struct SpanFinished {
    pub span_id: SpanId,
    pub finished_at: Timestamp,
    pub outcome: SpanOutcome,
}

#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub struct SpanAttributes {
    pub span_id: SpanId,
    pub attributes: AttributeMap,
}

impl std::ops::Deref for AttributeMap {
    type Target = BTreeMap<String, AttributeValue>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<BTreeMap<String, AttributeValue>> for AttributeMap {
    fn from(map: BTreeMap<String, AttributeValue>) -> Self {
        Self(map)
    }
}

impl From<AttributeMap> for BTreeMap<String, AttributeValue> {
    fn from(map: AttributeMap) -> Self {
        map.0
    }
}

pub struct OplogIndexRange {
    current: u64,
    end: u64,
}

impl Iterator for OplogIndexRange {
    type Item = OplogIndex;

    fn next(&mut self) -> Option<Self::Item> {
        if self.current <= self.end {
            let current = self.current;
            self.current += 1; // Move forward
            Some(OplogIndex(current))
        } else {
            None
        }
    }
}

impl OplogIndexRange {
    pub fn new(start: OplogIndex, end: OplogIndex) -> OplogIndexRange {
        OplogIndexRange {
            current: start.0,
            end: end.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AtomicOplogIndex(Arc<AtomicU64>);

impl AtomicOplogIndex {
    pub fn from_u64(value: u64) -> AtomicOplogIndex {
        AtomicOplogIndex(Arc::new(AtomicU64::new(value)))
    }

    pub fn get(&self) -> OplogIndex {
        OplogIndex(self.0.load(std::sync::atomic::Ordering::Acquire))
    }

    pub fn set(&self, value: OplogIndex) {
        self.0.store(value.0, std::sync::atomic::Ordering::Release);
    }

    pub fn from_oplog_index(value: OplogIndex) -> AtomicOplogIndex {
        AtomicOplogIndex(Arc::new(AtomicU64::new(value.0)))
    }

    /// Gets the previous oplog index
    pub fn previous(&self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// Gets the next oplog index
    pub fn next(&self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// Gets the last oplog index belonging to an inclusive range starting at this oplog index,
    /// having `count` elements.
    pub fn range_end(&self, count: u64) {
        self.0
            .fetch_sub(count - 1, std::sync::atomic::Ordering::AcqRel);
    }

    /// Keeps the larger value of this and `other`
    pub fn max(&self, other: OplogIndex) {
        self.0
            .fetch_max(other.0, std::sync::atomic::Ordering::AcqRel);
    }
}

impl Display for AtomicOplogIndex {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0.load(std::sync::atomic::Ordering::Acquire))
    }
}

impl From<AtomicOplogIndex> for u64 {
    fn from(value: AtomicOplogIndex) -> Self {
        value.0.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl From<AtomicOplogIndex> for OplogIndex {
    fn from(value: AtomicOplogIndex) -> Self {
        OplogIndex::from_u64(value.0.load(std::sync::atomic::Ordering::Acquire))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, BinaryCodec)]
#[desert(transparent)]
pub struct PayloadId(pub Uuid);

impl Default for PayloadId {
    fn default() -> Self {
        Self::new()
    }
}

impl PayloadId {
    pub fn new() -> PayloadId {
        Self(Uuid::new_v4())
    }
}

impl Display for PayloadId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub enum SpanData {
    LocalSpan {
        span_id: SpanId,
        start: Timestamp,
        parent_id: Option<SpanId>,
        linked_context: Option<Vec<SpanData>>,
        attributes: BTreeMap<String, AttributeValue>,
        inherited: bool,
    },
    ExternalSpan {
        span_id: SpanId,
    },
}

impl SpanData {
    pub fn from_chain(spans: &NEVec<Arc<InvocationContextSpan>>) -> Vec<SpanData> {
        let mut result_spans = Vec::new();
        for span in spans {
            let span_data = match &**span {
                InvocationContextSpan::ExternalParent { span_id } => SpanData::ExternalSpan {
                    span_id: span_id.clone(),
                },
                InvocationContextSpan::Local {
                    span_id,
                    start,
                    state,
                    inherited,
                } => {
                    let state = state.read().unwrap();
                    let parent_id = state.parent.as_ref().map(|parent| parent.span_id().clone());
                    let linked_context = state.linked_context.as_ref().map(|linked| {
                        let linked_chain = linked.to_chain();
                        SpanData::from_chain(&linked_chain)
                    });
                    SpanData::LocalSpan {
                        span_id: span_id.clone(),
                        start: *start,
                        parent_id,
                        linked_context,
                        attributes: state.attributes.clone(),
                        inherited: *inherited,
                    }
                }
            };
            result_spans.push(span_data);
        }
        result_spans
    }
}

/// The name of one filesystem snapshot of an agent.
///
/// The name is `p-<uuid>` for a periodic snapshot and `u-<uuid>` for a manual-update snapshot.
/// The name does not depend on an oplog index.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FilesystemSnapshotName(Arc<str>);

impl FilesystemSnapshotName {
    /// The prefix of the name of a periodic snapshot.
    pub const PERIODIC_PREFIX: &'static str = "p-";
    /// The prefix of the name of a manual-update snapshot.
    pub const UPDATE_PREFIX: &'static str = "u-";

    /// Makes a new name for a periodic snapshot from a random UUID. Make the name before you
    /// write the snapshot record that holds it.
    pub fn periodic() -> Self {
        Self::with_prefix(Self::PERIODIC_PREFIX)
    }

    /// Makes a new name for a manual-update snapshot from a random UUID. Make the name before
    /// you write the snapshot record that holds it.
    pub fn update() -> Self {
        Self::with_prefix(Self::UPDATE_PREFIX)
    }

    fn with_prefix(prefix: &str) -> Self {
        let mut name = String::with_capacity(prefix.len() + uuid::fmt::Hyphenated::LENGTH);
        name.push_str(prefix);
        name.push_str(
            Uuid::new_v4()
                .hyphenated()
                .encode_lower(&mut [0; uuid::fmt::Hyphenated::LENGTH]),
        );
        Self(name.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

// desert has no codec for `Arc<str>`. This pair writes and reads the name as a plain string.
impl BinarySerializer for FilesystemSnapshotName {
    fn serialize<Output: BinaryOutput>(
        &self,
        context: &mut SerializationContext<Output>,
    ) -> desert_rust::Result<()> {
        self.as_str().serialize(context)
    }
}

impl BinaryDeserializer for FilesystemSnapshotName {
    fn deserialize(context: &mut DeserializationContext<'_>) -> desert_rust::Result<Self> {
        String::deserialize(context).map(|name| Self(name.into()))
    }
}

impl Display for FilesystemSnapshotName {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for FilesystemSnapshotName {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let uuid = value
            .strip_prefix(Self::PERIODIC_PREFIX)
            .or_else(|| value.strip_prefix(Self::UPDATE_PREFIX))
            .ok_or_else(|| format!("Invalid filesystem snapshot name: {value}"))?;
        Uuid::parse_str(uuid).map_err(|_| format!("Invalid filesystem snapshot name: {value}"))?;
        Ok(Self(value.into()))
    }
}

impl From<FilesystemSnapshotName> for String {
    fn from(value: FilesystemSnapshotName) -> Self {
        value.0.to_string()
    }
}

/// What a `Snapshot` entry holds. Both kinds keep their bytes in an oplog payload.
#[derive(Clone, Debug, PartialEq, BinaryCodec)]
#[desert(evolution())]
pub enum SnapshotState {
    /// The state that the agent's `save-snapshot` hook returned.
    Application {
        data: OplogPayload<Vec<u8>>,
        mime_type: String,
    },
    /// An image of the agent's Wasm runtime state.
    RuntimeImage {
        payload: OplogPayload<Vec<u8>>,
        /// The size of the payload's bytes, so that a description of the image does not have
        /// to download them.
        size: u64,
        base: crate::base_model::oplog::RuntimeImageBase,
        /// Boxed, so that an image keeps `OplogEntry` as small as an application snapshot does.
        binding: Box<crate::base_model::oplog::RuntimeImageBinding>,
        /// The BLAKE3 hash of the image bytes in the payload. A restore checks the downloaded
        /// bytes against it before it trusts them. Boxed for the same reason as `binding`.
        digest: Box<crate::base_model::diff::Hash>,
        /// The earlier entries that were still open at the image. Boxed for the same reason as
        /// `binding`.
        open_entries: Box<crate::base_model::oplog::RuntimeImageOpenEntries>,
    },
}

impl SnapshotState {
    /// The payload that holds the snapshot's bytes.
    pub fn payload(&self) -> &OplogPayload<Vec<u8>> {
        match self {
            Self::Application { data, .. } => data,
            Self::RuntimeImage { payload, .. } => payload,
        }
    }

    /// The payload that holds the snapshot's bytes.
    pub fn payload_mut(&mut self) -> &mut OplogPayload<Vec<u8>> {
        match self {
            Self::Application { data, .. } => data,
            Self::RuntimeImage { payload, .. } => payload,
        }
    }

    /// The snapshot's kind, with the base of a runtime image.
    pub fn kind(&self) -> crate::model::agent::RecordedSnapshotKind {
        match self {
            Self::Application { .. } => crate::model::agent::RecordedSnapshotKind::Application,
            Self::RuntimeImage { base, .. } => {
                crate::model::agent::RecordedSnapshotKind::RuntimeImage {
                    base: base.link_base(),
                }
            }
        }
    }
}

/// Describes a pending update
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub enum UpdateDescription {
    /// Automatic update by replaying the oplog on the new version
    Automatic { target_revision: ComponentRevision },

    /// Automatic update using a periodic snapshot selected when the update reached the queue head.
    SnapshotAssistedAutomatic {
        target_revision: ComponentRevision,
        source_component_revision: ComponentRevision,
        source_revision_start_index: OplogIndex,
        snapshot_index: OplogIndex,
        snapshot_revision: ComponentRevision,
        /// The filesystem snapshot of the selected record. `None` when the record has no name.
        filesystem_snapshot: Option<FilesystemSnapshotName>,
        /// The bootstrap range that the selected record names.
        snapshot_bootstrap: Option<OplogRegion>,
    },

    /// Custom update by loading a given snapshot on the new version
    SnapshotBased {
        target_revision: ComponentRevision,
        payload: OplogPayload<Vec<u8>>,
        mime_type: String,
        /// The filesystem snapshot that the executor captured with this application snapshot.
        /// `None` means that the executor made no filesystem capture.
        filesystem_snapshot: Option<FilesystemSnapshotName>,
    },
}

impl UpdateDescription {
    pub fn target_revision(&self) -> &ComponentRevision {
        match self {
            UpdateDescription::Automatic { target_revision } => target_revision,
            UpdateDescription::SnapshotAssistedAutomatic {
                target_revision, ..
            } => target_revision,
            UpdateDescription::SnapshotBased {
                target_revision, ..
            } => target_revision,
        }
    }
}

/// Provenance of a snapshot-assisted automatic update, persisted on its successful outcome.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct SnapshotAssistedUpdateDetails {
    pub pending_update_index: OplogIndex,
    pub source_component_revision: ComponentRevision,
    pub source_revision_start_index: OplogIndex,
    pub snapshot_index: OplogIndex,
}

/// Provenance of a failed snapshot-assisted automatic update.
#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub struct FailedSnapshotAssistedUpdateDetails {
    pub pending_update_index: OplogIndex,
    pub source_component_revision: ComponentRevision,
    pub source_revision_start_index: OplogIndex,
    pub snapshot_index: OplogIndex,
}

/// Whether a failed update is about the record that the update selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub enum SnapshotFault {
    /// The store lost the filesystem snapshot of the selected record.
    Unavailable,
    /// The target could not load the selected record, or the history after it diverged.
    Incompatible,
}

#[derive(Clone, Debug, PartialEq, Eq, BinaryCodec)]
#[desert(evolution())]
pub enum DurableFunctionType {
    /// The side-effect reads from the worker's local state (for example local file system,
    /// random generator, etc.)
    #[desert(transparent)]
    ReadLocal,
    /// The side-effect writes to the worker's local state (for example local file system)
    #[desert(transparent)]
    WriteLocal,
    /// The side-effect reads from external state (for example a key-value store)
    #[desert(transparent)]
    ReadRemote,
    /// The side-effect manipulates external state (for example an RPC call)
    #[desert(transparent)]
    WriteRemote,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, BinaryCodec)]
#[desert(evolution())]
pub struct AgentTerminatedByQuotaError {
    pub environment_id: EnvironmentId,
    pub resource_name: ResourceName,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, BinaryCodec)]
pub struct EphemeralSleepTooLongError {
    pub requested_nanos: u64,
    pub max_nanos: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, BinaryCodec)]
pub struct EphemeralFuelExhaustedError {
    pub overdraft_limit: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, BinaryCodec)]
pub struct EphemeralCannotSuspendError {
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, BinaryCodec)]
#[desert(evolution())]
pub struct ReadOnlyViolationError {
    pub method: String,
    pub host_function: String,
}

/// Describes the error that occurred in the worker
#[derive(Clone, Debug, PartialEq, Eq, Hash, BinaryCodec)]
pub enum AgentError {
    Unknown(String),
    InvalidRequest(String),
    StackOverflow,
    OutOfMemory,
    // The worker tried to grow its memory beyond the limits of the plan
    ExceededMemoryLimit,
    InternalError(String),
    DeterministicTrap(String),
    TransientError(String),
    PermanentError(String),
    // The worker tried to grow its function table beyond the limits of the plan
    ExceededTableLimit,
    // The worker exceeded the per-invocation HTTP call limit from the plan
    ExceededHttpCallLimit,
    // The worker exceeded the per-invocation RPC call limit from the plan
    ExceededRpcCallLimit,
    // The agent was terminated by a quota with the terminae enforcement action (permanent)
    AgentTerminatedByQuota(AgentTerminatedByQuotaError),
    // Ephemeral agents cannot suspend and the requested sleep exceeded the configured maximum
    EphemeralSleepTooLong(EphemeralSleepTooLongError),
    // Ephemeral agent exhausted its per-invocation fuel overdraft allowance
    EphemeralFuelExhausted(EphemeralFuelExhaustedError),
    // Ephemeral agent reached a condition that would suspend a durable agent
    EphemeralCannotSuspend(EphemeralCannotSuspendError),
    // A read-only agent method attempted to perform a side effect (outgoing HTTP / RPC) that is
    // disallowed by the read-only strictness mode.
    ReadOnlyViolation(ReadOnlyViolationError),
    // A policy check rejected the invocation before guest execution began.
    PermissionDenied(String),
    // The invocation was ended before it started, because it would wait for an invocation of
    // its agent that it descends from.
    ReentrantCall(String),
    // The agent method ended early because a cancel request reached it.
    Cancelled,
}

impl AgentError {
    pub fn message(&self) -> &str {
        match self {
            Self::Unknown(message) => message,
            Self::InvalidRequest(message) => message,
            Self::StackOverflow => "Stack overflow",
            Self::OutOfMemory => "Out of memory",
            Self::ExceededMemoryLimit => "Exceeded plan memory limit",
            Self::InternalError(message) => message,
            Self::DeterministicTrap(message) => message,
            Self::TransientError(message) => message,
            Self::PermanentError(message) => message,
            Self::ExceededTableLimit => "Exceeded plan function table limit",
            Self::ExceededHttpCallLimit => "Exceeded per-invocation HTTP call limit",
            Self::ExceededRpcCallLimit => "Exceeded per-invocation RPC call limit",
            Self::AgentTerminatedByQuota(_) => "Terminated by quota",
            Self::EphemeralSleepTooLong(_) => "Ephemeral sleep too long",
            Self::EphemeralFuelExhausted(_) => "Ephemeral fuel exhausted",
            Self::EphemeralCannotSuspend(_) => "Ephemeral agent cannot suspend",
            Self::ReadOnlyViolation(_) => "Read-only agent method attempted a side effect",
            Self::PermissionDenied(message) => message,
            Self::ReentrantCall(message) => message,
            Self::Cancelled => "Cancelled on request",
        }
    }

    pub fn to_string(&self, error_logs: &str) -> String {
        let message = self.message();
        let error_logs = if !error_logs.is_empty() {
            format!("\n\n{error_logs}")
        } else {
            "".to_string()
        };
        format!("{message}{error_logs}")
    }
}

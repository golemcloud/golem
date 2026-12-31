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

mod attachment;
mod catch_up;
mod external_input;
mod fork;
mod index;
mod items;
pub(crate) mod metadata;
mod mutation;
mod probe;
pub struct StreamFoldRead(());
mod publication;
mod registration;
mod result;
mod routing;
mod session;
mod session_state;
mod terminals;
#[cfg(test)]
pub(crate) mod tests;

pub use catch_up::{DurableCatchUpReader, SourceWaitWake};
pub use fork::StreamForkRead;
pub use items::{StreamDataRead, StreamHead};
pub use metadata::{
    ProducerMetadataKey, ProducerMetadataRow, ProducerSessionMetadata, ProducerStreamMetadata,
};
pub use mutation::{StreamWriteAdmission, StreamWriteContext};
pub use probe::{
    ConsumerAttachmentStatus, ConsumerJournalInspection, DbDirectStreamAttachmentConsumerProbe,
    StreamAttachmentConsumerProbe,
};
use publication::CommittedEventRetention;
pub use registration::{ResultStreamRegistration, StreamResultRead};
use result::{IndexedResult, ResultEvidence};
pub use routing::{RoutedAttachedStreamSegmentSource, RoutedStreamAttachmentControl};
pub use session_state::{
    CancellationWork, RecoveredMappings, RecoveryTopology, ResultMaterializationState,
    SessionControlMetadata,
};

use crate::durable_host::stream_bus::{
    DurableLiveStreamBus, DurableLiveStreamBusError, DurableLiveStreamEvent,
    DurableLiveStreamSubscription, PublicationReceipt, QueuedDurableEvent,
};
use crate::services::activity::{ActivityGate, spawn_with_activity};
use crate::services::oplog::{
    CommitLevel, DurableStreamOplogRecord, Oplog, OplogError, OplogFence, OplogOps, OplogRefusal,
    OplogService, OplogServiceOps, UnreadableOplog,
};
use crate::services::rpc::{DurableStreamRemoteError, Rpc};
use crate::services::worker::WorkerService;
use crate::services::worker_fork::lineage::StreamForkLineage;
use async_trait::async_trait;
use futures::FutureExt;
use golem_common::base_model::component::ComponentRevision;
use golem_common::base_model::durable_stream::{
    AttachedStreamSegmentRequest, AttachmentId, DEFAULT_LIVE_JOIN_BUFFER_SIZE,
    DURABLE_STREAM_FORMAT_VERSION, DurableStreamHandle, ExternalProducerId, InputStreamHighWater,
    LocalStreamId, LocalStreamReaderId, MAX_DURABLE_STREAM_ITEM_SIZE,
    MAX_DURABLE_STREAMS_PER_SESSION, MAX_NEW_STREAM_HANDLES_PER_VALUE,
    MAX_PACKED_U8_STREAM_ITEM_SIZE, MAX_STREAM_VALUE_TRAVERSAL_DEPTH,
    STREAM_ATTACHMENT_LEASE_TTL_MILLIS, SessionStreamRole, StreamAttachmentActivatedRecord,
    StreamAttachmentControlOperation, StreamAttachmentControlRequest,
    StreamAttachmentFinalizationReason, StreamAttachmentFinalizedRecord, StreamAttachmentKey,
    StreamAttachmentPreparedRecord, StreamBindingRecord, StreamCancellationRequest,
    StreamCascadeDependentResult, StreamCascadeOutboxRecord, StreamEndpointSide, StreamError,
    StreamExternalProducerStateRecord, StreamId, StreamInvocationId, StreamItemsPayload,
    StreamItemsRecord, StreamOffset, StreamProducerDeletingRecord, StreamRecordReference,
    StreamRegisteredRecord, StreamRegistrationCoordinate, StreamRegistrationInvocation,
    StreamRegistrationRecordCoordinate, StreamSessionAttachedRecord,
    StreamSessionExpiryRefreshedRecord, StreamSessionFinishedRecord,
    StreamSessionInputHighWaterRecord, StreamSessionKey, StreamSessionMapping,
    StreamSessionMappingRecord, StreamSessionPreparedRecord, StreamSessionRecord, StreamSourceKind,
    StreamSourceUnavailableRecord, StreamTerminal, StreamTerminalAuthor, StreamTerminalOrigin,
    StreamTerminalRecord, StreamTopologyPreparedRecord,
};
use golem_common::base_model::environment::EnvironmentId;
use golem_common::base_model::oplog::OplogEntry;
use golem_common::base_model::{AgentFingerprint, AgentId, OplogIndex};
use golem_common::model::OwnedAgentId;
use golem_common::model::ShardEpoch;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::{DurableStreamEventSummary, payload::OplogPayload};
use golem_schema::schema::SchemaFingerprintV1;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use tokio::sync::{Mutex, MutexGuard, Notify, OwnedSemaphorePermit, Semaphore, oneshot};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Eq, PartialEq)]
/// Stable producer-side facts required to register a stream in an invocation session.
pub struct ProducerRegistrationRequest {
    pub coordinate: StreamRegistrationCoordinate,
    pub source_invocation: StreamRegistrationInvocation,
    pub entity_parent_start_index: Option<OplogIndex>,
    pub component_revision: ComponentRevision,
    pub element_schema_fingerprint: SchemaFingerprintV1,
    pub source_kind: StreamSourceKind,
    pub session_mapping: Option<StreamSessionMapping>,
}

#[derive(Clone, Debug, Eq, PartialEq, desert_rust::BinaryCodec)]
pub struct RegisteredStream {
    pub record: StreamRegisteredRecord,
    pub registration_oplog_index: OplogIndex,
    pub handle: DurableStreamHandle,
    pub coordinate: StreamRegistrationCoordinate,
    pub session_mapping: Option<StreamSessionMapping>,
}

/// Reads a payload of the stream history entry at `index` in the oplog of `agent_id`. A payload
/// that does not read makes that oplog unreadable at `index`, with its read class.
async fn download_history_record<
    T: desert_rust::BinaryCodec + std::fmt::Debug + Clone + PartialEq + Send + Sync + 'static,
>(
    oplog: &dyn Oplog,
    agent_id: &AgentId,
    index: OplogIndex,
    payload: OplogPayload<T>,
) -> Result<T, UnreadableOplog> {
    oplog
        .download_payload_classified(payload)
        .await
        .map_err(|error| UnreadableOplog::of_payload(agent_id, "stream history", index, error))
}

fn qualify_local_stream(
    local_id: LocalStreamId,
    environment_id: EnvironmentId,
    producer: &AgentId,
    producer_fingerprint: AgentFingerprint,
) -> Result<StreamId, StreamStoreError> {
    Ok(StreamId::derive(
        environment_id,
        producer,
        producer_fingerprint,
        local_id.0,
    ))
}

fn materialize_stream_reference(
    reference: &StreamRecordReference,
    environment_id: EnvironmentId,
    producer: &AgentId,
    producer_fingerprint: AgentFingerprint,
) -> Result<StreamId, StreamStoreError> {
    match reference {
        StreamRecordReference::Local(local_id) => {
            qualify_local_stream(*local_id, environment_id, producer, producer_fingerprint)
        }
        StreamRecordReference::Foreign(handle) => Ok(handle.stream_id),
    }
}

impl RegisteredStream {
    pub(crate) fn resolve(
        record: StreamRegisteredRecord,
        registration_oplog_index: OplogIndex,
        environment_id: EnvironmentId,
        producer: &AgentId,
        producer_fingerprint: AgentFingerprint,
    ) -> Result<Self, StreamStoreError> {
        let source_invocation = match &record.source_invocation {
            StreamRegistrationInvocation::Local(idempotency_key) => StreamInvocationId {
                callee_environment_id: environment_id,
                callee: *producer,
                callee_fingerprint: producer_fingerprint,
                idempotency_key: *idempotency_key,
            },
            StreamRegistrationInvocation::Remote(invocation) => invocation.clone(),
        };
        let session_mapping = record
            .session_role
            .map(|role| -> Result<_, StreamStoreError> {
                Ok(StreamSessionMapping {
                    session_key: source_invocation.clone(),
                    attachment_id: AttachmentId::primary(
                        source_invocation.callee_environment_id,
                        &source_invocation.callee,
                        &source_invocation.idempotency_key,
                    )
                    .map_err(|error| StreamStoreError::CorruptHistory(error.to_string()))?,
                    role,
                })
            })
            .transpose()?;
        let stream_id = StreamId::derive(
            environment_id,
            producer,
            producer_fingerprint,
            registration_oplog_index,
        );
        let handle = DurableStreamHandle {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            stream_id,
            producer_environment_id: environment_id,
            producer: *producer,
            expected_producer_fingerprint: producer_fingerprint,
            producer_generation: OplogIndex::NONE,
            source_invocation,
            component_revision: record.component_revision,
            element_schema_fingerprint: record.element_schema_fingerprint,
        };
        let coordinate = match &record.coordinate {
            StreamRegistrationRecordCoordinate::Root {
                invocation,
                root_kind,
                recursive_value_path,
            } => {
                let invocation_id = match invocation {
                    StreamRegistrationInvocation::Local(key) => StreamInvocationId {
                        callee_environment_id: environment_id,
                        callee: *producer,
                        callee_fingerprint: producer_fingerprint,
                        idempotency_key: *key,
                    },
                    StreamRegistrationInvocation::Remote(invocation) => invocation.clone(),
                };
                StreamRegistrationCoordinate::Root {
                    invocation_id,
                    root_kind: *root_kind,
                    recursive_value_path: recursive_value_path.clone(),
                }
            }
            StreamRegistrationRecordCoordinate::Nested {
                parent_stream,
                parent_producer_sequence,
                recursive_value_path,
            } => StreamRegistrationCoordinate::Nested {
                parent_stream_id: materialize_stream_reference(
                    parent_stream,
                    environment_id,
                    producer,
                    producer_fingerprint,
                )?,
                parent_producer_sequence: *parent_producer_sequence,
                recursive_value_path: recursive_value_path.clone(),
            },
        };
        Ok(Self {
            record,
            registration_oplog_index,
            handle,
            coordinate,
            session_mapping,
        })
    }

    pub(crate) fn issue(&self, generation: OplogIndex) -> DurableStreamHandle {
        let mut handle = self.handle.clone();
        handle.producer_generation = generation;
        handle
    }

    pub(crate) fn accepts(&self, handle: &DurableStreamHandle, generation: OplogIndex) -> bool {
        handle.producer_generation == generation && self.issue(generation) == *handle
    }
}

impl std::ops::Deref for RegisteredStream {
    type Target = StreamRegisteredRecord;

    fn deref(&self) -> &Self::Target {
        &self.record
    }
}

impl std::ops::DerefMut for RegisteredStream {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.record
    }
}

impl std::borrow::Borrow<StreamRegisteredRecord> for RegisteredStream {
    fn borrow(&self) -> &StreamRegisteredRecord {
        &self.record
    }
}

#[derive(Clone)]
/// Describes whether a nested stream is created here or forwards an existing durable handle.
pub enum NestedStreamWrite {
    Register(ProducerRegistrationRequest),
    Forward(DurableStreamHandle),
}

/// Selects a newly registered or already durable source for an output mapping.
pub enum ProducerOutputSource {
    New(ProducerRegistrationRequest),
    Existing(DurableStreamHandle),
    Registered(DurableStreamHandle, StreamRecordReference),
}

/// Associates a transport output slot with its durable producer source.
pub struct ProducerOutputRegistration {
    pub transport_stream_id: u64,
    pub source: ProducerOutputSource,
    pub cancellation_epoch: Option<u64>,
    pub role: SessionStreamRole,
}

/// A cancellation whose oplog record is durable but whose postcommit publication is pending.
pub(crate) struct PendingCommittedCancellation {
    stream_id: StreamId,
    sequence: u64,
    publication: PublicationReceipt,
    event: CommittedProducerStreamEvent,
    outcome: Result<ProducerWriteOutcome<StreamOffset>, StreamStoreError>,
}

#[derive(Clone, Debug, PartialEq, desert_rust::BinaryCodec)]
/// Guest-visible payload reconstructed from a committed producer stream record.
pub enum CommittedProducerStreamEventPayload {
    Value(Vec<u8>),
    PackedU8(u8),
    Terminal(StreamTerminal),
}

#[derive(Clone, Debug, PartialEq, desert_rust::BinaryCodec)]
/// A committed producer event, identified by stream sequence and durable oplog offset.
pub struct CommittedProducerStreamEvent {
    pub stream_id: StreamId,
    pub producer_sequence: u64,
    pub offset: StreamOffset,
    pub packed_u8_batch_end: Option<StreamOffset>,
    pub terminal_author: Option<StreamTerminalAuthor>,
    pub terminal_origin: Option<StreamTerminalOrigin>,
    pub nested_handles: Vec<DurableStreamHandle>,
    pub nested_references: Vec<StreamRecordReference>,
    pub payload: CommittedProducerStreamEventPayload,
}

impl CommittedProducerStreamEvent {
    /// Returns whether this event permanently closes the stream.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.payload,
            CommittedProducerStreamEventPayload::Terminal(_)
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Reports a mutation result and whether it was recovered from existing durable state.
pub struct ProducerWriteOutcome<T> {
    pub value: T,
    pub replayed: bool,
}

#[derive(Clone, Debug, PartialEq, desert_rust::BinaryCodec)]
/// A bounded durable read plus the cursor and terminal state needed to continue it.
pub struct StreamHandleReadResult {
    /// The item events; `next_offset` also passes the terminal event.
    pub events: Vec<CommittedProducerStreamEvent>,
    pub next_offset: Option<StreamOffset>,
    pub head_offset: Option<StreamOffset>,
    pub closed: bool,
    pub cancelled: bool,
    /// The recorded terminal once the stream is closed, for a read that returns no events. Events
    /// and a declared failure can together exceed a message. A declared failure that is larger than
    /// an item may be is replaced with `ResourceExhausted`.
    pub terminal: Option<StreamTerminal>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Identity and monotonic write position of an external producer attachment.
pub struct ExternalProducer {
    pub id: ExternalProducerId,
    pub epoch: u64,
    pub sequence: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Durable admission result for an externally supplied input event.
pub enum ExternalAppendOutcome {
    Accepted(StreamOffset),
    Duplicate {
        offset: StreamOffset,
        highest_sequence: Option<u64>,
    },
    EpochFenced(u64),
    SeqGap {
        expected: u64,
        received: u64,
    },
    Closed,
    NotFound,
}

#[derive(Clone, Debug)]
pub(crate) struct ExportForkStreamSnapshot {
    pub(crate) horizon: OplogIndex,
    pub(crate) registration_index: OplogIndex,
    pub(crate) batches: Vec<(OplogIndex, u32)>,
    pub(crate) terminal: Option<StreamOffset>,
}

#[derive(Clone, Debug, PartialEq)]
/// Contract and persistence failures detected by the durable stream store.
pub enum StreamStoreError {
    UnsupportedVersion(u8),
    InvalidHandle,
    RegistrationDivergence,
    UnknownStream(StreamId),
    AlreadyTerminal(StreamId),
    FencedByTerminal(Box<CommittedProducerStreamEvent>),
    ClosedByOtherProducer,
    EventConflict,
    SequenceGap {
        expected: u64,
        actual: u64,
    },
    CounterOverflow,
    ItemTooLarge,
    InvalidPackedU8Batch,
    InvalidValueBatch,
    StreamLimit,
    ValueStreamLimit,
    TraversalDepthLimit,
    InvalidOffset(String),
    CursorUnavailable,
    SessionFinished(StreamSessionKey),
    AttachmentConflict,
    StaleEpoch {
        current: u64,
        actual: u64,
    },
    InvalidEpoch {
        current: u64,
        actual: u64,
    },
    InvalidAttachmentState,
    ProducerDeleting,
    ConsumerDeleting,
    ConsumerJournalAdvanced,
    DeletionBlocked(Vec<StreamAttachmentKey>),
    CorruptHistory(String),
    Fenced(OplogFence),
    Oplog(String),
    /// The oplog of the agent does not read: the agent fails, not the stream operation alone.
    Unreadable(UnreadableOplog),
    RecoveryRequired,
    LiveBus(DurableLiveStreamBusError),
    /// The acceptance hook refused the invocation of a new session, so nothing was stored.
    InvocationRefused(Box<WorkerExecutorError>),
}

/// A refused write keeps its type as `Fenced` instead of joining `Oplog` as text, so the
/// boundaries can report it as `OplogFenced` - a caller reroutes on that - rather than as a
/// failure of the request.
impl From<OplogError> for StreamStoreError {
    fn from(error: OplogError) -> Self {
        match error {
            OplogError::Fenced(fence) => Self::Fenced(fence),
            OplogError::Unreadable(unreadable) => Self::Unreadable(unreadable),
            error @ (OplogError::Payload(_)
            | OplogError::Maintenance(_)
            | OplogError::ArchiveWrite(_)) => Self::Oplog(error.to_string()),
        }
    }
}

impl std::fmt::Display for StreamStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for StreamStoreError {}

/// Why a durable stream session operation failed. Storage failures retain their type, and
/// an output that stopped before its terminal requires reconstruction rather than success.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionError {
    Fenced(OplogFence),
    /// The oplog of the agent does not read. It keeps its type, so the agent fails with it.
    Unreadable(UnreadableOplog),
    IncompleteOutput(StreamId),
    RecoveryRequired,
    Failed(String),
}

impl SessionError {
    /// Whether this is an ordinary failure whose text starts with `prefix`.
    pub fn starts_with(&self, prefix: &str) -> bool {
        matches!(self, Self::Failed(text) if text.starts_with(prefix))
    }

    /// Whether this is an ordinary failure whose text contains `needle`.
    pub fn contains(&self, needle: &str) -> bool {
        matches!(self, Self::Failed(text) if text.contains(needle))
    }

    /// Retains storage and reconstruction failures; `otherwise` classifies ordinary failures.
    pub(crate) fn into_worker_executor_error(
        self,
        otherwise: impl FnOnce(String) -> WorkerExecutorError,
    ) -> WorkerExecutorError {
        match self {
            Self::Fenced(fence) => WorkerExecutorError::from(OplogError::Fenced(fence)),
            Self::Unreadable(unreadable) => WorkerExecutorError::from(unreadable),
            error @ (Self::IncompleteOutput(_) | Self::RecoveryRequired) => {
                WorkerExecutorError::recovery_required(error.to_string())
            }
            Self::Failed(text) => otherwise(text),
        }
    }

    /// Converts for a host function, retaining storage and reconstruction failures as typed traps.
    pub(crate) fn into_trap(self) -> anyhow::Error {
        match self {
            Self::Fenced(fence) => {
                anyhow::Error::from(WorkerExecutorError::from(OplogError::Fenced(fence)))
            }
            Self::Unreadable(unreadable) => {
                anyhow::Error::from(WorkerExecutorError::from(unreadable))
            }
            error @ (Self::IncompleteOutput(_) | Self::RecoveryRequired) => {
                anyhow::Error::from(WorkerExecutorError::recovery_required(error.to_string()))
            }
            Self::Failed(text) => anyhow::Error::msg(text),
        }
    }
}

impl From<UnreadableOplog> for StreamStoreError {
    fn from(error: UnreadableOplog) -> Self {
        Self::Unreadable(error)
    }
}

impl From<UnreadableOplog> for SessionError {
    fn from(error: UnreadableOplog) -> Self {
        Self::Unreadable(error)
    }
}

impl From<SessionError> for StreamStoreError {
    fn from(error: SessionError) -> Self {
        match error {
            SessionError::Fenced(fence) => Self::Fenced(fence),
            SessionError::Unreadable(unreadable) => Self::Unreadable(unreadable),
            error @ SessionError::IncompleteOutput(_) => Self::Oplog(error.to_string()),
            SessionError::RecoveryRequired => Self::RecoveryRequired,
            SessionError::Failed(text) => Self::Oplog(text),
        }
    }
}

impl From<StreamStoreError> for SessionError {
    fn from(error: StreamStoreError) -> Self {
        match error {
            StreamStoreError::Fenced(fence) => Self::Fenced(fence),
            StreamStoreError::Unreadable(unreadable) => Self::Unreadable(unreadable),
            StreamStoreError::RecoveryRequired => Self::RecoveryRequired,
            error => Self::Failed(error.to_string()),
        }
    }
}

impl From<OplogError> for SessionError {
    fn from(error: OplogError) -> Self {
        match error {
            OplogError::Fenced(fence) => Self::Fenced(fence),
            OplogError::Unreadable(unreadable) => Self::Unreadable(unreadable),
            error @ (OplogError::Payload(_)
            | OplogError::Maintenance(_)
            | OplogError::ArchiveWrite(_)) => Self::Failed(error.to_string()),
        }
    }
}

impl From<WorkerExecutorError> for SessionError {
    fn from(error: WorkerExecutorError) -> Self {
        match error {
            WorkerExecutorError::OplogFenced {
                agent_id,
                expected_epoch,
                actual_epoch,
            } => Self::Fenced(OplogFence {
                agent_id,
                expected_epoch: ShardEpoch(expected_epoch),
                actual_epoch: actual_epoch.map(ShardEpoch),
            }),
            error => Self::Failed(error.to_string()),
        }
    }
}

impl From<String> for SessionError {
    fn from(text: String) -> Self {
        Self::Failed(text)
    }
}

impl From<&str> for SessionError {
    fn from(text: &str) -> Self {
        Self::Failed(text.to_string())
    }
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fenced(fence) => write!(formatter, "{}", OplogError::Fenced(fence.clone())),
            Self::Unreadable(unreadable) => write!(formatter, "{unreadable}"),
            Self::IncompleteOutput(stream_id) => write!(
                formatter,
                "schema output {stream_id} stopped before its terminal became durable"
            ),
            Self::RecoveryRequired => formatter.write_str("durable stream recovery required"),
            Self::Failed(text) => formatter.write_str(text),
        }
    }
}

impl std::error::Error for SessionError {}

impl StreamStoreError {
    /// Converts at a boundary that reports `WorkerExecutorError`: a fence, an unreadable oplog and
    /// the refusal of an invocation keep their types, and every other error is rendered through
    /// `otherwise`, which says how that boundary classifies it.
    pub(crate) fn into_worker_executor_error(
        self,
        otherwise: impl FnOnce(String) -> WorkerExecutorError,
    ) -> WorkerExecutorError {
        match self {
            Self::Fenced(fence) => WorkerExecutorError::from(OplogError::Fenced(fence)),
            Self::Unreadable(unreadable) => WorkerExecutorError::from(unreadable),
            Self::InvocationRefused(refused) => *refused,
            error => otherwise(error.to_string()),
        }
    }

    /// Formats the dependent attachment identities that currently block deletion.
    pub fn deletion_blocked_evidence(&self) -> Option<String> {
        let Self::DeletionBlocked(dependents) = self else {
            return None;
        };
        Some(
            dependents
                .iter()
                .map(|key| {
                    format!(
                        "attachment={}, stream={}, epoch={}, consumer={}/{}, consumer_fingerprint={}",
                        key.attachment_id.0,
                        key.stream_id.0,
                        key.epoch,
                        key.consumer_environment_id,
                        key.consumer,
                        key.expected_consumer_fingerprint.0,
                    )
                })
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

impl From<DurableLiveStreamBusError> for StreamStoreError {
    fn from(value: DurableLiveStreamBusError) -> Self {
        match value {
            DurableLiveStreamBusError::Retired => Self::RecoveryRequired,
            value => Self::LiveBus(value),
        }
    }
}

#[derive(Clone)]
struct ProducerStreamIndex {
    fork_lineage: StreamForkLineage,
    applied_fork_cuts: BTreeMap<OplogIndex, Arc<HashSet<StreamId>>>,
    loaded_metadata: HashSet<metadata::ProducerMetadataKey>,
    registrations: HashMap<StreamId, RegisteredStream>,
    local_stream_ids: HashMap<LocalStreamId, StreamId>,
    entity_parent_start_indices: HashMap<StreamId, Option<OplogIndex>>,
    coordinates: HashMap<StreamRegistrationCoordinate, StreamId>,
    streams: HashMap<StreamId, IndexedProducerStream>,
    stream_sessions: HashMap<StreamId, StreamSessionKey>,
    stream_roles: HashMap<StreamId, SessionStreamRole>,
    session_stream_mappings:
        HashMap<StreamSessionKey, HashSet<(StreamRecordReference, SessionStreamRole)>>,
    session_stream_counts: HashMap<StreamSessionKey, usize>,
    session_count: u64,
    session_pages: HashMap<u64, Vec<StreamSessionKey>>,
    session_consumer_streams: HashMap<StreamSessionKey, HashSet<LocalStreamReaderId>>,
    session_entity_parent_start_indices: HashMap<StreamSessionKey, Option<OplogIndex>>,
    open_session_streams: HashMap<StreamSessionKey, HashSet<StreamId>>,
    invocation_results: HashMap<StreamSessionKey, IndexedResult>,
    remaining_inline_result_bytes: Option<usize>,
    finished_sessions: HashSet<StreamSessionKey>,
    attachments: HashMap<(AttachmentId, StreamId, EnvironmentId, AgentId), IndexedStreamAttachment>,
    active_attachments_by_session_stream: HashMap<(StreamSessionKey, StreamId), u64>,
    active_attachment_count: u64,
    attachment_pages: HashMap<u64, Vec<(AttachmentId, StreamId, EnvironmentId, AgentId)>>,
    attachment_positions: HashMap<(AttachmentId, StreamId, EnvironmentId, AgentId), Option<u64>>,
    batch_positions: HashMap<(StreamId, OplogIndex), (u64, u64)>,
    complete_for_deletion: bool,
    cascade_outbox: HashMap<StreamAttachmentKey, StreamCascadeDependentResult>,
    consumer_journals: HashMap<(StreamSessionKey, LocalStreamReaderId), IndexedConsumerJournal>,
    external_producer_heads:
        HashMap<(StreamSessionKey, StreamId, ExternalProducerId), IndexedExternalProducer>,
    external_producer_offsets:
        HashMap<(StreamSessionKey, StreamId, ExternalProducerId, u64, u64), StreamOffset>,
    open_streams: usize,
    deleting: bool,
    consumer_deleting: bool,
    /// The producer and the retention of the oplog that the index folds. A record at or after
    /// the retained start can reference a registration below it, which the fold does not see.
    retained: (AgentId, crate::services::oplog::retention::OplogRetention),
}

#[derive(Clone, Default, desert_rust::BinaryCodec)]
/// Reconstructed consumer progress for one session stream.
pub struct IndexedConsumerJournal {
    next_read_ordinal: u64,
    terminal: bool,
    terminal_outcome: Option<(StreamTerminalAuthor, StreamTerminal)>,
    outcome_observed: bool,
    last_source_offset: Option<StreamOffset>,
    source_unavailable: Option<StreamOffset>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ProducerJournalSummary {
    event_count: u64,
    last_offset: Option<StreamOffset>,
    terminal: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
/// Folded count, cursor, and terminal state of a consumer journal.
pub struct ConsumerJournalSummary {
    pub event_count: u64,
    pub last_offset: Option<StreamOffset>,
    pub terminal: bool,
    pub source_unavailable: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, desert_rust::BinaryCodec)]
enum IndexedStreamAttachmentState {
    Prepared {
        prepared_at_millis: u64,
        lease_expires_at_millis: u64,
    },
    Active {
        activated_at_millis: u64,
    },
    Finalized {
        finalized_at_millis: u64,
        reason: StreamAttachmentFinalizationReason,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, desert_rust::BinaryCodec)]
/// Reconstructed lifecycle state for a producer-to-consumer attachment.
pub struct IndexedStreamAttachment {
    key: StreamAttachmentKey,
    state: IndexedStreamAttachmentState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Externally relevant phase of a durable stream attachment.
pub enum StreamAttachmentState {
    Prepared,
    Active,
    Finalized(StreamAttachmentFinalizationReason),
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Current attachment phase and its preparation deadline, if still prepared.
pub struct StreamAttachmentView {
    pub key: StreamAttachmentKey,
    pub state: StreamAttachmentState,
    pub lease_expires_at_millis: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Durable evidence used to explain or perform producer deletion.
pub struct StreamDeletionDiagnostics {
    pub deleting: bool,
    pub attachments: Vec<StreamAttachmentView>,
    pub cascade_completed: Vec<(StreamAttachmentKey, StreamCascadeDependentResult)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AttachmentApplyOutcome {
    Changed,
    Replayed,
}

#[derive(Clone, Default)]
struct IndexedProducerStream {
    terminal_event: Option<CommittedProducerStreamEvent>,
    batches: BTreeMap<u64, OplogIndex>,
    first_sequence: Option<u64>,
    next_sequence: u64,
    last_offset: Option<StreamOffset>,
    last_item_offset: Option<StreamOffset>,
    terminal: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, desert_rust::BinaryCodec)]
/// Reconstructed epoch and sequence head for one external producer.
pub struct IndexedExternalProducer {
    epoch: u64,
    last_sequence: u64,
    next_sequence: u64,
    last_offset: StreamOffset,
}

/// Commits appended stream records and optionally acknowledges durable completion.
/// Commits the agent's oplog. The receipt, when given, is answered as soon as the commit lands or is
/// refused, ahead of whatever the commit does after that.
pub(crate) type DurableStreamCommit = Arc<
    dyn Fn(
            Option<oneshot::Sender<Result<(), OplogRefusal>>>,
        ) -> Pin<Box<dyn Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

/// Returns the oplog index through which the owner's entries are committed and folded into its
/// published status, or `None` when no such index is known.
pub(crate) type DurableStreamPublishedHorizon = Arc<dyn Fn() -> Option<OplogIndex> + Send + Sync>;
/// Wakes the owner when external input is appended, so a suspended consumer resumes to read it.
pub type DurableStreamInputWake = Arc<dyn Fn() + Send + Sync>;

/// Owns one agent's persisted stream journal, indexes, and disposable live publication state.
/// Session-specific transport and consumer behavior belongs to `StreamSession` instead.
pub struct DurableStreamStore {
    self_weak: std::sync::Weak<Self>,
    oplog: Arc<dyn Oplog>,
    pub(crate) fork_lineage: Arc<StreamForkLineage>,
    applied_fork_cuts: BTreeMap<OplogIndex, Arc<HashSet<StreamId>>>,
    commit: DurableStreamCommit,
    published_horizon: std::sync::OnceLock<DurableStreamPublishedHorizon>,
    input_wake: std::sync::OnceLock<DurableStreamInputWake>,
    worker_tasks: std::sync::OnceLock<crate::worker::tasks::WorkerTasks>,
    control_metadata_provider:
        std::sync::OnceLock<(Arc<dyn WorkerService>, AgentMode, AgentFingerprint)>,
    environment_id: EnvironmentId,
    producer: AgentId,
    producer_fingerprint: AgentFingerprint,
    producer_generation: OplogIndex,
    index: Mutex<ProducerStreamIndex>,
    poisoned: AtomicBool,
    /// The refusal that poisoned the store, when a refusal did: later work reports it rather than
    /// asking for a recovery this executor can no longer perform.
    refused_by: std::sync::OnceLock<OplogFence>,
    retirement: CancellationToken,
    durable_activity: Arc<ActivityGate>,
    mutations: mutation::MutationQueue,
    publication_gate: Arc<Mutex<()>>,
    owned_operations: Arc<Semaphore>,
    owned_operation_bytes: Arc<Semaphore>,
    lifecycle_operations: Arc<Semaphore>,
    lifecycle_operation_bytes: Arc<Semaphore>,
    buses: RwLock<BTreeMap<StreamId, Arc<DurableLiveStreamBus<CommittedProducerStreamEvent>>>>,
    terminal_dispatcher_started: AtomicBool,
    terminal_progress: Arc<Notify>,
    committed_retention: std::sync::Mutex<CommittedEventRetention>,
    source_cancellations: RwLock<HashMap<StreamId, (u64, CancellationToken)>>,
    next_source_cancellation_id: AtomicU64,
    reconciliation_cursor: AtomicUsize,
    reconcilable_attachment_count: AtomicU64,
    open_stream_count: AtomicUsize,
    live_join_capacity: usize,
    session_records_changed: Notify,
    session_locks:
        std::sync::Mutex<HashMap<StreamSessionKey, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    /// The number of transports of this process that serve each session.
    connections: std::sync::Mutex<HashMap<StreamSessionKey, usize>>,
}

/// Marks a session as served by a transport of this process until it is dropped.
pub struct StreamConnection {
    store: Arc<DurableStreamStore>,
    session_key: StreamSessionKey,
}

impl Drop for StreamConnection {
    fn drop(&mut self) {
        let mut connections = self
            .store
            .connections
            .lock()
            .expect("durable stream connection map poisoned");
        if let Some(count) = connections.get_mut(&self.session_key) {
            *count -= 1;
            if *count == 0 {
                connections.remove(&self.session_key);
            }
        }
    }
}

#[derive(Default)]
pub struct ConsumerDependencies {
    deleting: bool,
    slots: HashMap<
        (EnvironmentId, AgentId, AttachmentId, StreamId),
        (StreamAttachmentKey, StreamSessionMappingRecord),
    >,
}

impl ConsumerDependencies {
    fn record(
        &mut self,
        owner: &OwnedAgentId,
        fingerprint: AgentFingerprint,
        record: &StreamSessionRecord,
    ) -> Result<(), StreamStoreError> {
        if !record.has_supported_format() {
            return Err(StreamStoreError::CorruptHistory(
                "unsupported or malformed durable Stream Session record version".into(),
            ));
        }
        let (key, mapping) = match record {
            StreamSessionRecord::ConsumerDeleting(record) => {
                self.deleting |= record.consumer_environment_id == owner.environment_id
                    && record.consumer == owner.agent_id
                    && record.consumer_fingerprint == fingerprint;
                return Ok(());
            }
            StreamSessionRecord::TopologyPrepared(record) => (&record.attachment, &record.mapping),
            StreamSessionRecord::TopologyActivated(record) => (&record.attachment, &record.mapping),
            _ => return Ok(()),
        };
        if key.consumer_environment_id == owner.environment_id
            && key.consumer == owner.agent_id
            && key.expected_consumer_fingerprint == fingerprint
        {
            let slot = (
                key.producer_environment_id,
                key.producer,
                key.attachment_id,
                key.stream_id,
            );
            if self
                .slots
                .get(&slot)
                .is_none_or(|(old, _)| old.epoch <= key.epoch)
            {
                self.slots.insert(slot, (key.clone(), mapping.clone()));
            }
        }
        Ok(())
    }

    pub fn deleting(&self) -> bool {
        self.deleting
    }

    pub fn into_dependencies(
        self,
    ) -> impl ExactSizeIterator<Item = (StreamAttachmentKey, StreamSessionMappingRecord)> {
        self.slots.into_values()
    }
}

enum FoldPurpose<'a> {
    Structural,
    Deletion(&'a mut ConsumerDependencies),
    #[cfg(test)]
    Registration,
}

impl DurableStreamStore {
    pub async fn load_for_deletion(
        oplog: Arc<dyn Oplog>,
        owner: OwnedAgentId,
        fingerprint: AgentFingerprint,
        capacity: usize,
        commit: DurableStreamCommit,
    ) -> Result<(Arc<Self>, ConsumerDependencies), StreamStoreError> {
        let mut dependencies = ConsumerDependencies::default();
        let index = Self::read_complete_index(
            oplog.as_ref(),
            owner.environment_id,
            &owner.agent_id,
            fingerprint,
            oplog.current_oplog_index().await,
            FoldPurpose::Deletion(&mut dependencies),
        )
        .await?;
        let store = Self::from_index(
            oplog,
            owner.environment_id,
            owner.agent_id,
            fingerprint,
            capacity,
            commit,
            index,
        )?;
        Ok((store, dependencies))
    }

    pub(crate) fn qualify_session(
        &self,
        session: &StreamRegistrationInvocation,
    ) -> StreamSessionKey {
        session.qualify(
            self.environment_id,
            &self.producer,
            self.producer_fingerprint,
        )
    }

    pub(crate) fn owns_current_activity(&self) -> bool {
        self.durable_activity.is_current()
    }

    /// Present only when this store applied the marker during reconstruction.
    pub(crate) fn applied_fork_cut(
        &self,
        index: OplogIndex,
    ) -> Option<(
        &golem_common::model::durable_stream::StreamForkCutRecord,
        &HashSet<StreamId>,
    )> {
        let retained = self.applied_fork_cuts.get(&index)?;
        self.fork_lineage
            .cuts()
            .iter()
            .find_map(|(marker, cut)| (*marker == index).then_some((cut, retained.as_ref())))
    }

    pub(crate) fn set_worker_tasks(&self, tasks: crate::worker::tasks::WorkerTasks) {
        assert!(self.worker_tasks.set(tasks).is_ok());
    }

    /// Installs the owner's published commit horizon, which lets a write skip a commit that an
    /// earlier commit already made durable and published.
    pub(crate) fn set_published_horizon(&self, horizon: DurableStreamPublishedHorizon) {
        assert!(self.published_horizon.set(horizon).is_ok());
    }

    /// Installs the owner's wake for appended external input.
    pub fn set_input_wake(&self, wake: DurableStreamInputWake) {
        assert!(self.input_wake.set(wake).is_ok());
    }

    fn wake_for_input(&self) {
        if let Some(wake) = self.input_wake.get() {
            wake();
        }
    }

    pub(crate) fn tasks(&self) -> &crate::worker::tasks::WorkerTasks {
        self.worker_tasks
            .get_or_init(|| self.oplog.task_owner().cloned().unwrap_or_default())
    }

    /// The structural index belongs only to this append. It cannot replay registrations.
    pub async fn append_fork_input(
        oplog: Arc<dyn Oplog>,
        environment_id: EnvironmentId,
        producer: AgentId,
        producer_fingerprint: AgentFingerprint,
        selected: LocalStreamId,
        initial: Option<StreamItemsPayload>,
        closed: bool,
    ) -> Result<ExternalAppendOutcome, StreamStoreError> {
        let index = Self::read_complete_index(
            oplog.as_ref(),
            environment_id,
            &producer,
            producer_fingerprint,
            oplog.current_oplog_index().await,
            FoldPurpose::Structural,
        )
        .await?;
        let store = Self::from_index(
            oplog.clone(),
            environment_id,
            producer,
            producer_fingerprint,
            DEFAULT_LIVE_JOIN_BUFFER_SIZE,
            Self::always_commit(oplog),
            index,
        )?;
        let mapping = store
            .materialize_binding(&StreamBindingRecord {
                transport_stream_id: 0,
                source: StreamRecordReference::Local(selected),
                role: SessionStreamRole::Input,
            })
            .await?;
        store
            .append_external_input(
                None,
                &mapping.handle.source_invocation,
                mapping.handle.stream_id,
                initial,
                closed.then_some((StreamTerminalAuthor::Protocol, StreamTerminal::Finished)),
                None,
            )
            .await
    }

    #[cfg(test)]
    pub(crate) async fn load(
        oplog: Arc<dyn Oplog>,
        environment_id: EnvironmentId,
        producer: AgentId,
        producer_fingerprint: AgentFingerprint,
        live_join_capacity: Option<usize>,
    ) -> Result<Arc<Self>, StreamStoreError> {
        Self::load_with_commit(
            oplog.clone(),
            environment_id,
            producer,
            producer_fingerprint,
            live_join_capacity,
            Self::always_commit(oplog),
        )
        .await
    }

    fn always_commit(commit_oplog: Arc<dyn Oplog>) -> DurableStreamCommit {
        Arc::new(move |committed| {
            let oplog = commit_oplog.clone();
            Box::pin(async move {
                let result = match oplog.commit(CommitLevel::Always).await {
                    Ok(_) => Ok(()),
                    Err(error) => match error.into_refusal() {
                        Ok(refusal) => Err(refusal),
                        Err(error) => panic!("oplog write: {error}"),
                    },
                };
                if let Some(committed) = committed {
                    let _ = committed.send(result);
                }
            })
        })
    }

    #[cfg(test)]
    pub(crate) async fn load_with_commit(
        oplog: Arc<dyn Oplog>,
        environment_id: EnvironmentId,
        producer: AgentId,
        producer_fingerprint: AgentFingerprint,
        live_join_capacity: Option<usize>,
        commit: DurableStreamCommit,
    ) -> Result<Arc<Self>, StreamStoreError> {
        let live_join_capacity = live_join_capacity.unwrap_or(DEFAULT_LIVE_JOIN_BUFFER_SIZE);
        DurableLiveStreamBus::<CommittedProducerStreamEvent>::new(live_join_capacity)?;
        let index = Self::read_complete_index(
            oplog.as_ref(),
            environment_id,
            &producer,
            producer_fingerprint,
            oplog.current_oplog_index().await,
            FoldPurpose::Registration,
        )
        .await?;
        Self::from_index(
            oplog,
            environment_id,
            producer,
            producer_fingerprint,
            live_join_capacity,
            commit,
            index,
        )
    }

    async fn read_complete_index(
        oplog: &dyn Oplog,
        environment_id: EnvironmentId,
        producer: &AgentId,
        producer_fingerprint: AgentFingerprint,
        current_index: OplogIndex,
        mut purpose: FoldPurpose<'_>,
    ) -> Result<ProducerStreamIndex, StreamStoreError> {
        let owner = OwnedAgentId::new(environment_id, producer);
        let retention = oplog.retention();
        if matches!(purpose, FoldPurpose::Deletion(_)) {
            // No baseline accounts for dependencies in an expired physical prefix.
            retention.check_agent_from(producer, OplogIndex::INITIAL)?;
        }
        let (lineage, mut last_reobservations) =
            StreamForkLineage::load_for_stream_fold(oplog, &owner, current_index).await?;
        let mut index = ProducerStreamIndex::retained_by(*producer, retention);
        let remaining_inline_result_bytes = match purpose {
            #[cfg(test)]
            FoldPurpose::Registration => Some(16 * 1024 * 1024),
            _ => None,
        };
        index.remaining_inline_result_bytes = remaining_inline_result_bytes;
        let mut pending_nested_registrations = Vec::new();
        let mut session_records = HashMap::new();
        let mut covered = OplogIndex::NONE;
        while let Some(chunk) = retention.chunk(covered.next(), current_index, 1024) {
            let entries = oplog
                .read_exact(&StreamFoldRead(()).into(), chunk.start, chunk.count)
                .await?;
            for (oplog_index, entry) in entries {
                covered = oplog_index;
                if let Some(last) = last_reobservations.remove(&oplog_index)
                    && let OplogEntry::StreamSession { record, .. } = &entry
                {
                    session_records.insert(oplog_index, (last, record.reference()));
                }
                if lineage.deleted_regions().is_in_deleted_region(oplog_index) {
                    // A reverted attempt can still own a dependency on a remote producer.
                    if let FoldPurpose::Deletion(dependencies) = &mut purpose
                        && let OplogEntry::StreamSession { record, .. } = entry
                    {
                        let record =
                            download_history_record(oplog, producer, oplog_index, record).await?;
                        dependencies.record(&owner, producer_fingerprint, &record)?;
                    }
                    continue;
                }
                match entry {
                    OplogEntry::AgentInvocationReturned {
                        invocation_id,
                        method_name,
                        component_revision,
                        result,
                        ..
                    } => {
                        let value = oplog
                            .download_payload_classified(result.clone())
                            .await
                            .map_err(|error| {
                                UnreadableOplog::of_payload(
                                    producer,
                                    "invocation result",
                                    oplog_index,
                                    error,
                                )
                            })?;
                        let session = StreamRegistrationInvocation::Local(invocation_id).qualify(
                            environment_id,
                            producer,
                            producer_fingerprint,
                        );
                        index.apply_session_attribution(&session, None)?;
                        if remaining_inline_result_bytes.is_some() {
                            index.index_result(
                                session.clone(),
                                oplog_index,
                                ResultEvidence::Returned {
                                    invocation_id,
                                    method_name,
                                    component_revision,
                                    result,
                                },
                            )?;
                        } else if index
                            .invocation_results
                            .insert(session.clone(), IndexedResult::unloaded(oplog_index))
                            .is_some()
                        {
                            return Err(StreamStoreError::CorruptHistory(
                                "invocation returned more than once".into(),
                            ));
                        }
                        index.apply_returned_bindings(&session, &value.stream_bindings)?;
                    }
                    OplogEntry::StreamRegistered {
                        entity_parent_start_index,
                        record,
                        ..
                    } => {
                        let record =
                            download_history_record(oplog, producer, oplog_index, record).await?;
                        if matches!(
                            &record.coordinate,
                            StreamRegistrationRecordCoordinate::Nested { .. }
                        ) {
                            pending_nested_registrations.push((
                                oplog_index,
                                entity_parent_start_index,
                                record,
                            ));
                        } else {
                            if !pending_nested_registrations.is_empty() {
                                return Err(StreamStoreError::CorruptHistory(
                                    "nested registration batch is missing its enclosing item"
                                        .to_string(),
                                ));
                            }
                            index.apply_registration(
                                oplog_index,
                                entity_parent_start_index,
                                record,
                                environment_id,
                                producer,
                                producer_fingerprint,
                            )?;
                        }
                    }
                    OplogEntry::StreamItems {
                        entity_parent_start_index,
                        record,
                        ..
                    } => {
                        let record =
                            download_history_record(oplog, producer, oplog_index, record).await?;
                        index.apply_item_batch(
                            oplog_index,
                            entity_parent_start_index,
                            std::mem::take(&mut pending_nested_registrations),
                            record,
                            environment_id,
                            producer,
                            producer_fingerprint,
                            lineage
                                .cuts()
                                .iter()
                                .rev()
                                .find_map(|(marker, cut)| cut.revert.is_some().then_some(*marker))
                                .unwrap_or(OplogIndex::NONE),
                        )?;
                    }
                    OplogEntry::StreamTerminal {
                        entity_parent_start_index,
                        record,
                        ..
                    } => {
                        if !pending_nested_registrations.is_empty() {
                            return Err(StreamStoreError::CorruptHistory(
                                "nested registration batch is missing its enclosing item"
                                    .to_string(),
                            ));
                        }
                        let record =
                            download_history_record(oplog, producer, oplog_index, record).await?;
                        index.apply_terminal(
                            oplog_index,
                            entity_parent_start_index,
                            record,
                            producer_fingerprint,
                        )?;
                    }
                    OplogEntry::StreamSession {
                        entity_parent_start_index,
                        record: payload,
                        ..
                    } => {
                        if !pending_nested_registrations.is_empty() {
                            return Err(StreamStoreError::CorruptHistory(
                                "nested registration batch is missing its enclosing item"
                                    .to_string(),
                            ));
                        }
                        let record =
                            download_history_record(oplog, producer, oplog_index, payload.clone())
                                .await?;
                        if let FoldPurpose::Deletion(dependencies) = &mut purpose {
                            dependencies.record(&owner, producer_fingerprint, &record)?;
                        }
                        if let Some(original_index) = record.reobserves() {
                            retention.check_agent_from(producer, original_index)?;
                            let (last, original) = session_records
                                .get(&original_index)
                                .filter(|_| original_index < oplog_index)
                                .ok_or_else(|| {
                                    StreamStoreError::CorruptHistory(
                                        "consumer re-observation does not reference an earlier session record".into(),
                                    )
                                })?;
                            let original = original.clone();
                            if *last == oplog_index {
                                session_records.remove(&original_index);
                            }
                            let original =
                                download_history_record(oplog, producer, original_index, original)
                                    .await?;
                            if !record.has_supported_format()
                                || !record.matches_reobserved(&original)
                            {
                                return Err(StreamStoreError::CorruptHistory(format!(
                                    "consumer re-observation at {oplog_index} differs from original at {original_index}"
                                )));
                            }
                        }
                        if lineage.resets_control(oplog_index, &record) {
                            continue;
                        }
                        if let StreamSessionRecord::ForkCut(record) = &record {
                            let expected = lineage
                                .cuts()
                                .iter()
                                .find(|(index, _)| *index == oplog_index)
                                .map(|(_, record)| record);
                            if expected != Some(record) {
                                return Err(StreamStoreError::CorruptHistory(
                                    "fork marker differs from the validated lineage".into(),
                                ));
                            }
                            let retained_items = index.resolve_fork_prefix(record)?;
                            let changes = index.apply_fork_cut(record, retained_items)?;
                            index
                                .applied_fork_cuts
                                .insert(oplog_index, Arc::new(changes.changed_streams));
                            continue;
                        }
                        index.apply_session_references(
                            entity_parent_start_index,
                            &record,
                            environment_id,
                            producer,
                            producer_fingerprint,
                        )?;
                        if let StreamSessionRecord::RemoteResult(remote) = &record {
                            let key = remote.session_key.qualify(
                                environment_id,
                                producer,
                                producer_fingerprint,
                            );
                            if remaining_inline_result_bytes.is_some() {
                                index.index_result(
                                    key,
                                    oplog_index,
                                    ResultEvidence::Remote(payload),
                                )?;
                            } else {
                                index
                                    .invocation_results
                                    .entry(key)
                                    .or_insert_with(|| IndexedResult::unloaded(oplog_index));
                            }
                        }
                        if let StreamSessionRecord::ExternalProducerState(value) = &record {
                            index.apply_external_producer_state(value);
                        }
                        index.apply_deletion_record(
                            &record,
                            environment_id,
                            producer,
                            producer_fingerprint,
                        )?;
                        index.apply_attachment_record(
                            &record,
                            environment_id,
                            producer,
                            producer_fingerprint,
                        )?;
                        if let StreamSessionRecord::Finished(record) = &record {
                            index.apply_finished(
                                record,
                                environment_id,
                                producer,
                                producer_fingerprint,
                            )?;
                        }
                    }
                    _ => {
                        if !pending_nested_registrations.is_empty() {
                            return Err(StreamStoreError::CorruptHistory(
                                "nested registration batch is missing its enclosing item"
                                    .to_string(),
                            ));
                        }
                    }
                }
            }
        }
        if !pending_nested_registrations.is_empty() {
            return Err(StreamStoreError::CorruptHistory(
                "nested registration batch is missing its enclosing item".to_string(),
            ));
        }

        index.fork_lineage = lineage;
        Ok(index)
    }

    fn from_index(
        oplog: Arc<dyn Oplog>,
        environment_id: EnvironmentId,
        producer: AgentId,
        producer_fingerprint: AgentFingerprint,
        live_join_capacity: usize,
        commit: DurableStreamCommit,
        mut index: ProducerStreamIndex,
    ) -> Result<Arc<Self>, StreamStoreError> {
        let mut buses = BTreeMap::new();
        for (stream_id, stream) in &index.streams {
            let bus = Arc::new(DurableLiveStreamBus::from_committed_high_water(
                live_join_capacity,
                stream.last_offset,
            )?);
            buses.insert(*stream_id, bus);
        }

        let open_stream_count = index.open_streams;
        let reconcilable_attachment_count =
            if index.loaded_metadata.contains(&ProducerMetadataKey::Global) {
                index.active_attachment_count
            } else {
                index
                    .attachments
                    .values()
                    .filter(|attachment| {
                        !matches!(
                            attachment.state,
                            IndexedStreamAttachmentState::Finalized { .. }
                        )
                    })
                    .count() as u64
            };
        crate::metrics::durable_stream::add_open_streams(open_stream_count);
        if !index.streams.is_empty() {
            tracing::debug!(
                recovered_streams = index.streams.len(),
                recovered_open_streams = open_stream_count,
                "Durable stream producer index recovered"
            );
        }
        let producer_generation = index
            .fork_lineage
            .cuts()
            .iter()
            .rev()
            .find_map(|(marker, cut)| cut.revert.is_some().then_some(*marker))
            .unwrap_or(OplogIndex::NONE);
        let fork_lineage = Arc::new(std::mem::take(&mut index.fork_lineage));
        let applied_fork_cuts = std::mem::take(&mut index.applied_fork_cuts);
        Ok(Arc::new_cyclic(|self_weak| Self {
            self_weak: self_weak.clone(),
            oplog,
            fork_lineage,
            applied_fork_cuts,
            commit,
            published_horizon: std::sync::OnceLock::new(),
            input_wake: std::sync::OnceLock::new(),
            worker_tasks: std::sync::OnceLock::new(),
            control_metadata_provider: std::sync::OnceLock::new(),
            environment_id,
            producer,
            producer_fingerprint,
            producer_generation,
            index: Mutex::new(index),
            poisoned: AtomicBool::new(false),
            refused_by: std::sync::OnceLock::new(),
            retirement: CancellationToken::new(),
            durable_activity: ActivityGate::new(),
            mutations: mutation::MutationQueue::new(),
            publication_gate: Arc::new(Mutex::new(())),
            owned_operations: Arc::new(Semaphore::new(16)),
            owned_operation_bytes: Arc::new(Semaphore::new(256 * 1024 * 1024)),
            lifecycle_operations: Arc::new(Semaphore::new(16)),
            lifecycle_operation_bytes: Arc::new(Semaphore::new(256 * 1024 * 1024)),
            buses: RwLock::new(buses),
            terminal_dispatcher_started: AtomicBool::new(false),
            terminal_progress: Arc::new(Notify::new()),
            committed_retention: std::sync::Mutex::new(CommittedEventRetention::default()),
            source_cancellations: RwLock::new(HashMap::new()),
            next_source_cancellation_id: AtomicU64::new(1),
            reconciliation_cursor: AtomicUsize::new(0),
            reconcilable_attachment_count: AtomicU64::new(reconcilable_attachment_count),
            open_stream_count: AtomicUsize::new(open_stream_count),
            live_join_capacity,
            session_records_changed: Notify::new(),
            session_locks: std::sync::Mutex::new(HashMap::new()),
            connections: std::sync::Mutex::new(HashMap::new()),
        }))
    }

    fn record_registered_streams(&self, count: usize) {
        self.open_stream_count.fetch_add(count, Ordering::Relaxed);
        crate::metrics::durable_stream::add_open_streams(count);
        for _ in 0..count {
            crate::metrics::durable_stream::record_lifecycle("registered");
        }
    }

    fn record_terminal_streams(&self, count: usize) {
        self.open_stream_count.fetch_sub(count, Ordering::Relaxed);
        crate::metrics::durable_stream::remove_open_streams(count);
        for _ in 0..count {
            crate::metrics::durable_stream::record_lifecycle("terminal");
        }
    }

    /// Returns the environment containing the producer journal.
    pub fn environment_id(&self) -> EnvironmentId {
        self.environment_id
    }

    /// Returns the agent whose oplog owns these streams.
    pub fn agent_id(&self) -> &AgentId {
        &self.producer
    }

    /// Returns the durable producer identity that fences recreated agents.
    pub fn fingerprint(&self) -> AgentFingerprint {
        self.producer_fingerprint
    }

    pub(crate) fn generation(&self) -> OplogIndex {
        self.producer_generation
    }
}

impl Drop for DurableStreamStore {
    fn drop(&mut self) {
        self.terminal_progress.notify_one();
        crate::metrics::durable_stream::remove_open_streams(
            self.open_stream_count.load(Ordering::Relaxed),
        );
    }
}

#[async_trait]
/// Reads committed producer history without relying on a resident live subscription.
pub trait StreamSegmentSource: Send + Sync {
    /// Reads committed events after `after`, optionally stopping at `through`.
    async fn read_segment(
        &self,
        handle: &DurableStreamHandle,
        after: Option<StreamOffset>,
        through: Option<StreamOffset>,
    ) -> Result<Vec<CommittedProducerStreamEvent>, StreamStoreError>;
}

#[async_trait]
/// Reads producer history while validating a durable attachment.
pub trait AttachedStreamSegmentSource: Send + Sync {
    /// Counts committed producer events not yet represented in the consumer journal.
    async fn journal_lag_events(
        &self,
        handle: &DurableStreamHandle,
        after: Option<StreamOffset>,
    ) -> Result<usize, StreamStoreError>;

    /// Reads currently available committed events under an active attachment.
    async fn read_attached_segment(
        &self,
        attachment: &StreamAttachmentKey,
        handle: &DurableStreamHandle,
        now_millis: u64,
        after: Option<StreamOffset>,
        through: Option<StreamOffset>,
    ) -> Result<Vec<CommittedProducerStreamEvent>, StreamStoreError>;

    /// Waits for committed history beyond `after` while the attachment remains valid.
    async fn wait_for_attached_segment(
        &self,
        attachment: &StreamAttachmentKey,
        handle: &DurableStreamHandle,
        now_millis: u64,
        after: Option<StreamOffset>,
    ) -> Result<Vec<CommittedProducerStreamEvent>, StreamStoreError>;
}

#[async_trait]
/// Durable lifecycle operations for producer-to-consumer history dependencies.
pub trait StreamAttachmentControl: Send + Sync {
    /// Records an attachment before the consumer begins depending on producer history.
    async fn prepare_attachment(
        &self,
        key: StreamAttachmentKey,
        now_millis: u64,
    ) -> Result<ProducerWriteOutcome<StreamAttachmentView>, StreamStoreError>;

    /// Makes a prepared attachment active until it is explicitly finalized or superseded.
    async fn activate_attachment(
        &self,
        key: StreamAttachmentKey,
        now_millis: u64,
    ) -> Result<ProducerWriteOutcome<StreamAttachmentView>, StreamStoreError>;

    /// Finalizes a transport attachment without cancelling the stream itself.
    async fn detach_attachment(
        &self,
        key: &StreamAttachmentKey,
    ) -> Result<StreamAttachmentView, StreamStoreError>;

    /// Durably removes the consumer's remaining dependency on producer history.
    async fn finalize_attachment(
        &self,
        key: StreamAttachmentKey,
        reason: StreamAttachmentFinalizationReason,
        now_millis: u64,
    ) -> Result<ProducerWriteOutcome<StreamAttachmentView>, StreamStoreError>;

    #[cfg(test)]
    async fn inspect_attachments(&self) -> Vec<StreamAttachmentView>;
}

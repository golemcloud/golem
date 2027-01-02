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

use golem_common::model::InvocationId;

use super::*;
use crate::durable_host::durable_stream::{
    CommittedProducerStreamEventPayload, DurableStreamStore, ExternalAppendOutcome,
    ExternalProducer, SessionError, StreamHandleReadResult, StreamStoreError, StreamWriteAdmission,
};
use golem_common::model::AgentFingerprint;
use golem_common::model::IdempotencyKey;
use golem_common::model::ScheduledAction;
use golem_common::model::durable_stream::{
    DURABLE_STREAM_FORMAT_VERSION, DurableStreamHandle, DurableStreamReadRequest,
    ExternalProducerId, PersistedInvocationTarget, StreamHandleReadRequest, StreamId,
    StreamItemsPayload, StreamOffset, StreamRegistrationInvocation, StreamSessionExpiredRecord,
    StreamSessionExpiryPolicy, StreamSessionExpiryRefreshedRecord, StreamSessionKey,
    StreamTerminal, StreamTerminalAuthor,
};
use golem_common::model::invocation_session_public::validate_durable_stream_session_id;
use golem_common::schema::{
    AgentMethodSchema, FieldSource, NamedFieldType, OutputSchema, SchemaGraph, SchemaType,
    SchemaValue, TypedSchemaValue,
};
use golem_schema::proto::golem::schema::{SchemaValue as ProtoValue, result_value, schema_value};
use golem_schema::schema::fingerprint::schema_fingerprint_v1;
use golem_schema::schema::validation::{ValueError, validate_value};
use prost::Message;

/// Domain result of creating or replay-attaching a stream session.
pub struct CreateStreamSessionResult {
    pub session: String,
    pub replayed: bool,
    pub component_revision: Option<ComponentRevision>,
    pub invocation_key: InvocationId,
    pub expiry_policy: StreamSessionExpiryPolicy,
    pub expiry_deadline_millis: Option<u64>,
}

pub struct StreamSessionCreationAdmission {
    _guard: OwnedMutexGuard<()>,
    public_session_id: String,
    pub(super) route_scope: String,
    invocation_key: InvocationId,
    expiry_policy: StreamSessionExpiryPolicy,
    expiry_deadline_millis: Option<u64>,
}

#[derive(Clone)]
struct PublicStreamSessionBinding {
    route_scope: String,
    invocation_key: InvocationId,
    expiry_policy: StreamSessionExpiryPolicy,
    expiry_deadline_millis: Option<u64>,
}

enum StreamSessionExpiryTransition {
    Stale,
    Early,
    Applied,
    AlreadyApplied,
}

impl StreamSessionCreationAdmission {
    pub fn invocation_key(&self) -> &InvocationId {
        &self.invocation_key
    }
}

/// Domain request for reading one invocation stream slot.
pub struct ReadStreamSlotRequest {
    /// The public session. Every admission requires it except [`StreamSlotReadAdmission::Invocation`],
    /// which has none.
    pub session: Option<String>,
    pub route_scope: String,
    pub slot: String,
    pub from_offset: Option<StreamOffset>,
    pub max_items: u32,
    pub max_bytes: u64,
    pub wait_millis: u64,
    pub expected_method: String,
    pub admission: StreamSlotReadAdmission,
    /// Whether a continuation at the end of a closed slot whose stream did not fail also waits
    /// for the invocation to end, and returns [`ReadStreamSlotResult::value_parts`]. A read that
    /// returns items then returns no terminal, outcome or value parts.
    pub await_outcome: bool,
}

pub enum StreamSlotReadAdmission {
    /// A read that refreshes the session's sliding expiry. It reads only the session whose
    /// invocation is the given one, the invocation that the caller decided on.
    TouchingOriginGet(InvocationId),
    Head,
    WaitReady(Option<InvocationId>),
    Continuation(InvocationId),
    /// A read of the stream session of the given invocation, for a caller that has no public
    /// session. It reads the invocation's committed items from the oplog and the stream index,
    /// and it neither checks nor changes a public session: the items of an invocation whose
    /// public session expired stay readable, marked cancelled.
    Invocation(InvocationId),
}

/// One domain item returned by a stream-slot read.
pub struct StreamSlotItem {
    pub offset: StreamOffset,
    pub content: StreamSlotItemContent,
}

/// Encoding selected by the slot's pinned element schema.
pub enum StreamSlotItemContent {
    Value(Vec<u8>),
    PackedU8(Vec<u8>),
}

/// Domain result of reading one invocation stream slot.
pub struct ReadStreamSlotResult {
    pub items: Vec<StreamSlotItem>,
    pub next_offset: Option<StreamOffset>,
    pub closed: bool,
    pub cancelled: bool,
    pub element_schema: Option<SchemaGraph>,
    pub queued: bool,
    pub content_type: &'static str,
    pub up_to_date: bool,
    pub head_offset: Option<StreamOffset>,
    pub stream_identity: String,
    pub slots: Vec<String>,
    pub tombstoned: bool,
    pub writable: bool,
    pub fork: Option<golem_api_grpc::proto::golem::workerexecutor::v1::ForkStreamSlotSuccess>,
    pub invocation_key: InvocationId,
    pub expiry_policy: StreamSessionExpiryPolicy,
    pub expiry_deadline_millis: Option<u64>,
    pub agent_fingerprint: AgentFingerprint,
    /// The slot's stream; `None` for a value slot and before the session started.
    pub stream_id: Option<StreamId>,
    /// The terminal recorded by the slot's stream once it closed; `None` in a read with items.
    pub terminal: Option<StreamTerminal>,
    /// The outcome of the session's invocation, once it ended. A recorded success is `Ok`,
    /// also when background work failed after it, because the result stands.
    pub outcome: Option<Result<(), WorkerExecutorError>>,
    /// The fields of the result record that contain no stream, when the read awaited the outcome,
    /// the invocation completed and the read returns no items.
    pub value_parts: Option<TypedSchemaValue>,
}

/// Domain target for cancelling a session or tombstoning one export slot.
pub struct ExportStreamControlRequest {
    pub session: String,
    pub route_scope: String,
    /// The slot to tombstone. Without one, the control cancels the session.
    pub slot: Option<ExportSlotDelete>,
    pub expected_method: String,
    /// The caller of the route request, recorded as the requester of a cancel that withdraws
    /// the session's queued invocation.
    pub requester: Caller,
}

/// The delete of one export slot, with what the caller's access decision named.
pub struct ExportSlotDelete {
    pub name: String,
    /// The invocation that the decision named. The delete changes nothing when the session names
    /// another invocation.
    pub decided_invocation: InvocationId,
    /// Whether the decision took the slot for an input. The delete changes nothing when the
    /// invocation's pinned schema gives the slot the other direction.
    pub decided_writable: bool,
}

/// Stable outcome of an export stream control operation.
pub enum ExportStreamControlResult {
    Applied,
    NotFound,
    Gone,
}

/// Domain payload accepted by an input stream slot.
pub enum AppendStreamSlotPayload {
    Values(Vec<Vec<u8>>),
    PackedU8(Vec<u8>),
}

/// Client producer coordinates for idempotent external appends.
pub struct StreamSlotProducer {
    pub id: String,
    pub epoch: u64,
    pub sequence: u64,
}

/// Domain request for appending to one input stream slot.
pub struct AppendToStreamSlotRequest {
    pub session: String,
    pub route_scope: String,
    pub slot: String,
    pub payload: Option<AppendStreamSlotPayload>,
    pub close: bool,
    pub producer: Option<StreamSlotProducer>,
    pub stream_sequence: Option<String>,
    pub expected_invocation_key: Option<InvocationId>,
    pub expected_agent_fingerprint: Option<golem_common::model::AgentFingerprint>,
    pub expected_method: String,
}

/// Domain outcome of an input stream-slot append.
pub enum AppendStreamSlotOutcome {
    Accepted(StreamOffset),
    StreamSequenceConflict,
    Duplicate {
        offset: StreamOffset,
        highest_sequence: Option<u64>,
    },
    EpochFenced(u64),
    SequenceGap {
        expected: u64,
        received: u64,
    },
    Closed,
    NotFound,
    Gone,
    ReadOnly,
}

pub struct AppendToStreamSlotResult {
    pub outcome: AppendStreamSlotOutcome,
    pub invocation_key: Option<InvocationId>,
    pub expiry_policy: Option<StreamSessionExpiryPolicy>,
    pub expiry_deadline_millis: Option<u64>,
    pub stream_head_offset: Option<StreamOffset>,
    pub stream_closed: Option<bool>,
}

impl AppendToStreamSlotResult {
    fn not_found() -> Self {
        Self {
            outcome: AppendStreamSlotOutcome::NotFound,
            invocation_key: None,
            expiry_policy: None,
            expiry_deadline_millis: None,
            stream_head_offset: None,
            stream_closed: None,
        }
    }
}

struct Slot {
    session: StreamSessionKey,
    name: String,
    slots: Vec<String>,
    graph: SchemaGraph,
    writable: bool,
    bytes: bool,
    source: SlotSource,
    queued: bool,
    /// The recorded result record that holds the slot's stream in one of its fields.
    result_record: Option<ResultRecord>,
}

struct ResultRecord {
    fields: Vec<NamedFieldType>,
    encoded: Vec<u8>,
}

impl ResultRecord {
    /// The record without its fields that contain a stream; `None` when no field is left.
    fn value_parts(
        self,
        graph: &SchemaGraph,
    ) -> Result<Option<TypedSchemaValue>, WorkerExecutorError> {
        let Some(schema_value::Value::RecordValue(record)) = ProtoValue::decode(&*self.encoded)
            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
            .value
        else {
            return Err(WorkerExecutorError::runtime(
                "persisted result value is not a record",
            ));
        };
        if record.fields.len() != self.fields.len() {
            return Err(WorkerExecutorError::runtime(
                "persisted result record does not match its schema",
            ));
        }
        let mut types = Vec::new();
        let mut values = Vec::new();
        for (field, value) in self.fields.into_iter().zip(record.fields) {
            if !golem_common::schema::agent::contains_stream_in_graph(graph, &field.body) {
                types.push(field);
                values.push(value.try_into().map_err(WorkerExecutorError::runtime)?);
            }
        }
        Ok((!types.is_empty()).then(|| {
            TypedSchemaValue::new(
                SchemaGraph {
                    defs: graph.defs.clone(),
                    root: SchemaType::record(types),
                },
                SchemaValue::Record { fields: values },
            )
        }))
    }
}

pub(crate) struct ExportForkSlot {
    pub(crate) handle: Option<DurableStreamHandle>,
    pub(crate) expiry_policy: StreamSessionExpiryPolicy,
    pub(crate) writable: bool,
    pub(crate) bytes: bool,
    pub(crate) tombstoned: bool,
    pub(crate) graph: SchemaGraph,
    pub(crate) snapshot: Option<crate::durable_host::durable_stream::ExportForkStreamSnapshot>,
}

enum SlotSource {
    Stream(DurableStreamHandle),
    Value {
        encoded: Vec<u8>,
        offset: StreamOffset,
    },
    Pending {
        finished: bool,
        cancelled: bool,
    },
    /// A deleted slot. A stream slot keeps its handle, so a read reports the terminal its stream
    /// recorded.
    Tombstoned(Option<DurableStreamHandle>),
}

#[derive(Debug, PartialEq)]
struct SlotSchema {
    element: SchemaType,
    path: SlotPath,
    writable: bool,
    is_stream: bool,
}

/// Where a slot's value is in the persisted input or result value.
#[derive(Debug, PartialEq)]
enum SlotPath {
    /// The whole value.
    Whole,
    /// A field of the record value.
    Field(usize),
    /// The `ok` case of the result value. An `err` case has no stream.
    Ok,
}

fn append_error(error: StreamStoreError) -> WorkerExecutorError {
    match error {
        StreamStoreError::InvalidValueBatch
        | StreamStoreError::ItemTooLarge
        | StreamStoreError::InvalidPackedU8Batch
        | StreamStoreError::InvalidHandle
        | StreamStoreError::UnknownStream(_) => {
            WorkerExecutorError::invalid_request(error.to_string())
        }
        // A refused write keeps its type, so the caller is sent to the shard's new owner.
        error => error.into_worker_executor_error(WorkerExecutorError::runtime),
    }
}

impl SlotSchema {
    /// Looks up a canonical input or output slot in the method's pinned schema.
    fn lookup(
        graph: &SchemaGraph,
        method: &AgentMethodSchema,
        name: &str,
    ) -> Result<Option<Self>, WorkerExecutorError> {
        let resolve = |ty| {
            graph
                .resolve_ref(ty)
                .map_err(|error| WorkerExecutorError::runtime(error.to_string()))
        };
        for (index, field) in method
            .input_schema
            .fields()
            .iter()
            .filter(|field| matches!(field.source, FieldSource::UserSupplied))
            .enumerate()
        {
            if field.name == name
                && let SchemaType::Stream {
                    inner: Some(element),
                    ..
                } = resolve(&field.schema)?
            {
                return Ok(Some(Self {
                    element: (**element).clone(),
                    path: SlotPath::Field(index),
                    writable: true,
                    is_stream: true,
                }));
            }
        }
        let OutputSchema::Single(output) = &method.output_schema else {
            return Ok(None);
        };
        match resolve(output)? {
            SchemaType::Stream {
                inner: Some(element),
                ..
            } if name == "$result" => Ok(Some(Self {
                element: (**element).clone(),
                path: SlotPath::Whole,
                writable: false,
                is_stream: true,
            })),
            SchemaType::Result { spec, .. }
                if name == "$result"
                    && let Some(ok) = spec.ok.as_deref()
                    && let SchemaType::Stream {
                        inner: Some(element),
                        ..
                    } = resolve(ok)? =>
            {
                Ok(Some(Self {
                    element: (**element).clone(),
                    path: SlotPath::Ok,
                    writable: false,
                    is_stream: true,
                }))
            }
            SchemaType::Record { fields, .. } => {
                if let Some((index, field)) = fields
                    .iter()
                    .enumerate()
                    .find(|(_, field)| field.name == name)
                    && let SchemaType::Stream {
                        inner: Some(element),
                        ..
                    } = resolve(&field.body)?
                {
                    return Ok(Some(Self {
                        element: (**element).clone(),
                        path: SlotPath::Field(index),
                        writable: false,
                        is_stream: true,
                    }));
                }
                if name == "$result"
                    && !golem_common::schema::agent::contains_stream_in_graph(graph, output)
                {
                    Ok(Some(Self {
                        element: (**output).clone(),
                        path: SlotPath::Whole,
                        writable: false,
                        is_stream: false,
                    }))
                } else {
                    Ok(None)
                }
            }
            _ if name == "$result"
                && !golem_common::schema::agent::contains_stream_in_graph(graph, output) =>
            {
                Ok(Some(Self {
                    element: (**output).clone(),
                    path: SlotPath::Whole,
                    writable: false,
                    is_stream: false,
                }))
            }
            _ => Ok(None),
        }
    }

    /// Extracts this slot's canonical durable handle from a persisted value, or `None` when the
    /// value is the `err` case of a result whose `ok` case is the slot's stream.
    fn extract_handle(
        &self,
        encoded: &[u8],
        handles: &[DurableStreamHandle],
    ) -> Result<Option<DurableStreamHandle>, WorkerExecutorError> {
        let mut value = ProtoValue::decode(encoded)
            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
        match self.path {
            SlotPath::Whole => {}
            SlotPath::Field(index) => {
                let Some(schema_value::Value::RecordValue(record)) = value.value else {
                    return Err(WorkerExecutorError::runtime(
                        "persisted slot value is not a record",
                    ));
                };
                value = record.fields.get(index).cloned().ok_or_else(|| {
                    WorkerExecutorError::runtime("persisted slot field is missing")
                })?;
            }
            SlotPath::Ok => {
                let Some(schema_value::Value::ResultValue(result)) = value.value else {
                    return Err(WorkerExecutorError::runtime(
                        "persisted slot value is not a result",
                    ));
                };
                match result.result {
                    Some(result_value::Result::Ok(ok)) => value = *ok,
                    Some(result_value::Result::Err(_) | result_value::Result::ErrUnit(_)) => {
                        return Ok(None);
                    }
                    _ => {
                        return Err(WorkerExecutorError::runtime(
                            "persisted slot result has no stream",
                        ));
                    }
                }
            }
        }
        let Some(schema_value::Value::StreamReference(reference)) = value.value else {
            return Err(WorkerExecutorError::runtime(
                "persisted slot is not a stream reference",
            ));
        };
        usize::try_from(reference.stream_id)
            .ok()
            .and_then(|index| handles.get(index))
            .cloned()
            .map(Some)
            .ok_or_else(|| WorkerExecutorError::runtime("persisted slot has no durable handle"))
    }
}

impl<Ctx: WorkerCtx> Worker<Ctx> {
    async fn stream_session_content_key(
        &self,
        invocation_key: &InvocationId,
    ) -> Result<InvocationId, WorkerExecutorError> {
        Ok(self
            .durable_stream_session_status(invocation_key)
            .await?
            .and_then(|status| status.export_source_invocation)
            .map_or(*invocation_key, |source| source.idempotency_key))
    }

    async fn commit_stream_session_expiry_owned(
        self: &Arc<Self>,
        owner: &Arc<DurableStreamStore>,
        admission: &Arc<StreamWriteAdmission>,
        public_session_id: String,
        invocation_key: InvocationId,
        expected_deadline_millis: u64,
        expired_at_millis: u64,
    ) -> Result<(), AdmittedTouchError> {
        let content_key = self.stream_session_content_key(&invocation_key).await?;
        let prepared = self.prepared_stream_session(&content_key).await?;
        let session_reference = StreamRegistrationInvocation::Local(content_key);
        let streams = StreamSession::open(
            owner.clone(),
            self.oplog.clone(),
            session_reference.clone(),
            prepared
                .iter()
                .flat_map(|prepared| prepared.stream_mappings.iter().cloned()),
        )
        .await
        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
        let metadata = streams
            .current_control_metadata()
            .await
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
        let epoch = streams
            .authoritative_attachment_state()
            .await
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?
            .epoch;
        let mut records = metadata
            .cancellation_records(epoch, &session_reference)
            .map_err(WorkerExecutorError::runtime)?
            .unwrap_or_default();
        records.insert(
            0,
            StreamSessionRecord::Expired(StreamSessionExpiredRecord {
                format_version: DURABLE_STREAM_FORMAT_VERSION,
                route_scope: self
                    .durable_stream_session_status(&invocation_key)
                    .await?
                    .and_then(|status| status.route_scope)
                    .ok_or_else(|| {
                        WorkerExecutorError::runtime("expiring session has no route scope")
                    })?,
                session_key: invocation_key,
                public_session_id,
                expected_deadline_millis,
                expired_at_millis,
            }),
        );
        admission
            .submit(move |owner, context| async move {
                owner
                    .append_session_records_owned(&context, None, records)
                    .await?;
                Ok::<_, AdmittedTouchError>(())
            })
            .await
    }

    pub(crate) async fn schedule_stream_session_expiry(
        &self,
        public_session_id: String,
        session_key: InvocationId,
        deadline_millis: Option<u64>,
    ) -> Result<(), WorkerExecutorError> {
        let Some(deadline_millis) = deadline_millis else {
            return Ok(());
        };
        let deadline = i64::try_from(deadline_millis)
            .ok()
            .and_then(|v| jiff::Timestamp::from_millisecond(v).ok())
            .ok_or_else(|| WorkerExecutorError::invalid_request("stream expiry is out of range"))?;
        self.deps
            .scheduler_service()
            .schedule(
                deadline,
                ScheduledAction::ExpireDurableStreamSession {
                    owned_agent_id: self.owned_agent_id.clone(),
                    target_agent_fingerprint: self.initial_worker_metadata.fingerprint,
                    public_session_id,
                    session_key,
                    expected_deadline_millis: deadline_millis,
                },
            )
            .await;
        Ok(())
    }

    /// The invocation ID of a public session: its route scope and session ID, with the method,
    /// this agent and its fingerprint. Resolution derives it again, so nothing outside the
    /// agent's oplog maps a session ID to its invocation.
    fn public_stream_session_key(
        &self,
        route_scope: &str,
        public_session_id: &str,
        operation: &str,
    ) -> InvocationId {
        golem_common::model::invocation_id::InvocationRequestKey::RouteSession {
            scope: route_scope.to_owned(),
            key: IdempotencyKey::new(public_session_id.to_owned()),
        }
        .finalize(
            self.agent_id(),
            self.initial_worker_metadata.fingerprint,
            operation,
        )
        .id()
    }

    /// The status of the session with this invocation ID, when it is the public session
    /// `public_session_id` of `route_scope`.
    async fn public_stream_session_status(
        &self,
        route_scope: &str,
        public_session_id: &str,
        invocation_key: &InvocationId,
    ) -> Result<Option<golem_common::model::DurableStreamSessionStatus>, WorkerExecutorError> {
        golem_common::model::durable_stream::validate_durable_stream_route_scope(route_scope)
            .map_err(WorkerExecutorError::invalid_request)?;
        Ok(self
            .durable_stream_session_status(invocation_key)
            .await?
            .filter(|status| {
                status.public_session_id.as_deref() == Some(public_session_id)
                    && status.route_scope.as_deref() == Some(route_scope)
            }))
    }

    /// The live binding of the session with this invocation ID; `None` when it is missing or
    /// expired.
    async fn public_stream_session_binding_by_key(
        &self,
        route_scope: &str,
        public_session_id: &str,
        invocation_key: InvocationId,
    ) -> Result<Option<PublicStreamSessionBinding>, WorkerExecutorError> {
        Ok(self
            .public_stream_session_status(route_scope, public_session_id, &invocation_key)
            .await?
            .filter(|status| !status.expired)
            .map(|status| PublicStreamSessionBinding {
                route_scope: route_scope.to_owned(),
                invocation_key,
                expiry_policy: status.expiry_policy,
                expiry_deadline_millis: status.expiry_deadline_millis,
            }))
    }

    async fn expire_stream_session_transition(
        self: &Arc<Self>,
        public_session_id: String,
        invocation_key: InvocationId,
        expected_deadline_millis: u64,
    ) -> Result<StreamSessionExpiryTransition, WorkerExecutorError> {
        let Some(route_scope) = self
            .durable_stream_session_status(&invocation_key)
            .await?
            .and_then(|status| status.route_scope)
        else {
            return Ok(StreamSessionExpiryTransition::Stale);
        };
        let producer = self.durable_stream_producer().await?;
        let content_key = self.stream_session_content_key(&invocation_key).await?;
        let session_key =
            producer.qualify_session(&StreamRegistrationInvocation::Local(content_key));
        let worker = self.clone();
        let transition = producer
            .run_admitted(None, 0, true, move |owner, admission| async move {
                let lock = owner.session_lock(&session_key);
                let _guard = lock.lock_owned().await;
                let Some(status) = worker
                    .public_stream_session_status(&route_scope, &public_session_id, &invocation_key)
                    .await?
                else {
                    return Ok::<_, AdmittedTouchError>(StreamSessionExpiryTransition::Stale);
                };
                if status.expired {
                    return Ok(StreamSessionExpiryTransition::AlreadyApplied);
                }
                if status.expiry_deadline_millis != Some(expected_deadline_millis) {
                    return Ok(StreamSessionExpiryTransition::Stale);
                }
                let now_millis = Timestamp::now_utc().to_millis();
                if now_millis < expected_deadline_millis {
                    return Ok(StreamSessionExpiryTransition::Early);
                }
                worker
                    .commit_stream_session_expiry_owned(
                        &owner,
                        &admission,
                        public_session_id,
                        invocation_key,
                        expected_deadline_millis,
                        now_millis,
                    )
                    .await?;
                Ok(StreamSessionExpiryTransition::Applied)
            })
            .await
            .map_err(|AdmittedTouchError(error)| error)?;
        Ok(transition)
    }

    pub async fn deliver_stream_session_expiry(
        self: &Arc<Self>,
        public_session_id: String,
        invocation_key: InvocationId,
        expected_deadline_millis: u64,
    ) -> Result<(), WorkerExecutorError> {
        let transition = self
            .expire_stream_session_transition(
                public_session_id.clone(),
                invocation_key,
                expected_deadline_millis,
            )
            .await?;
        if matches!(transition, StreamSessionExpiryTransition::Early) {
            self.schedule_stream_session_expiry(
                public_session_id,
                invocation_key,
                Some(expected_deadline_millis),
            )
            .await?;
            return Ok(());
        }
        let recover = if matches!(transition, StreamSessionExpiryTransition::Stale) {
            self.durable_stream_session_status(&invocation_key)
                .await?
                .is_some_and(|status| status.expired)
        } else {
            true
        };
        if recover {
            let producer = self.durable_stream_producer().await?;
            let content_key = self.stream_session_content_key(&invocation_key).await?;
            let session_key =
                producer.qualify_session(&StreamRegistrationInvocation::Local(content_key));
            self.recover_durable_stream_topologies(true, Some(&session_key))
                .await?;
        }
        Ok(())
    }

    async fn expire_public_stream_session_if_due(
        self: &Arc<Self>,
        route_scope: &str,
        public_session_id: &str,
        operation: &str,
    ) -> Result<(), WorkerExecutorError> {
        let invocation_key =
            self.public_stream_session_key(route_scope, public_session_id, operation);
        let Some(PublicStreamSessionBinding {
            expiry_deadline_millis: Some(deadline),
            ..
        }) = self
            .public_stream_session_binding_by_key(route_scope, public_session_id, invocation_key)
            .await?
        else {
            return Ok(());
        };
        if Timestamp::now_utc().to_millis() < deadline {
            return Ok(());
        }
        match self
            .deliver_stream_session_expiry(public_session_id.to_owned(), invocation_key, deadline)
            .await
        {
            Ok(()) => Ok(()),
            Err(error) => {
                if self
                    .public_stream_session_status(route_scope, public_session_id, &invocation_key)
                    .await?
                    .is_some_and(|status| status.expired)
                {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        }
    }

    async fn resolve_public_stream_session_binding(
        &self,
        route_scope: &str,
        public_session_id: &str,
        operation: &str,
    ) -> Result<Option<PublicStreamSessionBinding>, WorkerExecutorError> {
        validate_durable_stream_session_id(public_session_id)
            .map_err(WorkerExecutorError::invalid_request)?;
        let invocation_key =
            self.public_stream_session_key(route_scope, public_session_id, operation);
        self.public_stream_session_binding_by_key(route_scope, public_session_id, invocation_key)
            .await
    }

    /// Admits the creation of a public session. Its invocation ID is derived from the route
    /// scope, the session ID and the method, so a repeated creating request reaches the same
    /// invocation. An expired session keeps its invocation ID, so its session ID never starts
    /// another invocation.
    pub async fn begin_stream_session_creation(
        self: &Arc<Self>,
        public_session_id: String,
        route_scope: String,
        operation: &str,
        requested_expiry_policy: StreamSessionExpiryPolicy,
    ) -> Result<StreamSessionCreationAdmission, WorkerExecutorError> {
        validate_durable_stream_session_id(&public_session_id)
            .map_err(WorkerExecutorError::invalid_request)?;
        let guard = self.stream_session_creation_lock.clone().lock_owned().await;
        self.expire_public_stream_session_if_due(&route_scope, &public_session_id, operation)
            .await?;
        let invocation_key =
            self.public_stream_session_key(&route_scope, &public_session_id, operation);
        let status = self
            .public_stream_session_status(&route_scope, &public_session_id, &invocation_key)
            .await?;
        let (expiry_policy, expiry_deadline_millis) = match status {
            Some(status) if status.expired => {
                return Err(WorkerExecutorError::invalid_request(
                    "IdempotencyKeyExpired: the public stream session has expired",
                ));
            }
            Some(status) => {
                if status.expiry_policy != requested_expiry_policy {
                    return Err(WorkerExecutorError::invalid_request(
                        "IdempotencyConflict: the public stream session is already bound with a different expiry policy",
                    ));
                }
                (status.expiry_policy, status.expiry_deadline_millis)
            }
            None => {
                let now_millis = Timestamp::now_utc().to_millis();
                let deadline = match requested_expiry_policy {
                    StreamSessionExpiryPolicy::None => None,
                    StreamSessionExpiryPolicy::Sliding { ttl_seconds } => Some(
                        ttl_seconds
                            .checked_mul(1_000)
                            .and_then(|ttl| now_millis.checked_add(ttl))
                            .ok_or_else(|| {
                                WorkerExecutorError::invalid_request("stream TTL overflows")
                            })?,
                    ),
                    StreamSessionExpiryPolicy::Absolute { expires_at_millis }
                        if expires_at_millis > now_millis =>
                    {
                        Some(expires_at_millis)
                    }
                    StreamSessionExpiryPolicy::Absolute { .. } => {
                        return Err(WorkerExecutorError::invalid_request(
                            "stream expiry must be in the future",
                        ));
                    }
                };
                (requested_expiry_policy, deadline)
            }
        };
        Ok(StreamSessionCreationAdmission {
            _guard: guard,
            public_session_id,
            route_scope,
            invocation_key,
            expiry_policy,
            expiry_deadline_millis,
        })
    }

    pub(crate) async fn resolve_export_fork_slot(
        self: &Arc<Self>,
        route_scope: &str,
        session: &str,
        name: &str,
        expected_method: &str,
    ) -> Result<Option<ExportForkSlot>, WorkerExecutorError> {
        self.expire_public_stream_session_if_due(route_scope, session, expected_method)
            .await?;
        let Some(binding) = self
            .resolve_public_stream_session_binding(route_scope, session, expected_method)
            .await?
        else {
            return Ok(None);
        };
        // A fork target's session holds no preparation of its own: its content is the prepared
        // session of the fork source's invocation.
        let content_key = self
            .stream_session_content_key(&binding.invocation_key)
            .await?;
        self.clone().wait_method_session_ready(content_key).await?;
        let producer = self.durable_stream_producer().await?;
        let Some(slot) = producer
            .with_metadata_activity(self.resolve_stream_slot_by_key(
                &binding.invocation_key,
                name,
                Some(expected_method),
            ))
            .await
            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))??
        else {
            return Ok(None);
        };
        let Some(admitted) = self
            .admit_public_stream_read(&producer, session.to_owned(), binding, false, true)
            .await?
        else {
            return Ok(None);
        };
        let tombstoned = matches!(slot.source, SlotSource::Tombstoned(_));
        let handle = match slot.source {
            SlotSource::Stream(handle) => handle,
            SlotSource::Tombstoned(_) | SlotSource::Value { .. } | SlotSource::Pending { .. } => {
                return Ok(Some(ExportForkSlot {
                    handle: None,
                    expiry_policy: admitted.expiry_policy,
                    writable: slot.writable,
                    bytes: slot.bytes,
                    tombstoned,
                    graph: slot.graph,
                    snapshot: None,
                }));
            }
        };
        let snapshot = producer
            .export_fork_snapshot(&handle)
            .await
            .map_err(|error| WorkerExecutorError::invalid_request(error.to_string()))?;
        Ok(Some(ExportForkSlot {
            handle: Some(handle),
            expiry_policy: admitted.expiry_policy,
            writable: slot.writable,
            bytes: slot.bytes,
            tombstoned,
            graph: slot.graph,
            snapshot: Some(snapshot),
        }))
    }

    /// Commits the original invocation and route claim without selecting an execution schema.
    ///
    /// The result is `replayed` when another request created the session. A caller repeats a
    /// request whose answer it lost with the same `attempt_id`, and that repeat gets the answer of
    /// the creation.
    pub async fn create_stream_session(
        self: &Arc<Self>,
        invocation: AgentInvocation,
        mut acceptance: golem_common::model::durable_stream::StreamSessionAcceptance,
        attempt_id: AttemptId,
        admission: StreamSessionCreationAdmission,
    ) -> Result<CreateStreamSessionResult, WorkerExecutorError> {
        if invocation.idempotency_key() != Some(&admission.invocation_key) {
            return Err(WorkerExecutorError::runtime(
                "stream session admission key does not match the invocation",
            ));
        }
        acceptance.public_session_id = admission.public_session_id.clone();
        acceptance.route_scope = Some(admission.route_scope.clone());
        acceptance.expiry_policy = admission.expiry_policy;
        acceptance.expiry_deadline_millis = admission.expiry_deadline_millis;
        let public_session_id = admission.public_session_id.clone();
        let invocation_key = admission.invocation_key;
        let expiry_policy = admission.expiry_policy;
        let expiry_deadline_millis = admission.expiry_deadline_millis;
        let (committed, _) = tokio::sync::oneshot::channel();
        let (attached, retained) = self
            .accept_queued_method(invocation, acceptance, attempt_id, committed, None)
            .await?;
        let replayed = retained && attached.attempt_id != attempt_id;
        let component_revision = self
            .prepared_stream_session(&invocation_key)
            .await?
            .map(|prepared| prepared.attempt.invocation.target_component_revision);
        Ok(CreateStreamSessionResult {
            session: public_session_id,
            replayed,
            component_revision,
            invocation_key,
            expiry_policy,
            expiry_deadline_millis,
        })
    }

    async fn resolve_stream_slot_by_key(
        &self,
        session_key: &InvocationId,
        name: &str,
        expected_method: Option<&str>,
    ) -> Result<Option<Slot>, WorkerExecutorError> {
        let Some(status) = self.durable_stream_session_status(session_key).await? else {
            return Ok(None);
        };
        let content_status = match status.export_source_invocation.as_ref() {
            Some(source) => self
                .durable_stream_session_status(&source.idempotency_key)
                .await?
                .ok_or_else(|| {
                    WorkerExecutorError::runtime("fork source session status is missing")
                })?,
            None => status.clone(),
        };
        let Some(prepared_index) = content_status.first_prepared else {
            let Some(golem_common::model::agent::AgentInvocationPayload::AgentMethod {
                method_name,
                ..
            }) = self.accepted_invocation_payload(session_key).await?
            else {
                return Ok(None);
            };
            if expected_method.is_some_and(|expected| expected != method_name) {
                return Ok(None);
            }
            let (finished, cancelled) = queued_slot_state(
                &status,
                &self.try_lookup_invocation_result(session_key).await?,
            );
            return Ok(Some(Slot {
                session: StreamRegistrationInvocation::Local(*session_key).qualify(
                    self.owned_agent_id.environment_id,
                    &self.owned_agent_id.agent_id,
                    self.initial_worker_metadata.fingerprint,
                ),
                name: name.to_owned(),
                slots: Vec::new(),
                graph: SchemaGraph::empty(),
                writable: false,
                bytes: false,
                source: SlotSource::Pending {
                    finished,
                    cancelled,
                },
                queued: true,
                result_record: None,
            }));
        };
        let StreamSessionRecord::Prepared(prepared) =
            self.read_stream_session_record(prepared_index).await?
        else {
            return Err(WorkerExecutorError::runtime(
                "session prepared locator is invalid",
            ));
        };
        let descriptor = &prepared.attempt.invocation;
        let PersistedInvocationTarget::AgentMethod { method_name } = &descriptor.target else {
            return Ok(None);
        };
        if expected_method.is_some_and(|expected| expected != method_name) {
            return Ok(None);
        }
        let component = self
            .component_service()
            .get_metadata(
                self.require_component_id()?,
                Some(descriptor.target_component_revision),
            )
            .await?;
        let parsed = self
            .initial_worker_metadata
            .parse_agent_id(&component.metadata)
            .map_err(WorkerExecutorError::invalid_request)?;
        let agent = component
            .metadata
            .find_agent_type_by_name_ref(&parsed.agent_type)
            .ok_or_else(|| WorkerExecutorError::runtime("persisted agent type is missing"))?;
        let method = agent
            .methods
            .iter()
            .find(|method| method.name == *method_name)
            .ok_or_else(|| WorkerExecutorError::runtime("persisted agent method is missing"))?;
        let mut candidates = method
            .input_schema
            .fields()
            .iter()
            .map(|field| field.name.clone())
            .collect::<Vec<_>>();
        candidates.push("$result".into());
        if let OutputSchema::Single(output) = &method.output_schema
            && let SchemaType::Record { fields, .. } = agent
                .schema
                .resolve_ref(output)
                .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
        {
            candidates.extend(fields.iter().map(|field| field.name.clone()));
        }
        let mut slots = Vec::new();
        for candidate in candidates {
            if !slots.contains(&candidate)
                && SlotSchema::lookup(&agent.schema, method, &candidate)?.is_some()
            {
                slots.push(candidate);
            }
        }
        let name = if name.is_empty() {
            let Some(name) = slots.first() else {
                return Ok(None);
            };
            name.as_str()
        } else {
            name
        };
        let Some(schema) = SlotSchema::lookup(&agent.schema, method, name)? else {
            return Ok(None);
        };
        let tombstoned = status.tombstoned_slots.contains(name)
            || content_status.tombstoned_slots.contains(name);
        let mut result_record = None;
        let source = if schema.writable {
            let mappings = self
                .durable_stream_producer()
                .await?
                .materialize_bindings(&prepared.stream_mappings)
                .await
                .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
            let input = golem_schema::proto::golem::schema::TypedSchemaValue::decode(
                descriptor.invocation_value.as_slice(),
            )
            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
            .value
            .ok_or_else(|| WorkerExecutorError::runtime("persisted invocation input is missing"))?;
            SlotSource::Stream(
                schema
                    .extract_handle(
                        &input.encode_to_vec(),
                        &mappings
                            .into_iter()
                            .map(|mapping| mapping.handle)
                            .collect::<Vec<_>>(),
                    )?
                    .ok_or_else(|| WorkerExecutorError::runtime("an input slot has no stream"))?,
            )
        } else if let Some(result_index) = content_status.invocation_result {
            let result = self
                .durable_stream_producer()
                .await?
                .read_invocation_result_value(
                    result_index,
                    content_status.session_key.unwrap_or(*session_key),
                )
                .await
                .map_err(|error| {
                    crate::durable_host::durable_stream::SessionError::from(error)
                        .into_worker_executor_error(WorkerExecutorError::runtime)
                })?;
            if schema.is_stream {
                let mappings = self
                    .durable_stream_producer()
                    .await?
                    .materialize_bindings(&result.stream_bindings)
                    .await
                    .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
                // A result that is the `err` case has no stream, so the slot names nothing.
                let Some(handle) = schema.extract_handle(
                    &result.value,
                    &mappings
                        .into_iter()
                        .map(|mapping| mapping.handle)
                        .collect::<Vec<_>>(),
                )?
                else {
                    return Ok(None);
                };
                if let OutputSchema::Single(output) = &method.output_schema
                    && let SchemaType::Record { fields, .. } = agent
                        .schema
                        .resolve_ref(output)
                        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
                {
                    result_record = Some(ResultRecord {
                        fields: fields.clone(),
                        encoded: result.value,
                    });
                }
                SlotSource::Stream(handle)
            } else {
                SlotSource::Value {
                    encoded: result.value,
                    offset: StreamOffset::new(result_index, 0),
                }
            }
        } else {
            {
                let finished = content_status.finished.is_some()
                    || status.finished.is_some()
                    || (schema.is_stream
                        && (content_status.cancellation_requested
                            || status.cancellation_requested));
                SlotSource::Pending {
                    finished,
                    cancelled: finished,
                }
            }
        };
        let source = if tombstoned {
            SlotSource::Tombstoned(match source {
                SlotSource::Stream(handle) => Some(handle),
                _ => None,
            })
        } else {
            source
        };
        if let SlotSource::Stream(handle) = &source {
            let fingerprint = schema_fingerprint_v1(&agent.schema, Some(&schema.element))
                .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;
            if fingerprint != handle.element_schema_fingerprint {
                return Err(WorkerExecutorError::runtime(
                    "slot schema does not match durable handle",
                ));
            }
        }
        let bytes = matches!(
            agent
                .schema
                .resolve_ref(&schema.element)
                .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?,
            SchemaType::U8 { .. }
        ) && schema.is_stream;
        Ok(Some(Slot {
            session: StreamRegistrationInvocation::Local(prepared.session_key).qualify(
                self.owned_agent_id.environment_id,
                &self.owned_agent_id.agent_id,
                self.initial_worker_metadata.fingerprint,
            ),
            name: name.to_owned(),
            slots,
            graph: SchemaGraph {
                defs: agent.schema.defs.clone(),
                root: schema.element,
            },
            writable: schema.writable,
            bytes,
            source,
            queued: false,
            result_record,
        }))
    }

    fn expiry_refresh(
        public_session_id: &str,
        binding: &PublicStreamSessionBinding,
        refreshed_at_millis: u64,
    ) -> Result<Option<StreamSessionExpiryRefreshedRecord>, WorkerExecutorError> {
        let StreamSessionExpiryPolicy::Sliding { ttl_seconds } = binding.expiry_policy else {
            return Ok(None);
        };
        let expected_deadline_millis = binding.expiry_deadline_millis.ok_or_else(|| {
            WorkerExecutorError::runtime("sliding stream session has no expiry deadline")
        })?;
        let ttl_millis = ttl_seconds
            .checked_mul(1_000)
            .ok_or_else(|| WorkerExecutorError::runtime("stream TTL deadline overflows"))?;
        let deadline_millis = refreshed_at_millis
            .checked_add(ttl_millis)
            .ok_or_else(|| WorkerExecutorError::runtime("stream TTL deadline overflows"))?;
        let minimum_extension_millis = (ttl_millis / 10).max(1);
        if deadline_millis.saturating_sub(expected_deadline_millis) < minimum_extension_millis {
            return Ok(None);
        }
        Ok(Some(StreamSessionExpiryRefreshedRecord {
            format_version: DURABLE_STREAM_FORMAT_VERSION,
            session_key: binding.invocation_key,
            public_session_id: public_session_id.to_owned(),
            route_scope: binding.route_scope.clone(),
            expected_deadline_millis,
            refreshed_at_millis,
            deadline_millis,
        }))
    }

    /// Admits a public read under the session lock. With `commit_due_expiry`, it commits the
    /// expiry of a session whose deadline passed after the read's own check.
    async fn admit_public_stream_read(
        self: &Arc<Self>,
        producer: &Arc<DurableStreamStore>,
        public_session_id: String,
        expected: PublicStreamSessionBinding,
        refresh_sliding_expiry: bool,
        commit_due_expiry: bool,
    ) -> Result<Option<PublicStreamSessionBinding>, WorkerExecutorError> {
        let content_key = self
            .stream_session_content_key(&expected.invocation_key)
            .await?;
        let session_key =
            producer.qualify_session(&StreamRegistrationInvocation::Local(content_key));
        let recovery_key = session_key.clone();
        let worker = self.clone();
        let (binding, expired) = producer
            .run_admitted(None, 0, false, move |owner, admission| async move {
                let lock = owner.session_lock(&session_key);
                let _guard = lock.lock_owned().await;
                let Some(current) = worker
                    .public_stream_session_binding_by_key(
                        &expected.route_scope,
                        &public_session_id,
                        expected.invocation_key,
                    )
                    .await?
                else {
                    return Ok::<_, AdmittedTouchError>((None, false));
                };
                if current.invocation_key != expected.invocation_key
                    || current.expiry_policy != expected.expiry_policy
                {
                    return Ok((None, false));
                }
                let now_millis = Timestamp::now_utc().to_millis();
                if current
                    .expiry_deadline_millis
                    .is_some_and(|deadline| deadline <= now_millis)
                {
                    if !commit_due_expiry {
                        return Ok((None, false));
                    }
                    let deadline = current
                        .expiry_deadline_millis
                        .expect("checked stream expiry deadline");
                    worker
                        .commit_stream_session_expiry_owned(
                            &owner,
                            &admission,
                            public_session_id,
                            current.invocation_key,
                            deadline,
                            now_millis,
                        )
                        .await?;
                    return Ok((None, true));
                }
                if !refresh_sliding_expiry
                    || !matches!(
                        current.expiry_policy,
                        StreamSessionExpiryPolicy::Sliding { .. }
                    )
                {
                    return Ok((Some(current), false));
                }
                let Some(refresh) = Self::expiry_refresh(&public_session_id, &current, now_millis)?
                else {
                    return Ok((Some(current), false));
                };
                let deadline_millis = refresh.deadline_millis;
                worker
                    .schedule_stream_session_expiry(
                        public_session_id.clone(),
                        current.invocation_key,
                        Some(deadline_millis),
                    )
                    .await?;
                owner
                    .refresh_session_expiry_admitted(&admission, refresh)
                    .await?;
                Ok((
                    Some(PublicStreamSessionBinding {
                        expiry_deadline_millis: Some(deadline_millis),
                        ..current
                    }),
                    false,
                ))
            })
            .await
            .map_err(|AdmittedTouchError(error)| error)?;
        if expired {
            self.recover_durable_stream_topologies(true, Some(&recovery_key))
                .await?;
        }
        Ok(binding)
    }

    /// The outcome of a session's invocation, once it ended.
    async fn stream_session_outcome(
        &self,
        invocation_key: &InvocationId,
    ) -> Result<Option<Result<(), WorkerExecutorError>>, WorkerExecutorError> {
        Ok(
            match self.try_lookup_invocation_result(invocation_key).await? {
                LookupResult::Complete(Ok(_)) => Some(Ok(())),
                LookupResult::Complete(Err(error)) => Some(Err(error)),
                LookupResult::New | LookupResult::Pending | LookupResult::Interrupted => None,
            },
        )
    }

    /// Waits until a session's invocation ends. `None` when it did not end before `deadline`.
    async fn wait_for_stream_session_outcome(
        &self,
        invocation_key: &InvocationId,
        deadline: tokio::time::Instant,
    ) -> Result<Option<Result<(), WorkerExecutorError>>, WorkerExecutorError> {
        /// An interrupted invocation ends only after a resume, which publishes no event here.
        const INTERRUPTED_RECHECK: std::time::Duration = std::time::Duration::from_millis(500);
        loop {
            let subscription = self.events().subscribe();
            let waited = tokio::time::timeout_at(
                deadline,
                self.wait_for_invocation_result(invocation_key, subscription),
            )
            .await;
            // The event may report a failure that is not the recorded outcome, so the answer
            // comes from the lookup.
            let outcome = self.stream_session_outcome(invocation_key).await?;
            if outcome.is_some() || waited.is_err() {
                return Ok(outcome);
            }
            tokio::time::sleep_until(
                deadline.min(tokio::time::Instant::now() + INTERRUPTED_RECHECK),
            )
            .await;
        }
    }

    /// Reads data and metadata from a slot resolved against the session's pinned schema.
    ///
    /// The `$result` slot of a `result<stream, E>` output is the stream in its `ok` case. When the
    /// invocation returns the `err` case, the slot names nothing and the read is not found.
    pub async fn read_stream_slot(
        self: &Arc<Self>,
        request: ReadStreamSlotRequest,
    ) -> Result<Option<ReadStreamSlotResult>, DurableStreamRemoteError<WorkerExecutorError>> {
        let invocation_read = matches!(request.admission, StreamSlotReadAdmission::Invocation(_));
        let session = match (request.session.as_deref(), invocation_read) {
            (None, true) => "",
            (Some(session), false) => {
                golem_common::model::durable_stream::validate_durable_stream_route_scope(
                    &request.route_scope,
                )
                .map_err(WorkerExecutorError::invalid_request)?;
                validate_durable_stream_session_id(session)
                    .map_err(WorkerExecutorError::invalid_request)?;
                session
            }
            _ => {
                return Err(WorkerExecutorError::invalid_request(
                    "an invocation stream read has no session, and every other read requires one",
                )
                .into());
            }
        };
        let requested_wait_millis = request.wait_millis;
        let touching = matches!(
            &request.admission,
            StreamSlotReadAdmission::TouchingOriginGet(_)
        );
        let deadline = tokio::time::Instant::now()
            + std::time::Duration::from_millis(if touching {
                0
            } else {
                requested_wait_millis.min(30_000)
            });
        let after = request.from_offset;
        let producer = self.load_durable_stream_producer().await.map_err(|error| {
            DurableStreamRemoteError::from_producer(error, WorkerExecutorError::runtime)
        })?;
        // A head read is the lookup that runs before the caller's access decision, so it changes
        // nothing: it treats a due session as absent and leaves the expiry to the scheduler or
        // to a decided operation. A touching read commits a due expiry only once the session
        // names the invocation that the caller decided on.
        let head = matches!(request.admission, StreamSlotReadAdmission::Head);
        let binding = match &request.admission {
            StreamSlotReadAdmission::TouchingOriginGet(_)
            | StreamSlotReadAdmission::Head
            | StreamSlotReadAdmission::WaitReady(_) => {
                let Some(binding) = self
                    .resolve_public_stream_session_binding(
                        &request.route_scope,
                        session,
                        &request.expected_method,
                    )
                    .await?
                else {
                    return Ok(None);
                };
                // The session URL now names another invocation than the one the caller
                // decided on, so the read finds nothing and changes nothing.
                if let StreamSlotReadAdmission::TouchingOriginGet(decided)
                | StreamSlotReadAdmission::WaitReady(Some(decided)) = &request.admission
                    && *decided != binding.invocation_key
                {
                    return Ok(None);
                }
                // The same rule as the expiry itself: a session is due once its deadline is not
                // after now.
                let due = binding
                    .expiry_deadline_millis
                    .is_some_and(|deadline| deadline <= Timestamp::now_utc().to_millis());
                if head && due {
                    return Ok(None);
                }
                if (touching || matches!(request.admission, StreamSlotReadAdmission::WaitReady(_)))
                    && due
                {
                    self.expire_public_stream_session_if_due(
                        &request.route_scope,
                        session,
                        &request.expected_method,
                    )
                    .await?;
                    match self
                        .resolve_public_stream_session_binding(
                            &request.route_scope,
                            session,
                            &request.expected_method,
                        )
                        .await?
                    {
                        Some(current) if current.invocation_key == binding.invocation_key => {
                            current
                        }
                        _ => return Ok(None),
                    }
                } else {
                    binding
                }
            }
            StreamSlotReadAdmission::Continuation(invocation_key) => {
                let Some(status) = self.durable_stream_session_status(invocation_key).await? else {
                    return Ok(None);
                };
                if status.public_session_id.as_deref() != Some(session)
                    || status.route_scope.as_deref() != Some(&request.route_scope)
                {
                    return Ok(None);
                }
                PublicStreamSessionBinding {
                    route_scope: request.route_scope.clone(),
                    invocation_key: *invocation_key,
                    expiry_policy: status.expiry_policy,
                    expiry_deadline_millis: status.expiry_deadline_millis,
                }
            }
            // The invocation names its stream session directly. The read neither resolves nor
            // checks a public session, and it skips the public-session admission after the read,
            // so it changes no session expiry and creates no attachment.
            StreamSlotReadAdmission::Invocation(invocation_key) => {
                let Some(status) = self.durable_stream_session_status(invocation_key).await? else {
                    return Ok(None);
                };
                PublicStreamSessionBinding {
                    route_scope: String::new(),
                    invocation_key: *invocation_key,
                    expiry_policy: status.expiry_policy,
                    expiry_deadline_millis: status.expiry_deadline_millis,
                }
            }
        };
        if matches!(request.admission, StreamSlotReadAdmission::WaitReady(_)) {
            let content_key = self
                .stream_session_content_key(&binding.invocation_key)
                .await?;
            self.clone().wait_method_session_ready(content_key).await?;
        }
        let Some(mut slot) = producer
            .with_metadata_activity(self.resolve_stream_slot_by_key(
                &binding.invocation_key,
                &request.slot,
                Some(&request.expected_method),
            ))
            .await
            .map_err(|error| {
                DurableStreamRemoteError::from_producer(error, WorkerExecutorError::runtime)
            })??
        else {
            return Ok(None);
        };
        loop {
            if !matches!(
                slot.source,
                SlotSource::Pending {
                    finished: false,
                    ..
                }
            ) || request.max_items == 0
                || tokio::time::Instant::now() >= deadline
            {
                break;
            }
            let notified = producer.session_records_changed().notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let Some(next) = producer
                .with_metadata_activity(self.resolve_stream_slot_by_key(
                    &binding.invocation_key,
                    &request.slot,
                    Some(&request.expected_method),
                ))
                .await
                .map_err(|error| {
                    DurableStreamRemoteError::from_producer(error, WorkerExecutorError::runtime)
                })??
            else {
                return Ok(None);
            };
            slot = next;
            if matches!(
                slot.source,
                SlotSource::Pending {
                    finished: false,
                    ..
                }
            ) {
                let _ = tokio::time::timeout_at(deadline, notified).await;
            }
        }
        let stream_id = match &slot.source {
            SlotSource::Stream(handle) => Some(handle.stream_id),
            SlotSource::Value { .. } | SlotSource::Pending { .. } | SlotSource::Tombstoned(_) => {
                None
            }
        };
        let identity = golem_common::serialization::serialize(&(
            slot.session.clone(),
            slot.name.clone(),
            stream_id,
        ))
        .map_err(WorkerExecutorError::runtime)?;
        let content_key = self
            .stream_session_content_key(&binding.invocation_key)
            .await?;
        let outcome = self.stream_session_outcome(&content_key).await?;
        let invocation_failed = matches!(outcome, Some(Err(_)));
        let mut response = ReadStreamSlotResult {
            items: Vec::new(),
            next_offset: after,
            closed: false,
            cancelled: false,
            element_schema: (!slot.queued).then_some(slot.graph),
            queued: slot.queued,
            content_type: if slot.queued {
                ""
            } else if slot.bytes {
                "application/octet-stream"
            } else {
                "application/json"
            },
            up_to_date: true,
            head_offset: None,
            stream_identity: blake3::hash(&identity).to_hex().to_string(),
            slots: slot.slots,
            tombstoned: matches!(slot.source, SlotSource::Tombstoned(_)),
            writable: slot.writable,
            fork: self
                .export_fork_receipt
                .get_or_try_init(|| async {
                    use crate::services::worker_fork::export;
                    let receipt = if self.agent_mode() == AgentMode::Durable {
                        export::creation_record(self.oplog_service().as_ref(), &self.owned_agent_id)
                            .await?
                    } else {
                        None
                    };
                    Ok::<_, WorkerExecutorError>(receipt.and_then(|receipt| {
                        receipt.export.map(|export| {
                            export::response(
                                &export,
                                receipt.cut_index,
                                true,
                                &binding.invocation_key,
                            )
                        })
                    }))
                })
                .await?
                .clone(),
            invocation_key: binding.invocation_key,
            expiry_policy: binding.expiry_policy,
            expiry_deadline_millis: binding.expiry_deadline_millis,
            agent_fingerprint: self.initial_worker_metadata.fingerprint,
            stream_id,
            terminal: None,
            outcome,
            value_parts: None,
        };
        let result_record = slot.result_record;
        match slot.source {
            SlotSource::Stream(handle) => {
                let read = StreamHandleReadRequest {
                    handle,
                    after,
                    max_items: request.max_items,
                    max_bytes: request.max_bytes,
                    wait_millis: deadline
                        .saturating_duration_since(tokio::time::Instant::now())
                        .as_millis() as u64,
                };
                let bytes = self
                    .rpc()
                    .read_durable_stream_segment(
                        DurableStreamReadRequest::AuthorizedExport(Box::new(read)),
                        &AuthCtx::System,
                    )
                    .await
                    .map_err(|error| {
                        error.map_other(|error| WorkerExecutorError::runtime(error.to_string()))
                    })?;
                let read: StreamHandleReadResult = golem_common::serialization::deserialize(&bytes)
                    .map_err(WorkerExecutorError::runtime)?;
                response.next_offset = read.next_offset;
                response.head_offset = read.head_offset;
                response.closed = read.closed || invocation_failed;
                response.cancelled = read.cancelled;
                response.terminal = read.terminal;
                response.up_to_date = read.next_offset >= read.head_offset;
                for event in read.events {
                    let content = match event.payload {
                        CommittedProducerStreamEventPayload::Value(value) => {
                            Some(StreamSlotItemContent::Value(value))
                        }
                        CommittedProducerStreamEventPayload::PackedU8(byte) => {
                            Some(StreamSlotItemContent::PackedU8(vec![byte]))
                        }
                        _ => None,
                    };
                    if let Some(content) = content {
                        response.items.push(StreamSlotItem {
                            offset: event.offset,
                            content,
                        });
                    }
                }
            }
            SlotSource::Value {
                encoded: value,
                offset,
            } => {
                response.head_offset = Some(offset);
                response.closed = true;
                if request.max_items > 0 && after.is_none_or(|after| after < offset) {
                    if value.len() as u64 > request.max_bytes {
                        return Err(WorkerExecutorError::invalid_request(
                            "slot value exceeds read byte limit",
                        )
                        .into());
                    }
                    response.next_offset = Some(offset);
                    response.items.push(StreamSlotItem {
                        offset,
                        content: StreamSlotItemContent::Value(value),
                    });
                }
                response.up_to_date = response.next_offset >= response.head_offset;
            }
            SlotSource::Pending {
                finished,
                cancelled,
            } => {
                response.closed = finished || invocation_failed;
                response.cancelled = cancelled;
            }
            SlotSource::Tombstoned(None) => {}
            SlotSource::Tombstoned(Some(handle)) => {
                let read = StreamHandleReadRequest {
                    handle,
                    after,
                    max_items: 0,
                    max_bytes: 0,
                    wait_millis: 0,
                };
                let bytes = self
                    .rpc()
                    .read_durable_stream_segment(
                        DurableStreamReadRequest::AuthorizedExport(Box::new(read)),
                        &AuthCtx::System,
                    )
                    .await
                    .map_err(|error| {
                        error.map_other(|error| WorkerExecutorError::runtime(error.to_string()))
                    })?;
                let read: StreamHandleReadResult = golem_common::serialization::deserialize(&bytes)
                    .map_err(WorkerExecutorError::runtime)?;
                response.terminal = read.terminal;
            }
        }
        if request.await_outcome && !response.items.is_empty() {
            // Like the terminal, the outcome comes only with the read after the last item.
            response.outcome = None;
        } else if request.await_outcome && response.closed && response.up_to_date {
            // A failure is returned at once.
            if response.outcome.is_none()
                && !matches!(response.terminal, Some(StreamTerminal::Failed(_)))
            {
                response.outcome = self
                    .wait_for_stream_session_outcome(&content_key, deadline)
                    .await?;
            }
            // A declared failure and the value parts can each be as large as an item may be, so a
            // response never has both.
            if let (Some(StreamTerminal::Finished), Some(Ok(())), Some(record), Some(graph)) = (
                &response.terminal,
                &response.outcome,
                result_record,
                &response.element_schema,
            ) {
                response.value_parts = record.value_parts(graph)?;
            }
        }
        producer.ensure_healthy().map_err(|error| {
            DurableStreamRemoteError::from_producer(error, WorkerExecutorError::runtime)
        })?;
        if !matches!(
            request.admission,
            StreamSlotReadAdmission::Continuation(_) | StreamSlotReadAdmission::Invocation(_)
        ) {
            let refresh = touching && (!response.tombstoned || request.slot.is_empty());
            let Some(admitted) = self
                .admit_public_stream_read(&producer, session.to_owned(), binding, refresh, !head)
                .await?
            else {
                return Ok(None);
            };
            response.expiry_deadline_millis = admitted.expiry_deadline_millis;
            if touching
                && requested_wait_millis > 0
                && request.max_items > 0
                && response.items.is_empty()
                && !response.closed
            {
                return Box::pin(self.read_stream_slot(ReadStreamSlotRequest {
                    session: request.session,
                    route_scope: request.route_scope,
                    slot: request.slot,
                    from_offset: response.next_offset,
                    max_items: request.max_items,
                    max_bytes: request.max_bytes,
                    wait_millis: requested_wait_millis,
                    expected_method: request.expected_method,
                    admission: StreamSlotReadAdmission::Continuation(admitted.invocation_key),
                    await_outcome: request.await_outcome,
                }))
                .await;
            }
        }
        Ok(Some(response))
    }

    /// Cancels all session streams or tombstones one canonical export slot.
    pub async fn control_export_stream(
        self: &Arc<Self>,
        request: ExportStreamControlRequest,
    ) -> Result<ExportStreamControlResult, WorkerExecutorError> {
        validate_durable_stream_session_id(&request.session)
            .map_err(WorkerExecutorError::invalid_request)?;
        if request.slot.as_ref().is_some_and(|slot| {
            slot.decided_invocation
                != self.public_stream_session_key(
                    &request.route_scope,
                    &request.session,
                    &request.expected_method,
                )
        }) {
            return Ok(ExportStreamControlResult::NotFound);
        }
        self.expire_public_stream_session_if_due(
            &request.route_scope,
            &request.session,
            &request.expected_method,
        )
        .await?;
        if request.expected_method.is_empty()
            || request
                .slot
                .as_ref()
                .is_some_and(|slot| slot.name.is_empty() || slot.name.starts_with("__ds"))
        {
            return Err(WorkerExecutorError::invalid_request(
                "invalid export stream control target",
            ));
        }
        let producer = self.durable_stream_producer().await?;
        let Some(binding) = self
            .resolve_public_stream_session_binding(
                &request.route_scope,
                &request.session,
                &request.expected_method,
            )
            .await?
        else {
            return Ok(ExportStreamControlResult::NotFound);
        };
        let Some(admitted) = self
            .admit_public_stream_read(&producer, request.session.clone(), binding, false, true)
            .await?
        else {
            return Ok(ExportStreamControlResult::NotFound);
        };
        let session_key = admitted.invocation_key;
        let expected_invocation_key = session_key;
        let content_key = self.stream_session_content_key(&session_key).await?;
        let Some(prepared) = self.prepared_stream_session(&content_key).await? else {
            let Some(golem_common::model::agent::AgentInvocationPayload::AgentMethod {
                method_name,
                ..
            }) = self.accepted_invocation_payload(&session_key).await?
            else {
                return Ok(ExportStreamControlResult::NotFound);
            };
            if request.slot.is_some() || method_name != request.expected_method {
                return Ok(ExportStreamControlResult::NotFound);
            }
            let status = self
                .durable_stream_session_status(&session_key)
                .await?
                .ok_or_else(|| WorkerExecutorError::runtime("queued session status missing"))?;
            let streams = self
                .queued_method_session(
                    session_key,
                    status.attachment_epoch.unwrap_or_default(),
                    status.attachment_attempt_id.ok_or_else(|| {
                        WorkerExecutorError::runtime("queued session attempt missing")
                    })?,
                )
                .await?;
            // The method may count as started before its session is prepared, as on an ephemeral
            // target whose execution began. It has no session streams yet, so the control records
            // the method's cancel request instead of cancelling streams.
            if self
                .cancel_invocation(session_key, Some(&request.requester))
                .await?
                == super::CancelInvocationOutcome::Requested
            {
                return Ok(ExportStreamControlResult::Applied);
            }
            streams
                .cancel_session_streams()
                .await
                .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
            return Ok(ExportStreamControlResult::Applied);
        };
        if !matches!(&prepared.attempt.invocation.target,
            PersistedInvocationTarget::AgentMethod { method_name } if *method_name == request.expected_method)
        {
            return Ok(ExportStreamControlResult::NotFound);
        }
        let streams = StreamSession::open(
            producer.clone(),
            self.oplog.clone(),
            StreamRegistrationInvocation::Local(prepared.session_key),
            prepared.stream_mappings.iter().cloned(),
        )
        .await
        .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?
        .with_rpc(self.rpc())
        .with_consumer_journal(self.durable_stream_consumer_journal())
        .with_auth_ctx(self.durable_stream_consumer_auth_ctx()?);
        if let Some(delete) = request.slot {
            let worker = self.clone();
            let session_key = streams.session_key.clone();
            producer
                .run_admitted(None, 0, true, move |owner, admission| async move {
                    let lock = owner.session_lock(&session_key);
                    let guard = lock.lock_owned().await;
                    if worker
                        .public_stream_session_binding_by_key(
                            &request.route_scope,
                            &request.session,
                            expected_invocation_key,
                        )
                        .await
                        .map_err(SessionError::from)?
                        .is_none()
                    {
                        return Ok::<_, SessionError>(ExportStreamControlResult::NotFound);
                    }
                    let Some(slot) = worker
                        .resolve_stream_slot_by_key(
                            &session_key.idempotency_key,
                            &delete.name,
                            Some(&request.expected_method),
                        )
                        .await
                        .map_err(SessionError::from)?
                    else {
                        return Ok::<_, SessionError>(ExportStreamControlResult::NotFound);
                    };
                    if delete.decided_writable != slot.writable {
                        return Ok(ExportStreamControlResult::NotFound);
                    }
                    let stream = match slot.source {
                        SlotSource::Tombstoned(_) => return Ok(ExportStreamControlResult::Gone),
                        SlotSource::Stream(handle) => Some((
                            handle,
                            if slot.writable {
                                SessionStreamRole::Input
                            } else {
                                SessionStreamRole::Output
                            },
                        )),
                        SlotSource::Value { .. } | SlotSource::Pending { .. } => None,
                    };
                    let applied = streams
                        .tombstone_slot_owned(&admission, slot.name, stream, guard)
                        .await?;
                    Ok(if applied {
                        ExportStreamControlResult::Applied
                    } else {
                        ExportStreamControlResult::Gone
                    })
                })
                .await
                .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))
        } else {
            streams
                .cancel_session_streams()
                .await
                .map(|exists| {
                    if exists {
                        ExportStreamControlResult::Applied
                    } else {
                        ExportStreamControlResult::NotFound
                    }
                })
                .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))
        }
    }

    /// Validates and durably appends a batch to one writable stream slot.
    ///
    /// The slot is resolved and the batch committed under the session lock, so a concurrent
    /// slot or session deletion cannot tombstone the slot between the check and the commit.
    pub async fn append_to_stream_slot(
        self: &Arc<Self>,
        request: AppendToStreamSlotRequest,
    ) -> Result<AppendToStreamSlotResult, WorkerExecutorError> {
        validate_durable_stream_session_id(&request.session)
            .map_err(WorkerExecutorError::invalid_request)?;
        if request
            .expected_agent_fingerprint
            .is_some_and(|fingerprint| fingerprint != self.initial_worker_metadata.fingerprint)
        {
            return Ok(AppendToStreamSlotResult::not_found());
        }
        let producer = self.durable_stream_producer().await?;
        let Some(binding) = self
            .resolve_public_stream_session_binding(
                &request.route_scope,
                &request.session,
                &request.expected_method,
            )
            .await?
        else {
            return Ok(AppendToStreamSlotResult::not_found());
        };
        let content_key = self
            .stream_session_content_key(&binding.invocation_key)
            .await?;
        if request
            .expected_invocation_key
            .is_some_and(|key| key != binding.invocation_key)
        {
            return Ok(AppendToStreamSlotResult::not_found());
        }
        self.expire_public_stream_session_if_due(
            &request.route_scope,
            &request.session,
            &request.expected_method,
        )
        .await?;
        let Some(prepared) = producer
            .with_metadata_activity(self.prepared_stream_session(&content_key))
            .await
            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))??
        else {
            return Ok(AppendToStreamSlotResult::not_found());
        };
        let payload = request.payload.map(|payload| match payload {
            AppendStreamSlotPayload::PackedU8(bytes) => StreamItemsPayload::PackedU8(bytes),
            AppendStreamSlotPayload::Values(values) => StreamItemsPayload::Values(values),
        });
        let external_producer = request.producer.map(|producer| ExternalProducer {
            id: ExternalProducerId::Client(producer.id),
            epoch: producer.epoch,
            sequence: producer.sequence,
        });
        let terminal = request
            .close
            .then_some((StreamTerminalAuthor::Protocol, StreamTerminal::Finished));
        let retained_bytes = DurableStreamStore::external_input_reservation(
            payload.as_ref(),
            terminal.as_ref(),
            external_producer.as_ref(),
        )
        .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?
        .saturating_add(request.stream_sequence.as_ref().map_or(0, String::len));
        let worker = self.clone();
        let session_key =
            producer.qualify_session(&StreamRegistrationInvocation::Local(prepared.session_key));
        let public_session_id = request.session.clone();
        let expiry_policy = binding.expiry_policy;
        let invocation_key = binding.invocation_key;
        let (outcome, expiry_deadline_millis, stream_metadata, expired_session) = producer
            .run_admitted(
                None,
                retained_bytes,
                false,
                move |owner, admission| async move {
                    let lock = owner.session_lock(&session_key);
                    let _guard = lock.lock_owned().await;
                    let Some(current) = worker
                        .public_stream_session_binding_by_key(
                            &request.route_scope,
                            &public_session_id,
                            binding.invocation_key,
                        )
                        .await?
                    else {
                        return Ok::<_, AdmittedAppendError>((
                            AppendStreamSlotOutcome::NotFound,
                            None,
                            None,
                            None,
                        ));
                    };
                    if current.invocation_key != binding.invocation_key
                        || current.expiry_policy != binding.expiry_policy
                    {
                        return Ok((AppendStreamSlotOutcome::NotFound, None, None, None));
                    }
                    let now_millis = Timestamp::now_utc().to_millis();
                    if current
                        .expiry_deadline_millis
                        .is_some_and(|deadline| deadline <= now_millis)
                    {
                        let deadline = current
                            .expiry_deadline_millis
                            .expect("checked stream expiry deadline");
                        worker
                            .commit_stream_session_expiry_owned(
                                &owner,
                                &admission,
                                public_session_id,
                                current.invocation_key,
                                deadline,
                                now_millis,
                            )
                            .await
                            .map_err(|AdmittedTouchError(error)| AdmittedAppendError(error))?;
                        return Ok((
                            AppendStreamSlotOutcome::NotFound,
                            None,
                            None,
                            Some(session_key),
                        ));
                    }
                    let Some(slot) = owner
                        .with_metadata_activity(worker.resolve_stream_slot_by_key(
                            &current.invocation_key,
                            &request.slot,
                            Some(&request.expected_method),
                        ))
                        .await??
                    else {
                        return Ok((AppendStreamSlotOutcome::NotFound, None, None, None));
                    };
                    if matches!(slot.source, SlotSource::Tombstoned(_)) {
                        return Ok((
                            AppendStreamSlotOutcome::Gone,
                            current.expiry_deadline_millis,
                            None,
                            None,
                        ));
                    }
                    if !slot.writable {
                        return Ok((
                            AppendStreamSlotOutcome::ReadOnly,
                            current.expiry_deadline_millis,
                            None,
                            None,
                        ));
                    }
                    let SlotSource::Stream(handle) = slot.source else {
                        return Err(WorkerExecutorError::runtime("input slot has no stream").into());
                    };
                    let invalid_item = |errors: Vec<ValueError>| {
                        WorkerExecutorError::invalid_request(format!(
                            "invalid stream item: {}",
                            errors
                                .iter()
                                .map(ValueError::diagnostic)
                                .collect::<Vec<_>>()
                                .join("; ")
                        ))
                    };
                    match &payload {
                        Some(StreamItemsPayload::PackedU8(bytes)) if slot.bytes => {
                            let mut validated = [false; 256];
                            for byte in bytes {
                                if !std::mem::replace(&mut validated[*byte as usize], true) {
                                    validate_value(
                                        &slot.graph,
                                        &slot.graph.root,
                                        &SchemaValue::U8(*byte),
                                    )
                                    .map_err(invalid_item)?;
                                }
                            }
                        }
                        Some(StreamItemsPayload::Values(values)) if !slot.bytes => {
                            for encoded in values {
                                let proto =
                                    ProtoValue::decode(encoded.as_slice()).map_err(|error| {
                                        WorkerExecutorError::invalid_request(error.to_string())
                                    })?;
                                let value: SchemaValue = proto
                                    .try_into()
                                    .map_err(WorkerExecutorError::invalid_request)?;
                                validate_value(&slot.graph, &slot.graph.root, &value)
                                    .map_err(invalid_item)?;
                            }
                        }
                        None => {}
                        _ => {
                            return Err(WorkerExecutorError::invalid_request(
                                "payload does not match stream content type",
                            )
                            .into());
                        }
                    }
                    owner.validate_handle(&handle).await?;
                    DurableStreamStore::validate_external_input(payload.as_ref())?;
                    let expiry_refresh =
                        Self::expiry_refresh(&public_session_id, &current, now_millis)?;
                    let refreshed_deadline = expiry_refresh
                        .as_ref()
                        .map(|refresh| refresh.deadline_millis);
                    if let Some(refresh) = &expiry_refresh {
                        worker
                            .schedule_stream_session_expiry(
                                public_session_id.clone(),
                                current.invocation_key,
                                Some(refresh.deadline_millis),
                            )
                            .await?;
                    }
                    let result = owner
                        .append_external_input_admitted(
                            &admission,
                            &slot.session,
                            handle.stream_id,
                            payload,
                            terminal,
                            external_producer,
                            expiry_refresh,
                            request.stream_sequence,
                        )
                        .await?;
                    let outcome = AppendStreamSlotOutcome::from(result);
                    let stream_metadata = if matches!(
                        outcome,
                        AppendStreamSlotOutcome::Accepted(_)
                            | AppendStreamSlotOutcome::Duplicate { .. }
                            | AppendStreamSlotOutcome::Closed
                    ) {
                        let head = owner.stream_head(&handle).await?;
                        Some((head.offset, head.closed))
                    } else {
                        None
                    };
                    let deadline = if matches!(
                        outcome,
                        AppendStreamSlotOutcome::Accepted(_)
                            | AppendStreamSlotOutcome::Duplicate { .. }
                    ) {
                        refreshed_deadline.or(current.expiry_deadline_millis)
                    } else {
                        current.expiry_deadline_millis
                    };
                    Ok((outcome, deadline, stream_metadata, None))
                },
            )
            .await
            .map_err(|AdmittedAppendError(error)| error)?;
        if let Some(session_key) = expired_session {
            self.recover_durable_stream_topologies(true, Some(&session_key))
                .await?;
        }
        Ok(AppendToStreamSlotResult {
            outcome,
            invocation_key: Some(invocation_key),
            expiry_policy: Some(expiry_policy),
            expiry_deadline_millis,
            stream_head_offset: stream_metadata.and_then(|(offset, _)| offset),
            stream_closed: stream_metadata.map(|(_, closed)| closed),
        })
    }
}

struct AdmittedTouchError(WorkerExecutorError);

impl From<StreamStoreError> for AdmittedTouchError {
    fn from(error: StreamStoreError) -> Self {
        Self(WorkerExecutorError::runtime(error.to_string()))
    }
}

impl From<WorkerExecutorError> for AdmittedTouchError {
    fn from(error: WorkerExecutorError) -> Self {
        Self(error)
    }
}

/// Error of an admitted slot append: store errors are classified like direct append errors.
struct AdmittedAppendError(WorkerExecutorError);

impl From<StreamStoreError> for AdmittedAppendError {
    fn from(error: StreamStoreError) -> Self {
        Self(append_error(error))
    }
}

impl From<WorkerExecutorError> for AdmittedAppendError {
    fn from(error: WorkerExecutorError) -> Self {
        Self(error)
    }
}

impl From<ExternalAppendOutcome> for AppendStreamSlotOutcome {
    fn from(result: ExternalAppendOutcome) -> Self {
        match result {
            ExternalAppendOutcome::Accepted(offset) => AppendStreamSlotOutcome::Accepted(offset),
            ExternalAppendOutcome::StreamSequenceConflict => {
                AppendStreamSlotOutcome::StreamSequenceConflict
            }
            ExternalAppendOutcome::Duplicate {
                offset,
                highest_sequence,
            } => AppendStreamSlotOutcome::Duplicate {
                offset,
                highest_sequence,
            },
            ExternalAppendOutcome::EpochFenced(current_epoch) => {
                AppendStreamSlotOutcome::EpochFenced(current_epoch)
            }
            ExternalAppendOutcome::SeqGap { expected, received } => {
                AppendStreamSlotOutcome::SequenceGap { expected, received }
            }
            ExternalAppendOutcome::Closed => AppendStreamSlotOutcome::Closed,
            ExternalAppendOutcome::NotFound => AppendStreamSlotOutcome::NotFound,
        }
    }
}

/// Whether the slots of a session that never started are finished and cancelled. An expired or
/// cancelled session, and a cancelled invocation, finish them as cancelled. Any other failure of
/// the invocation finishes them without cancellation, so they read as closed with the outcome.
fn queued_slot_state(
    status: &golem_common::model::agent::DurableStreamSessionStatus,
    lookup: &LookupResult,
) -> (bool, bool) {
    let (cancelled, failed) = match lookup {
        LookupResult::Complete(Err(WorkerExecutorError::InvocationCancelled)) => (true, true),
        LookupResult::Complete(Err(_)) => (false, true),
        _ => (false, false),
    };
    let cancelled = status.expired || status.cancellation_requested || cancelled;
    (cancelled || failed, cancelled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::schema::{InputSchema, NamedField, NamedFieldType, ResultSpec};
    use test_r::test;
    use uuid::Uuid;

    #[test]
    fn a_session_that_never_started_reads_closed_once_its_invocation_ended() {
        use golem_common::model::agent::DurableStreamSessionStatus;
        let open = DurableStreamSessionStatus::default();
        let failed = LookupResult::Complete(Err(WorkerExecutorError::runtime("trap")));
        let cancelled = LookupResult::Complete(Err(WorkerExecutorError::InvocationCancelled));
        assert_eq!(queued_slot_state(&open, &failed), (true, false));
        assert_eq!(queued_slot_state(&open, &cancelled), (true, true));
        assert_eq!(
            queued_slot_state(&open, &LookupResult::Pending),
            (false, false)
        );
        assert_eq!(queued_slot_state(&open, &LookupResult::New), (false, false));
        for status in [
            DurableStreamSessionStatus {
                expired: true,
                ..Default::default()
            },
            DurableStreamSessionStatus {
                cancellation_requested: true,
                ..Default::default()
            },
        ] {
            assert_eq!(
                queued_slot_state(&status, &LookupResult::Pending),
                (true, true)
            );
        }
    }

    #[test]
    fn sliding_expiry_refreshes_at_most_ten_times_per_ttl_window() {
        let binding = PublicStreamSessionBinding {
            route_scope: golem_common::model::durable_stream::durable_stream_route_scope(
                "environment",
                "1",
                "route",
            ),
            invocation_key: InvocationId(Uuid::from_u128(1)),
            expiry_policy: StreamSessionExpiryPolicy::Sliding { ttl_seconds: 10 },
            expiry_deadline_millis: Some(20_000),
        };

        assert!(
            Worker::<crate::workerctx::default::Context>::expiry_refresh(
                "session", &binding, 10_999,
            )
            .unwrap()
            .is_none()
        );
        let refresh = Worker::<crate::workerctx::default::Context>::expiry_refresh(
            "session", &binding, 11_000,
        )
        .unwrap()
        .expect("ten percent extension refreshes the deadline");
        assert_eq!(refresh.expected_deadline_millis, 20_000);
        assert_eq!(refresh.route_scope, binding.route_scope);
        assert_eq!(refresh.refreshed_at_millis, 11_000);
        assert_eq!(refresh.deadline_millis, 21_000);
    }

    #[test]
    fn named_slots_preserve_field_indices_and_scalar_results() {
        let graph = SchemaGraph::empty();
        let mut method = AgentMethodSchema {
            name: "run".into(),
            description: String::new(),
            prompt_hint: None,
            input_schema: InputSchema::parameters(vec![
                NamedField::user_supplied("count", SchemaType::u32()),
                NamedField::user_supplied("input", SchemaType::stream(Some(SchemaType::string()))),
            ]),
            output_schema: OutputSchema::Single(Box::new(SchemaType::record(vec![
                NamedFieldType {
                    name: "numbers".into(),
                    body: SchemaType::stream(Some(SchemaType::u64())),
                    metadata: Default::default(),
                },
                NamedFieldType {
                    name: "bytes".into(),
                    body: SchemaType::stream(Some(SchemaType::u8())),
                    metadata: Default::default(),
                },
            ]))),
            http_endpoint: vec![],
            read_only: None,
        };
        assert_eq!(
            SlotSchema::lookup(&graph, &method, "input").unwrap(),
            Some(SlotSchema {
                element: SchemaType::string(),
                path: SlotPath::Field(1),
                writable: true,
                is_stream: true
            })
        );
        assert_eq!(
            SlotSchema::lookup(&graph, &method, "bytes").unwrap(),
            Some(SlotSchema {
                element: SchemaType::u8(),
                path: SlotPath::Field(1),
                writable: false,
                is_stream: true
            })
        );
        method.input_schema = InputSchema::parameters(vec![NamedField::user_supplied(
            "bytes",
            SchemaType::string(),
        )]);
        assert_eq!(
            SlotSchema::lookup(&graph, &method, "bytes").unwrap(),
            Some(SlotSchema {
                element: SchemaType::u8(),
                path: SlotPath::Field(1),
                writable: false,
                is_stream: true
            })
        );
        assert_eq!(SlotSchema::lookup(&graph, &method, "count").unwrap(), None);
        assert_eq!(
            SlotSchema::lookup(&graph, &method, "$result").unwrap(),
            None
        );
        method.output_schema = OutputSchema::Single(Box::new(SchemaType::u64()));
        assert_eq!(
            SlotSchema::lookup(&graph, &method, "$result").unwrap(),
            Some(SlotSchema {
                element: SchemaType::u64(),
                path: SlotPath::Whole,
                writable: false,
                is_stream: false
            })
        );
        method.output_schema = OutputSchema::Single(Box::new(SchemaType::result(ResultSpec {
            ok: Some(Box::new(SchemaType::stream(Some(SchemaType::string())))),
            err: Some(Box::new(SchemaType::string())),
        })));
        assert_eq!(
            SlotSchema::lookup(&graph, &method, "$result").unwrap(),
            Some(SlotSchema {
                element: SchemaType::string(),
                path: SlotPath::Ok,
                writable: false,
                is_stream: true
            })
        );
        method.output_schema = OutputSchema::Single(Box::new(SchemaType::result(ResultSpec {
            ok: Some(Box::new(SchemaType::u64())),
            err: Some(Box::new(SchemaType::stream(Some(SchemaType::u8())))),
        })));
        assert_eq!(
            SlotSchema::lookup(&graph, &method, "$result").unwrap(),
            None,
            "a stream in the `err` case is no slot"
        );
        method.output_schema =
            OutputSchema::Single(Box::new(SchemaType::stream(Some(SchemaType::u8()))));
        assert_eq!(
            SlotSchema::lookup(&graph, &method, "$result").unwrap(),
            Some(SlotSchema {
                element: SchemaType::u8(),
                path: SlotPath::Whole,
                writable: false,
                is_stream: true
            })
        );
    }

    #[test]
    fn canonical_slot_reference_is_not_a_transport_id_or_field_index() {
        use golem_common::model::durable_stream::{StreamId, StreamInvocationId};
        let id = AgentId::from_parts(7, 1);
        let environment =
            golem_common::base_model::environment::EnvironmentId(uuid::Uuid::from_u128(3));
        let fingerprint = AgentFingerprint(uuid::Uuid::from_u128(4));
        let source = StreamInvocationId {
            callee_environment_id: environment,
            callee: id,
            callee_fingerprint: fingerprint,
            idempotency_key: InvocationId(Uuid::from_u128(2)),
        };
        let first = DurableStreamHandle {
            format_version: 1,
            stream_id: StreamId(uuid::Uuid::from_u128(101)),
            producer_environment_id: environment,
            producer: id,
            expected_producer_fingerprint: fingerprint,
            producer_generation: OplogIndex::NONE,
            source_invocation: source,
            component_revision: golem_common::model::component::ComponentRevision::INITIAL,
            element_schema_fingerprint: golem_schema::schema::SchemaFingerprintV1([0; 32]),
        };
        let mut second = first.clone();
        second.stream_id = StreamId(uuid::Uuid::from_u128(202));
        let reference = ProtoValue {
            value: Some(schema_value::Value::StreamReference(
                golem_schema::proto::golem::schema::SchemaValueStreamReference { stream_id: 1 },
            )),
        };
        let record = ProtoValue {
            value: Some(schema_value::Value::RecordValue(
                golem_schema::proto::golem::schema::RecordValue {
                    fields: vec![reference.clone()],
                },
            )),
        };
        assert_eq!(
            SlotSchema {
                element: SchemaType::u8(),
                path: SlotPath::Field(0),
                writable: false,
                is_stream: true
            }
            .extract_handle(&record.encode_to_vec(), &[first.clone(), second.clone()])
            .unwrap(),
            Some(second.clone())
        );
        assert_eq!(
            SlotSchema {
                element: SchemaType::u8(),
                path: SlotPath::Whole,
                writable: false,
                is_stream: true
            }
            .extract_handle(&reference.encode_to_vec(), &[first.clone(), second.clone()])
            .unwrap(),
            Some(second.clone())
        );
        assert!(
            SlotSchema {
                element: SchemaType::u8(),
                path: SlotPath::Field(0),
                writable: false,
                is_stream: true
            }
            .extract_handle(&record.encode_to_vec(), std::slice::from_ref(&first))
            .is_err()
        );
        let result = |result| ProtoValue {
            value: Some(schema_value::Value::ResultValue(Box::new(
                golem_schema::proto::golem::schema::ResultValue {
                    result: Some(result),
                },
            ))),
        };
        let ok_slot = SlotSchema {
            element: SchemaType::u8(),
            path: SlotPath::Ok,
            writable: false,
            is_stream: true,
        };
        assert_eq!(
            ok_slot
                .extract_handle(
                    &result(result_value::Result::Ok(Box::new(reference.clone()))).encode_to_vec(),
                    &[first.clone(), second.clone()]
                )
                .unwrap(),
            Some(second)
        );
        assert_eq!(
            ok_slot
                .extract_handle(
                    &result(result_value::Result::Err(Box::new(reference.clone()))).encode_to_vec(),
                    std::slice::from_ref(&first)
                )
                .unwrap(),
            None,
            "an `err` case has no stream, even when it holds a stream reference"
        );
        assert!(
            ok_slot
                .extract_handle(&reference.encode_to_vec(), &[first])
                .is_err()
        );
    }
}

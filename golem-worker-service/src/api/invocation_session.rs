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

use crate::config::InvocationSessionConfig;
use crate::invocation_session_token::{
    CursorTokenPayload, InvocationSessionTokenBindings, InvocationSessionTokenKeyring,
    InvocationSessionTokenKind, InvocationSessionTokenPayload, SessionAgentIdentity,
    SessionInvocationTarget, SessionTokenPayload, StreamTokenPayload, StreamTokenRole,
    decode_session_agent_identity, encode_session_agent_identity,
};
use crate::service::auth::AuthServiceError;
use crate::service::worker::connect_proxy::is_websocket_capacity_error;
use crate::service::worker::connect_proxy::keep_alive::{KeepAliveError, WebSocketKeepAlive};
use crate::service::worker::{
    PublicAgentSessionResume, PublicAgentSessionStart, PublicAgentSessionStartError,
    PublicToolSessionStart, StartedPublicAgentSession, WorkerService, WorkerServiceError,
    decode_public_session_schema_value,
};
use futures::{SinkExt, StreamExt};
use golem_api_grpc::invocation_session_protocol::InvocationSessionState;
use golem_api_grpc::proto::golem::worker::v1::WorkerExecutionError;
use golem_api_grpc::proto::golem::worker::{
    DurableStreamMapping, InputStreamItem, InvocationAccepted, InvocationRejected,
    InvocationRejectionReason, InvocationRequest, InvocationResponse, InvocationSessionResult,
    OutputStreamItem, ResumeOperation, StreamCursor, StreamDirection, StreamEnd, StreamMappingRole,
    StreamTerminalAuthor, ToolByteStreamRole, input_stream_item, invocation_request,
    invocation_response, invocation_session_completion, invocation_session_result,
};
use golem_common::SafeDisplay;
use golem_common::model::InvocationId;
#[cfg(test)]
use golem_common::model::invocation_session_public::encode_client_text;
use golem_common::model::invocation_session_public::{
    BinaryMessage, BinaryMessageKind, BinaryMessageMetadata, DecimalU64, MAX_LOGICAL_VALUE_SIZE,
    MAX_STREAM_MAPPINGS, MAX_WEBSOCKET_MESSAGE_SIZE, PublicAttachmentRevokedReason,
    PublicByteStreamRole, PublicClientMessage, PublicErrorCode, PublicInputHighWater,
    PublicInvocationOutcome, PublicInvocationResult, PublicResumeOperation, PublicServerMessage,
    PublicStreamDirection, PublicStreamError, PublicStreamMapping, PublicStreamOutcome,
    PublicTypedValue, decode_binary_message, decode_client_text, encode_binary_message,
    encode_text,
};
use golem_common::schema::agent::reachable_defs;
use golem_common::schema::fingerprint::{
    SchemaFingerprintV1, resolve_stream_element_schema_v1, schema_fingerprint_v1,
};
use golem_common::schema::public_json::{
    PublicSchemaValueError, PublicStreamReference, PublicStreamReferencePolicy,
    decode_public_schema_value_with_charge, encode_public_schema_value_with_charge,
};
use golem_common::schema::stream::SchemaValueStream;
use golem_common::schema::validation::{ValueError, validate_value};
use golem_common::schema::{
    BinaryValuePayload, SchemaGraph, SchemaType, SchemaValue, schema_value_to_proto_with_streams,
};
use golem_schema::proto::golem::schema::SchemaValue as ProtoSchemaValue;
use golem_service_base::clients::registry::RegistryServiceError;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use golem_service_base::model::auth::surface::Surface;
use poem::web::websocket::{CloseCode, Message, WebSocketStream};
use prost::Message as _;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc};
use uuid::Uuid;

const CHANNEL_CAPACITY: usize = 16;
const WRITE_PROGRESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// How long a session whose client half ended first waits for the private session to end before
/// the WebSocket is closed. Ending the client half closes the private request stream, and the
/// executor persists the durable transport detach before it ends the private response stream, so
/// a client that resumes right after the close handshake completes finds the session detached.
const CLIENT_GONE_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const SESSION_BYTE_BUDGET: usize = 64 * 1024 * 1024;
const OUTPUT_BYTE_BUDGET: usize = 32 * 1024 * 1024;
const INPUT_BYTE_BUDGET: usize = SESSION_BYTE_BUDGET - OUTPUT_BYTE_BUDGET;
const CONTROL_BYTE_BUDGET: usize = 64 * 1024;
const MAX_FAILURE_STDERR_BYTES: usize = 1024 * 1024;
const INPUT_UNACKNOWLEDGED_BYTE_BUDGET: usize = 16 * 1024 * 1024;
const STREAM_BYTE_BUDGET: usize = 16 * 1024 * 1024;
const STREAM_ITEM_BUDGET: usize = 256;

#[cfg(test)]
mod admission_tests;
#[cfg(test)]
mod backpressure_tests;
#[cfg(test)]
mod keep_alive_tests;
#[cfg(test)]
mod oversize_tests;

struct AdmittedRequest {
    request: InvocationRequest,
    _admission: Option<InboundAdmission>,
}

struct AdmittedMessage {
    message: Message,
    admission: InboundAdmission,
}

struct InboundAdmission {
    _input: OwnedSemaphorePermit,
    _session: OwnedSemaphorePermit,
}

#[derive(Clone, Copy)]
enum WebSocketShutdown {
    Close,
    MessageTooLarge,
}

#[derive(Debug, thiserror::Error)]
#[error("invocation session application message exceeds 32 MiB")]
struct WebSocketMessageTooLarge;

fn is_message_too_large(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|source| source.is::<WebSocketMessageTooLarge>())
}

fn message_too_large_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, WebSocketMessageTooLarge)
}

struct PendingInputAdmission {
    terminal: bool,
    _unacknowledged: OwnedSemaphorePermit,
    _stream_bytes: OwnedSemaphorePermit,
    _stream_item: OwnedSemaphorePermit,
}

struct QueuedMessage {
    message: Message,
    stream_channel: Option<u32>,
    drop_if_output_cancelled: bool,
    _admission: OutboundAdmission,
    _stream_bytes: Option<OwnedSemaphorePermit>,
    _stream_item: Option<OwnedSemaphorePermit>,
}

enum OutboundAdmission {
    Data {
        _session: OwnedSemaphorePermit,
        _output: OwnedSemaphorePermit,
    },
    Control {
        _bytes: OwnedSemaphorePermit,
    },
}

impl QueuedMessage {
    async fn should_drop(&self, budgets: &SessionBudgets) -> bool {
        if !self.drop_if_output_cancelled {
            return false;
        }
        let Some(channel) = self.stream_channel else {
            return false;
        };
        budgets.cancelled_outputs.lock().await.contains(&channel)
    }
}

#[derive(Clone)]
struct SessionBudgets {
    session: Arc<Semaphore>,
    input: Arc<Semaphore>,
    output: Arc<Semaphore>,
    control: Arc<Semaphore>,
    unacknowledged_input: Arc<Semaphore>,
    stream_bytes: Arc<Mutex<HashMap<u32, Arc<Semaphore>>>>,
    stream_items: Arc<Mutex<HashMap<u32, Arc<Semaphore>>>>,
    cancelled_outputs: Arc<Mutex<HashSet<u32>>>,
}

impl SessionBudgets {
    fn new() -> Self {
        Self {
            session: Arc::new(Semaphore::new(SESSION_BYTE_BUDGET)),
            input: Arc::new(Semaphore::new(INPUT_BYTE_BUDGET)),
            output: Arc::new(Semaphore::new(OUTPUT_BYTE_BUDGET)),
            control: Arc::new(Semaphore::new(CONTROL_BYTE_BUDGET)),
            unacknowledged_input: Arc::new(Semaphore::new(INPUT_UNACKNOWLEDGED_BYTE_BUDGET)),
            stream_bytes: Arc::new(Mutex::new(HashMap::new())),
            stream_items: Arc::new(Mutex::new(HashMap::new())),
            cancelled_outputs: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    async fn admit_inbound_frame(&self, bytes: usize) -> Result<InboundAdmission, ()> {
        if bytes > INPUT_BYTE_BUDGET {
            return Err(());
        }
        // Retain the input limit through private request delivery, leaving output headroom.
        let input = acquire_bytes(&self.input, bytes).await?;
        let session = acquire_bytes(&self.session, bytes).await?;
        Ok(InboundAdmission {
            _input: input,
            _session: session,
        })
    }

    async fn stream_budget(
        budgets: &Mutex<HashMap<u32, Arc<Semaphore>>>,
        channel: u32,
        permits: usize,
    ) -> Arc<Semaphore> {
        budgets
            .lock()
            .await
            .entry(channel)
            .or_insert_with(|| Arc::new(Semaphore::new(permits)))
            .clone()
    }
}

#[derive(Clone)]
struct Outbound {
    sender: mpsc::Sender<QueuedMessage>,
    budgets: SessionBudgets,
}

impl Outbound {
    async fn send(&self, message: Message, stream: Option<(u32, usize)>) -> Result<(), ()> {
        if matches!(
            message,
            Message::Close(_) | Message::Ping(_) | Message::Pong(_)
        ) {
            return self.send_control(message).await;
        }
        self.send_with_policy(message, stream, true).await
    }

    async fn send_control(&self, message: Message) -> Result<(), ()> {
        let bytes = message_size(&message).max(1);
        if bytes > CONTROL_BYTE_BUDGET {
            return Err(());
        }
        // Prefetched input and queued output must not consume protocol rejection credit.
        let credit = acquire_bytes(&self.budgets.control, bytes).await?;
        self.sender
            .send(QueuedMessage {
                message,
                stream_channel: None,
                drop_if_output_cancelled: false,
                _admission: OutboundAdmission::Control { _bytes: credit },
                _stream_bytes: None,
                _stream_item: None,
            })
            .await
            .map_err(|_| ())
    }

    async fn send_stream_terminal(
        &self,
        message: Message,
        channel: u32,
        byte_charge: usize,
    ) -> Result<(), ()> {
        self.send_with_policy(message, Some((channel, byte_charge)), false)
            .await
    }

    async fn send_with_policy(
        &self,
        message: Message,
        stream: Option<(u32, usize)>,
        drop_if_output_cancelled: bool,
    ) -> Result<(), ()> {
        let stream_channel = stream.map(|(channel, _)| channel);
        if drop_if_output_cancelled
            && let Some(channel) = stream_channel
            && self
                .budgets
                .cancelled_outputs
                .lock()
                .await
                .contains(&channel)
        {
            return Ok(());
        }
        let bytes = message_size(&message).max(1);
        let session = acquire_bytes(&self.budgets.session, bytes).await?;
        let output = acquire_bytes(&self.budgets.output, bytes).await?;
        let (stream_bytes, stream_item) = if let Some((channel, byte_charge)) = stream {
            let bytes_budget = SessionBudgets::stream_budget(
                &self.budgets.stream_bytes,
                channel,
                STREAM_BYTE_BUDGET,
            )
            .await;
            let item_budget = SessionBudgets::stream_budget(
                &self.budgets.stream_items,
                channel,
                STREAM_ITEM_BUDGET,
            )
            .await;
            (
                Some(acquire_bytes(&bytes_budget, byte_charge.max(1)).await?),
                Some(acquire_bytes(&item_budget, 1).await?),
            )
        } else {
            (None, None)
        };
        self.sender
            .send(QueuedMessage {
                message,
                stream_channel,
                drop_if_output_cancelled,
                _admission: OutboundAdmission::Data {
                    _session: session,
                    _output: output,
                },
                _stream_bytes: stream_bytes,
                _stream_item: stream_item,
            })
            .await
            .map_err(|_| ())
    }

    async fn cancel_output(&self, channel: u32) {
        self.budgets.cancelled_outputs.lock().await.insert(channel);
    }
}

struct TranslatedFrame {
    message: Message,
    stream_channel: Option<u32>,
    stream_byte_charge: Option<usize>,
    preserve_after_output_cancel: bool,
    cancel_output_before_send: Option<u32>,
}

struct TranslatedRequest {
    request: InvocationRequest,
    input: Option<PendingInput>,
    cancelled_output: Option<u32>,
}

struct PendingInput {
    channel: u32,
    terminal: bool,
    byte_charge: usize,
}

#[derive(Debug)]
struct AdapterError {
    code: PublicErrorCode,
    message: String,
    /// The error comes only from the private response and the pinned schemas, so a resume
    /// receives the same response and fails the same way.
    repeats_on_resume: bool,
}

impl AdapterError {
    fn new(code: PublicErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            repeats_on_resume: false,
        }
    }

    fn protocol(message: impl Into<String>) -> Self {
        Self::new(PublicErrorCode::ProtocolError, message)
    }

    fn unresolvable_stream_schema(message: impl Into<String>) -> Self {
        Self {
            repeats_on_resume: true,
            ..Self::protocol(message)
        }
    }
}

fn request_protocol_error(message: String) -> AdapterError {
    let code = if message.contains("conflict") || message.contains("overlaps") {
        PublicErrorCode::InputConflict
    } else if message.contains("expected sequence")
        || message.contains("expected terminal offset")
        || message.contains("expected discarded sequence")
        || message.contains("expected discarded terminal offset")
    {
        PublicErrorCode::InputGap
    } else {
        PublicErrorCode::ProtocolError
    };
    AdapterError::new(code, message)
}

impl From<golem_common::model::invocation_session_public::PublicProtocolError> for AdapterError {
    fn from(value: golem_common::model::invocation_session_public::PublicProtocolError) -> Self {
        Self::new(value.code, value.message)
    }
}

impl From<PublicSchemaValueError> for AdapterError {
    fn from(value: PublicSchemaValueError) -> Self {
        Self::new(value.code, value.message)
    }
}

enum InitialMessage {
    Start {
        start: PublicAgentSessionStart,
        attempt_id: Uuid,
        _admission: InboundAdmission,
    },
    ToolStart {
        start: PublicToolSessionStart,
        attempt_id: Uuid,
        _admission: InboundAdmission,
    },
    Resume {
        resume: PublicAgentSessionResume,
        attempt_id: Uuid,
        token_bindings: InvocationSessionTokenBindings,
        token_key_id: String,
        _admission: InboundAdmission,
    },
}

#[derive(Clone)]
struct PrivateMapping {
    mapping: DurableStreamMapping,
    durable_stream_id: Uuid,
    schema_fingerprint: [u8; 32],
    direction: PublicStreamDirection,
}

struct ChannelState {
    transport_id: u64,
    direction: PublicStreamDirection,
    schema: SchemaType,
    provisional_ref: Option<Uuid>,
    durable: Option<PrivateMapping>,
    stream_token: Option<String>,
    next_input_sequence: u64,
    pending_input: VecDeque<PendingInputAdmission>,
    exposed: bool,
    terminal: bool,
    invalid_input: Option<InvalidInput>,
}

/// An input item of the channel failed validation. The client frames that follow on the
/// channel are dropped, because the client sent them before it saw the end of the input.
enum InvalidInput {
    /// This service ended the input at the invalid item. The public `stream-end` replaces the
    /// acknowledgement of that terminal.
    Ended { message: String },
    /// The input has a terminal already, or the client saw its `stream-end`.
    Dropped,
}

struct TokenContext {
    bindings: InvocationSessionTokenBindings,
    key_id: String,
    logical_invocation_id: Uuid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProvisionalOwner {
    Initial,
    InputItem { channel: u32, sequence: u64 },
}

struct ProvisionalBinding {
    owner: ProvisionalOwner,
    schema: SchemaType,
    transport_id: u64,
}

struct AdapterState {
    protocol_state: InvocationSessionState,
    standalone_tool: bool,
    raw_input: Option<golem_common::model::agent::JsonMethodInput>,
    graph: Option<SchemaGraph>,
    output_schema: Option<SchemaType>,
    identity: Option<SessionAgentIdentity>,
    application: Option<String>,
    environment: Option<String>,
    next_channel: u32,
    next_transport_id: u64,
    channels: HashMap<u32, ChannelState>,
    channel_by_transport: HashMap<u64, u32>,
    provisional_refs: HashMap<Uuid, ProvisionalBinding>,
    private_mappings: HashMap<u64, PrivateMapping>,
    byte_roles: HashMap<u64, PublicByteStreamRole>,
    tokens: Option<TokenContext>,
    attachment_epoch: u64,
}

impl AdapterState {
    #[cfg(test)]
    fn new() -> Self {
        Self::with_first_channel(1)
    }

    fn new_connection(connection_id: Uuid) -> Self {
        let range_size = MAX_STREAM_MAPPINGS as u128;
        let range_count = u32::MAX as u128 / range_size;
        let range = connection_id.as_u128() % range_count;
        Self::with_first_channel((range * range_size + 1) as u32)
    }

    fn with_first_channel(first_channel: u32) -> Self {
        Self {
            protocol_state: InvocationSessionState::default(),
            standalone_tool: false,
            raw_input: None,
            graph: None,
            output_schema: None,
            identity: None,
            application: None,
            environment: None,
            next_channel: first_channel,
            next_transport_id: 1,
            channels: HashMap::new(),
            channel_by_transport: HashMap::new(),
            provisional_refs: HashMap::new(),
            private_mappings: HashMap::new(),
            byte_roles: HashMap::new(),
            tokens: None,
            attachment_epoch: 0,
        }
    }

    fn initialize(&mut self, started: &StartedPublicAgentSession) -> Result<(), AdapterError> {
        self.standalone_tool = started.standalone_tool;
        self.protocol_state
            .validate_trusted_request(&started.initial_request)
            .map_err(AdapterError::protocol)?;
        if let Some(invocation_request::Request::Start(start)) = &started.initial_request.request
            && let Some(input) = &start.captured_method_input
        {
            let input = golem_common::serialization::deserialize(input)
                .map_err(|error| AdapterError::protocol(error.to_string()))?;
            if let golem_common::model::agent::AgentMethodInput::PublicJson(input) = input {
                self.raw_input = Some(input);
                self.next_transport_id = 0;
            }
        }
        self.graph = Some(started.schema.clone());
        self.output_schema = started.output_schema.clone();
        self.application = Some(started.application.0.clone());
        self.environment = Some(started.environment.0.clone());
        self.identity = Some(SessionAgentIdentity {
            component_id: started.component_id.map(|id| id.0),
            component_revision: if matches!(
                started.target,
                SessionInvocationTarget::ExternalTool { .. }
            ) {
                started.component_revision.map(|revision| revision.get())
            } else {
                None
            },
            agent_id: started.agent_id,
            target: started.target.clone(),
        });
        Ok(())
    }

    fn allocate_channel(&mut self) -> Result<u32, PublicSchemaValueError> {
        if self.channels.len() >= MAX_STREAM_MAPPINGS {
            return Err(PublicSchemaValueError::new(
                PublicErrorCode::ResourceExhausted,
                "stream mapping limit exceeded",
            ));
        }
        let channel = self.next_channel;
        self.next_channel = self.next_channel.checked_add(1).ok_or_else(|| {
            PublicSchemaValueError::new(
                PublicErrorCode::ResourceExhausted,
                "public channel space exhausted",
            )
        })?;
        Ok(channel)
    }

    fn allocate_transport_id(&mut self) -> Result<u64, PublicSchemaValueError> {
        loop {
            let transport_id = self.next_transport_id;
            self.next_transport_id = self.next_transport_id.checked_add(1).ok_or_else(|| {
                PublicSchemaValueError::new(
                    PublicErrorCode::ResourceExhausted,
                    "private transport stream ID space exhausted",
                )
            })?;
            if !self.channel_by_transport.contains_key(&transport_id)
                && !self.private_mappings.contains_key(&transport_id)
            {
                return Ok(transport_id);
            }
        }
    }

    fn register_provisional(
        &mut self,
        reference: PublicStreamReference,
        schema: Option<&SchemaType>,
        owner: ProvisionalOwner,
    ) -> Result<SchemaValueStream, PublicSchemaValueError> {
        let PublicStreamReference::Provisional(provisional_ref) = reference else {
            return Err(PublicSchemaValueError::new(
                PublicErrorCode::TokenInvalid,
                "stable stream tokens are not valid before acceptance",
            ));
        };
        let schema = schema.cloned().ok_or_else(|| {
            PublicSchemaValueError::new(
                PublicErrorCode::UnsupportedValue,
                "dynamically typed streams cannot cross the public boundary",
            )
        })?;
        if let Some(existing) = self.provisional_refs.get(&provisional_ref) {
            if existing.owner == owner && existing.schema == schema {
                return Ok(SchemaValueStream::from_host_endpoint(existing.transport_id));
            }
            let (code, message) = if existing.owner == owner {
                (
                    PublicErrorCode::StreamConflict,
                    "provisional stream reference schema changed during an exact retry",
                )
            } else {
                (
                    PublicErrorCode::StreamAlreadyConsumed,
                    "provisional stream reference was rebound to another input item",
                )
            };
            return Err(PublicSchemaValueError::new(code, message));
        }
        let channel = self.allocate_channel()?;
        let transport_id = self.allocate_transport_id()?;
        self.channel_by_transport.insert(transport_id, channel);
        self.provisional_refs.insert(
            provisional_ref,
            ProvisionalBinding {
                owner,
                schema: schema.clone(),
                transport_id,
            },
        );
        self.channels.insert(
            channel,
            ChannelState {
                transport_id,
                direction: PublicStreamDirection::Input,
                schema,
                provisional_ref: Some(provisional_ref),
                durable: None,
                stream_token: None,
                next_input_sequence: 0,
                pending_input: VecDeque::new(),
                exposed: false,
                terminal: false,
                invalid_input: None,
            },
        );
        Ok(SchemaValueStream::from_host_endpoint(transport_id))
    }

    fn rollback_provisional_registrations(
        &mut self,
        existing: &HashSet<Uuid>,
        next_channel: u32,
        next_transport_id: u64,
    ) {
        let added = self
            .provisional_refs
            .keys()
            .filter(|reference| !existing.contains(reference))
            .copied()
            .collect::<Vec<_>>();
        for reference in added {
            if let Some(binding) = self.provisional_refs.remove(&reference)
                && let Some(channel) = self.channel_by_transport.remove(&binding.transport_id)
            {
                self.channels.remove(&channel);
            }
        }
        self.next_channel = next_channel;
        self.next_transport_id = next_transport_id;
    }

    fn replayed_public_mapping(
        &self,
        mapping: &DurableStreamMapping,
    ) -> Result<Option<PublicStreamMapping>, AdapterError> {
        let Some(channel) = self
            .channel_by_transport
            .get(&mapping.transport_stream_id)
            .copied()
        else {
            return Ok(None);
        };
        let state = self
            .channels
            .get(&channel)
            .ok_or_else(|| AdapterError::protocol("stream channel is unavailable"))?;
        let Some(durable) = &state.durable else {
            return Ok(None);
        };
        if durable.mapping != *mapping {
            return Err(AdapterError::new(
                PublicErrorCode::StreamConflict,
                "replayed stream mapping changed its durable identity",
            ));
        }
        let stream_token = state
            .stream_token
            .clone()
            .ok_or_else(|| AdapterError::protocol("exposed stream has no public token"))?;
        Ok(Some(PublicStreamMapping {
            channel,
            direction: state.direction,
            byte_role: self.byte_roles.get(&mapping.transport_stream_id).copied(),
            input_high_water: (state.direction == PublicStreamDirection::Input).then_some(
                PublicInputHighWater {
                    sequence: DecimalU64(state.next_input_sequence),
                    terminal: state.terminal,
                    outcome: public_server_outcome(mapping)?,
                },
            ),
            provisional_ref: state.provisional_ref,
            stream_token,
        }))
    }

    fn add_private_mapping(&mut self, mapping: DurableStreamMapping) -> Result<(), AdapterError> {
        let handle = mapping
            .handle
            .as_ref()
            .ok_or_else(|| AdapterError::protocol("private stream mapping has no handle"))?;
        let durable_stream_id = required_uuid(handle.stream_id.as_ref(), "durable stream id")?;
        let schema_fingerprint: [u8; 32] = handle
            .element_schema_fingerprint
            .as_slice()
            .try_into()
            .map_err(|_| {
                AdapterError::protocol("private stream schema fingerprint has wrong size")
            })?;
        let direction = match StreamMappingRole::try_from(mapping.role) {
            Ok(StreamMappingRole::Input) => PublicStreamDirection::Input,
            Ok(StreamMappingRole::Output) => PublicStreamDirection::Output,
            _ => {
                return Err(AdapterError::protocol(
                    "private stream mapping has invalid role",
                ));
            }
        };
        if self
            .private_mappings
            .contains_key(&mapping.transport_stream_id)
            || self
                .channel_by_transport
                .get(&mapping.transport_stream_id)
                .and_then(|channel| self.channels.get(channel))
                .is_some_and(|channel| channel.durable.is_some())
        {
            return Err(AdapterError::new(
                PublicErrorCode::StreamConflict,
                "private stream mapping was rebound",
            ));
        }
        self.next_transport_id = self
            .next_transport_id
            .max(mapping.transport_stream_id.saturating_add(1));
        self.private_mappings.insert(
            mapping.transport_stream_id,
            PrivateMapping {
                mapping,
                durable_stream_id,
                schema_fingerprint,
                direction,
            },
        );
        Ok(())
    }

    fn expose_transport(
        &mut self,
        transport_id: u64,
        expected_schema: Option<&SchemaType>,
        keyring: &InvocationSessionTokenKeyring,
    ) -> Result<PublicStreamMapping, AdapterError> {
        let private = self.private_mappings.remove(&transport_id).ok_or_else(|| {
            AdapterError::protocol("stream value has no preceding private mapping")
        })?;
        let graph = self
            .graph
            .as_ref()
            .ok_or_else(|| AdapterError::protocol("session schema is unavailable"))?;
        let schema = if let Some(schema) = expected_schema {
            schema.clone()
        } else if let Some(channel) = self.channel_by_transport.get(&transport_id) {
            self.channels
                .get(channel)
                .map(|state| state.schema.clone())
                .ok_or_else(|| AdapterError::protocol("stream channel is unavailable"))?
        } else {
            // The root of the pinned graph is the method's input. An output stream that the
            // acceptance or an acknowledgement announces is part of the method's output schema,
            // which shares the pinned definitions.
            let output_graph;
            let search = match (private.direction, &self.output_schema) {
                (PublicStreamDirection::Output, Some(output)) => {
                    output_graph = SchemaGraph {
                        defs: graph.defs.clone(),
                        root: output.clone(),
                    };
                    &output_graph
                }
                _ => graph,
            };
            resolve_stream_element_schema_v1(
                search,
                SchemaFingerprintV1(private.schema_fingerprint),
            )
            .map_err(|_| {
                AdapterError::unresolvable_stream_schema("stream schema fingerprint is invalid")
            })?
            .map(|graph| graph.root)
            .ok_or_else(|| {
                AdapterError::unresolvable_stream_schema("stream schema is not in the pinned graph")
            })?
        };
        let expected_fingerprint = schema_fingerprint_v1(graph, Some(&schema))
            .map_err(|_| {
                AdapterError::unresolvable_stream_schema("stream schema cannot be fingerprinted")
            })?
            .0;
        if expected_fingerprint != private.schema_fingerprint {
            return Err(AdapterError::new(
                PublicErrorCode::StreamConflict,
                "stream mapping schema does not match its structural coordinate",
            ));
        }

        let channel = if let Some(channel) = self.channel_by_transport.get(&transport_id).copied() {
            channel
        } else {
            let channel = self.allocate_channel().map_err(AdapterError::from)?;
            self.channel_by_transport.insert(transport_id, channel);
            self.channels.insert(
                channel,
                ChannelState {
                    transport_id,
                    direction: private.direction,
                    schema,
                    provisional_ref: None,
                    durable: None,
                    stream_token: None,
                    next_input_sequence: 0,
                    pending_input: VecDeque::new(),
                    exposed: false,
                    terminal: false,
                    invalid_input: None,
                },
            );
            channel
        };
        let tokens = self
            .tokens
            .as_ref()
            .ok_or_else(|| AdapterError::protocol("invocation was not accepted"))?;
        let stream_token = sign_stream_token(keyring, tokens, &private)?;
        let state = self
            .channels
            .get_mut(&channel)
            .ok_or_else(|| AdapterError::protocol("stream channel is unavailable"))?;
        if state.direction != private.direction {
            return Err(AdapterError::new(
                PublicErrorCode::StreamConflict,
                "stream direction changed while binding its durable mapping",
            ));
        }
        state.durable = Some(private.clone());
        state.stream_token = Some(stream_token.clone());
        state.exposed = true;
        let input_high_water = if state.direction == PublicStreamDirection::Input {
            let high_water = private.mapping.high_water.as_ref();
            let terminal = high_water.map(|value| value.terminal).unwrap_or(false);
            let sequence = high_water
                .map(|value| {
                    if value.terminal {
                        Ok(value.highest_contiguous_sequence)
                    } else {
                        value
                            .highest_contiguous_sequence
                            .checked_add(1)
                            .ok_or_else(|| {
                                AdapterError::new(
                                    PublicErrorCode::InvalidSequence,
                                    "private input high-water sequence overflow",
                                )
                            })
                    }
                })
                .transpose()?
                .unwrap_or_default();
            state.next_input_sequence = sequence;
            state.terminal = terminal;
            Some(PublicInputHighWater {
                sequence: DecimalU64(sequence),
                terminal,
                outcome: public_server_outcome(&private.mapping)?,
            })
        } else {
            None
        };
        Ok(PublicStreamMapping {
            channel,
            direction: state.direction,
            byte_role: self.byte_roles.get(&transport_id).copied(),
            input_high_water,
            provisional_ref: state.provisional_ref,
            stream_token,
        })
    }

    fn expose_output_reference(
        &mut self,
        stream: &SchemaValueStream,
        schema: Option<&SchemaType>,
        keyring: &InvocationSessionTokenKeyring,
    ) -> Result<(PublicStreamReference, PublicStreamMapping), PublicSchemaValueError> {
        let transport_id = stream.take_host_endpoint::<u64>().map_err(|_| {
            PublicSchemaValueError::new(
                PublicErrorCode::StreamAlreadyConsumed,
                "output stream reference was already consumed",
            )
        })?;
        if let Some(channel) = self.channel_by_transport.get(&transport_id).copied() {
            let state = self.channels.get(&channel).ok_or_else(|| {
                PublicSchemaValueError::new(
                    PublicErrorCode::ProtocolError,
                    "stream channel is unavailable",
                )
            })?;
            if state.durable.is_some() {
                if state.direction != PublicStreamDirection::Output
                    || schema.is_some_and(|schema| schema != &state.schema)
                {
                    return Err(PublicSchemaValueError::new(
                        PublicErrorCode::StreamConflict,
                        "replayed output stream reference changed its schema or direction",
                    ));
                }
                let stream_token = state.stream_token.clone().ok_or_else(|| {
                    PublicSchemaValueError::new(
                        PublicErrorCode::ProtocolError,
                        "exposed stream has no public token",
                    )
                })?;
                let mapping = PublicStreamMapping {
                    channel,
                    direction: state.direction,
                    byte_role: self.byte_roles.get(&transport_id).copied(),
                    input_high_water: None,
                    provisional_ref: state.provisional_ref,
                    stream_token: stream_token.clone(),
                };
                return Ok((PublicStreamReference::Stable(stream_token), mapping));
            }
        }
        let mapping = self
            .expose_transport(transport_id, schema, keyring)
            .map_err(|error| PublicSchemaValueError::new(error.code, error.message))?;
        Ok((
            PublicStreamReference::Stable(mapping.stream_token.clone()),
            mapping,
        ))
    }
}

pub async fn serve_public_invocation_session(
    socket: WebSocketStream,
    worker_service: Arc<WorkerService>,
    keyring: Arc<InvocationSessionTokenKeyring>,
    auth: AuthCtx,
    config: InvocationSessionConfig,
    environment_id: golem_common::model::environment::EnvironmentId,
) {
    serve_invocation_session_connection(
        invocation_session_websocket(socket, config),
        move |incoming, outbound, budgets, setup_complete| {
            serve_session_messages(
                incoming,
                worker_service,
                keyring,
                auth,
                environment_id,
                outbound,
                budgets,
                setup_complete,
            )
        },
    )
    .await;
}

async fn serve_invocation_session_connection<F>(
    websocket: impl futures::Sink<Message, Error = std::io::Error>
    + futures::Stream<Item = std::io::Result<Message>>
    + Unpin
    + Send
    + 'static,
    handler: impl FnOnce(
        tokio_stream::wrappers::ReceiverStream<std::io::Result<AdmittedMessage>>,
        Outbound,
        SessionBudgets,
        tokio::sync::oneshot::Sender<()>,
    ) -> F,
) where
    F: std::future::Future<Output = ()>,
{
    let (mut websocket_sink, websocket_stream) = websocket.split();
    let budgets = SessionBudgets::new();
    let (incoming_tx, incoming_rx) = mpsc::channel(CHANNEL_CAPACITY);
    let (shutdown, mut requested_shutdown) = mpsc::channel(1);
    let reader_shutdown = shutdown.clone();
    let reader_budgets = budgets.clone();
    let input_open = incoming_tx.clone();
    // Keep reading control frames while session setup waits for the executor.
    let mut reader = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        let result = read_websocket(websocket_stream, incoming_tx, reader_budgets).await;
        if result.as_ref().is_err_and(is_message_too_large) {
            let _ = reader_shutdown
                .send(WebSocketShutdown::MessageTooLarge)
                .await;
        }
        // Publish a fatal close reason before the application can observe input EOF.
        drop(input_open);
        result
    }));
    let websocket_stream = tokio_stream::wrappers::ReceiverStream::new(incoming_rx);
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<QueuedMessage>(CHANNEL_CAPACITY);
    let outbound = Outbound {
        sender: outbound_tx,
        budgets: budgets.clone(),
    };
    let writer_budgets = budgets.clone();
    let mut writer = tokio::spawn(async move {
        // A queued close frame is held back and sent as the final frame once the session ends,
        // so the client cannot observe the close handshake before the private session has been
        // drained. Everything queued after a close frame is dropped.
        let mut pending_close = None;
        'messages: loop {
            let message = tokio::select! {
                biased;
                requested = requested_shutdown.recv() => match requested {
                    Some(WebSocketShutdown::MessageTooLarge) => {
                        pending_close = Some(message_too_large_close());
                        continue;
                    }
                    Some(WebSocketShutdown::Close) | None => break,
                },
                message = outbound_rx.recv() => match message {
                    Some(message) => message,
                    None => break,
                },
            };
            if pending_close.is_some() || message.should_drop(&writer_budgets).await {
                continue;
            }
            if message.message.is_close() {
                pending_close = Some(message.message);
                continue;
            }
            let write =
                tokio::time::timeout(WRITE_PROGRESS_TIMEOUT, websocket_sink.send(message.message));
            tokio::pin!(write);
            loop {
                tokio::select! {
                    biased;
                    requested = requested_shutdown.recv() => match requested {
                        Some(WebSocketShutdown::MessageTooLarge) => pending_close = Some(message_too_large_close()),
                        Some(WebSocketShutdown::Close) | None => break 'messages,
                    },
                    sent = &mut write => {
                        if !matches!(sent, Ok(Ok(()))) {
                            return;
                        }
                        break;
                    },
                }
            }
        }
        if let Some(close) = pending_close {
            let _ = tokio::time::timeout(WRITE_PROGRESS_TIMEOUT, websocket_sink.send(close)).await;
        }
        let _ = tokio::time::timeout(WRITE_PROGRESS_TIMEOUT, websocket_sink.close()).await;
    });
    let (setup_complete, mut setup_completed) = tokio::sync::oneshot::channel();
    let close_now = {
        let session = handler(websocket_stream, outbound, budgets, setup_complete);
        tokio::pin!(session);
        tokio::select! {
            biased;
            _ = &mut session => false,
            _ = &mut writer => return,
            _ = &mut reader => {
                if setup_completed.try_recv().is_ok() {
                    tokio::select! {
                        biased;
                        drained = tokio::time::timeout(CLIENT_GONE_DRAIN_TIMEOUT, &mut session) => drained.is_err(),
                        _ = &mut writer => return,
                    }
                } else {
                    true
                }
            }
        }
    };
    if close_now {
        let _ = shutdown.send(WebSocketShutdown::Close).await;
    }
    let _ = writer.await;
}

async fn serve_session_messages(
    mut websocket_stream: tokio_stream::wrappers::ReceiverStream<std::io::Result<AdmittedMessage>>,
    worker_service: Arc<WorkerService>,
    keyring: Arc<InvocationSessionTokenKeyring>,
    auth: AuthCtx,
    environment_id: golem_common::model::environment::EnvironmentId,
    outbound: Outbound,
    budgets: SessionBudgets,
    setup_complete: tokio::sync::oneshot::Sender<()>,
) {
    let bindings = token_bindings(&auth);
    let initial = match receive_initial(
        &mut websocket_stream,
        &outbound,
        &keyring,
        &bindings,
        environment_id,
    )
    .await
    {
        Ok(Some(initial)) => initial,
        Ok(None) | Err(()) => {
            drop(outbound);
            return;
        }
    };
    let (attempt_id, token_bindings, token_key_id) = match &initial {
        InitialMessage::Start { attempt_id, .. } | InitialMessage::ToolStart { attempt_id, .. } => {
            (
                *attempt_id,
                bindings.clone(),
                keyring.active_key_id().to_string(),
            )
        }
        InitialMessage::Resume {
            attempt_id,
            token_bindings,
            token_key_id,
            ..
        } => (*attempt_id, token_bindings.clone(), token_key_id.clone()),
    };
    let (request_sender, request_receiver) = mpsc::channel(CHANNEL_CAPACITY);
    let tail = tokio_stream::wrappers::ReceiverStream::new(request_receiver)
        .map(|admitted: AdmittedRequest| admitted.request);
    let mut initial_state = AdapterState::new_connection(Uuid::new_v4());
    let started = match initial {
        InitialMessage::Start {
            start, _admission, ..
        } => {
            let result = worker_service
                .invoke_public_agent_session_v1(
                    start,
                    Box::pin(tail),
                    auth.clone(),
                    |reference, schema| {
                        initial_state.register_provisional(
                            reference,
                            schema,
                            ProvisionalOwner::Initial,
                        )
                    },
                    Surface::Attach,
                )
                .await;
            drop(_admission);
            result
        }
        InitialMessage::ToolStart {
            start, _admission, ..
        } => {
            let token_application = start.application.clone();
            let token_environment = start.environment.clone();
            let token_idempotency_key = start.idempotency_key.clone();
            let result = worker_service
                .invoke_public_tool_session_v1(
                    start,
                    Box::pin(tail),
                    auth.clone(),
                    |identity| {
                        let encoded = encode_session_agent_identity(identity).map_err(|error| {
                            PublicSchemaValueError::new(error.code, error.to_string())
                        })?;
                        keyring
                            .sign(
                                &bindings,
                                &InvocationSessionTokenPayload::Session(SessionTokenPayload {
                                    application: token_application,
                                    environment: token_environment,
                                    agent: encoded,
                                    idempotency_key: token_idempotency_key,
                                    logical_invocation_id: Uuid::nil(),
                                    attachment_id: Uuid::nil(),
                                    expected_attachment_generation: 0,
                                    callee_incarnation: Uuid::nil(),
                                    stream_key_id: keyring.active_key_id().to_string(),
                                }),
                            )
                            .map(|_| ())
                            .map_err(|error| {
                                PublicSchemaValueError::new(error.code, error.to_string())
                            })
                    },
                    Surface::Attach,
                )
                .await;
            drop(_admission);
            result
        }
        InitialMessage::Resume {
            resume, _admission, ..
        } => {
            let result = worker_service
                .resume_public_agent_session_v1(
                    resume,
                    Box::pin(tail),
                    auth.clone(),
                    Surface::Attach,
                )
                .await;
            drop(_admission);
            result
        }
    };
    let started = match started {
        Ok(started) => started,
        Err(error) => {
            let (code, message) = public_start_error(error);
            let _ = send_text(
                &outbound,
                &PublicServerMessage::InvocationRejected {
                    attempt_id: Some(attempt_id),
                    code,
                    message,
                    retryable: false,
                    stderr: None,
                    version: 1,
                },
            )
            .await;
            let _ = outbound
                .send(
                    Message::close_with(CloseCode::Normal, "session rejected"),
                    None,
                )
                .await;
            drop(outbound);
            return;
        }
    };
    if let Err(error) = initial_state.initialize(&started) {
        tracing::warn!(
            attempt_id = %attempt_id,
            error = ?error,
            "Invocation session adapter initialization failed"
        );
        let message = safe_rejection_message(PublicErrorCode::InternalError);
        send_rejection(
            &outbound,
            Some(attempt_id),
            PublicErrorCode::InternalError,
            message.clone(),
        )
        .await;
        close_error(&outbound, &message).await;
        drop(outbound);
        return;
    }
    let _ = setup_complete.send(());
    let state = Arc::new(Mutex::new(initial_state));
    let responses = started.responses;
    {
        let client = handle_client_messages(
            websocket_stream,
            request_sender,
            outbound.clone(),
            state.clone(),
            budgets,
            attempt_id,
        );
        let server = handle_private_responses(
            responses,
            Some(worker_service.clone()),
            outbound.clone(),
            state,
            keyring,
            token_bindings,
            token_key_id,
            attempt_id,
        );
        tokio::pin!(client, server);
        tokio::select! {
            _ = &mut client => {
                let _ = tokio::time::timeout(CLIENT_GONE_DRAIN_TIMEOUT, &mut server).await;
            }
            _ = &mut server => {}
        }
    }
    drop(outbound);
}

fn invocation_session_websocket(
    socket: WebSocketStream,
    config: InvocationSessionConfig,
) -> impl futures::Stream<Item = std::io::Result<Message>>
+ futures::Sink<Message, Error = std::io::Error>
+ Unpin {
    let (sink, stream) = socket.split();
    WebSocketKeepAlive::from_sink_and_stream(
        stream,
        sink,
        config.keep_alive_interval,
        config.max_pong_timeout,
    )
    .map(|result| result.map_err(invocation_session_websocket_error))
}

fn invocation_session_websocket_error(
    error: KeepAliveError<std::io::Error, std::io::Error>,
) -> std::io::Error {
    match error {
        KeepAliveError::Sink(error) | KeepAliveError::Stream(error) => {
            // Wire-level tests cover this adapter.
            if is_websocket_capacity_error(&error) {
                message_too_large_error()
            } else {
                error
            }
        }
        KeepAliveError::Timeout => std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "invocation session Ping confirmation timed out",
        ),
    }
}

async fn read_websocket(
    mut websocket: impl futures::Stream<Item = std::io::Result<Message>> + Unpin,
    incoming: mpsc::Sender<std::io::Result<AdmittedMessage>>,
    budgets: SessionBudgets,
) -> std::io::Result<()> {
    loop {
        let message = tokio::select! {
            _ = incoming.closed() => return Ok(()),
            message = websocket.next() => message,
        };
        match message {
            // Tungstenite queues the Pong and flushes it on the next read.
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            Some(Ok(Message::Close(_))) | None => return Ok(()),
            Some(Err(error)) => return Err(error),
            Some(Ok(message)) => {
                if message_size(&message) > MAX_WEBSOCKET_MESSAGE_SIZE {
                    return Err(message_too_large_error());
                }
                let Ok(admission) = budgets
                    .admit_inbound_frame(message_size(&message).max(1))
                    .await
                else {
                    return Ok(());
                };
                if incoming
                    .send(Ok(AdmittedMessage { message, admission }))
                    .await
                    .is_err()
                {
                    return Ok(());
                }
            }
        }
    }
}

async fn receive_initial<S>(
    websocket: &mut S,
    outbound: &Outbound,
    keyring: &InvocationSessionTokenKeyring,
    bindings: &InvocationSessionTokenBindings,
    environment_id: golem_common::model::environment::EnvironmentId,
) -> Result<Option<InitialMessage>, ()>
where
    S: futures::Stream<Item = std::io::Result<AdmittedMessage>> + Unpin,
{
    loop {
        let Some(message) = websocket.next().await else {
            return Ok(None);
        };
        let AdmittedMessage { message, admission } = match message {
            Ok(message) => message,
            Err(_) => return Ok(None),
        };
        match message {
            Message::Ping(payload) => {
                if outbound.send(Message::pong(payload), None).await.is_err() {
                    return Ok(None);
                }
            }
            Message::Pong(_) => {}
            Message::Close(_) => return Ok(None),
            Message::Binary(bytes) => {
                if bytes.len() > MAX_WEBSOCKET_MESSAGE_SIZE {
                    close_too_large(outbound).await;
                    return Err(());
                }
                close_protocol(outbound, "first application message must be text").await;
                return Err(());
            }
            message @ Message::Text(_) => {
                if message_size(&message) > MAX_WEBSOCKET_MESSAGE_SIZE {
                    close_too_large(outbound).await;
                    return Err(());
                }
                let Message::Text(text) = message else {
                    unreachable!()
                };
                let message = match decode_client_text(text.as_bytes()) {
                    Ok(message) => message,
                    Err(error) => {
                        close_protocol(outbound, &error.message).await;
                        return Err(());
                    }
                };
                return match message {
                    PublicClientMessage::InvocationStart {
                        attempt_id,
                        config,
                        idempotency_key,
                        method_parameters,
                        selector,
                        ..
                    } => Ok(Some(InitialMessage::Start {
                        start: PublicAgentSessionStart {
                            environment_id,
                            selector: *selector,
                            config,
                            idempotency_key,
                            attempt_id,
                            method_parameters,
                        },
                        attempt_id,
                        _admission: admission,
                    })),
                    PublicClientMessage::ToolStart {
                        attempt_id,
                        application,
                        environment,
                        idempotency_key,
                        tool_name,
                        command_path,
                        target,
                        input,
                        stdin,
                        stdout,
                        stderr,
                        env_overlay,
                        expected_deployment_revision,
                        refuse_provisioned_files,
                        ..
                    } => Ok(Some(InitialMessage::ToolStart {
                        start: PublicToolSessionStart {
                            environment_id,
                            application,
                            environment,
                            target,
                            tool_name,
                            command_path,
                            input: *input,
                            stdin,
                            stdout,
                            stderr,
                            idempotency_key,
                            attempt_id,
                            expected_deployment_revision,
                            refuse_provisioned_files,
                            env_overlay,
                        },
                        attempt_id,
                        _admission: admission,
                    })),
                    PublicClientMessage::ResumeAttach {
                        attempt_id,
                        operation,
                        output_cursors,
                        session_token,
                        ..
                    } => {
                        let verified = match keyring.verify(
                            &session_token,
                            InvocationSessionTokenKind::Session,
                            &bindings.account,
                            &bindings.effective_principal,
                        ) {
                            Ok(verified) => verified,
                            Err(error) => {
                                send_rejection(
                                    outbound,
                                    Some(attempt_id),
                                    error.code,
                                    error.to_string(),
                                )
                                .await;
                                return Err(());
                            }
                        };
                        let token_bindings = verified.bindings.clone();
                        let InvocationSessionTokenPayload::Session(session) = verified.payload
                        else {
                            unreachable!("token kind was verified")
                        };
                        let token_key_id = session.stream_key_id.clone();
                        let identity = match decode_session_agent_identity(&session.agent) {
                            Ok(identity) => identity,
                            Err(error) => {
                                send_rejection(
                                    outbound,
                                    Some(attempt_id),
                                    error.code,
                                    error.to_string(),
                                )
                                .await;
                                return Err(());
                            }
                        };
                        let mut verified_cursors = Vec::with_capacity(output_cursors.len());
                        let mut streams = HashSet::new();
                        for token in output_cursors {
                            let verified = match keyring.verify(
                                &token,
                                InvocationSessionTokenKind::Cursor,
                                &bindings.account,
                                &bindings.effective_principal,
                            ) {
                                Ok(verified) => verified,
                                Err(error) => {
                                    send_rejection(
                                        outbound,
                                        Some(attempt_id),
                                        error.code,
                                        error.to_string(),
                                    )
                                    .await;
                                    return Err(());
                                }
                            };
                            let InvocationSessionTokenPayload::Cursor(cursor) = verified.payload
                            else {
                                unreachable!("token kind was verified")
                            };
                            if cursor.parent_logical_invocation_id != session.logical_invocation_id
                                || !streams.insert(cursor.output_durable_stream_id)
                            {
                                send_rejection(
                                    outbound,
                                    Some(attempt_id),
                                    PublicErrorCode::InvalidCursor,
                                    "cursor does not belong to this session or is duplicated",
                                )
                                .await;
                                return Err(());
                            }
                            verified_cursors.push(cursor);
                        }
                        // Clients order cursor tokens by public stream, while the trusted
                        // protocol requires cursors sorted by durable stream ID, which only
                        // the decoded tokens reveal.
                        verified_cursors
                            .sort_by_key(|cursor| cursor.output_durable_stream_id.as_u64_pair());
                        let cursors = verified_cursors
                            .into_iter()
                            .map(|cursor| StreamCursor {
                                stream_id: Some(cursor.output_durable_stream_id.into()),
                                last_observed_offset: Some(cursor.durable_offset),
                            })
                            .collect();
                        Ok(Some(InitialMessage::Resume {
                            resume: PublicAgentSessionResume {
                                environment_id,
                                identity,
                                session,
                                attempt_id,
                                operation: match operation {
                                    PublicResumeOperation::Resume => ResumeOperation::Resume,
                                    PublicResumeOperation::Takeover => ResumeOperation::Takeover,
                                },
                                cursors,
                            },
                            attempt_id,
                            token_bindings,
                            token_key_id,
                            _admission: admission,
                        }))
                    }
                    _ => {
                        close_protocol(
                            outbound,
                            "first application message must start or resume an invocation",
                        )
                        .await;
                        Err(())
                    }
                };
            }
        }
    }
}

async fn handle_client_messages<S>(
    mut websocket: S,
    requests: mpsc::Sender<AdmittedRequest>,
    outbound: Outbound,
    state: Arc<Mutex<AdapterState>>,
    budgets: SessionBudgets,
    attempt_id: Uuid,
) where
    S: futures::Stream<Item = std::io::Result<AdmittedMessage>> + Unpin,
{
    while let Some(message) = websocket.next().await {
        let AdmittedMessage { message, admission } = match message {
            Ok(message) => message,
            Err(_) => return,
        };
        let request = match message {
            Message::Ping(payload) => {
                if outbound.send(Message::pong(payload), None).await.is_err() {
                    return;
                }
                continue;
            }
            Message::Pong(_) => continue,
            Message::Close(_) => return,
            message @ Message::Text(_) => {
                if message_size(&message) > MAX_WEBSOCKET_MESSAGE_SIZE {
                    close_too_large(&outbound).await;
                    return;
                }
                let Message::Text(text) = message else {
                    unreachable!()
                };
                match decode_client_text(text.as_bytes()) {
                    Ok(message) => translate_client_text(message, &state).await,
                    Err(error) => Err(AdapterError::from(error)),
                }
                .map(|request| (request.into_iter().collect(), admission, text.len().max(1)))
            }
            message @ Message::Binary(_) => {
                if message_size(&message) > MAX_WEBSOCKET_MESSAGE_SIZE {
                    close_too_large(&outbound).await;
                    return;
                }
                let Message::Binary(bytes) = message else {
                    unreachable!()
                };
                let size = bytes.len().max(1);
                match decode_binary_message(&bytes) {
                    Ok(message) => translate_client_binary(message, &state).await,
                    Err(error) => Err(AdapterError::from(error)),
                }
                .map(|request| (request, admission, size))
            }
        };
        let (translated, admission, _frame_size): (Vec<TranslatedRequest>, _, _) = match request {
            Ok(request) => request,
            Err(error) => {
                let safe_message = match error.code {
                    // Value diagnostics carry the path and the restriction, not the value.
                    PublicErrorCode::ValidationError | PublicErrorCode::UnsupportedValue => {
                        error.message.clone()
                    }
                    code => safe_rejection_message(code),
                };
                send_rejection(
                    &outbound,
                    Some(attempt_id),
                    error.code,
                    safe_message.clone(),
                )
                .await;
                close_protocol(&outbound, &safe_message).await;
                return;
            }
        };
        // The frame admission is released with the last request that the frame produced.
        let mut admission = Some(admission);
        let count = translated.len();
        for (index, translated) in translated.into_iter().enumerate() {
            let TranslatedRequest {
                request,
                input,
                cancelled_output,
            } = translated;
            if let Some(channel) = cancelled_output {
                outbound.cancel_output(channel).await;
            }
            if let Some(input) = input {
                let admission = match acquire_input_admission(
                    &budgets,
                    input.terminal,
                    input.channel,
                    input.byte_charge,
                )
                .await
                {
                    Ok(admission) => admission,
                    Err(error) => {
                        let safe_message = safe_rejection_message(error.code);
                        send_rejection(
                            &outbound,
                            Some(attempt_id),
                            error.code,
                            safe_message.clone(),
                        )
                        .await;
                        close_protocol(&outbound, &safe_message).await;
                        return;
                    }
                };
                let mut state = state.lock().await;
                let Some(channel) = state.channels.get_mut(&input.channel) else {
                    drop(state);
                    close_protocol(
                        &outbound,
                        "input channel disappeared while admitting a frame",
                    )
                    .await;
                    return;
                };
                channel.pending_input.push_back(admission);
            }
            if requests
                .send(AdmittedRequest {
                    request,
                    _admission: if index + 1 == count {
                        admission.take()
                    } else {
                        None
                    },
                })
                .await
                .is_err()
            {
                return;
            }
        }
    }
}

/// Translates a client text message into a private request. `None` means that the message is
/// dropped: it is a frame of an input that ended at an invalid item.
async fn translate_client_text(
    message: PublicClientMessage,
    state: &Arc<Mutex<AdapterState>>,
) -> Result<Option<TranslatedRequest>, AdapterError> {
    let mut state = state.lock().await;
    match message {
        PublicClientMessage::InputStreamItem {
            channel,
            sequence,
            value,
            ..
        } => {
            let (transport_id, durable_stream_id, epoch, schema) = input_channel(&state, channel)?;
            if state.channels[&channel].invalid_input.is_some() {
                return Ok(None);
            }
            let graph = state.graph.clone().unwrap();
            let provisional_refs = state
                .provisional_refs
                .keys()
                .copied()
                .collect::<HashSet<_>>();
            let next_channel = state.next_channel;
            let next_transport_id = state.next_transport_id;
            let decoded = decode_public_schema_value_with_charge(
                &graph,
                &schema,
                &value,
                PublicStreamReferencePolicy::Provisional,
                |reference, schema| {
                    state.register_provisional(
                        reference,
                        schema,
                        ProvisionalOwner::InputItem {
                            channel,
                            sequence: sequence.0,
                        },
                    )
                },
            );
            let (decoded, byte_charge) = match decoded {
                Ok(decoded) => decoded,
                Err(error) => {
                    state.rollback_provisional_registrations(
                        &provisional_refs,
                        next_channel,
                        next_transport_id,
                    );
                    return end_input_at_invalid_item(
                        &mut state,
                        channel,
                        sequence.0,
                        error.into(),
                    );
                }
            };
            let value = match schema_value_to_proto_with_streams(decoded, |stream| {
                stream.take_host_endpoint::<u64>()
            }) {
                Ok(value) => value,
                Err(_) => {
                    state.rollback_provisional_registrations(
                        &provisional_refs,
                        next_channel,
                        next_transport_id,
                    );
                    return Err(AdapterError::protocol(
                        "failed to transfer nested input stream",
                    ));
                }
            };
            let request = request(invocation_request::Request::InputItem(InputStreamItem {
                transport_stream_id: transport_id,
                sequence: sequence.0,
                payload: Some(input_stream_item::Payload::Value(value)),
                durable_stream_id: Some(durable_stream_id.into()),
                epoch,
            }));
            if let Err(error) = state
                .protocol_state
                .validate_trusted_request(&request)
                .map_err(request_protocol_error)
            {
                state.rollback_provisional_registrations(
                    &provisional_refs,
                    next_channel,
                    next_transport_id,
                );
                return Err(error);
            }
            let channel_state = state.channels.get_mut(&channel).unwrap();
            if sequence.0 == channel_state.next_input_sequence {
                channel_state.next_input_sequence = sequence.0.checked_add(1).ok_or_else(|| {
                    AdapterError::new(PublicErrorCode::InvalidSequence, "sequence overflow")
                })?;
            }
            Ok(Some(TranslatedRequest {
                request,
                input: Some(PendingInput {
                    channel,
                    terminal: false,
                    byte_charge,
                }),
                cancelled_output: None,
            }))
        }
        PublicClientMessage::StreamEnd {
            channel,
            direction,
            sequence,
            outcome,
            ..
        } => {
            if direction == PublicStreamDirection::Input
                && state
                    .channels
                    .get(&channel)
                    .is_some_and(|channel| channel.invalid_input.is_some())
            {
                return Ok(None);
            }
            let request = translate_stream_end(&state, channel, direction, sequence, outcome)?;
            let byte_charge = request.encoded_len().max(1);
            if byte_charge > MAX_LOGICAL_VALUE_SIZE {
                return Err(AdapterError::new(
                    PublicErrorCode::ResourceExhausted,
                    "stream terminal exceeds the logical value limit",
                ));
            }
            state
                .protocol_state
                .validate_received_trusted_request(&request)
                .map_err(request_protocol_error)?;
            let is_input = direction == PublicStreamDirection::Input;
            if !is_input {
                let channel_state = state.channels.get_mut(&channel).unwrap();
                channel_state.terminal = true;
                channel_state.pending_input.clear();
            }
            Ok(Some(TranslatedRequest {
                request,
                input: is_input.then_some(PendingInput {
                    channel,
                    terminal: true,
                    byte_charge,
                }),
                cancelled_output: (!is_input).then_some(channel),
            }))
        }
        PublicClientMessage::InvocationStart { .. }
        | PublicClientMessage::ToolStart { .. }
        | PublicClientMessage::ResumeAttach { .. } => Err(AdapterError::protocol(
            "start and resume messages are only valid as the first application message",
        )),
    }
}

/// Translates a client binary message into private requests. A packed `u8` frame with an invalid
/// byte forwards the bytes before it and then ends the input at the invalid byte. No request means
/// that the frame is dropped: it is a frame of an input that ended at an invalid item.
async fn translate_client_binary(
    message: BinaryMessage,
    state: &Arc<Mutex<AdapterState>>,
) -> Result<Vec<TranslatedRequest>, AdapterError> {
    let mut state = state.lock().await;
    let channel = message.metadata.channel;
    let sequence = message.metadata.sequence.0;
    let mut item_count = message.metadata.item_count.0;
    let mut invalid_byte = None;
    let (transport_id, durable_stream_id, epoch, schema) = input_channel(&state, channel)?;
    if state.channels[&channel].invalid_input.is_some() {
        return Ok(Vec::new());
    }
    let graph = state.graph.as_ref().unwrap();
    let lane = binary_lane(graph, &schema);
    let translated = 'validated: {
        Ok(match (lane, message.metadata.kind) {
            (Some(BinaryMessageKind::InputU8), BinaryMessageKind::InputU8) => {
                if message.metadata.item_count.0 != message.payload.len() as u64 {
                    return Err(AdapterError::new(
                        PublicErrorCode::InvalidSequence,
                        "u8 binary item count does not match payload size",
                    ));
                }
                let mut payload = message.payload;
                match validate_packed_u8(graph, &schema, &payload, PublicErrorCode::ValidationError)
                {
                    Ok(()) => {}
                    Err((0, error)) => break 'validated Err(error),
                    Err((index, error)) => {
                        payload.truncate(index);
                        item_count = index as u64;
                        invalid_byte = Some(error);
                    }
                }
                let byte_charge = payload.len().checked_mul(2).ok_or_else(|| {
                    AdapterError::new(
                        PublicErrorCode::ResourceExhausted,
                        "u8 byte charge overflow",
                    )
                })?;
                (input_stream_item::Payload::PackedU8(payload), byte_charge)
            }
            (Some(BinaryMessageKind::InputBinary), BinaryMessageKind::InputBinary) => {
                if message.metadata.item_count.0 != 1 {
                    return Err(AdapterError::new(
                        PublicErrorCode::InvalidSequence,
                        "binary stream frames contain exactly one logical item",
                    ));
                }
                let value = SchemaValue::Binary(BinaryValuePayload {
                    bytes: message.payload,
                    mime_type: message.metadata.mime_type,
                });
                if let Err(error) =
                    validate_direct_value(graph, &schema, &value, PublicErrorCode::ValidationError)
                {
                    break 'validated Err(error);
                }
                let byte_charge = direct_binary_charge(&value)?;
                let value: ProtoSchemaValue = value
                    .try_into()
                    .map_err(|_| AdapterError::protocol("failed to encode binary input item"))?;
                (input_stream_item::Payload::Value(value), byte_charge)
            }
            _ => {
                return Err(AdapterError::new(
                    PublicErrorCode::InvalidChannel,
                    "binary frame kind does not match the channel element schema",
                ));
            }
        })
    };
    let (payload, byte_charge) = match translated {
        Ok(translated) => translated,
        Err(error) => {
            return Ok(
                end_input_at_invalid_item(&mut state, channel, sequence, error)?
                    .into_iter()
                    .collect(),
            );
        }
    };
    let next_input_sequence = sequence
        .checked_add(item_count)
        .ok_or_else(|| AdapterError::new(PublicErrorCode::InvalidSequence, "sequence overflow"))?;
    let request = request(invocation_request::Request::InputItem(InputStreamItem {
        transport_stream_id: transport_id,
        sequence: message.metadata.sequence.0,
        payload: Some(payload),
        durable_stream_id: Some(durable_stream_id.into()),
        epoch,
    }));
    state
        .protocol_state
        .validate_trusted_request(&request)
        .map_err(request_protocol_error)?;
    let channel_state = state.channels.get_mut(&channel).unwrap();
    if sequence == channel_state.next_input_sequence {
        channel_state.next_input_sequence = next_input_sequence;
    }
    let mut translated = vec![TranslatedRequest {
        request,
        input: Some(PendingInput {
            channel,
            terminal: false,
            byte_charge,
        }),
        cancelled_output: None,
    }];
    if let Some(error) = invalid_byte {
        translated.extend(end_input_at_invalid_item(
            &mut state,
            channel,
            next_input_sequence,
            error,
        )?);
    }
    Ok(translated)
}

async fn handle_private_responses<S>(
    mut responses: S,
    worker_service: Option<Arc<WorkerService>>,
    outbound: Outbound,
    state: Arc<Mutex<AdapterState>>,
    keyring: Arc<InvocationSessionTokenKeyring>,
    bindings: InvocationSessionTokenBindings,
    token_key_id: String,
    attempt_id: Uuid,
) where
    S: futures::Stream<Item = Result<InvocationResponse, tonic::Status>> + Unpin,
{
    while let Some(response) = responses.next().await {
        let response = match response {
            Ok(response) => response,
            Err(status) => {
                tracing::warn!(
                    attempt_id = %attempt_id,
                    error = %status,
                    "Invocation session transport failed"
                );
                fail_session(
                    &outbound,
                    &state,
                    attempt_id,
                    PublicErrorCode::InvocationFailed,
                )
                .await;
                return;
            }
        };
        let (selected, original) = match response.response.as_ref() {
            Some(invocation_response::Response::Ready(ready))
            | Some(invocation_response::Response::Accepted(ready)) => (
                ready.component_revision,
                ready.captured_method_input.as_deref(),
            ),
            _ => (None, None),
        };
        if let (Some(service), Some(revision)) = (&worker_service, selected) {
            let identity = state.lock().await.identity.clone();
            if let Some(identity) = identity
                && matches!(identity.target, SessionInvocationTarget::Method { .. })
            {
                let selected = async {
                    let revision = golem_common::model::component::ComponentRevision::new(revision)
                        .map_err(|error| AdapterError::protocol(error.to_string()))?;
                    let (graph, output) = service
                        .selected_public_method_schema(&identity, revision)
                        .await
                        .map_err(|error| AdapterError::protocol(error.to_string()))?;
                    let mut state = state.lock().await;
                    if state.raw_input.is_none()
                        && state.provisional_refs.is_empty()
                        && let Some(original) = original
                    {
                        let original = golem_common::serialization::deserialize(original)
                            .map_err(|error| AdapterError::protocol(error.to_string()))?;
                        if let golem_common::model::agent::AgentMethodInput::PublicJson(input) =
                            original
                        {
                            state.raw_input = Some(input);
                            state.next_transport_id = 0;
                        }
                    }
                    if let Some(input) = state.raw_input.take() {
                        let json = serde_json::from_str(input.as_str())
                            .map_err(|error| AdapterError::protocol(error.to_string()))?;
                        decode_public_schema_value_with_charge(
                            &graph,
                            &graph.root,
                            &json,
                            PublicStreamReferencePolicy::Provisional,
                            |reference, schema| {
                                state.register_provisional(
                                    reference,
                                    schema,
                                    ProvisionalOwner::Initial,
                                )
                            },
                        )?;
                    }
                    state.graph = Some(graph);
                    state.output_schema = output;
                    Ok::<_, AdapterError>(())
                }
                .await;
                if selected.is_err() {
                    fail_session(
                        &outbound,
                        &state,
                        attempt_id,
                        PublicErrorCode::InternalError,
                    )
                    .await;
                    return;
                }
            }
        }
        let translated = translate_private_response(
            response,
            &state,
            &keyring,
            &bindings,
            &token_key_id,
            attempt_id,
        )
        .await;
        let messages = match translated {
            Ok(messages) => messages,
            Err(error) => {
                tracing::warn!(
                    attempt_id = %attempt_id,
                    error = ?error,
                    "Invocation session response translation failed"
                );
                if !error.repeats_on_resume {
                    fail_session(
                        &outbound,
                        &state,
                        attempt_id,
                        PublicErrorCode::InternalError,
                    )
                    .await;
                    return;
                }
                // A resume would fail the same way, so the attempt ends with a rejection that
                // the client does not retry. The invocation itself continues on the agent.
                send_rejection(
                    &outbound,
                    Some(attempt_id),
                    PublicErrorCode::InternalError,
                    "the server could not translate an invocation session response; the invocation continues on the agent",
                )
                .await;
                let _ = outbound
                    .send(
                        Message::close_with(
                            CloseCode::Error,
                            "invocation session response translation failed",
                        ),
                        None,
                    )
                    .await;
                return;
            }
        };
        for message in messages {
            if let Some(channel) = message.cancel_output_before_send {
                outbound.cancel_output(channel).await;
            }
            let result = if message.preserve_after_output_cancel {
                let Some((channel, byte_charge)) =
                    message.stream_channel.zip(message.stream_byte_charge)
                else {
                    return;
                };
                outbound
                    .send_stream_terminal(message.message, channel, byte_charge)
                    .await
            } else {
                outbound
                    .send(
                        message.message,
                        message.stream_channel.zip(message.stream_byte_charge),
                    )
                    .await
            };
            if result.is_err() {
                return;
            }
        }
        if state.lock().await.protocol_state.is_complete() {
            let _ = outbound
                .send(
                    Message::close_with(CloseCode::Normal, "session complete"),
                    None,
                )
                .await;
            return;
        }
    }
    tracing::warn!(
        attempt_id = %attempt_id,
        "Invocation session response stream ended before the session completed"
    );
    fail_session(
        &outbound,
        &state,
        attempt_id,
        PublicErrorCode::InvocationFailed,
    )
    .await;
}

async fn fail_session(
    outbound: &Outbound,
    state: &Arc<Mutex<AdapterState>>,
    attempt_id: Uuid,
    code: PublicErrorCode,
) {
    let accepted = state.lock().await.tokens.is_some();
    if !accepted {
        send_rejection(
            outbound,
            Some(attempt_id),
            code,
            safe_rejection_message(code),
        )
        .await;
        let _ = outbound
            .send(
                Message::close_with(CloseCode::Error, "invocation failed"),
                None,
            )
            .await;
        return;
    }
    // An attachment failure is not an authoritative invocation outcome. Closing without
    // completion lets the client resume and recover the recorded stream terminals.
    let _ = outbound
        .send(
            Message::close_with(CloseCode::Error, "session attachment failed"),
            None,
        )
        .await;
}

async fn translate_private_response(
    response: InvocationResponse,
    state: &Arc<Mutex<AdapterState>>,
    keyring: &InvocationSessionTokenKeyring,
    bindings: &InvocationSessionTokenBindings,
    token_key_id: &str,
    attempt_id: Uuid,
) -> Result<Vec<TranslatedFrame>, AdapterError> {
    let mut state = state.lock().await;
    state
        .protocol_state
        .validate_response(&response)
        .map_err(AdapterError::protocol)?;
    let response = response
        .response
        .ok_or_else(|| AdapterError::protocol("private response has no payload"))?;
    let ready = matches!(response, invocation_response::Response::Ready(_));
    match response {
        invocation_response::Response::Accepted(accepted)
        | invocation_response::Response::Ready(accepted) => {
            let mut message = translate_accepted(
                &mut state,
                accepted,
                keyring,
                bindings,
                token_key_id,
                attempt_id,
            )?;
            if ready {
                let PublicServerMessage::InvocationAccepted {
                    attempt_id,
                    agent_id,
                    idempotency_key,
                    mappings,
                    session_token,
                    version,
                    ..
                } = message
                else {
                    unreachable!()
                };
                message = PublicServerMessage::InvocationReady {
                    attempt_id,
                    agent_id,
                    idempotency_key,
                    mappings,
                    session_token,
                    version,
                };
            }
            Ok(vec![frame(text_message(&message)?)])
        }
        invocation_response::Response::Rejected(rejected) => {
            let code = rejection_code(&rejected);
            tracing::warn!(
                attempt_id = %attempt_id,
                reason = rejected.reason,
                public_code = ?code,
                error = %rejected.error,
                worker_error = ?rejected.worker_error,
                "Private invocation session response was rejected"
            );
            let message = match agent_failure(rejected.worker_error.as_ref()) {
                Some(failure) => PublicServerMessage::InvocationRejected {
                    attempt_id: Some(attempt_id),
                    code: failure.code,
                    message: failure.message,
                    retryable: false,
                    stderr: failure.stderr,
                    version: 1,
                },
                None => PublicServerMessage::InvocationRejected {
                    attempt_id: Some(attempt_id),
                    code,
                    message: pending_bound_message(rejected.worker_error.as_ref())
                        .unwrap_or_else(|| safe_rejection_message(code)),
                    retryable: matches!(
                        code,
                        PublicErrorCode::ResourceExhausted | PublicErrorCode::RoutingMiss
                    ),
                    stderr: None,
                    version: 1,
                },
            };
            Ok(vec![frame(text_message(&message)?)])
        }
        invocation_response::Response::Result(result) => {
            translate_result(&mut state, result, keyring)
        }
        invocation_response::Response::OutputItem(item) => {
            translate_output_item(&mut state, item, keyring)
        }
        invocation_response::Response::StreamEnd(end) => {
            translate_stream_terminal(&mut state, end, keyring)
        }
        invocation_response::Response::InputAck(ack) => {
            let mut mappings = Vec::new();
            for mapping in ack.new_stream_mappings {
                let transport_id = mapping.transport_stream_id;
                if let Some(mapping) = state.replayed_public_mapping(&mapping)? {
                    mappings.push(mapping);
                } else {
                    state.add_private_mapping(mapping)?;
                    mappings.push(state.expose_transport(transport_id, None, keyring)?);
                }
            }
            let channel = channel_for_transport(&state, ack.transport_stream_id)?;
            let channel_state = state.channels.get_mut(&channel).ok_or_else(|| {
                AdapterError::protocol("acknowledged input channel is unavailable")
            })?;
            let admission = channel_state.pending_input.pop_front().ok_or_else(|| {
                AdapterError::protocol("input acknowledgement has no pending public frame")
            })?;
            let terminal = admission.terminal;
            let highest_contiguous_sequence = if terminal {
                ack.highest_contiguous_sequence
            } else {
                ack.highest_contiguous_sequence
                    .checked_add(1)
                    .ok_or_else(|| {
                        AdapterError::new(
                            PublicErrorCode::InvalidSequence,
                            "private input acknowledgement sequence overflow",
                        )
                    })?
            };
            channel_state.next_input_sequence = highest_contiguous_sequence;
            if terminal {
                channel_state.terminal = true;
                if let Some(InvalidInput::Ended { message }) = channel_state
                    .invalid_input
                    .take_if(|invalid| matches!(invalid, InvalidInput::Ended { .. }))
                {
                    channel_state.invalid_input = Some(InvalidInput::Dropped);
                    let message = text_message(&PublicServerMessage::StreamEnd {
                        channel,
                        direction: PublicStreamDirection::Input,
                        cursor_token: None,
                        outcome: PublicStreamOutcome::Failed {
                            error: PublicStreamError::Interrupted { message },
                        },
                        sequence: DecimalU64(ack.highest_contiguous_sequence),
                        version: 1,
                    })?;
                    return Ok(vec![cancel_frame(message, channel)]);
                }
            }
            Ok(vec![frame(text_message(
                &PublicServerMessage::InputStreamAck {
                    channel,
                    highest_contiguous_sequence: DecimalU64(highest_contiguous_sequence),
                    mappings,
                    terminal,
                    version: 1,
                },
            )?)])
        }
        invocation_response::Response::AttachmentRevoked(_revoked) => Ok(vec![frame(
            text_message(&PublicServerMessage::AttachmentRevoked {
                reason: PublicAttachmentRevokedReason::Replaced,
                version: 1,
            })?,
        )]),
        invocation_response::Response::Finished(finished) => {
            let outcome = match finished.outcome {
                Some(invocation_session_completion::Outcome::Success(_)) => {
                    PublicInvocationOutcome::Success
                }
                Some(invocation_session_completion::Outcome::Failure(failure)) => {
                    tracing::warn!(
                        attempt_id = %attempt_id,
                        kind = failure.kind,
                        code = %failure.code,
                        message = %failure.message,
                        worker_error = ?failure.worker_error,
                        "Invocation session finished with failure"
                    );
                    match agent_failure(failure.worker_error.as_ref()) {
                        Some(failure) => PublicInvocationOutcome::Failure {
                            code: failure.code,
                            message: failure.message,
                            stderr: failure.stderr,
                        },
                        None => PublicInvocationOutcome::Failure {
                            code: PublicErrorCode::InvocationFailed,
                            message: "invocation failed".to_string(),
                            stderr: None,
                        },
                    }
                }
                None => {
                    tracing::warn!(
                        attempt_id = %attempt_id,
                        "Invocation session finished without an outcome"
                    );
                    PublicInvocationOutcome::Failure {
                        code: PublicErrorCode::InvocationFailed,
                        message: "invocation failed".to_string(),
                        stderr: None,
                    }
                }
            };
            Ok(vec![frame(text_message(
                &PublicServerMessage::InvocationFinished {
                    outcome,
                    version: 1,
                },
            )?)])
        }
    }
}

fn translate_accepted(
    state: &mut AdapterState,
    accepted: InvocationAccepted,
    keyring: &InvocationSessionTokenKeyring,
    bindings: &InvocationSessionTokenBindings,
    token_key_id: &str,
    attempt_id: Uuid,
) -> Result<PublicServerMessage, AdapterError> {
    let accepted_attempt = accepted
        .attempt_id
        .as_ref()
        .map(|value| required_uuid(Some(value), "accepted attempt id"))
        .transpose()?
        .unwrap_or(attempt_id);
    if accepted_attempt != attempt_id {
        return Err(AdapterError::new(
            PublicErrorCode::AttemptConflict,
            "accepted attempt does not match the requested attempt",
        ));
    }
    let attachment_id = accepted
        .attachment_id
        .as_ref()
        .map(|value| required_uuid(Some(value), "attachment id"))
        .transpose()?
        .unwrap_or(Uuid::nil());
    let callee_incarnation = accepted
        .callee_fingerprint
        .as_ref()
        .map(|value| required_uuid(Some(value), "callee fingerprint"))
        .transpose()?
        .unwrap_or_else(|| deterministic_uuid(b"non-durable-callee"));
    let idempotency_key: InvocationId = accepted
        .idempotency_key
        .ok_or_else(|| AdapterError::protocol("accepted response has no idempotency key"))?
        .into();
    let agent_id: golem_common::model::AgentId = accepted
        .agent_id
        .ok_or_else(|| AdapterError::protocol("accepted response has no agent identity"))?
        .try_into()
        .map_err(|_| AdapterError::protocol("accepted response has invalid agent identity"))?;
    let identity = state
        .identity
        .as_mut()
        .ok_or_else(|| AdapterError::protocol("session identity is unavailable"))?;
    if identity.agent_id != agent_id {
        return Err(AdapterError::protocol(
            "accepted agent identity differs from the pinned invocation",
        ));
    }
    if let Some(revision) = accepted.component_revision {
        identity.component_revision = Some(revision);
    }
    match &identity.target {
        SessionInvocationTarget::Method { method, .. } => {
            if accepted.method_name.as_deref() != Some(method) {
                return Err(AdapterError::protocol(
                    "accepted method differs from the pinned invocation",
                ));
            }
            if accepted.tool_name.is_some() || !accepted.command_path.is_empty() {
                return Err(AdapterError::protocol(
                    "accepted target unexpectedly names a native tool",
                ));
            }
        }
        SessionInvocationTarget::ExternalTool {
            tool_name,
            command_path,
            ..
        } => {
            if accepted.method_name.is_some()
                || accepted.tool_name.as_deref() != Some(tool_name)
                || accepted.command_path != *command_path
            {
                return Err(AdapterError::protocol(
                    "accepted native tool metadata differs from the pinned invocation",
                ));
            }
        }
    }
    let logical_invocation_id = invocation_uuid(&agent_id, &idempotency_key, callee_incarnation);
    state.tokens = Some(TokenContext {
        bindings: bindings.clone(),
        key_id: token_key_id.to_string(),
        logical_invocation_id,
    });
    state.attachment_epoch = accepted.epoch;
    let encoded_identity = encode_session_agent_identity(identity)
        .map_err(|error| AdapterError::new(error.code, error.to_string()))?;
    let session_token = keyring
        .sign(
            bindings,
            &InvocationSessionTokenPayload::Session(SessionTokenPayload {
                application: state.application.clone().unwrap_or_default(),
                environment: state.environment.clone().unwrap_or_default(),
                agent: encoded_identity,
                idempotency_key: idempotency_key.to_string(),
                logical_invocation_id,
                attachment_id,
                expected_attachment_generation: accepted.epoch,
                callee_incarnation,
                stream_key_id: token_key_id.to_string(),
            }),
        )
        .map_err(|error| AdapterError::new(error.code, error.to_string()))?;
    if accepted.tool_name.is_some() {
        for mapping in &accepted.stream_mappings {
            let Some(role) = mapping.tool_byte_stream_role else {
                continue;
            };
            let role = match ToolByteStreamRole::try_from(role) {
                Ok(ToolByteStreamRole::Stdin) => PublicByteStreamRole::Stdin,
                Ok(ToolByteStreamRole::Stdout) => PublicByteStreamRole::Stdout,
                Ok(ToolByteStreamRole::Stderr) => PublicByteStreamRole::Stderr,
                Err(_) => continue,
            };
            state.byte_roles.insert(mapping.transport_stream_id, role);
        }
    }
    for mapping in accepted.stream_mappings {
        state.add_private_mapping(mapping)?;
    }
    let transport_ids = state.private_mappings.keys().copied().collect::<Vec<_>>();
    let mut mappings = Vec::with_capacity(transport_ids.len());
    for transport_id in transport_ids {
        let byte_schema = state
            .byte_roles
            .contains_key(&transport_id)
            .then(SchemaType::u8);
        mappings.push(state.expose_transport(transport_id, byte_schema.as_ref(), keyring)?);
    }
    Ok(PublicServerMessage::InvocationAccepted {
        attempt_id,
        invocation_id: golem_common::model::OwnedInvocationId::new(
            match accepted.tool_name.filter(|_| state.standalone_tool) {
                Some(name) => golem_common::model::InvocationOwner::Tool(
                    golem_common::model::tool::ToolName::try_from(name)
                        .map_err(AdapterError::protocol)?,
                ),
                None => golem_common::model::InvocationOwner::Agent(agent_id),
            },
            idempotency_key,
        ),
        agent_id,
        idempotency_key,
        mappings,
        session_token,
        version: 1,
    })
}

fn translate_result(
    state: &mut AdapterState,
    result: InvocationSessionResult,
    keyring: &InvocationSessionTokenKeyring,
) -> Result<Vec<TranslatedFrame>, AdapterError> {
    for mapping in result.new_stream_mappings {
        if state.replayed_public_mapping(&mapping)?.is_none() {
            state.add_private_mapping(mapping)?;
        }
    }
    let mut mappings = Vec::new();
    let result = match result.result {
        Some(invocation_session_result::Result::NoResult(_)) => PublicInvocationResult::None,
        Some(invocation_session_result::Result::MethodResult(value))
            if state.output_schema.is_none() =>
        {
            let value = decode_public_session_schema_value(value)
                .map_err(|_| AdapterError::protocol("private result value is malformed"))?;
            if !matches!(value, SchemaValue::Tuple { elements } if elements.is_empty()) {
                return Err(AdapterError::protocol(
                    "private invocation returned a value for a unit method",
                ));
            }
            PublicInvocationResult::None
        }
        Some(invocation_session_result::Result::MethodResult(value)) => {
            let schema = state.output_schema.clone().unwrap();
            let value = decode_public_session_schema_value(value)
                .map_err(|_| AdapterError::protocol("private result value is malformed"))?;
            let graph = state.graph.clone().unwrap();
            let (value, _) = encode_public_schema_value_with_charge(
                &graph,
                &schema,
                &value,
                |stream, element| {
                    let (reference, mapping) =
                        state.expose_output_reference(stream, element, keyring)?;
                    mappings.push(mapping);
                    Ok(reference)
                },
            )?;
            let graph = SchemaGraph {
                defs: reachable_defs(&graph, &schema),
                root: schema,
            };
            PublicInvocationResult::Value { graph, value }
        }
        Some(invocation_session_result::Result::ToolResult(value)) => {
            use golem_api_grpc::proto::golem::worker::{
                public_external_tool_result, public_tool_error, public_tool_rpc_error,
            };
            let decode_typed = |typed: golem_schema::proto::golem::schema::TypedSchemaValue,
                                state: &mut AdapterState,
                                mappings: &mut Vec<PublicStreamMapping>|
             -> Result<PublicTypedValue, AdapterError> {
                let graph: SchemaGraph = typed
                    .graph
                    .ok_or_else(|| {
                        AdapterError::protocol("private typed tool result has no schema")
                    })?
                    .try_into()
                    .map_err(AdapterError::protocol)?;
                let value = decode_public_session_schema_value(typed.value.ok_or_else(|| {
                    AdapterError::protocol("private typed tool result has no value")
                })?)
                .map_err(AdapterError::protocol)?;
                let root = graph.root.clone();
                state.graph = Some(graph.clone());
                let (value, _) = encode_public_schema_value_with_charge(
                    &graph,
                    &root,
                    &value,
                    |stream, element| {
                        let (reference, mapping) =
                            state.expose_output_reference(stream, element, keyring)?;
                        mappings.push(mapping);
                        Ok(reference)
                    },
                )?;
                Ok::<_, PublicSchemaValueError>(PublicTypedValue { graph, value })
                    .map_err(AdapterError::from)
            };
            match value
                .result
                .ok_or_else(|| AdapterError::protocol("private tool result has no payload"))?
            {
                public_external_tool_result::Result::Success(success) => {
                    let result = success
                        .result
                        .map(|typed| decode_typed(typed, state, &mut mappings))
                        .transpose()?;
                    PublicInvocationResult::ToolSuccess { result }
                }
                public_external_tool_result::Result::Error(error) => {
                    let (code, message, custom_error) = match error.error.ok_or_else(|| {
                        AdapterError::protocol("private tool error has no payload")
                    })? {
                        public_tool_rpc_error::Error::ProtocolError(message) => {
                            ("protocol-error", Some(message), None)
                        }
                        public_tool_rpc_error::Error::Denied(message) => {
                            ("denied", Some(message), None)
                        }
                        public_tool_rpc_error::Error::NotFound(message) => {
                            ("not-found", Some(message), None)
                        }
                        public_tool_rpc_error::Error::RemoteInternalError(message) => {
                            ("remote-internal-error", Some(message), None)
                        }
                        public_tool_rpc_error::Error::Cancelled(_) => ("cancelled", None, None),
                        public_tool_rpc_error::Error::ResourceExhausted(message) => {
                            ("resource-exhausted", Some(message), None)
                        }
                        public_tool_rpc_error::Error::RemoteToolError(error) => {
                            match error.error.ok_or_else(|| {
                                AdapterError::protocol("private remote tool error has no payload")
                            })? {
                                public_tool_error::Error::CustomError(error) => (
                                    "custom-error",
                                    Some(error.name),
                                    Some(decode_typed(
                                        error.payload.ok_or_else(|| {
                                            AdapterError::protocol(
                                                "private custom tool error has no payload",
                                            )
                                        })?,
                                        state,
                                        &mut mappings,
                                    )?),
                                ),
                                public_tool_error::Error::InvalidToolName(message) => {
                                    ("invalid-tool-name", Some(message), None)
                                }
                                public_tool_error::Error::InvalidInput(message) => {
                                    ("invalid-input", Some(message), None)
                                }
                                public_tool_error::Error::ConstraintViolation(message) => {
                                    ("constraint-violation", Some(message), None)
                                }
                                public_tool_error::Error::InvalidResult(message) => {
                                    ("invalid-result", Some(message), None)
                                }
                                public_tool_error::Error::InvalidCommandPath(path) => {
                                    ("invalid-command-path", Some(path.values.join("/")), None)
                                }
                            }
                        }
                    };
                    PublicInvocationResult::ToolFailure {
                        code: code.to_string(),
                        message,
                        custom_error,
                    }
                }
            }
        }
        None => return Err(AdapterError::protocol("private result has no payload")),
    };
    Ok(vec![frame(text_message(
        &PublicServerMessage::InvocationResult {
            mappings,
            result: Box::new(result),
            version: 1,
        },
    )?)])
}

fn translate_output_item(
    state: &mut AdapterState,
    item: OutputStreamItem,
    keyring: &InvocationSessionTokenKeyring,
) -> Result<Vec<TranslatedFrame>, AdapterError> {
    for mapping in item.new_stream_mappings {
        if state.replayed_public_mapping(&mapping)?.is_none() {
            state.add_private_mapping(mapping)?;
        }
    }
    let channel = channel_for_transport(state, item.transport_stream_id)?;
    let schema = state.channels.get(&channel).unwrap().schema.clone();
    let cursor_token = sign_cursor_token(keyring, state, channel, item.durable_offset.clone())?;
    if !item.packed_u8.is_empty() {
        let graph = state.graph.as_ref().unwrap();
        validate_packed_u8(
            graph,
            &schema,
            &item.packed_u8,
            PublicErrorCode::ProtocolError,
        )
        .map_err(|(_, error)| error)?;
        let byte_charge = item.packed_u8.len().checked_mul(2).ok_or_else(|| {
            AdapterError::new(
                PublicErrorCode::ResourceExhausted,
                "u8 byte charge overflow",
            )
        })?;
        let message = BinaryMessage {
            metadata: BinaryMessageMetadata {
                channel,
                cursor_token: Some(cursor_token),
                item_count: DecimalU64(item.logical_item_count),
                kind: BinaryMessageKind::OutputU8,
                mime_type: None,
                sequence: DecimalU64(item.producer_sequence),
                version: 1,
            },
            payload: item.packed_u8,
        };
        return Ok(vec![stream_frame(
            Message::binary(encode_binary_message(&message)?),
            channel,
            byte_charge,
        )]);
    }
    let value = item
        .value
        .ok_or_else(|| AdapterError::protocol("private output item has no value"))?;
    let value = decode_public_session_schema_value(value)
        .map_err(|_| AdapterError::protocol("private output item is malformed"))?;
    if binary_lane(state.graph.as_ref().unwrap(), &schema) == Some(BinaryMessageKind::InputBinary) {
        validate_direct_value(
            state.graph.as_ref().unwrap(),
            &schema,
            &value,
            PublicErrorCode::ProtocolError,
        )?;
        let byte_charge = direct_binary_charge(&value)?;
        let SchemaValue::Binary(binary) = value else {
            return Err(AdapterError::protocol(
                "private binary stream item has the wrong schema value",
            ));
        };
        let message = BinaryMessage {
            metadata: BinaryMessageMetadata {
                channel,
                cursor_token: Some(cursor_token),
                item_count: DecimalU64(1),
                kind: BinaryMessageKind::OutputBinary,
                mime_type: binary.mime_type,
                sequence: DecimalU64(item.producer_sequence),
                version: 1,
            },
            payload: binary.bytes,
        };
        return Ok(vec![stream_frame(
            Message::binary(encode_binary_message(&message)?),
            channel,
            byte_charge,
        )]);
    }
    let graph = state.graph.clone().unwrap();
    let mut mappings = Vec::new();
    let (value, byte_charge) =
        encode_public_schema_value_with_charge(&graph, &schema, &value, |stream, element| {
            let (reference, mapping) = state.expose_output_reference(stream, element, keyring)?;
            mappings.push(mapping);
            Ok(reference)
        })?;
    Ok(vec![stream_frame(
        text_message(&PublicServerMessage::OutputStreamItem {
            channel,
            cursor_token,
            mappings,
            sequence: DecimalU64(item.producer_sequence),
            value,
            version: 1,
        })?,
        channel,
        byte_charge,
    )])
}

fn translate_stream_terminal(
    state: &mut AdapterState,
    end: StreamEnd,
    keyring: &InvocationSessionTokenKeyring,
) -> Result<Vec<TranslatedFrame>, AdapterError> {
    let channel = channel_for_transport(state, end.transport_stream_id)?;
    let direction = match StreamDirection::try_from(end.direction) {
        Ok(StreamDirection::Input) => PublicStreamDirection::Input,
        Ok(StreamDirection::Output) => PublicStreamDirection::Output,
        _ => return Err(AdapterError::protocol("unknown stream terminal direction")),
    };
    if state.channels[&channel].direction != direction {
        return Err(AdapterError::protocol(
            "stream terminal direction does not match channel",
        ));
    }
    let terminal: golem_common::model::durable_stream::StreamTerminal = end
        .outcome
        .ok_or_else(|| AdapterError::protocol("stream terminal has no outcome"))?
        .try_into()
        .map_err(|_| AdapterError::protocol("invalid stream terminal outcome"))?;
    let outcome = PublicStreamOutcome::try_from(terminal)
        .map_err(|_| AdapterError::protocol("invalid public stream terminal outcome"))?;
    let cursor_token = if direction == PublicStreamDirection::Output {
        Some(sign_cursor_token(
            keyring,
            state,
            channel,
            end.durable_offset,
        )?)
    } else {
        None
    };
    let channel_state = state.channels.get_mut(&channel).unwrap();
    channel_state.terminal = true;
    let message = text_message(&PublicServerMessage::StreamEnd {
        channel,
        direction,
        cursor_token,
        outcome,
        sequence: DecimalU64(end.producer_sequence),
        version: 1,
    })?;
    if direction == PublicStreamDirection::Input {
        channel_state.pending_input.clear();
        Ok(vec![cancel_frame(message, channel)])
    } else {
        let byte_charge = message_size(&message).max(1);
        Ok(vec![stream_terminal_frame(message, channel, byte_charge)])
    }
}

/// Ends an input stream at an item that fails validation, instead of failing the session.
///
/// Only a value error of the next expected item ends the input; every other error stays fatal.
/// The private terminal is a `Protocol` `interrupted` failure. After a consumer cancellation of
/// the input, the item and the frames after it are dropped like the other discarded frames.
fn end_input_at_invalid_item(
    state: &mut AdapterState,
    channel: u32,
    sequence: u64,
    error: AdapterError,
) -> Result<Option<TranslatedRequest>, AdapterError> {
    use golem_common::model::durable_stream::{StreamError, StreamTerminal};
    let reason = match error.code {
        PublicErrorCode::ValidationError => "does not satisfy the element schema",
        PublicErrorCode::UnsupportedValue => "contains an unsupported value",
        _ => return Err(error),
    };
    let channel_state = &state.channels[&channel];
    let transport_id = channel_state.transport_id;
    if state.protocol_state.input_consumer_cancelled(transport_id) {
        state.channels.get_mut(&channel).unwrap().invalid_input = Some(InvalidInput::Dropped);
        return Ok(None);
    }
    match state.protocol_state.next_input_sequence(transport_id) {
        Some(next) if next == sequence => {}
        Some(next) if sequence > next => {
            return Err(AdapterError::new(
                PublicErrorCode::InputGap,
                format!("input expected sequence {next}, got {sequence}"),
            ));
        }
        Some(_) => {
            return Err(AdapterError::new(
                PublicErrorCode::InputConflict,
                "input retry conflicts with a committed item",
            ));
        }
        None => return Err(error),
    }
    let durable_stream_id = channel_state
        .durable
        .as_ref()
        .ok_or_else(|| AdapterError::protocol("input channel has no durable mapping"))?
        .durable_stream_id;
    let message = format!("input item {sequence} {reason}: {}", error.message);
    let outcome = StreamTerminal::Failed(StreamError::Interrupted(message.clone()))
        .try_into()
        .map_err(|_| AdapterError::protocol("invalid private stream terminal outcome"))?;
    let request = request(invocation_request::Request::StreamEnd(StreamEnd {
        transport_stream_id: transport_id,
        producer_sequence: sequence,
        direction: StreamDirection::Input as i32,
        outcome: Some(outcome),
        authored_by: StreamTerminalAuthor::Protocol as i32,
        durable_stream_id: Some(durable_stream_id.into()),
        epoch: state.attachment_epoch,
        durable_offset: Vec::new(),
    }));
    state
        .protocol_state
        .validate_trusted_request(&request)
        .map_err(request_protocol_error)?;
    let byte_charge = request.encoded_len().max(1);
    state.channels.get_mut(&channel).unwrap().invalid_input = Some(InvalidInput::Ended { message });
    Ok(Some(TranslatedRequest {
        request,
        input: Some(PendingInput {
            channel,
            terminal: true,
            byte_charge,
        }),
        cancelled_output: None,
    }))
}

/// The public outcome of an input that the server ended, from its private high-water.
fn public_server_outcome(
    mapping: &DurableStreamMapping,
) -> Result<Option<PublicStreamOutcome>, AdapterError> {
    let Some(high_water) = &mapping.high_water else {
        return Ok(None);
    };
    let Some(outcome) = high_water.server_outcome.clone() else {
        return Ok(None);
    };
    if !high_water.terminal {
        return Err(AdapterError::protocol(
            "an open input high-water has a server outcome",
        ));
    }
    let terminal: golem_common::model::durable_stream::StreamTerminal = outcome
        .try_into()
        .map_err(|_| AdapterError::protocol("invalid input server outcome"))?;
    PublicStreamOutcome::try_from(terminal)
        .map(Some)
        .map_err(|_| AdapterError::protocol("invalid public input server outcome"))
}

fn input_channel(
    state: &AdapterState,
    channel: u32,
) -> Result<(u64, Uuid, u64, SchemaType), AdapterError> {
    let channel_state = state.channels.get(&channel).ok_or_else(|| {
        AdapterError::new(PublicErrorCode::InvalidChannel, "unknown stream channel")
    })?;
    if channel_state.direction != PublicStreamDirection::Input || !channel_state.exposed {
        return Err(AdapterError::new(
            PublicErrorCode::InvalidChannel,
            "stream channel is not an input channel",
        ));
    }
    let durable = channel_state
        .durable
        .as_ref()
        .ok_or_else(|| AdapterError::protocol("input channel has no durable mapping"))?;
    Ok((
        channel_state.transport_id,
        durable.durable_stream_id,
        state.attachment_epoch,
        channel_state.schema.clone(),
    ))
}

fn translate_stream_end(
    state: &AdapterState,
    channel: u32,
    direction: PublicStreamDirection,
    sequence: DecimalU64,
    outcome: PublicStreamOutcome,
) -> Result<InvocationRequest, AdapterError> {
    let attachment_epoch = state.attachment_epoch;
    let channel_state = state.channels.get(&channel).ok_or_else(|| {
        AdapterError::new(PublicErrorCode::InvalidChannel, "unknown stream channel")
    })?;
    if channel_state.direction != direction || !channel_state.exposed {
        return Err(AdapterError::new(
            PublicErrorCode::InvalidChannel,
            "stream channel is not open",
        ));
    }
    let durable = channel_state
        .durable
        .as_ref()
        .ok_or_else(|| AdapterError::protocol("stream channel has no durable mapping"))?;
    let consumer_cancelled = matches!(&outcome, PublicStreamOutcome::ConsumerCancelled { .. });
    if consumer_cancelled != (direction == PublicStreamDirection::Output) {
        return Err(AdapterError::protocol(
            "stream terminal outcome is invalid for client direction",
        ));
    }
    let terminal: golem_common::model::durable_stream::StreamTerminal = outcome
        .try_into()
        .map_err(|_| AdapterError::protocol("invalid stream terminal outcome"))?;
    let outcome = terminal
        .try_into()
        .map_err(|_| AdapterError::protocol("invalid private stream terminal outcome"))?;
    Ok(request(invocation_request::Request::StreamEnd(StreamEnd {
        transport_stream_id: channel_state.transport_id,
        producer_sequence: sequence.0,
        direction: match direction {
            PublicStreamDirection::Input => StreamDirection::Input as i32,
            PublicStreamDirection::Output => StreamDirection::Output as i32,
        },
        outcome: Some(outcome),
        authored_by: StreamTerminalAuthor::Guest as i32,
        durable_stream_id: Some(durable.durable_stream_id.into()),
        epoch: attachment_epoch,
        durable_offset: Vec::new(),
    })))
}

fn sign_stream_token(
    keyring: &InvocationSessionTokenKeyring,
    tokens: &TokenContext,
    private: &PrivateMapping,
) -> Result<String, AdapterError> {
    let handle = private.mapping.handle.as_ref().unwrap();
    let producer: golem_common::model::AgentId = handle
        .producer
        .ok_or_else(|| AdapterError::protocol("stream mapping has no producer"))?
        .try_into()
        .map_err(|_| AdapterError::protocol("stream mapping producer is invalid"))?;
    let producer_incarnation = required_uuid(
        handle.expected_producer_fingerprint.as_ref(),
        "producer fingerprint",
    )?;
    let component_revision = handle
        .component_revision
        .ok_or_else(|| AdapterError::protocol("stream mapping has no pinned component revision"))?;
    let mapping_id = mapping_uuid(
        tokens.logical_invocation_id,
        private.durable_stream_id,
        private.direction,
    );
    keyring
        .sign_with_key_id(
            &tokens.key_id,
            &tokens.bindings,
            &InvocationSessionTokenPayload::Stream(StreamTokenPayload {
                parent_logical_invocation_id: tokens.logical_invocation_id,
                durable_stream_id: private.durable_stream_id,
                producer: producer.to_string(),
                producer_incarnation,
                component_revision,
                schema_fingerprint: private.schema_fingerprint,
                role: match private.direction {
                    PublicStreamDirection::Input => StreamTokenRole::Input,
                    PublicStreamDirection::Output => StreamTokenRole::Output,
                },
                durable_mapping_id: mapping_id,
            }),
        )
        .map_err(|error| AdapterError::new(error.code, error.to_string()))
}

fn sign_cursor_token(
    keyring: &InvocationSessionTokenKeyring,
    state: &AdapterState,
    channel: u32,
    durable_offset: Vec<u8>,
) -> Result<String, AdapterError> {
    let channel = state
        .channels
        .get(&channel)
        .ok_or_else(|| AdapterError::protocol("output channel is unavailable"))?;
    let durable = channel
        .durable
        .as_ref()
        .ok_or_else(|| AdapterError::protocol("output channel has no durable mapping"))?;
    let tokens = state
        .tokens
        .as_ref()
        .ok_or_else(|| AdapterError::protocol("invocation was not accepted"))?;
    keyring
        .sign(
            &tokens.bindings,
            &InvocationSessionTokenPayload::Cursor(CursorTokenPayload {
                parent_logical_invocation_id: tokens.logical_invocation_id,
                output_durable_stream_id: durable.durable_stream_id,
                durable_offset,
            }),
        )
        .map_err(|error| AdapterError::new(error.code, error.to_string()))
}

fn token_bindings(auth: &AuthCtx) -> InvocationSessionTokenBindings {
    let effective_principal = match auth {
        AuthCtx::System => "system".to_string(),
        AuthCtx::User(user) => format!("user:{}", user.account_id),
        AuthCtx::Agent(agent) => format!("agent:{}", agent.account_id),
        AuthCtx::AdminImpersonation(admin) => format!(
            "admin:{}:as:{}",
            admin.admin_account_id, admin.target_account_id
        ),
    };
    InvocationSessionTokenBindings {
        account: auth.access_account_id().to_string(),
        effective_principal,
        issued_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    }
}

pub(crate) fn public_start_error(error: PublicAgentSessionStartError) -> (PublicErrorCode, String) {
    match error {
        PublicAgentSessionStartError::Protocol(error) => (error.code, error.message),
        PublicAgentSessionStartError::Worker(error) => {
            let code = match &error {
                WorkerServiceError::TypeChecker(_)
                | WorkerServiceError::GolemError(WorkerExecutorError::NotAnAgent { .. })
                | WorkerServiceError::RegistryServiceError(RegistryServiceError::BadRequest(_)) => {
                    PublicErrorCode::ValidationError
                }
                WorkerServiceError::AuthError(AuthServiceError::Unauthorized(_))
                | WorkerServiceError::AgentAccessDenied { .. }
                | WorkerServiceError::RegistryServiceError(
                    RegistryServiceError::Unauthorized(_)
                    | RegistryServiceError::CouldNotAuthenticate(_),
                ) => PublicErrorCode::Unauthorized,
                WorkerServiceError::ComponentNotFound(_)
                | WorkerServiceError::AgentNotFound(_)
                | WorkerServiceError::RegistryServiceError(RegistryServiceError::NotFound(_)) => {
                    PublicErrorCode::NotFound
                }
                WorkerServiceError::GolemError(
                    WorkerExecutorError::DeploymentRevisionMismatch { .. },
                ) => PublicErrorCode::DeploymentRevisionMismatch,
                WorkerServiceError::GolemError(WorkerExecutorError::ToolProvisionsFiles {
                    ..
                }) => PublicErrorCode::ToolProvisionsFiles,
                _ => PublicErrorCode::InternalError,
            };
            (code, error.to_safe_string())
        }
    }
}

fn rejection_code(rejected: &InvocationRejected) -> PublicErrorCode {
    match InvocationRejectionReason::try_from(rejected.reason) {
        Ok(InvocationRejectionReason::Validation) => PublicErrorCode::ValidationError,
        Ok(InvocationRejectionReason::Unauthorized) => PublicErrorCode::Unauthorized,
        Ok(InvocationRejectionReason::NotFound) => PublicErrorCode::NotFound,
        Ok(InvocationRejectionReason::Protocol) => PublicErrorCode::ProtocolError,
        Ok(InvocationRejectionReason::IdempotencyConflict) => PublicErrorCode::IdempotencyConflict,
        Ok(InvocationRejectionReason::AttemptConflict) => PublicErrorCode::AttemptConflict,
        Ok(InvocationRejectionReason::StaleEpoch) => PublicErrorCode::StaleSession,
        Ok(InvocationRejectionReason::InvalidEpoch) => PublicErrorCode::FutureSession,
        Ok(InvocationRejectionReason::InvalidAttachmentState) => {
            PublicErrorCode::InvalidAttachmentState
        }
        Ok(InvocationRejectionReason::InputConflict) => PublicErrorCode::InputConflict,
        Ok(InvocationRejectionReason::InputGap) => PublicErrorCode::InputGap,
        Ok(
            InvocationRejectionReason::ResourceExhausted
            | InvocationRejectionReason::PendingBoundFull,
        ) => PublicErrorCode::ResourceExhausted,
        Ok(InvocationRejectionReason::DeploymentRevisionMismatch) => {
            PublicErrorCode::DeploymentRevisionMismatch
        }
        Ok(InvocationRejectionReason::ToolProvisionsFiles) => PublicErrorCode::ToolProvisionsFiles,
        // The unary and agent-RPC paths reroute on a routing miss; a session client is told the
        // same thing so it can retry instead of surfacing a server fault.
        Ok(InvocationRejectionReason::Internal) if is_routing_miss(rejected) => {
            PublicErrorCode::RoutingMiss
        }
        _ => PublicErrorCode::InternalError,
    }
}

fn is_routing_miss(rejected: &InvocationRejected) -> bool {
    rejected
        .worker_error
        .clone()
        .and_then(|error| WorkerExecutorError::try_from(error).ok())
        .is_some_and(|error| {
            // A fenced oplog crosses the wire as `ShardingNotReady`.
            matches!(
                error,
                WorkerExecutorError::InvalidShardId { .. } | WorkerExecutorError::ShardingNotReady
            )
        })
}

/// A failure of the agent itself, which the caller sees as the agent reported it: its error text
/// and what the failed invocation wrote to stderr. The unary HTTP API returns the same details.
/// Other worker errors describe the platform, so the caller sees only the generic text of their
/// public code.
struct AgentFailure {
    code: PublicErrorCode,
    message: String,
    stderr: Option<String>,
}

fn agent_failure(worker_error: Option<&WorkerExecutionError>) -> Option<AgentFailure> {
    let (code, error, stderr) = match WorkerExecutorError::try_from(worker_error?.clone()).ok()? {
        WorkerExecutorError::InvocationFailed { error, stderr } => {
            (PublicErrorCode::InvocationFailed, error, stderr)
        }
        WorkerExecutorError::PreviousInvocationFailed { error, stderr } => {
            (PublicErrorCode::PreviousInvocationFailed, error, stderr)
        }
        _ => return None,
    };
    Some(AgentFailure {
        code,
        message: error.message().to_string(),
        stderr: (!stderr.is_empty()).then(|| stderr_tail(stderr)),
    })
}

/// The end of a failed invocation's stderr, at most `MAX_FAILURE_STDERR_BYTES` long, so that the
/// failure fits in one WebSocket message within the session's output budget.
fn stderr_tail(stderr: String) -> String {
    if stderr.len() <= MAX_FAILURE_STDERR_BYTES {
        return stderr;
    }
    let mut start = stderr.len() - MAX_FAILURE_STDERR_BYTES;
    while !stderr.is_char_boundary(start) {
        start += 1;
    }
    stderr[start..].to_string()
}

/// The message of a rejection by the target's pending bound, which names when to retry. The
/// public frame has no field for the delay, so the message carries it.
fn pending_bound_message(worker_error: Option<&WorkerExecutionError>) -> Option<String> {
    match WorkerExecutorError::try_from(worker_error?.clone()).ok()? {
        WorkerExecutorError::PendingBoundFull {
            retry_after_seconds,
            ..
        } => Some(format!(
            "the agent has too many pending invocations; retry after {retry_after_seconds} seconds"
        )),
        _ => None,
    }
}

fn safe_rejection_message(code: PublicErrorCode) -> String {
    match code {
        PublicErrorCode::UnsupportedSubprotocol => "required WebSocket subprotocol is unsupported",
        PublicErrorCode::AuthenticationFailed => "authentication failed",
        PublicErrorCode::ValidationError => "invocation validation failed",
        PublicErrorCode::Unauthorized => "invocation is not authorized",
        PublicErrorCode::NotFound => "invocation target was not found",
        PublicErrorCode::UnsupportedValue => "invocation contains an unsupported value",
        PublicErrorCode::MalformedMessage => "invocation message is malformed",
        PublicErrorCode::UnsupportedVersion => "invocation protocol version is unsupported",
        PublicErrorCode::InvalidChannel => "stream channel is invalid",
        PublicErrorCode::InvalidSequence => "stream sequence is invalid",
        PublicErrorCode::StreamAlreadyConsumed => "stream reference was already consumed",
        PublicErrorCode::StreamConflict => "stream mapping conflicts with the session",
        PublicErrorCode::IdempotencyConflict => "idempotency key conflict",
        PublicErrorCode::DeploymentRevisionMismatch => {
            "the tool resolves to another deployment revision"
        }
        PublicErrorCode::ToolProvisionsFiles => "the tool provisions files",
        PublicErrorCode::AttemptConflict => "attempt conflict",
        PublicErrorCode::StaleSession => "session attachment is stale",
        PublicErrorCode::FutureSession => "session attachment generation is invalid",
        PublicErrorCode::InvalidAttachmentState => "session attachment state is invalid",
        PublicErrorCode::InputConflict => "input conflicts with durable history",
        PublicErrorCode::InputGap => "input sequence has a gap",
        PublicErrorCode::InvalidCursor => "output cursor is invalid",
        PublicErrorCode::TokenInvalid => "session token is invalid",
        PublicErrorCode::ResourceExhausted => "session resource limit exceeded",
        PublicErrorCode::ProducerError => "stream producer failed",
        PublicErrorCode::InvocationFailed => "invocation failed",
        PublicErrorCode::PreviousInvocationFailed => "previous invocation failed",
        PublicErrorCode::ProtocolError => "invocation protocol failed",
        PublicErrorCode::RoutingMiss => {
            "the agent's shard is moving between executors; retry the invocation"
        }
        PublicErrorCode::InternalError => "invocation failed",
    }
    .to_string()
}

fn binary_lane(graph: &SchemaGraph, schema: &SchemaType) -> Option<BinaryMessageKind> {
    match schema {
        SchemaType::Ref { id, .. } => graph
            .lookup(id)
            .and_then(|definition| binary_lane(graph, &definition.body)),
        SchemaType::U8 { .. } => Some(BinaryMessageKind::InputU8),
        SchemaType::Binary { .. } => Some(BinaryMessageKind::InputBinary),
        _ => None,
    }
}

fn validate_direct_value(
    graph: &SchemaGraph,
    schema: &SchemaType,
    value: &SchemaValue,
    code: PublicErrorCode,
) -> Result<(), AdapterError> {
    validate_value(graph, schema, value).map_err(|errors| {
        AdapterError::new(
            code,
            errors
                .iter()
                .map(ValueError::diagnostic)
                .collect::<Vec<_>>()
                .join("; "),
        )
    })
}

/// Validates each byte of a packed `u8` payload. An error carries the index of the first invalid
/// byte.
fn validate_packed_u8(
    graph: &SchemaGraph,
    schema: &SchemaType,
    payload: &[u8],
    code: PublicErrorCode,
) -> Result<(), (usize, AdapterError)> {
    let mut validated = [false; 256];
    for (position, byte) in payload.iter().enumerate() {
        let index = *byte as usize;
        if !validated[index] {
            validate_direct_value(graph, schema, &SchemaValue::U8(*byte), code)
                .map_err(|error| (position, error))?;
            validated[index] = true;
        }
    }
    Ok(())
}

fn direct_binary_charge(value: &SchemaValue) -> Result<usize, AdapterError> {
    let SchemaValue::Binary(binary) = value else {
        return Err(AdapterError::protocol(
            "binary lane value has the wrong schema value",
        ));
    };
    let charge = 1_usize
        .checked_add(binary.bytes.len())
        .and_then(|charge| {
            charge.checked_add(
                binary
                    .mime_type
                    .as_ref()
                    .map(|mime| mime.len())
                    .unwrap_or_default(),
            )
        })
        .ok_or_else(|| {
            AdapterError::new(
                PublicErrorCode::ResourceExhausted,
                "binary item byte charge overflow",
            )
        })?;
    if charge > MAX_LOGICAL_VALUE_SIZE {
        return Err(AdapterError::new(
            PublicErrorCode::ResourceExhausted,
            "binary item exceeds the logical value byte limit",
        ));
    }
    Ok(charge)
}

fn channel_for_transport(state: &AdapterState, transport_id: u64) -> Result<u32, AdapterError> {
    state
        .channel_by_transport
        .get(&transport_id)
        .copied()
        .ok_or_else(|| {
            AdapterError::new(
                PublicErrorCode::InvalidChannel,
                "private response references an unknown transport stream",
            )
        })
}

fn required_uuid(
    value: Option<&golem_schema::proto::golem::common::Uuid>,
    name: &str,
) -> Result<Uuid, AdapterError> {
    Ok(value
        .cloned()
        .ok_or_else(|| AdapterError::protocol(format!("private {name} is missing")))?
        .into())
}

fn invocation_uuid(
    agent_id: &golem_common::model::AgentId,
    idempotency_key: &InvocationId,
    callee_incarnation: Uuid,
) -> Uuid {
    let identity = format!("{}\0{idempotency_key}\0{callee_incarnation}", agent_id);
    Uuid::new_v5(&Uuid::NAMESPACE_URL, identity.as_bytes())
}

fn deterministic_uuid(value: &[u8]) -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_URL, value)
}

fn mapping_uuid(
    logical_invocation_id: Uuid,
    durable_stream_id: Uuid,
    direction: PublicStreamDirection,
) -> Uuid {
    let mut value = Vec::with_capacity(33);
    value.extend_from_slice(durable_stream_id.as_bytes());
    value.push(match direction {
        PublicStreamDirection::Input => 1,
        PublicStreamDirection::Output => 2,
    });
    Uuid::new_v5(&logical_invocation_id, &value)
}

fn request(request: invocation_request::Request) -> InvocationRequest {
    InvocationRequest {
        request: Some(request),
    }
}

fn text_message(message: &PublicServerMessage) -> Result<Message, AdapterError> {
    Ok(Message::text(encode_text(message)?))
}

fn frame(message: Message) -> TranslatedFrame {
    TranslatedFrame {
        message,
        stream_channel: None,
        stream_byte_charge: None,
        preserve_after_output_cancel: false,
        cancel_output_before_send: None,
    }
}

fn stream_frame(message: Message, channel: u32, byte_charge: usize) -> TranslatedFrame {
    TranslatedFrame {
        message,
        stream_channel: Some(channel),
        stream_byte_charge: Some(byte_charge),
        preserve_after_output_cancel: false,
        cancel_output_before_send: None,
    }
}

fn stream_terminal_frame(message: Message, channel: u32, byte_charge: usize) -> TranslatedFrame {
    TranslatedFrame {
        message,
        stream_channel: Some(channel),
        stream_byte_charge: Some(byte_charge),
        preserve_after_output_cancel: true,
        cancel_output_before_send: None,
    }
}

fn cancel_frame(message: Message, channel: u32) -> TranslatedFrame {
    TranslatedFrame {
        message,
        stream_channel: None,
        stream_byte_charge: None,
        preserve_after_output_cancel: false,
        cancel_output_before_send: Some(channel),
    }
}

fn message_size(message: &Message) -> usize {
    match message {
        Message::Text(text) => text.len(),
        Message::Binary(bytes) | Message::Ping(bytes) | Message::Pong(bytes) => bytes.len(),
        Message::Close(Some((_, reason))) => reason.len(),
        Message::Close(None) => 0,
    }
}

async fn acquire_bytes(
    semaphore: &Arc<Semaphore>,
    bytes: usize,
) -> Result<OwnedSemaphorePermit, ()> {
    let bytes = u32::try_from(bytes).map_err(|_| ())?;
    tokio::time::timeout(
        WRITE_PROGRESS_TIMEOUT,
        semaphore.clone().acquire_many_owned(bytes),
    )
    .await
    .map_err(|_| ())?
    .map_err(|_| ())
}

async fn acquire_input_admission(
    budgets: &SessionBudgets,
    terminal: bool,
    channel: u32,
    bytes: usize,
) -> Result<PendingInputAdmission, AdapterError> {
    let unacknowledged = acquire_bytes(&budgets.unacknowledged_input, bytes)
        .await
        .map_err(|_| {
            AdapterError::new(
                PublicErrorCode::ResourceExhausted,
                "unacknowledged input byte budget exhausted",
            )
        })?;
    let stream_bytes =
        SessionBudgets::stream_budget(&budgets.stream_bytes, channel, STREAM_BYTE_BUDGET).await;
    let stream_items =
        SessionBudgets::stream_budget(&budgets.stream_items, channel, STREAM_ITEM_BUDGET).await;
    let stream_bytes = acquire_bytes(&stream_bytes, bytes).await.map_err(|_| {
        AdapterError::new(
            PublicErrorCode::ResourceExhausted,
            "input stream byte budget exhausted",
        )
    })?;
    let stream_item = acquire_bytes(&stream_items, 1).await.map_err(|_| {
        AdapterError::new(
            PublicErrorCode::ResourceExhausted,
            "input stream item budget exhausted",
        )
    })?;
    Ok(PendingInputAdmission {
        terminal,
        _unacknowledged: unacknowledged,
        _stream_bytes: stream_bytes,
        _stream_item: stream_item,
    })
}

async fn send_text(sender: &Outbound, message: &PublicServerMessage) -> Result<(), ()> {
    let mut frame = text_message(message).map_err(|_| ())?;
    if let PublicServerMessage::InvocationRejected {
        attempt_id,
        code,
        retryable,
        version,
        ..
    } = message
    {
        if message_size(&frame) > CONTROL_BYTE_BUDGET {
            frame = text_message(&PublicServerMessage::InvocationRejected {
                attempt_id: *attempt_id,
                code: *code,
                message: safe_rejection_message(*code),
                retryable: *retryable,
                stderr: None,
                version: *version,
            })
            .map_err(|_| ())?;
        }
        sender.send_control(frame).await
    } else {
        sender.send(frame, None).await
    }
}

async fn send_rejection(
    sender: &Outbound,
    attempt_id: Option<Uuid>,
    code: PublicErrorCode,
    message: impl Into<String>,
) {
    let _ = send_text(
        sender,
        &PublicServerMessage::InvocationRejected {
            attempt_id,
            code,
            message: message.into(),
            retryable: false,
            stderr: None,
            version: 1,
        },
    )
    .await;
}

async fn close_protocol(sender: &Outbound, reason: &str) {
    let _ = sender
        .send(
            Message::close_with(CloseCode::Protocol, bounded_close_reason(reason)),
            None,
        )
        .await;
}

async fn close_error(sender: &Outbound, reason: &str) {
    let _ = sender
        .send(
            Message::close_with(CloseCode::Error, bounded_close_reason(reason)),
            None,
        )
        .await;
}

async fn close_too_large(sender: &Outbound) {
    let _ = sender.send(message_too_large_close(), None).await;
}

fn message_too_large_close() -> Message {
    Message::close_with(CloseCode::Size, "application message exceeds 32 MiB")
}

fn bounded_close_reason(reason: &str) -> String {
    const MAX_BYTES: usize = 123;
    if reason.len() <= MAX_BYTES {
        return reason.to_string();
    }
    let mut end = MAX_BYTES;
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{InvocationSessionTokenConfig, InvocationSessionTokenKeyConfig};
    use golem_api_grpc::proto::golem::common::EnvironmentId;
    use golem_api_grpc::proto::golem::worker::{
        AgentId as ProtoAgentId, DurableStreamHandle, IdempotencyKey as ProtoIdempotencyKey,
        InputStreamAck, InvocationStart, ResumeAttach, StreamInvocationIdentity,
    };
    use golem_common::base_model::base64::Base64;
    use golem_common::schema::schema_type::{NumericBound, NumericRestrictions};
    use golem_common::schema::{BinaryRestrictions, MetadataEnvelope};
    use golem_schema::proto::golem::common::Uuid as ProtoUuid;
    use golem_schema::proto::golem::schema::{
        SchemaValue as ProtoSchemaValue, SchemaValueStreamReference, schema_value,
    };
    use test_r::test;

    fn proto_uuid(value: u64) -> ProtoUuid {
        ProtoUuid {
            high_bits: 0,
            low_bits: value,
        }
    }

    fn session_agent_id() -> golem_common::model::AgentId {
        golem_common::model::AgentId::from_parts(7, 20)
    }

    fn proto_agent_id() -> ProtoAgentId {
        session_agent_id().into()
    }

    fn session_environment_id() -> golem_common::model::environment::EnvironmentId {
        golem_common::model::environment::EnvironmentId(Uuid::from_u128(30))
    }

    fn idempotency_key() -> Option<ProtoUuid> {
        Some(proto_uuid(5))
    }

    fn request_idempotency_key() -> Option<ProtoIdempotencyKey> {
        Some(ProtoIdempotencyKey {
            value: "session-key".to_string(),
        })
    }

    fn stream_value(transport_id: u64) -> ProtoSchemaValue {
        ProtoSchemaValue {
            value: Some(schema_value::Value::StreamReference(
                SchemaValueStreamReference {
                    stream_id: transport_id,
                },
            )),
        }
    }

    fn durable_offset(value: u64) -> Vec<u8> {
        let mut offset = vec![0; 24];
        offset[0] = 1;
        offset[8..16].copy_from_slice(&value.to_be_bytes());
        offset
    }

    fn private_mapping(
        transport_id: u64,
        role: StreamMappingRole,
        schema_fingerprint: [u8; 32],
    ) -> DurableStreamMapping {
        DurableStreamMapping {
            transport_stream_id: transport_id,
            handle: Some(DurableStreamHandle {
                format_version: 1,
                stream_id: Some(proto_uuid(100 + transport_id)),
                producer_environment_id: Some(EnvironmentId {
                    value: Some(proto_uuid(3)),
                }),
                producer: Some(proto_agent_id()),
                expected_producer_fingerprint: Some(proto_uuid(4)),
                producer_generation: 0,
                source_invocation: Some(StreamInvocationIdentity {
                    callee_environment_id: Some(EnvironmentId {
                        value: Some(proto_uuid(3)),
                    }),
                    callee: Some(proto_agent_id()),
                    callee_fingerprint: Some(proto_uuid(4)),
                    idempotency_key: idempotency_key(),
                }),
                component_revision: Some(12),
                element_schema_fingerprint: schema_fingerprint.to_vec(),
            }),
            high_water: None,
            role: role as i32,
            tool_byte_stream_role: None,
        }
    }

    fn active_input_state() -> Arc<Mutex<AdapterState>> {
        active_input_state_with_schema(SchemaType::u8())
    }

    fn active_input_state_with_schema(schema: SchemaType) -> Arc<Mutex<AdapterState>> {
        active_input_state_with_stream_count(schema, 1)
    }

    fn active_input_state_with_stream_count(
        schema: SchemaType,
        count: usize,
    ) -> Arc<Mutex<AdapterState>> {
        let stream_types = (0..count)
            .map(|_| SchemaType::stream(Some(schema.clone())))
            .collect::<Vec<_>>();
        let graph = SchemaGraph {
            defs: Vec::new(),
            root: if count == 1 {
                stream_types.into_iter().next().unwrap()
            } else {
                SchemaType::tuple(stream_types)
            },
        };
        let fingerprint = schema_fingerprint_v1(&graph, Some(&schema)).unwrap().0;
        let mappings = (0..count)
            .map(|index| private_mapping(7 + index as u64, StreamMappingRole::Input, fingerprint))
            .collect::<Vec<_>>();
        let mut streams = (0..count)
            .map(|index| {
                SchemaValue::Stream(SchemaValueStream::from_host_endpoint(7 + index as u64))
            })
            .collect::<Vec<_>>();
        let input = if count == 1 {
            streams.pop().unwrap()
        } else {
            SchemaValue::Tuple { elements: streams }
        };
        let input =
            schema_value_to_proto_with_streams(input, |stream| stream.take_host_endpoint::<u64>())
                .unwrap();
        let mut protocol_state = InvocationSessionState::default();
        protocol_state
            .validate_trusted_request(&request(invocation_request::Request::Start(
                InvocationStart {
                    method_name: Some("run".to_string()),
                    input: Some(input),
                    idempotency_key: request_idempotency_key(),
                    ..Default::default()
                },
            )))
            .unwrap();
        protocol_state
            .validate_response(&InvocationResponse {
                response: Some(invocation_response::Response::Accepted(
                    InvocationAccepted {
                        agent_id: Some(proto_agent_id()),
                        idempotency_key: idempotency_key(),
                        component_revision: Some(12),
                        attachment_id: Some(proto_uuid(1)),
                        attempt_id: Some(proto_uuid(2)),
                        epoch: 1,
                        stream_mappings: mappings.clone(),
                        environment_id: Some(EnvironmentId {
                            value: Some(proto_uuid(3)),
                        }),
                        callee_fingerprint: Some(proto_uuid(4)),
                        method_name: Some("run".to_string()),
                        ..Default::default()
                    },
                )),
            })
            .unwrap();
        let mut channels = HashMap::new();
        for (index, mapping) in mappings.into_iter().enumerate() {
            let transport_id = mapping.transport_stream_id;
            let private = PrivateMapping {
                mapping,
                durable_stream_id: Uuid::from_u128(100 + transport_id as u128),
                schema_fingerprint: fingerprint,
                direction: PublicStreamDirection::Input,
            };
            channels.insert(
                index as u32 + 1,
                ChannelState {
                    transport_id,
                    direction: PublicStreamDirection::Input,
                    schema: schema.clone(),
                    provisional_ref: None,
                    durable: Some(private),
                    stream_token: Some("stream-token".to_string()),
                    next_input_sequence: 0,
                    pending_input: VecDeque::new(),
                    exposed: true,
                    terminal: false,
                    invalid_input: None,
                },
            );
        }
        let channel_by_transport = channels
            .iter()
            .map(|(channel, state)| (state.transport_id, *channel))
            .collect();
        Arc::new(Mutex::new(AdapterState {
            protocol_state,
            standalone_tool: false,
            graph: Some(graph),
            output_schema: None,
            identity: None,
            application: Some("app".to_string()),
            environment: Some("env".to_string()),
            next_channel: count as u32 + 1,
            next_transport_id: 7 + count as u64,
            channels,
            channel_by_transport,
            provisional_refs: HashMap::new(),
            raw_input: None,
            private_mappings: HashMap::new(),
            byte_roles: HashMap::new(),
            tokens: Some(TokenContext {
                bindings: token_bindings(&AuthCtx::system()),
                key_id: keyring().active_key_id().to_string(),
                logical_invocation_id: Uuid::from_u128(10),
            }),
            attachment_epoch: 1,
        }))
    }

    fn keyring() -> InvocationSessionTokenKeyring {
        InvocationSessionTokenKeyring::new(&InvocationSessionTokenConfig::default()).unwrap()
    }

    fn input_item(sequence: u64, value: u8) -> PublicClientMessage {
        PublicClientMessage::InputStreamItem {
            channel: 1,
            sequence: DecimalU64(sequence),
            value: serde_json::json!({"kind": "u8", "value": value}),
            version: 1,
        }
    }

    fn input_ack(sequence: u64, offset: Vec<u8>) -> InvocationResponse {
        InvocationResponse {
            response: Some(invocation_response::Response::InputAck(InputStreamAck {
                transport_stream_id: 7,
                highest_contiguous_sequence: sequence,
                logical_item_count: 1,
                durable_stream_id: Some(proto_uuid(107)),
                resulting_offset: offset,
                epoch: 1,
                new_stream_mappings: Vec::new(),
            })),
        }
    }

    async fn admit_input(state: &Arc<Mutex<AdapterState>>, terminal: bool) {
        let admission = acquire_input_admission(&SessionBudgets::new(), terminal, 1, 1)
            .await
            .unwrap();
        state
            .lock()
            .await
            .channels
            .get_mut(&1)
            .unwrap()
            .pending_input
            .push_back(admission);
    }

    fn restricted_u8() -> SchemaType {
        SchemaType::U8 {
            restrictions: Some(NumericRestrictions {
                min: Some(NumericBound::Unsigned(10)),
                max: Some(NumericBound::Unsigned(20)),
                unit: None,
            }),
            metadata: MetadataEnvelope::default(),
        }
    }

    /// Asserts that `translated` ends the input at `sequence` with a terminal that carries
    /// `diagnostic`, and returns the terminal message.
    fn assert_ends_input_at_invalid_item(
        translated: impl IntoIterator<Item = TranslatedRequest>,
        sequence: u64,
        diagnostic: &str,
    ) -> String {
        use golem_common::model::durable_stream::{StreamError, StreamTerminal};
        let mut translated = translated.into_iter().collect::<Vec<_>>();
        assert!(
            translated.len() <= 1,
            "the invalid item produced several requests"
        );
        let translated = translated
            .pop()
            .expect("the invalid item was dropped instead of ending the input");
        assert!(translated.input.unwrap().terminal);
        let Some(invocation_request::Request::StreamEnd(end)) = translated.request.request else {
            panic!("the invalid item did not end the input")
        };
        assert_eq!(end.direction(), StreamDirection::Input);
        assert_eq!(end.producer_sequence, sequence);
        assert_eq!(end.authored_by(), StreamTerminalAuthor::Protocol);
        let terminal = StreamTerminal::try_from(end.outcome.unwrap()).unwrap();
        let StreamTerminal::Failed(StreamError::Interrupted(message)) = terminal else {
            panic!("unexpected terminal {terminal:?}")
        };
        assert!(
            message.starts_with(&format!("input item {sequence} ")) && message.contains(diagnostic),
            "unexpected terminal message {message:?}"
        );
        message
    }

    fn decode_frame(frame: &TranslatedFrame) -> PublicServerMessage {
        let Message::Text(text) = &frame.message else {
            panic!("frame is not text")
        };
        golem_common::model::invocation_session_public::decode_server_text(text.as_bytes()).unwrap()
    }

    #[test]
    #[test_r::timeout("15s")]
    async fn invalid_input_item_ends_only_its_input_stream() {
        let state = active_input_state_with_stream_count(restricted_u8(), 2);
        let keyring = keyring();
        let bindings = token_bindings(&AuthCtx::system());
        let ack = |sequence, offset| {
            translate_private_response(
                input_ack(sequence, durable_offset(offset)),
                &state,
                &keyring,
                &bindings,
                keyring.active_key_id(),
                Uuid::from_u128(2),
            )
        };

        translate_client_text(input_item(0, 11), &state)
            .await
            .unwrap()
            .unwrap();
        admit_input(&state, false).await;
        ack(0, 1).await.unwrap();

        let translated = translate_client_text(input_item(1, 9), &state)
            .await
            .unwrap();
        assert_ends_input_at_invalid_item(translated, 1, "below minimum 10");
        admit_input(&state, true).await;

        // The client sent these frames before it saw the end of its input.
        assert!(
            translate_client_text(input_item(2, 12), &state)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            translate_client_text(
                PublicClientMessage::StreamEnd {
                    channel: 1,
                    direction: PublicStreamDirection::Input,
                    sequence: DecimalU64(3),
                    outcome: PublicStreamOutcome::Finished,
                    version: 1,
                },
                &state,
            )
            .await
            .unwrap()
            .is_none()
        );

        // The other input stream continues.
        let other = translate_client_text(
            PublicClientMessage::InputStreamItem {
                channel: 2,
                sequence: DecimalU64(0),
                value: serde_json::json!({"kind": "u8", "value": 12}),
                version: 1,
            },
            &state,
        )
        .await
        .unwrap()
        .unwrap();
        let Some(invocation_request::Request::InputItem(item)) = other.request.request else {
            panic!("the item of the other stream was not forwarded")
        };
        assert_eq!(item.transport_stream_id, 8);

        // The client gets a stream-local failure in place of the terminal ACK.
        let frames = ack(1, 2).await.unwrap();
        assert_eq!(frames.len(), 1);
        let PublicServerMessage::StreamEnd {
            channel,
            direction,
            outcome,
            sequence,
            cursor_token,
            ..
        } = decode_frame(&frames[0])
        else {
            panic!("the end of the invalid input is not a stream-end")
        };
        assert_eq!(channel, 1);
        assert_eq!(direction, PublicStreamDirection::Input);
        assert_eq!(sequence, DecimalU64(1));
        assert!(cursor_token.is_none());
        assert!(matches!(
            outcome,
            PublicStreamOutcome::Failed {
                error: PublicStreamError::Interrupted { .. }
            }
        ));
        assert!(state.lock().await.channels[&1].terminal);
        assert!(
            translate_client_text(input_item(2, 12), &state)
                .await
                .unwrap()
                .is_none()
        );

        // An invalid item that is not the next expected item stays a fatal protocol error.
        let state = active_input_state_with_schema(restricted_u8());
        let Err(gap) = translate_client_text(input_item(1, 9), &state).await else {
            panic!("an invalid item after a gap was accepted")
        };
        assert_eq!(gap.code, PublicErrorCode::InputGap);
    }

    #[test]
    #[test_r::timeout("15s")]
    async fn packed_u8_frame_ends_the_input_at_its_invalid_byte() {
        let state = active_input_state_with_schema(restricted_u8());
        let keyring = keyring();
        let bindings = token_bindings(&AuthCtx::system());
        let mut translated = translate_client_binary(
            BinaryMessage {
                metadata: BinaryMessageMetadata {
                    channel: 1,
                    cursor_token: None,
                    item_count: DecimalU64(4),
                    kind: BinaryMessageKind::InputU8,
                    mime_type: None,
                    sequence: DecimalU64(0),
                    version: 1,
                },
                // Items 0 and 1 are valid, item 2 is below the minimum, item 3 is valid again.
                payload: vec![11, 12, 9, 13],
            },
            &state,
        )
        .await
        .unwrap();
        assert_eq!(translated.len(), 2);
        let end = translated.pop();
        let prefix = translated.pop().unwrap();
        assert!(!prefix.input.unwrap().terminal);
        let Some(invocation_request::Request::InputItem(item)) = prefix.request.request else {
            panic!("the valid bytes before the invalid byte were not forwarded")
        };
        assert_eq!(item.sequence, 0);
        assert_eq!(
            item.payload,
            Some(input_stream_item::Payload::PackedU8(vec![11, 12]))
        );
        assert_ends_input_at_invalid_item(end, 2, "below minimum 10");

        admit_input(&state, false).await;
        admit_input(&state, true).await;
        let ack = |sequence, logical_item_count| {
            let mut response = input_ack(sequence, durable_offset(sequence + 1));
            if let Some(invocation_response::Response::InputAck(ack)) = &mut response.response {
                ack.logical_item_count = logical_item_count;
            }
            translate_private_response(
                response,
                &state,
                &keyring,
                &bindings,
                keyring.active_key_id(),
                Uuid::from_u128(2),
            )
        };
        let frames = ack(1, 2).await.unwrap();
        let PublicServerMessage::InputStreamAck {
            highest_contiguous_sequence,
            terminal,
            ..
        } = decode_frame(&frames[0])
        else {
            panic!("the forwarded bytes were not acknowledged")
        };
        assert_eq!(highest_contiguous_sequence, DecimalU64(2));
        assert!(!terminal);
        let frames = ack(2, 1).await.unwrap();
        let PublicServerMessage::StreamEnd {
            sequence, outcome, ..
        } = decode_frame(&frames[0])
        else {
            panic!("the end of the invalid input is not a stream-end")
        };
        assert_eq!(sequence, DecimalU64(2));
        let PublicStreamOutcome::Failed {
            error: PublicStreamError::Interrupted { message },
        } = outcome
        else {
            panic!("unexpected outcome {outcome:?}")
        };
        assert!(message.starts_with("input item 2 "), "{message}");
    }

    #[test]
    #[test_r::timeout("15s")]
    async fn invalid_input_item_after_a_consumer_cancellation_is_dropped() {
        use golem_common::model::durable_stream::StreamTerminal;
        let keyring = keyring();
        let bindings = token_bindings(&AuthCtx::system());
        let state = active_input_state_with_schema(restricted_u8());
        let respond = |response| {
            translate_private_response(
                response,
                &state,
                &keyring,
                &bindings,
                keyring.active_key_id(),
                Uuid::from_u128(2),
            )
        };
        translate_client_text(input_item(0, 11), &state)
            .await
            .unwrap()
            .unwrap();
        admit_input(&state, false).await;
        respond(input_ack(0, durable_offset(1))).await.unwrap();
        // The callee stops reading: the executor cancels the consumer side.
        let frames = respond(InvocationResponse {
            response: Some(invocation_response::Response::StreamEnd(StreamEnd {
                transport_stream_id: 7,
                producer_sequence: 1,
                direction: StreamDirection::Input as i32,
                outcome: Some(
                    StreamTerminal::ConsumerCancelled { details: None }
                        .try_into()
                        .unwrap(),
                ),
                authored_by: StreamTerminalAuthor::Host as i32,
                durable_stream_id: Some(proto_uuid(107)),
                epoch: 1,
                durable_offset: durable_offset(2),
            })),
        })
        .await
        .unwrap();
        assert_eq!(frames.len(), 1);

        // Frames that the client sent before it saw the cancellation.
        for message in [
            input_item(1, 9),
            input_item(2, 12),
            PublicClientMessage::StreamEnd {
                channel: 1,
                direction: PublicStreamDirection::Input,
                sequence: DecimalU64(3),
                outcome: PublicStreamOutcome::Finished,
                version: 1,
            },
        ] {
            assert!(
                translate_client_text(message, &state)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    #[test_r::timeout("15s")]
    async fn input_ack_progresses_past_a_burst_from_independently_buffered_streams() {
        let state = active_input_state_with_stream_count(
            SchemaType::binary(BinaryRestrictions::default()),
            11,
        );
        let budgets = SessionBudgets::new();
        let (wire, received) = mpsc::channel(CHANNEL_CAPACITY);
        for channel in 1..=11 {
            let mut binary = BinaryMessage {
                metadata: BinaryMessageMetadata {
                    channel,
                    cursor_token: None,
                    item_count: DecimalU64(1),
                    kind: BinaryMessageKind::InputBinary,
                    mime_type: None,
                    sequence: DecimalU64(0),
                    version: 1,
                },
                payload: vec![0],
            };
            let envelope_bytes = 8 * 1024 * 1024;
            let overhead = encode_binary_message(&binary).unwrap().len() - 1;
            binary.payload = vec![0; envelope_bytes - overhead];
            let encoded = encode_binary_message(&binary).unwrap();
            assert_eq!(encoded.len(), envelope_bytes);
            wire.send(Ok(Message::Binary(encoded))).await.unwrap();
        }
        let (incoming, messages) = mpsc::channel(CHANNEL_CAPACITY);
        let reader = read_websocket(
            tokio_stream::wrappers::ReceiverStream::new(received),
            incoming,
            budgets.clone(),
        );
        let (requests, mut executor) = mpsc::channel(CHANNEL_CAPACITY);
        let (sender, mut outgoing) = mpsc::channel(CHANNEL_CAPACITY);
        let outbound = Outbound {
            sender,
            budgets: budgets.clone(),
        };
        let attempt = Uuid::new_v4();
        let client = handle_client_messages(
            tokio_stream::wrappers::ReceiverStream::new(messages),
            requests,
            outbound.clone(),
            state.clone(),
            budgets.clone(),
            attempt,
        );
        // Manual polls must stop on backpressure, not Tokio's cooperative task budget.
        let reader = tokio::task::unconstrained(reader);
        let client = tokio::task::unconstrained(client);
        futures::pin_mut!(reader, client);
        assert!(futures::poll!(&mut reader).is_pending());
        assert!(futures::poll!(&mut client).is_pending());
        assert!(futures::poll!(&mut reader).is_pending());
        assert_eq!(executor.len(), 2);
        let before_private_delivery = budgets.session.available_permits();
        // The private consumer accepts two input items, then waits for ACK delivery.
        for _ in 0..2 {
            tokio::select! {
                request = executor.recv() => drop(request.unwrap()),
                _ = &mut reader => panic!("reader stopped while input was queued"),
                _ = &mut client => panic!("input handler stopped before the ACK"),
            }
        }
        assert!(futures::poll!(&mut reader).is_pending());
        assert!(futures::poll!(&mut client).is_pending());
        assert!(executor.try_recv().is_err());
        let remaining = budgets.session.available_permits();
        let (responses, received_responses) = mpsc::channel(1);
        responses
            .send(Ok(input_ack(0, durable_offset(5))))
            .await
            .unwrap();
        let keyring = Arc::new(keyring());
        let server = handle_private_responses(
            tokio_stream::wrappers::ReceiverStream::new(received_responses),
            None,
            outbound,
            state,
            keyring.clone(),
            token_bindings(&AuthCtx::system()),
            keyring.active_key_id().to_string(),
            attempt,
        );
        futures::pin_mut!(server);
        let ack = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::select! {
                message = outgoing.recv() => message.unwrap(),
                _ = &mut reader => panic!("reader stopped before ACK delivery"),
                _ = &mut client => panic!("input handler stopped before ACK delivery"),
                _ = &mut server => panic!("private response handler stopped before ACK delivery"),
            }
        })
        .await
        .expect("prefetched input must leave data credit available for ACKs");
        let Message::Text(text) = &ack.message else {
            panic!("expected ACK text");
        };
        assert!(matches!(
            golem_common::model::invocation_session_public::decode_server_text(text.as_bytes())
                .unwrap(),
            PublicServerMessage::InputStreamAck { channel: 1, .. }
        ));
        assert!(
            remaining >= OUTPUT_BYTE_BUDGET,
            "input admission must preserve the entire outbound allowance"
        );
        assert!(
            before_private_delivery >= OUTPUT_BYTE_BUDGET,
            "the input limit must also cover requests queued for the private consumer"
        );
    }

    /// A routing miss is an `Internal` rejection whose carried error names a shard or a fence.
    /// It gets its own public code, so a client retries it, and any other `Internal` stays one.
    #[test]
    fn a_rejection_carrying_a_routing_miss_maps_to_a_retryable_public_code() {
        let rejected = |worker_error: Option<WorkerExecutorError>| InvocationRejected {
            reason: InvocationRejectionReason::Internal as i32,
            error: String::new(),
            idempotency_key: None,
            agent_id: None,
            component_revision: None,
            worker_error: worker_error.map(Into::into),
        };
        for miss in [
            WorkerExecutorError::InvalidShardId {
                shard_id: golem_common::model::ShardId::new(0),
                shard_ids: Vec::new(),
            },
            WorkerExecutorError::ShardingNotReady,
            WorkerExecutorError::OplogFenced {
                agent_id: session_agent_id(),
                expected_epoch: 1,
                actual_epoch: Some(2),
            },
        ] {
            assert_eq!(
                rejection_code(&rejected(Some(miss))),
                PublicErrorCode::RoutingMiss
            );
        }
        assert_eq!(
            rejection_code(&rejected(Some(WorkerExecutorError::unknown("boom")))),
            PublicErrorCode::InternalError
        );
        assert_eq!(
            rejection_code(&rejected(None)),
            PublicErrorCode::InternalError
        );
        assert_eq!(PublicErrorCode::RoutingMiss.as_str(), "routing-miss");
    }

    /// A refusal by the target's pending bound is the retryable `resource-exhausted` code, and its
    /// message carries the delay the executor named, which the public frame has no field for.
    #[test]
    fn a_pending_bound_rejection_is_resource_exhausted_with_its_delay() {
        let error: WorkerExecutionError = WorkerExecutorError::PendingBoundFull {
            agent_id: session_agent_id(),
            retry_after_seconds: 5,
        }
        .into();
        let rejected = InvocationRejected {
            reason: InvocationRejectionReason::PendingBoundFull as i32,
            error: String::new(),
            idempotency_key: None,
            agent_id: None,
            component_revision: None,
            worker_error: Some(error.clone()),
        };

        assert_eq!(
            rejection_code(&rejected),
            PublicErrorCode::ResourceExhausted
        );
        assert_eq!(
            pending_bound_message(Some(&error)).as_deref(),
            Some("the agent has too many pending invocations; retry after 5 seconds")
        );
        assert_eq!(
            pending_bound_message(Some(&WorkerExecutorError::unknown("boom").into())),
            None
        );
    }

    /// A failure of the agent reaches the caller with the agent's error text and stderr, which
    /// survive the private wire; a platform error keeps the generic text of its public code.
    #[test]
    fn agent_failures_carry_the_agent_error_and_stderr() {
        let failure = |error: WorkerExecutorError| agent_failure(Some(&error.into()));
        let guest_error = || golem_common::model::oplog::AgentError::Unknown("boom".to_string());

        let failed = failure(WorkerExecutorError::InvocationFailed {
            error: guest_error(),
            stderr: "trace\n".to_string(),
        })
        .unwrap();
        assert_eq!(failed.code, PublicErrorCode::InvocationFailed);
        assert_eq!(failed.message, "boom");
        assert_eq!(failed.stderr.as_deref(), Some("trace\n"));

        let previous = failure(WorkerExecutorError::PreviousInvocationFailed {
            error: guest_error(),
            stderr: String::new(),
        })
        .unwrap();
        assert_eq!(previous.code, PublicErrorCode::PreviousInvocationFailed);
        assert_eq!(previous.message, "boom");
        assert_eq!(previous.stderr, None);

        assert!(failure(WorkerExecutorError::unknown("internal detail")).is_none());
        assert!(agent_failure(None).is_none());

        // The kept tail starts at a character boundary: the cut falls inside the 'é'.
        let stderr = format!("é{}", "x".repeat(MAX_FAILURE_STDERR_BYTES - 1));
        let long = failure(WorkerExecutorError::InvocationFailed {
            error: guest_error(),
            stderr: format!("dropped{stderr}"),
        })
        .unwrap();
        assert_eq!(
            long.stderr.unwrap(),
            "x".repeat(MAX_FAILURE_STDERR_BYTES - 1)
        );
    }

    #[test]
    async fn input_retries_gaps_and_terminal_high_water_use_public_sequences() {
        let state = active_input_state();
        translate_client_text(input_item(0, 7), &state)
            .await
            .unwrap();
        translate_client_text(input_item(0, 7), &state)
            .await
            .unwrap();
        let Err(conflict) = translate_client_text(input_item(0, 8), &state).await else {
            panic!("conflicting input retry was accepted")
        };
        assert_eq!(conflict.code, PublicErrorCode::InputConflict);
        let Err(gap) = translate_client_text(input_item(2, 7), &state).await else {
            panic!("input sequence gap was accepted")
        };
        assert_eq!(gap.code, PublicErrorCode::InputGap);

        admit_input(&state, false).await;
        admit_input(&state, false).await;
        for _ in 0..2 {
            let frames = translate_private_response(
                input_ack(0, durable_offset(1)),
                &state,
                &keyring(),
                &token_bindings(&AuthCtx::system()),
                keyring().active_key_id(),
                Uuid::from_u128(2),
            )
            .await
            .unwrap();
            let Message::Text(text) = &frames[0].message else {
                panic!("input acknowledgement was not text")
            };
            assert!(matches!(
                golem_common::model::invocation_session_public::decode_server_text(text.as_bytes())
                    .unwrap(),
                PublicServerMessage::InputStreamAck {
                    highest_contiguous_sequence: DecimalU64(1),
                    terminal: false,
                    ..
                }
            ));
        }

        translate_client_text(
            PublicClientMessage::StreamEnd {
                channel: 1,
                direction: PublicStreamDirection::Input,
                outcome: PublicStreamOutcome::Finished,
                sequence: DecimalU64(1),
                version: 1,
            },
            &state,
        )
        .await
        .unwrap();
        admit_input(&state, true).await;
        let frames = translate_private_response(
            input_ack(1, durable_offset(2)),
            &state,
            &keyring(),
            &token_bindings(&AuthCtx::system()),
            keyring().active_key_id(),
            Uuid::from_u128(2),
        )
        .await
        .unwrap();
        let Message::Text(text) = &frames[0].message else {
            panic!("terminal acknowledgement was not text")
        };
        assert!(matches!(
            golem_common::model::invocation_session_public::decode_server_text(text.as_bytes())
                .unwrap(),
            PublicServerMessage::InputStreamAck {
                highest_contiguous_sequence: DecimalU64(1),
                terminal: true,
                ..
            }
        ));

        assert!(
            translate_client_text(
                PublicClientMessage::StreamEnd {
                    channel: 1,
                    direction: PublicStreamDirection::Input,
                    outcome: PublicStreamOutcome::Failed {
                        error: golem_common::model::invocation_session_public::PublicStreamError::Interrupted {
                            message: "changed outcome".into(),
                        },
                    },
                    sequence: DecimalU64(1),
                    version: 1,
                },
                &state,
            )
            .await
            .is_err()
        );
        translate_client_text(
            PublicClientMessage::StreamEnd {
                channel: 1,
                direction: PublicStreamDirection::Input,
                outcome: PublicStreamOutcome::Finished,
                sequence: DecimalU64(1),
                version: 1,
            },
            &state,
        )
        .await
        .unwrap();
        admit_input(&state, true).await;
        let retry_frames = translate_private_response(
            input_ack(1, durable_offset(2)),
            &state,
            &keyring(),
            &token_bindings(&AuthCtx::system()),
            keyring().active_key_id(),
            Uuid::from_u128(2),
        )
        .await
        .unwrap();
        assert_eq!(retry_frames[0].message, frames[0].message);
    }

    #[test]
    async fn typed_stream_terminals_preserve_outcomes_and_directions() {
        use golem_common::model::durable_stream::{StreamError, StreamTerminal};
        let declared = golem_common::schema::TypedSchemaValue::new(
            SchemaGraph {
                defs: vec![],
                root: SchemaType::u8(),
            },
            SchemaValue::U8(42),
        );
        let terminals = vec![
            StreamTerminal::Finished,
            StreamTerminal::Failed(StreamError::Failed(Box::new(declared))),
            StreamTerminal::Failed(StreamError::Trapped("trap details".into())),
            StreamTerminal::Failed(StreamError::Cancelled),
            StreamTerminal::Failed(StreamError::Abandoned),
            StreamTerminal::Failed(StreamError::Interrupted("interruption details".into())),
            StreamTerminal::Failed(StreamError::ResourceExhausted("budget details".into())),
            StreamTerminal::ConsumerCancelled { details: None },
            StreamTerminal::ConsumerCancelled {
                details: Some("consumer details".into()),
            },
        ];
        for direction in [PublicStreamDirection::Input, PublicStreamDirection::Output] {
            for terminal in &terminals {
                if direction == PublicStreamDirection::Input
                    && !matches!(terminal, StreamTerminal::ConsumerCancelled { .. })
                {
                    continue;
                }
                let state = active_input_state();
                let mut state = state.lock().await;
                state.channels.get_mut(&1).unwrap().direction = direction;
                let frames = translate_stream_terminal(
                    &mut state,
                    StreamEnd {
                        transport_stream_id: 7,
                        producer_sequence: 3,
                        durable_stream_id: Some(proto_uuid(107)),
                        durable_offset: durable_offset(4),
                        epoch: 1,
                        direction: match direction {
                            PublicStreamDirection::Input => StreamDirection::Input as i32,
                            PublicStreamDirection::Output => StreamDirection::Output as i32,
                        },
                        authored_by: StreamTerminalAuthor::Guest as i32,
                        outcome: Some(terminal.clone().try_into().unwrap()),
                    },
                    &keyring(),
                )
                .unwrap();
                let Message::Text(text) = &frames[0].message else {
                    panic!("terminal is not text")
                };
                let PublicServerMessage::StreamEnd {
                    direction: actual_direction,
                    outcome,
                    sequence,
                    cursor_token,
                    version,
                    ..
                } = golem_common::model::invocation_session_public::decode_server_text(
                    text.as_bytes(),
                )
                .unwrap()
                else {
                    panic!("terminal has the wrong message type")
                };
                assert_eq!(actual_direction, direction);
                assert_eq!(sequence, DecimalU64(3));
                assert_eq!(version, 1);
                assert_eq!(StreamTerminal::try_from(outcome).unwrap(), *terminal);
                assert_eq!(
                    cursor_token.is_some(),
                    direction == PublicStreamDirection::Output
                );
            }
        }
    }

    #[test]
    async fn input_failures_use_sequential_terminal_acknowledgements() {
        use golem_common::model::durable_stream::{StreamError, StreamTerminal};
        for terminal in [
            StreamTerminal::Failed(StreamError::Cancelled),
            StreamTerminal::Failed(StreamError::Trapped("input trap".into())),
            StreamTerminal::Failed(StreamError::Abandoned),
            StreamTerminal::Failed(StreamError::Interrupted("input interrupted".into())),
            StreamTerminal::Failed(StreamError::ResourceExhausted("input budget".into())),
        ] {
            let state = active_input_state();
            let translated = translate_client_text(
                PublicClientMessage::StreamEnd {
                    channel: 1,
                    direction: PublicStreamDirection::Input,
                    sequence: DecimalU64(0),
                    outcome: terminal.clone().try_into().unwrap(),
                    version: 1,
                },
                &state,
            )
            .await
            .unwrap()
            .unwrap();
            assert!(translated.cancelled_output.is_none());
            let pending = translated.input.unwrap();
            assert!(pending.terminal);
            assert!(pending.byte_charge > 1);
            assert!(!state.lock().await.channels[&1].terminal);
            let Some(invocation_request::Request::StreamEnd(end)) = translated.request.request
            else {
                panic!("input failure is not a stream end")
            };
            assert_eq!(end.direction(), StreamDirection::Input);
            assert_eq!(end.authored_by(), StreamTerminalAuthor::Guest);
            assert_eq!(
                StreamTerminal::try_from(end.outcome.unwrap()).unwrap(),
                terminal
            );
            admit_input(&state, true).await;
            let frames = translate_private_response(
                input_ack(0, durable_offset(1)),
                &state,
                &keyring(),
                &token_bindings(&AuthCtx::system()),
                keyring().active_key_id(),
                Uuid::new_v4(),
            )
            .await
            .unwrap();
            let Message::Text(text) = &frames[0].message else {
                panic!("ACK is not text")
            };
            assert!(matches!(
                golem_common::model::invocation_session_public::decode_server_text(text.as_bytes())
                    .unwrap(),
                PublicServerMessage::InputStreamAck {
                    terminal: true,
                    highest_contiguous_sequence: DecimalU64(0),
                    ..
                }
            ));
            assert!(state.lock().await.channels[&1].terminal);
        }
    }

    #[test]
    async fn invalid_client_terminal_roles_and_unknown_outcomes_are_rejected() {
        for (direction, outcome) in [
            (
                PublicStreamDirection::Input,
                PublicStreamOutcome::ConsumerCancelled { details: None },
            ),
            (PublicStreamDirection::Output, PublicStreamOutcome::Finished),
        ] {
            let state = active_input_state();
            state.lock().await.channels.get_mut(&1).unwrap().direction = direction;
            assert!(
                translate_client_text(
                    PublicClientMessage::StreamEnd {
                        channel: 1,
                        direction,
                        sequence: DecimalU64(0),
                        outcome,
                        version: 1
                    },
                    &state
                )
                .await
                .is_err()
            );
        }
        let state = active_input_state();
        assert!(
            translate_client_text(
                PublicClientMessage::StreamEnd {
                    channel: 1,
                    direction: PublicStreamDirection::Output,
                    sequence: DecimalU64(0),
                    outcome: PublicStreamOutcome::ConsumerCancelled { details: None },
                    version: 1
                },
                &state
            )
            .await
            .is_err()
        );
        assert!(decode_client_text(br#"{"type":"stream-end","channel":1,"direction":"input","sequence":"0","outcome":{"kind":"unknown"},"version":1}"#).is_err());
        let mut state = state.lock().await;
        assert!(
            translate_stream_terminal(
                &mut state,
                StreamEnd {
                    transport_stream_id: 7,
                    direction: StreamDirection::Input as i32,
                    outcome: Some(golem_api_grpc::proto::golem::worker::StreamTerminal {
                        terminal: None
                    }),
                    ..Default::default()
                },
                &keyring()
            )
            .is_err()
        );
    }

    #[test]
    async fn closed_or_dropped_websockets_only_detach_the_request_stream() {
        for ending in 0..3 {
            let state = active_input_state();
            let budgets = SessionBudgets::new();
            let messages = match ending {
                0 => vec![Ok(AdmittedMessage {
                    message: Message::Close(None),
                    admission: budgets.admit_inbound_frame(1).await.unwrap(),
                })],
                1 => vec![Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "socket dropped",
                ))],
                _ => vec![],
            };
            let (requests, mut received) = mpsc::channel(1);
            let (sender, mut outgoing) = mpsc::channel(1);
            handle_client_messages(
                futures::stream::iter(messages),
                requests,
                Outbound {
                    sender,
                    budgets: budgets.clone(),
                },
                state.clone(),
                budgets,
                Uuid::new_v4(),
            )
            .await;
            assert!(
                received.recv().await.is_none(),
                "socket loss synthesized a request"
            );
            assert!(
                outgoing.recv().await.is_none(),
                "socket loss synthesized a public terminal"
            );
            assert!(!state.lock().await.channels[&1].terminal);
        }
    }

    #[test]
    #[test_r::timeout("15s")]
    async fn input_terminal_of_an_invalid_item_reaches_the_executor_when_the_client_closes() {
        let state = active_input_state_with_schema(restricted_u8());
        let budgets = SessionBudgets::new();
        let mut messages = Vec::new();
        for item in [input_item(0, 11), input_item(1, 9)] {
            messages.push(Ok(AdmittedMessage {
                message: Message::text(encode_client_text(&item).unwrap()),
                admission: budgets.admit_inbound_frame(1).await.unwrap(),
            }));
        }
        messages.push(Ok(AdmittedMessage {
            message: Message::Close(None),
            admission: budgets.admit_inbound_frame(1).await.unwrap(),
        }));
        // The executor has not acknowledged anything when the client closes.
        let (requests, mut received) = mpsc::channel(4);
        let (sender, mut outgoing) = mpsc::channel(4);
        handle_client_messages(
            futures::stream::iter(messages),
            requests,
            Outbound {
                sender,
                budgets: budgets.clone(),
            },
            state.clone(),
            budgets,
            Uuid::new_v4(),
        )
        .await;
        let Some(invocation_request::Request::InputItem(item)) =
            received.recv().await.unwrap().request.request
        else {
            panic!("the valid item was not forwarded")
        };
        assert_eq!(item.sequence, 0);
        let Some(invocation_request::Request::StreamEnd(end)) =
            received.recv().await.unwrap().request.request
        else {
            panic!("the input terminal was not forwarded before the request stream ended")
        };
        assert_eq!(end.producer_sequence, 1);
        assert_eq!(end.authored_by(), StreamTerminalAuthor::Protocol);
        assert!(received.recv().await.is_none());
        assert!(
            outgoing.recv().await.is_none(),
            "the invalid item was rejected instead of ending its input"
        );
    }

    #[test]
    fn connections_receive_fresh_channel_ranges() {
        let mut first = AdapterState::new_connection(Uuid::from_u128(0));
        let mut second = AdapterState::new_connection(Uuid::from_u128(1_u128 << 96));

        let first_channel = first.allocate_channel().unwrap();
        let second_channel = second.allocate_channel().unwrap();

        assert_ne!(first_channel, second_channel);
        assert!(first_channel > 0);
        assert!(second_channel > 0);
    }

    #[test]
    fn acceptance_pins_executor_revision_and_exposes_native_byte_roots() {
        let keyring = keyring();
        let bindings = token_bindings(&AuthCtx::system());
        for (native, standalone, revision) in [
            (false, false, None),
            (false, false, Some(17)),
            (true, false, Some(9)),
            (true, true, Some(9)),
        ] {
            let mut state = AdapterState::new();
            state.standalone_tool = standalone;
            state.graph = Some(SchemaGraph::empty());
            state.identity = Some(SessionAgentIdentity {
                component_id: (!standalone).then_some(Uuid::from_u128(20)),
                component_revision: Some(12),
                agent_id: session_agent_id(),
                target: if native {
                    SessionInvocationTarget::ExternalTool {
                        tool_name: "tool".to_string(),
                        command_path: vec!["run".to_string()],
                    }
                } else {
                    SessionInvocationTarget::Method {
                        agent_type: "test-agent".to_string(),
                        method: "run".to_string(),
                    }
                },
            });
            state.application = Some("app".to_string());
            state.environment = Some("env".to_string());
            let schema = SchemaType::u8();
            let graph = SchemaGraph {
                defs: Vec::new(),
                root: SchemaType::stream(Some(schema.clone())),
            };
            state.graph = Some(graph.clone());
            let fingerprint = schema_fingerprint_v1(&graph, Some(&schema)).unwrap().0;
            let accepted = translate_accepted(
                &mut state,
                InvocationAccepted {
                    agent_id: Some(proto_agent_id()),
                    idempotency_key: idempotency_key(),
                    component_revision: revision,
                    attachment_id: Some(proto_uuid(1)),
                    attempt_id: Some(proto_uuid(2)),
                    epoch: 1,
                    callee_fingerprint: Some(proto_uuid(4)),
                    method_name: (!native).then(|| "run".to_string()),
                    tool_name: native.then(|| "tool".to_string()),
                    command_path: if native {
                        vec!["run".to_string()]
                    } else {
                        Vec::new()
                    },
                    stream_mappings: if native {
                        let mut stdin = private_mapping(7, StreamMappingRole::Input, fingerprint);
                        stdin.tool_byte_stream_role = Some(ToolByteStreamRole::Stdin as i32);
                        let mut stdout = private_mapping(8, StreamMappingRole::Output, fingerprint);
                        stdout.tool_byte_stream_role = Some(ToolByteStreamRole::Stdout as i32);
                        vec![stdin, stdout]
                    } else {
                        Vec::new()
                    },
                    ..Default::default()
                },
                &keyring,
                &bindings,
                keyring.active_key_id(),
                Uuid::from_u128(2),
            )
            .unwrap();
            let wire = serde_json::to_value(&accepted).unwrap();
            assert_eq!(
                wire["invocationId"],
                format!(
                    "{}.{}",
                    if standalone {
                        "tool:tool".to_string()
                    } else {
                        session_agent_id().to_string()
                    },
                    InvocationId(Uuid::from_u128(5)),
                ),
            );
            let PublicServerMessage::InvocationAccepted {
                idempotency_key,
                agent_id: accepted_agent_id,
                invocation_id,
                mappings,
                session_token,
                ..
            } = accepted
            else {
                panic!("expected acceptance")
            };
            assert_eq!(
                invocation_id.to_string(),
                format!(
                    "{}.{idempotency_key}",
                    if standalone {
                        "tool:tool".to_string()
                    } else {
                        accepted_agent_id.to_string()
                    }
                ),
            );
            let verified = keyring
                .verify(
                    &session_token,
                    InvocationSessionTokenKind::Session,
                    &bindings.account,
                    &bindings.effective_principal,
                )
                .unwrap();
            let InvocationSessionTokenPayload::Session(session) = verified.payload else {
                panic!("expected session token")
            };
            assert_eq!(idempotency_key, InvocationId(Uuid::from_u128(5)));
            assert_eq!(session.idempotency_key, idempotency_key.to_string());
            let agent_id: golem_common::model::AgentId = proto_agent_id().try_into().unwrap();
            assert_eq!(accepted_agent_id, agent_id);
            assert_eq!(
                session.logical_invocation_id,
                Uuid::new_v5(
                    &Uuid::NAMESPACE_URL,
                    format!("{agent_id}\0{idempotency_key}\0{}", Uuid::from_u128(4)).as_bytes(),
                )
            );
            assert_eq!(
                decode_session_agent_identity(&session.agent)
                    .unwrap()
                    .component_revision,
                revision.or(Some(12))
            );
            assert_eq!(mappings.len(), if native { 2 } else { 0 });
            if native {
                for (role, direction) in [
                    (PublicByteStreamRole::Stdin, PublicStreamDirection::Input),
                    (PublicByteStreamRole::Stdout, PublicStreamDirection::Output),
                ] {
                    let mapping = mappings
                        .iter()
                        .find(|mapping| mapping.byte_role == Some(role))
                        .unwrap();
                    assert_eq!(mapping.direction, direction);
                    let channel = &state.channels[&mapping.channel];
                    assert_eq!(
                        binary_lane(state.graph.as_ref().unwrap(), &channel.schema),
                        Some(BinaryMessageKind::InputU8)
                    );
                }
            }
        }
    }

    #[test]
    fn acceptance_carries_the_input_outcome_that_the_server_selected() {
        use golem_common::model::durable_stream::{StreamError, StreamTerminal};
        let keyring = keyring();
        let bindings = token_bindings(&AuthCtx::system());
        for terminal in [true, false] {
            let mut state = AdapterState::new();
            state.identity = Some(SessionAgentIdentity {
                component_id: None,
                component_revision: Some(12),
                agent_id: session_agent_id(),
                target: SessionInvocationTarget::ExternalTool {
                    tool_name: "tool".to_string(),
                    command_path: vec!["run".to_string()],
                },
            });
            state.application = Some("app".to_string());
            state.environment = Some("env".to_string());
            let schema = SchemaType::u8();
            let graph = SchemaGraph {
                defs: Vec::new(),
                root: SchemaType::stream(Some(schema.clone())),
            };
            state.graph = Some(graph.clone());
            let fingerprint = schema_fingerprint_v1(&graph, Some(&schema)).unwrap().0;
            let mut stdin = private_mapping(7, StreamMappingRole::Input, fingerprint);
            stdin.tool_byte_stream_role = Some(ToolByteStreamRole::Stdin as i32);
            stdin.high_water = Some(golem_api_grpc::proto::golem::worker::InputStreamHighWater {
                highest_contiguous_sequence: 2,
                resulting_offset: durable_offset(2),
                terminal,
                server_outcome: Some(
                    StreamTerminal::Failed(StreamError::Interrupted(
                        "input item 2 does not satisfy the element schema".to_string(),
                    ))
                    .try_into()
                    .unwrap(),
                ),
            });
            let accepted = translate_accepted(
                &mut state,
                InvocationAccepted {
                    agent_id: Some(proto_agent_id()),
                    idempotency_key: idempotency_key(),
                    component_revision: Some(12),
                    attachment_id: Some(proto_uuid(1)),
                    attempt_id: Some(proto_uuid(2)),
                    epoch: 1,
                    callee_fingerprint: Some(proto_uuid(4)),
                    tool_name: Some("tool".to_string()),
                    command_path: vec!["run".to_string()],
                    stream_mappings: vec![stdin],
                    ..Default::default()
                },
                &keyring,
                &bindings,
                keyring.active_key_id(),
                Uuid::from_u128(2),
            );
            if !terminal {
                assert!(accepted.is_err(), "an open high-water carried an outcome");
                continue;
            }
            let PublicServerMessage::InvocationAccepted { mappings, .. } = accepted.unwrap() else {
                panic!("expected acceptance")
            };
            assert_eq!(
                mappings[0].input_high_water,
                Some(PublicInputHighWater {
                    sequence: DecimalU64(2),
                    terminal: true,
                    outcome: Some(PublicStreamOutcome::Failed {
                        error: PublicStreamError::Interrupted {
                            message: "input item 2 does not satisfy the element schema".to_string(),
                        },
                    }),
                })
            );
        }
    }

    #[test]
    fn distinct_connections_never_reuse_public_channel_ranges() {
        let mut first = AdapterState::new_connection(Uuid::from_u128(0));
        let mut reconnected = AdapterState::new_connection(Uuid::from_u128(1));

        let first_channel = first.allocate_channel().unwrap();
        let reconnected_channel = reconnected.allocate_channel().unwrap();

        assert_ne!(
            first_channel, reconnected_channel,
            "a reconnect must receive a fresh public channel range"
        );
    }

    #[test]
    fn resumed_acceptance_refreshes_session_token_with_active_key() {
        let old_key = InvocationSessionTokenKeyConfig {
            id: "old".to_string(),
            key: Base64(vec![7; 32]),
        };
        let keyring = InvocationSessionTokenKeyring::new(&InvocationSessionTokenConfig {
            issuer: "test-deployment".to_string(),
            active_key: InvocationSessionTokenKeyConfig {
                id: "new".to_string(),
                key: Base64(vec![9; 32]),
            },
            verify_only_keys: vec![old_key],
        })
        .unwrap();
        let bindings = token_bindings(&AuthCtx::system());
        let mut state = AdapterState::new();
        state.identity = Some(SessionAgentIdentity {
            component_id: Some(Uuid::from_u128(20)),
            component_revision: Some(12),
            agent_id: session_agent_id(),
            target: SessionInvocationTarget::Method {
                agent_type: "test-agent".to_string(),
                method: "run".to_string(),
            },
        });
        state.application = Some("app".to_string());
        state.environment = Some("env".to_string());

        let accepted = translate_accepted(
            &mut state,
            InvocationAccepted {
                agent_id: Some(proto_agent_id()),
                idempotency_key: idempotency_key(),
                component_revision: Some(12),
                attachment_id: Some(proto_uuid(1)),
                attempt_id: Some(proto_uuid(2)),
                epoch: 2,
                stream_mappings: Vec::new(),
                environment_id: Some(EnvironmentId {
                    value: Some(proto_uuid(3)),
                }),
                callee_fingerprint: Some(proto_uuid(4)),
                method_name: Some("run".to_string()),
                ..Default::default()
            },
            &keyring,
            &bindings,
            "old",
            Uuid::from_u128(2),
        )
        .unwrap();
        let PublicServerMessage::InvocationAccepted { session_token, .. } = accepted else {
            panic!("acceptance translated to the wrong public message")
        };
        let verified = keyring
            .verify(
                &session_token,
                InvocationSessionTokenKind::Session,
                &bindings.account,
                &bindings.effective_principal,
            )
            .unwrap();

        assert_eq!(verified.key_id, keyring.active_key_id());
        let InvocationSessionTokenPayload::Session(session) = verified.payload else {
            panic!("verified token has the wrong kind")
        };
        assert_eq!(session.stream_key_id, "old");
        assert_eq!(state.tokens.unwrap().key_id, "old");
    }

    #[test]
    fn accepted_transport_ids_are_reserved_and_exact_provisional_retries_are_stable() {
        let schema = SchemaType::u8();
        let graph = SchemaGraph::anonymous(schema.clone());
        let fingerprint = schema_fingerprint_v1(&graph, Some(&schema)).unwrap().0;
        let mut state = AdapterState::new();
        state.graph = Some(graph);
        state
            .add_private_mapping(private_mapping(1, StreamMappingRole::Input, fingerprint))
            .unwrap();

        let provisional_ref = Uuid::new_v4();
        let owner = ProvisionalOwner::InputItem {
            channel: 9,
            sequence: 3,
        };
        let first = state
            .register_provisional(
                PublicStreamReference::Provisional(provisional_ref),
                Some(&schema),
                owner,
            )
            .unwrap();
        let retry = state
            .register_provisional(
                PublicStreamReference::Provisional(provisional_ref),
                Some(&schema),
                owner,
            )
            .unwrap();
        assert_eq!(first.take_host_endpoint::<u64>().unwrap(), 2);
        assert_eq!(retry.take_host_endpoint::<u64>().unwrap(), 2);
        assert_eq!(state.channel_by_transport.get(&1), None);
        assert_eq!(state.channel_by_transport.get(&2), Some(&1));

        let error = state
            .register_provisional(
                PublicStreamReference::Provisional(provisional_ref),
                Some(&schema),
                ProvisionalOwner::InputItem {
                    channel: 9,
                    sequence: 4,
                },
            )
            .unwrap_err();
        assert_eq!(error.code, PublicErrorCode::StreamAlreadyConsumed);
    }

    #[test]
    async fn binary_lanes_enforce_schema_restrictions_and_logical_byte_budgets() {
        let binary_schema = SchemaType::binary(BinaryRestrictions {
            mime_types: Some(vec!["application/octet-stream".to_string()]),
            min_bytes: Some(2),
            max_bytes: Some(3),
        });
        let restricted_binary = active_input_state_with_schema(binary_schema.clone());
        for (payload, mime_type, diagnostic) in [
            (
                vec![1],
                Some("application/octet-stream".to_string()),
                "below min-bytes 2",
            ),
            (
                vec![1, 2],
                Some("text/plain".to_string()),
                "mime-type not in the allow-list",
            ),
            (
                vec![1, 2, 3, 4],
                Some("application/octet-stream".to_string()),
                "above max-bytes 3",
            ),
        ] {
            let translated = translate_client_binary(
                BinaryMessage {
                    metadata: BinaryMessageMetadata {
                        channel: 1,
                        cursor_token: None,
                        item_count: DecimalU64(1),
                        kind: BinaryMessageKind::InputBinary,
                        mime_type,
                        sequence: DecimalU64(0),
                        version: 1,
                    },
                    payload,
                },
                &active_input_state_with_schema(binary_schema.clone()),
            )
            .await
            .unwrap();
            let message = assert_ends_input_at_invalid_item(translated, 0, diagnostic);
            assert!(!message.contains("text/plain"), "{message}");
        }

        translate_client_binary(
            BinaryMessage {
                metadata: BinaryMessageMetadata {
                    channel: 1,
                    cursor_token: None,
                    item_count: DecimalU64(1),
                    kind: BinaryMessageKind::InputBinary,
                    mime_type: Some("application/octet-stream".to_string()),
                    sequence: DecimalU64(0),
                    version: 1,
                },
                payload: vec![1, 2],
            },
            &restricted_binary,
        )
        .await
        .unwrap();

        let translated = translate_client_binary(
            BinaryMessage {
                metadata: BinaryMessageMetadata {
                    channel: 1,
                    cursor_token: None,
                    item_count: DecimalU64(1),
                    kind: BinaryMessageKind::InputU8,
                    mime_type: None,
                    sequence: DecimalU64(0),
                    version: 1,
                },
                payload: vec![9],
            },
            &active_input_state_with_schema(restricted_u8()),
        )
        .await
        .unwrap();
        assert_ends_input_at_invalid_item(translated, 0, "below minimum 10");

        let maximum_binary = translate_client_binary(
            BinaryMessage {
                metadata: BinaryMessageMetadata {
                    channel: 1,
                    cursor_token: None,
                    item_count: DecimalU64(1),
                    kind: BinaryMessageKind::InputBinary,
                    mime_type: None,
                    sequence: DecimalU64(0),
                    version: 1,
                },
                payload: vec![0; MAX_LOGICAL_VALUE_SIZE - 1],
            },
            &active_input_state_with_schema(SchemaType::binary(BinaryRestrictions::default())),
        )
        .await
        .unwrap()
        .pop()
        .unwrap();
        let pending = maximum_binary.input.unwrap();
        assert_eq!(pending.byte_charge, MAX_LOGICAL_VALUE_SIZE);
        let budgets = SessionBudgets::new();
        let admission = acquire_input_admission(
            &budgets,
            pending.terminal,
            pending.channel,
            pending.byte_charge,
        )
        .await
        .unwrap();
        assert_eq!(budgets.unacknowledged_input.available_permits(), 0);
        drop(admission);
    }

    #[test]
    async fn byte_and_item_permits_are_held_until_the_downstream_owner_releases_them() {
        let budgets = SessionBudgets::new();
        let mut admissions = Vec::new();
        for _ in 0..STREAM_ITEM_BUDGET {
            admissions.push(
                acquire_input_admission(&budgets, false, 1, 1)
                    .await
                    .unwrap(),
            );
        }
        let items =
            SessionBudgets::stream_budget(&budgets.stream_items, 1, STREAM_ITEM_BUDGET).await;
        assert_eq!(items.available_permits(), 0);
        assert_eq!(
            budgets.unacknowledged_input.available_permits(),
            INPUT_UNACKNOWLEDGED_BYTE_BUDGET - STREAM_ITEM_BUDGET
        );
        admissions.pop();
        assert_eq!(items.available_permits(), 1);

        let (sender, mut receiver) = mpsc::channel(1);
        let outbound = Outbound {
            sender,
            budgets: budgets.clone(),
        };
        outbound
            .send(Message::text("four"), Some((2, 4)))
            .await
            .unwrap();
        assert_eq!(budgets.output.available_permits(), OUTPUT_BYTE_BUDGET - 4);
        drop(receiver.recv().await.unwrap());
        assert_eq!(budgets.output.available_permits(), OUTPUT_BYTE_BUDGET);

        outbound
            .send(
                Message::binary(vec![0; MAX_LOGICAL_VALUE_SIZE + 128]),
                Some((3, MAX_LOGICAL_VALUE_SIZE)),
            )
            .await
            .unwrap();
        let stream_bytes =
            SessionBudgets::stream_budget(&budgets.stream_bytes, 3, STREAM_BYTE_BUDGET).await;
        assert_eq!(stream_bytes.available_permits(), 0);
        drop(receiver.recv().await.unwrap());
        assert_eq!(stream_bytes.available_permits(), STREAM_BYTE_BUDGET);
    }

    #[test]
    async fn output_cancellation_drops_queued_items_but_preserves_a_queued_terminal() {
        let budgets = SessionBudgets::new();
        let (sender, mut receiver) = mpsc::channel(2);
        let outbound = Outbound {
            sender,
            budgets: budgets.clone(),
        };
        outbound
            .send(Message::text("item"), Some((7, 1)))
            .await
            .unwrap();
        outbound
            .send_stream_terminal(Message::text("terminal"), 7, 1)
            .await
            .unwrap();

        outbound.cancel_output(7).await;

        let item = receiver.recv().await.unwrap();
        assert!(item.should_drop(&budgets).await);
        let terminal = receiver.recv().await.unwrap();
        assert!(!terminal.should_drop(&budgets).await);
        assert!(matches!(terminal.message, Message::Text(text) if text == "terminal"));
    }

    /// The state of a method session once its component revision is selected: the pinned graph
    /// is the record of the method's input, and the method returns a stream of numbers.
    fn selected_method_state() -> AdapterState {
        let mut state = AdapterState::new();
        state.graph = Some(SchemaGraph {
            defs: Vec::new(),
            root: SchemaType::record_from_fields([("count", SchemaType::u32())]),
        });
        state.output_schema = Some(SchemaType::stream(Some(SchemaType::f64())));
        state.identity = Some(SessionAgentIdentity {
            component_id: Some(Uuid::from_u128(20)),
            component_revision: None,
            agent_id: session_agent_id(),
            target: SessionInvocationTarget::Method {
                agent_type: "test-agent".to_string(),
                method: "run".to_string(),
            },
        });
        state.application = Some("app".to_string());
        state.environment = Some("env".to_string());
        state
            .protocol_state
            .validate_trusted_request(&request(invocation_request::Request::Start(
                InvocationStart {
                    method_name: Some("run".to_string()),
                    input: Some(ProtoSchemaValue {
                        value: Some(schema_value::Value::U8Value(1)),
                    }),
                    idempotency_key: request_idempotency_key(),
                    ..Default::default()
                },
            )))
            .unwrap();
        state
    }

    fn method_attempt_id() -> Uuid {
        "00000000-0000-4000-8000-000000000002".parse().unwrap()
    }

    fn stream_fingerprint(element: SchemaType) -> [u8; 32] {
        schema_fingerprint_v1(&SchemaGraph::empty(), Some(&element))
            .unwrap()
            .0
    }

    fn method_acceptance(
        attempt_id: Uuid,
        component_revision: Option<u64>,
        stream_mappings: Vec<DurableStreamMapping>,
    ) -> InvocationAccepted {
        InvocationAccepted {
            agent_id: Some(proto_agent_id()),
            idempotency_key: idempotency_key(),
            component_revision,
            attachment_id: Some(proto_uuid(1)),
            attempt_id: Some(attempt_id.into()),
            epoch: 1,
            stream_mappings,
            environment_id: Some(EnvironmentId {
                value: Some(proto_uuid(3)),
            }),
            callee_fingerprint: Some(proto_uuid(4)),
            method_name: Some("run".to_string()),
            ..Default::default()
        }
    }

    /// An acceptance, a readiness after queueing and the acceptance of a resume can carry the
    /// result stream, when the agent registered it before the executor answered. Its element
    /// schema is in the method's output schema, not in the pinned input graph.
    #[test]
    async fn an_output_stream_that_the_acceptance_announces_resolves_against_the_output_schema() {
        let keyring = keyring();
        let bindings = token_bindings(&AuthCtx::system());
        let attempt_id = method_attempt_id();
        let output = private_mapping(
            8,
            StreamMappingRole::Output,
            stream_fingerprint(SchemaType::f64()),
        );
        for queued in [false, true] {
            let state = Arc::new(Mutex::new(selected_method_state()));
            let translate = |response| {
                translate_private_response(
                    InvocationResponse {
                        response: Some(response),
                    },
                    &state,
                    &keyring,
                    &bindings,
                    keyring.active_key_id(),
                    attempt_id,
                )
            };
            if queued {
                translate(invocation_response::Response::Accepted(method_acceptance(
                    attempt_id,
                    None,
                    Vec::new(),
                )))
                .await
                .unwrap();
            }
            let accepted = method_acceptance(attempt_id, Some(12), vec![output.clone()]);
            let frames = translate(if queued {
                invocation_response::Response::Ready(accepted)
            } else {
                invocation_response::Response::Accepted(accepted)
            })
            .await
            .unwrap_or_else(|error| panic!("queued={queued}: {error:?}"));
            let Message::Text(text) = &frames[0].message else {
                panic!("acceptance was not text")
            };
            let mappings = match golem_common::model::invocation_session_public::decode_server_text(
                text.as_bytes(),
            )
            .unwrap()
            {
                PublicServerMessage::InvocationAccepted { mappings, .. } if !queued => mappings,
                PublicServerMessage::InvocationReady { mappings, .. } if queued => mappings,
                other => panic!("queued={queued}: unexpected message {other:?}"),
            };
            let output_mapping = mappings
                .iter()
                .find(|mapping| mapping.direction == PublicStreamDirection::Output)
                .expect("the acceptance exposes the result stream");

            // The result names the stream that the acceptance exposed, with the same token.
            let frames = translate(invocation_response::Response::Result(
                InvocationSessionResult {
                    result: Some(invocation_session_result::Result::MethodResult(
                        stream_value(8),
                    )),
                    component_revision: Some(12),
                    agent_id: Some(proto_agent_id()),
                    idempotency_key: idempotency_key(),
                    new_stream_mappings: vec![output.clone()],
                    ..Default::default()
                },
            ))
            .await
            .unwrap_or_else(|error| panic!("queued={queued}: {error:?}"));
            let Message::Text(text) = &frames[0].message else {
                panic!("result was not text")
            };
            let PublicServerMessage::InvocationResult { mappings, .. } =
                golem_common::model::invocation_session_public::decode_server_text(text.as_bytes())
                    .unwrap()
            else {
                panic!("result translated to the wrong public message")
            };
            assert_eq!(mappings.len(), 1);
            assert_eq!(mappings[0].channel, output_mapping.channel);
            assert_eq!(mappings[0].stream_token, output_mapping.stream_token);
        }
    }

    /// The messages that the adapter sends for `responses` on a method session.
    async fn messages_for_responses(
        attempt_id: Uuid,
        responses: Vec<Result<InvocationResponse, tonic::Status>>,
    ) -> Vec<Message> {
        let state = Arc::new(Mutex::new(selected_method_state()));
        let (sender, mut receiver) = mpsc::channel(8);
        let outbound = Outbound {
            sender,
            budgets: SessionBudgets::new(),
        };
        handle_private_responses(
            futures::stream::iter(responses),
            None,
            outbound,
            state,
            Arc::new(keyring()),
            token_bindings(&AuthCtx::system()),
            keyring().active_key_id().to_string(),
            attempt_id,
        )
        .await;
        let mut messages = Vec::new();
        while let Some(queued) = receiver.recv().await {
            messages.push(queued.message);
        }
        messages
    }

    fn decode_public(message: &Message) -> PublicServerMessage {
        let Message::Text(text) = message else {
            panic!("expected a text message, got {message:?}")
        };
        golem_common::model::invocation_session_public::decode_server_text(text.as_bytes()).unwrap()
    }

    /// A stream schema that the pinned schemas do not contain makes every resume fail the same
    /// way, so the attempt ends with a rejection that the client does not retry, also after
    /// acceptance.
    #[test]
    async fn an_unresolvable_stream_schema_ends_the_attempt_without_a_retry() {
        let attempt_id = method_attempt_id();
        // No stream of the method has this element schema.
        let unknown = private_mapping(
            8,
            StreamMappingRole::Output,
            stream_fingerprint(SchemaType::bool()),
        );
        let messages = messages_for_responses(
            attempt_id,
            vec![
                Ok(InvocationResponse {
                    response: Some(invocation_response::Response::Accepted(method_acceptance(
                        attempt_id,
                        None,
                        Vec::new(),
                    ))),
                }),
                Ok(InvocationResponse {
                    response: Some(invocation_response::Response::Ready(method_acceptance(
                        attempt_id,
                        Some(12),
                        vec![unknown],
                    ))),
                }),
            ],
        )
        .await;

        assert_eq!(messages.len(), 3, "{messages:?}");
        assert!(matches!(
            decode_public(&messages[0]),
            PublicServerMessage::InvocationAccepted { .. }
        ));
        match decode_public(&messages[1]) {
            PublicServerMessage::InvocationRejected {
                attempt_id: rejected_attempt,
                code,
                retryable,
                ..
            } => {
                assert_eq!(rejected_attempt, Some(attempt_id));
                assert_eq!(code, PublicErrorCode::InternalError);
                assert!(!retryable);
            }
            other => panic!("expected a rejection, got {other:?}"),
        }
        assert!(matches!(
            &messages[2],
            Message::Close(Some((CloseCode::Error, _)))
        ));
    }

    /// A translation error that comes from the state of this connection need not repeat on a
    /// resume, so after acceptance the adapter closes the socket for a resume and sends no
    /// rejection.
    #[test]
    async fn a_connection_state_error_after_acceptance_lets_the_client_resume() {
        let attempt_id = method_attempt_id();
        let output = private_mapping(
            8,
            StreamMappingRole::Output,
            stream_fingerprint(SchemaType::f64()),
        );
        let mut rebound = output.clone();
        rebound.handle.as_mut().unwrap().stream_id = Some(proto_uuid(999));
        let messages = messages_for_responses(
            attempt_id,
            vec![
                Ok(InvocationResponse {
                    response: Some(invocation_response::Response::Accepted(method_acceptance(
                        attempt_id,
                        Some(12),
                        vec![output],
                    ))),
                }),
                Ok(InvocationResponse {
                    response: Some(invocation_response::Response::Result(
                        InvocationSessionResult {
                            result: Some(invocation_session_result::Result::MethodResult(
                                stream_value(8),
                            )),
                            component_revision: Some(12),
                            agent_id: Some(proto_agent_id()),
                            idempotency_key: idempotency_key(),
                            new_stream_mappings: vec![rebound],
                            ..Default::default()
                        },
                    )),
                }),
            ],
        )
        .await;

        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(matches!(
            decode_public(&messages[0]),
            PublicServerMessage::InvocationAccepted { .. }
        ));
        assert!(matches!(
            &messages[1],
            Message::Close(Some((CloseCode::Error, reason))) if reason == "session attachment failed"
        ));
    }

    #[test]
    async fn backend_transport_loss_detaches_without_inventing_completion() {
        let mut state = AdapterState::new();
        state.tokens = Some(TokenContext {
            bindings: token_bindings(&AuthCtx::system()),
            key_id: keyring().active_key_id().to_string(),
            logical_invocation_id: Uuid::from_u128(10),
        });
        for channel in [1, 2] {
            state.channels.insert(
                channel,
                ChannelState {
                    transport_id: channel as u64,
                    direction: if channel == 1 {
                        PublicStreamDirection::Input
                    } else {
                        PublicStreamDirection::Output
                    },
                    schema: SchemaType::u8(),
                    provisional_ref: None,
                    durable: None,
                    stream_token: None,
                    next_input_sequence: 0,
                    pending_input: VecDeque::new(),
                    exposed: true,
                    terminal: false,
                    invalid_input: None,
                },
            );
        }
        let state = Arc::new(Mutex::new(state));
        for responses in [
            Vec::new(),
            vec![Err(tonic::Status::unavailable("backend disconnected"))],
        ] {
            let budgets = SessionBudgets::new();
            let (sender, mut receiver) = mpsc::channel(8);
            let outbound = Outbound { sender, budgets };
            handle_private_responses(
                futures::stream::iter(responses),
                None,
                outbound,
                state.clone(),
                Arc::new(keyring()),
                token_bindings(&AuthCtx::system()),
                keyring().active_key_id().to_string(),
                Uuid::from_u128(2),
            )
            .await;

            assert!(matches!(
                receiver.recv().await.unwrap().message,
                Message::Close(Some((CloseCode::Error, _)))
            ));
            assert!(receiver.recv().await.is_none());
            assert!(
                state
                    .lock()
                    .await
                    .channels
                    .values()
                    .all(|channel| !channel.terminal)
            );
        }
    }

    #[test]
    async fn received_output_cancellation_may_race_with_queued_terminal() {
        let graph = SchemaGraph {
            defs: Vec::new(),
            root: SchemaType::stream(Some(SchemaType::u8())),
        };
        let fingerprint = schema_fingerprint_v1(&graph, Some(&SchemaType::u8()))
            .unwrap()
            .0;
        let mapping = private_mapping(8, StreamMappingRole::Output, fingerprint);
        let mut protocol_state = InvocationSessionState::default();
        protocol_state
            .validate_trusted_request(&request(invocation_request::Request::Start(
                InvocationStart {
                    method_name: Some("run".to_string()),
                    input: Some(ProtoSchemaValue {
                        value: Some(schema_value::Value::U8Value(1)),
                    }),
                    idempotency_key: request_idempotency_key(),
                    ..Default::default()
                },
            )))
            .unwrap();
        protocol_state
            .validate_response(&InvocationResponse {
                response: Some(invocation_response::Response::Accepted(
                    InvocationAccepted {
                        agent_id: Some(proto_agent_id()),
                        idempotency_key: idempotency_key(),
                        component_revision: Some(12),
                        attachment_id: Some(proto_uuid(1)),
                        attempt_id: Some(proto_uuid(2)),
                        epoch: 1,
                        stream_mappings: Vec::new(),
                        environment_id: Some(EnvironmentId {
                            value: Some(proto_uuid(3)),
                        }),
                        callee_fingerprint: Some(proto_uuid(4)),
                        method_name: Some("run".to_string()),
                        ..Default::default()
                    },
                )),
            })
            .unwrap();
        protocol_state
            .validate_response(&InvocationResponse {
                response: Some(invocation_response::Response::Result(
                    InvocationSessionResult {
                        result: Some(invocation_session_result::Result::MethodResult(
                            stream_value(8),
                        )),
                        component_revision: Some(12),
                        agent_id: Some(proto_agent_id()),
                        idempotency_key: idempotency_key(),
                        new_stream_mappings: vec![mapping.clone()],
                        ..Default::default()
                    },
                )),
            })
            .unwrap();
        protocol_state
            .validate_response(&InvocationResponse {
                response: Some(invocation_response::Response::StreamEnd(StreamEnd {
                    transport_stream_id: 8,
                    producer_sequence: 0,
                    direction: StreamDirection::Output as i32,
                    authored_by: StreamTerminalAuthor::Guest as i32,
                    outcome: Some(
                        golem_common::model::durable_stream::StreamTerminal::Finished
                            .try_into()
                            .unwrap(),
                    ),
                    durable_stream_id: Some(proto_uuid(108)),
                    durable_offset: durable_offset(1),
                    epoch: 1,
                })),
            })
            .unwrap();

        let private = PrivateMapping {
            mapping,
            durable_stream_id: Uuid::from_u128(108),
            schema_fingerprint: fingerprint,
            direction: PublicStreamDirection::Output,
        };
        let state = Arc::new(Mutex::new(AdapterState {
            protocol_state,
            standalone_tool: false,
            graph: Some(graph),
            output_schema: None,
            identity: None,
            application: Some("app".to_string()),
            environment: Some("env".to_string()),
            next_channel: 2,
            next_transport_id: 9,
            channels: HashMap::from([(
                1,
                ChannelState {
                    transport_id: 8,
                    direction: PublicStreamDirection::Output,
                    schema: SchemaType::u8(),
                    provisional_ref: None,
                    durable: Some(private),
                    stream_token: Some("stream-token".to_string()),
                    next_input_sequence: 0,
                    pending_input: VecDeque::new(),
                    exposed: true,
                    terminal: true,
                    invalid_input: None,
                },
            )]),
            channel_by_transport: HashMap::from([(8, 1)]),
            provisional_refs: HashMap::new(),
            raw_input: None,
            private_mappings: HashMap::new(),
            byte_roles: HashMap::new(),
            tokens: None,
            attachment_epoch: 1,
        }));

        translate_client_text(
            PublicClientMessage::StreamEnd {
                channel: 1,
                direction: PublicStreamDirection::Output,
                sequence: DecimalU64(0),
                outcome: PublicStreamOutcome::ConsumerCancelled { details: None },
                version: 1,
            },
            &state,
        )
        .await
        .expect("a received cancellation may race with a terminal not yet observed by the client");
    }

    #[test]
    fn method_results_distinguish_unit_from_an_explicit_empty_tuple() {
        for output_schema in [None, Some(SchemaType::tuple(Vec::new()))] {
            let mut state = AdapterState::new();
            state.graph = Some(SchemaGraph::anonymous(SchemaType::tuple(Vec::new())));
            state.output_schema = output_schema.clone();
            let value: ProtoSchemaValue = SchemaValue::Tuple {
                elements: Vec::new(),
            }
            .try_into()
            .unwrap();
            let frames = translate_result(
                &mut state,
                InvocationSessionResult {
                    result: Some(invocation_session_result::Result::MethodResult(value)),
                    ..Default::default()
                },
                &keyring(),
            )
            .unwrap();
            let Message::Text(text) = &frames[0].message else {
                panic!("method result was not text")
            };
            let PublicServerMessage::InvocationResult {
                result, mappings, ..
            } = golem_common::model::invocation_session_public::decode_server_text(text.as_bytes())
                .unwrap()
            else {
                panic!("method result translated to the wrong public message")
            };
            assert!(mappings.is_empty());
            match (output_schema, *result) {
                (None, PublicInvocationResult::None) => {}
                (Some(schema), PublicInvocationResult::Value { graph, value }) => {
                    assert_eq!(graph.root, schema);
                    assert_eq!(
                        value,
                        serde_json::json!({ "kind": "tuple", "value": { "elements": [] } })
                    );
                }
                other => panic!("method result did not match its output schema: {other:?}"),
            }
        }

        for value in [
            SchemaValue::U8(7),
            SchemaValue::Tuple {
                elements: vec![SchemaValue::U8(7)],
            },
        ] {
            let Err(error) = translate_result(
                &mut AdapterState::new(),
                InvocationSessionResult {
                    result: Some(invocation_session_result::Result::MethodResult(
                        value.try_into().unwrap(),
                    )),
                    ..Default::default()
                },
                &keyring(),
            ) else {
                panic!("unit method accepted a non-unit value")
            };
            assert_eq!(error.code, PublicErrorCode::ProtocolError);
        }
    }

    #[test]
    async fn dynamically_discovered_output_uses_binary_frames_and_opaque_tokens() {
        let graph = SchemaGraph {
            defs: Vec::new(),
            root: SchemaType::stream(Some(SchemaType::u8())),
        };
        let fingerprint = schema_fingerprint_v1(&graph, Some(&SchemaType::u8()))
            .unwrap()
            .0;
        let mut state = AdapterState::new();
        state.graph = Some(graph);
        state.output_schema = Some(SchemaType::stream(Some(SchemaType::u8())));
        state.identity = Some(SessionAgentIdentity {
            component_id: Some(Uuid::from_u128(20)),
            component_revision: Some(12),
            agent_id: session_agent_id(),
            target: SessionInvocationTarget::Method {
                agent_type: "test-agent".to_string(),
                method: "run".to_string(),
            },
        });
        state.application = Some("app".to_string());
        state.environment = Some("env".to_string());
        state
            .protocol_state
            .validate_trusted_request(&request(invocation_request::Request::Start(
                InvocationStart {
                    method_name: Some("run".to_string()),
                    input: Some(ProtoSchemaValue {
                        value: Some(schema_value::Value::U8Value(1)),
                    }),
                    idempotency_key: request_idempotency_key(),
                    ..Default::default()
                },
            )))
            .unwrap();
        let state = Arc::new(Mutex::new(state));
        let keyring = keyring();
        let bindings = token_bindings(&AuthCtx::system());
        let attempt_id = "00000000-0000-4000-8000-000000000002"
            .parse::<Uuid>()
            .unwrap();
        let accepted = InvocationResponse {
            response: Some(invocation_response::Response::Accepted(
                InvocationAccepted {
                    agent_id: Some(proto_agent_id()),
                    idempotency_key: idempotency_key(),
                    component_revision: Some(12),
                    attachment_id: Some(proto_uuid(1)),
                    attempt_id: Some(attempt_id.into()),
                    epoch: 1,
                    stream_mappings: Vec::new(),
                    environment_id: Some(EnvironmentId {
                        value: Some(proto_uuid(3)),
                    }),
                    callee_fingerprint: Some(proto_uuid(4)),
                    method_name: Some("run".to_string()),
                    ..Default::default()
                },
            )),
        };
        let accepted_frames = translate_private_response(
            accepted,
            &state,
            &keyring,
            &bindings,
            keyring.active_key_id(),
            attempt_id,
        )
        .await
        .unwrap();
        let Message::Text(accepted_text) = &accepted_frames[0].message else {
            panic!("acceptance was not text")
        };
        let accepted = golem_common::model::invocation_session_public::decode_server_text(
            accepted_text.as_bytes(),
        )
        .unwrap();
        let PublicServerMessage::InvocationAccepted { session_token, .. } = accepted else {
            panic!("acceptance translated to the wrong public message")
        };
        assert!(matches!(
            keyring
                .verify(
                    &session_token,
                    InvocationSessionTokenKind::Session,
                    &bindings.account,
                    &bindings.effective_principal,
                )
                .unwrap()
                .payload,
            InvocationSessionTokenPayload::Session(_)
        ));

        let mapping = private_mapping(8, StreamMappingRole::Output, fingerprint);
        let result = InvocationResponse {
            response: Some(invocation_response::Response::Result(
                InvocationSessionResult {
                    result: Some(invocation_session_result::Result::MethodResult(
                        stream_value(8),
                    )),
                    component_revision: Some(12),
                    agent_id: Some(proto_agent_id()),
                    idempotency_key: idempotency_key(),
                    new_stream_mappings: vec![mapping.clone()],
                    ..Default::default()
                },
            )),
        };
        let result_frames = translate_private_response(
            result,
            &state,
            &keyring,
            &bindings,
            keyring.active_key_id(),
            attempt_id,
        )
        .await
        .unwrap();
        let Message::Text(result_text) = &result_frames[0].message else {
            panic!("invocation result was not text")
        };
        let result = golem_common::model::invocation_session_public::decode_server_text(
            result_text.as_bytes(),
        )
        .unwrap();
        let PublicServerMessage::InvocationResult {
            mappings, result, ..
        } = result
        else {
            panic!("stream result translated to the wrong public message")
        };
        let PublicInvocationResult::Value { graph, value } = *result else {
            panic!("stream result translated to the wrong public value")
        };
        assert_eq!(graph.root, SchemaType::stream(Some(SchemaType::u8())));
        assert!(graph.defs.is_empty());
        assert_eq!(mappings.len(), 1);
        assert_eq!(mappings[0].direction, PublicStreamDirection::Output);
        assert_eq!(mappings[0].channel, 1);
        assert_eq!(value["kind"], "stream");
        assert_eq!(
            value["value"]["streamToken"],
            serde_json::Value::String(mappings[0].stream_token.clone())
        );
        assert!(matches!(
            keyring
                .verify(
                    &mappings[0].stream_token,
                    InvocationSessionTokenKind::Stream,
                    &bindings.account,
                    &bindings.effective_principal,
                )
                .unwrap()
                .payload,
            InvocationSessionTokenPayload::Stream(StreamTokenPayload {
                role: StreamTokenRole::Output,
                ..
            })
        ));

        let output = InvocationResponse {
            response: Some(invocation_response::Response::OutputItem(
                OutputStreamItem {
                    transport_stream_id: 8,
                    producer_sequence: 0,
                    value: None,
                    durable_stream_id: Some(proto_uuid(108)),
                    durable_offset: durable_offset(1),
                    epoch: 1,
                    new_stream_mappings: Vec::new(),
                    packed_u8: vec![3, 5, 8],
                    logical_item_count: 3,
                },
            )),
        };
        let output_frames = translate_private_response(
            output,
            &state,
            &keyring,
            &bindings,
            keyring.active_key_id(),
            attempt_id,
        )
        .await
        .unwrap();
        assert_eq!(output_frames[0].stream_channel, Some(1));
        let Message::Binary(binary) = &output_frames[0].message else {
            panic!("packed output was not binary")
        };
        let decoded = decode_binary_message(binary).unwrap();
        assert_eq!(decoded.metadata.kind, BinaryMessageKind::OutputU8);
        assert_eq!(decoded.metadata.sequence, DecimalU64(0));
        assert_eq!(decoded.metadata.item_count, DecimalU64(3));
        assert_eq!(decoded.payload, vec![3, 5, 8]);
        let cursor = decoded.metadata.cursor_token.unwrap();
        assert!(matches!(
            keyring
                .verify(
                    &cursor,
                    InvocationSessionTokenKind::Cursor,
                    &bindings.account,
                    &bindings.effective_principal,
                )
                .unwrap()
                .payload,
            InvocationSessionTokenPayload::Cursor(CursorTokenPayload {
                output_durable_stream_id,
                ..
            }) if output_durable_stream_id == Uuid::from_u128(108)
        ));

        let replayed_frames = translate_result(
            &mut *state.lock().await,
            InvocationSessionResult {
                result: Some(invocation_session_result::Result::MethodResult(
                    stream_value(8),
                )),
                new_stream_mappings: vec![mapping.clone()],
                ..Default::default()
            },
            &keyring,
        )
        .unwrap();
        let Message::Text(replayed_text) = &replayed_frames[0].message else {
            panic!("replayed invocation result was not text")
        };
        let PublicServerMessage::InvocationResult {
            mappings: replayed_mappings,
            ..
        } = golem_common::model::invocation_session_public::decode_server_text(
            replayed_text.as_bytes(),
        )
        .unwrap()
        else {
            panic!("replayed invocation result translated to the wrong public message")
        };
        assert_eq!(replayed_mappings, mappings);

        let mut rebound = mapping;
        rebound.handle.as_mut().unwrap().stream_id = Some(proto_uuid(999));
        let Err(error) = translate_result(
            &mut *state.lock().await,
            InvocationSessionResult {
                result: Some(invocation_session_result::Result::MethodResult(
                    stream_value(8),
                )),
                new_stream_mappings: vec![rebound],
                ..Default::default()
            },
            &keyring,
        ) else {
            panic!("rebound durable output mapping was accepted")
        };
        assert_eq!(error.code, PublicErrorCode::StreamConflict);

        let output_error = InvocationResponse {
            response: Some(invocation_response::Response::StreamEnd(StreamEnd {
                transport_stream_id: 8,
                producer_sequence: 3,
                direction: StreamDirection::Output as i32,
                authored_by: StreamTerminalAuthor::Guest as i32,
                outcome: Some(
                    golem_common::model::durable_stream::StreamTerminal::Failed(
                        golem_common::model::durable_stream::StreamError::Trapped(
                            "upstream failed".to_string(),
                        ),
                    )
                    .try_into()
                    .unwrap(),
                ),
                durable_stream_id: Some(proto_uuid(108)),
                durable_offset: durable_offset(2),
                epoch: 1,
            })),
        };
        let error_frames = translate_private_response(
            output_error,
            &state,
            &keyring,
            &bindings,
            keyring.active_key_id(),
            attempt_id,
        )
        .await
        .unwrap();
        assert_eq!(error_frames[0].stream_channel, Some(1));
        let Message::Text(error_text) = &error_frames[0].message else {
            panic!("output error was not text")
        };
        assert!(error_text.contains("upstream failed"));
        assert!(matches!(
            golem_common::model::invocation_session_public::decode_server_text(
                error_text.as_bytes()
            )
            .unwrap(),
            PublicServerMessage::StreamEnd {
                channel: 1,
                direction: PublicStreamDirection::Output,
                sequence: DecimalU64(3),
                outcome: PublicStreamOutcome::Failed {
                    error:
                        golem_common::model::invocation_session_public::PublicStreamError::Trapped { .. },
                },
                ..
            }
        ));
    }

    #[test]
    async fn resume_message_verifies_session_and_cursor_tokens() {
        let keyring = keyring();
        let bindings = token_bindings(&AuthCtx::system());
        let logical_invocation_id = Uuid::from_u128(10);
        let identity = SessionAgentIdentity {
            component_id: Some(Uuid::from_u128(20)),
            component_revision: Some(12),
            agent_id: session_agent_id(),
            target: SessionInvocationTarget::Method {
                agent_type: "test-agent".to_string(),
                method: "run".to_string(),
            },
        };
        let session = SessionTokenPayload {
            application: "app".to_string(),
            environment: "env".to_string(),
            agent: encode_session_agent_identity(&identity).unwrap(),
            idempotency_key: InvocationId(Uuid::from_u128(5)).to_string(),
            logical_invocation_id,
            attachment_id: Uuid::from_u128(1),
            expected_attachment_generation: 1,
            callee_incarnation: Uuid::from_u128(4),
            stream_key_id: keyring.active_key_id().to_string(),
        };
        let session_token = keyring
            .sign(&bindings, &InvocationSessionTokenPayload::Session(session))
            .unwrap();
        let cursor_token = keyring
            .sign(
                &bindings,
                &InvocationSessionTokenPayload::Cursor(CursorTokenPayload {
                    parent_logical_invocation_id: logical_invocation_id,
                    output_durable_stream_id: Uuid::from_u128(108),
                    durable_offset: durable_offset(4),
                }),
            )
            .unwrap();
        let message = PublicClientMessage::ResumeAttach {
            attempt_id: "00000000-0000-4000-8000-000000000002".parse().unwrap(),
            operation: PublicResumeOperation::Takeover,
            output_cursors: vec![cursor_token],
            session_token,
            version: 1,
        };
        let budgets = SessionBudgets::new();
        let message = Message::text(encode_client_text(&message).unwrap());
        let admission = budgets
            .admit_inbound_frame(message_size(&message))
            .await
            .unwrap();
        let websocket = futures::stream::iter(vec![Ok(AdmittedMessage { message, admission })]);
        futures::pin_mut!(websocket);
        let (sender, _receiver) = mpsc::channel(1);
        let outbound = Outbound {
            sender,
            budgets: budgets.clone(),
        };
        let initial = receive_initial(
            &mut websocket,
            &outbound,
            &keyring,
            &bindings,
            session_environment_id(),
        )
        .await
        .unwrap()
        .unwrap();
        let InitialMessage::Resume { resume, .. } = initial else {
            panic!("resume message was decoded as a start")
        };
        assert_eq!(resume.environment_id, session_environment_id());
        assert_eq!(resume.identity, identity);
        assert_eq!(resume.operation, ResumeOperation::Takeover);
        assert_eq!(resume.cursors.len(), 1);
        assert_eq!(
            Uuid::from(resume.cursors[0].stream_id.unwrap()),
            Uuid::from_u128(108)
        );
        assert_eq!(
            resume.cursors[0].last_observed_offset,
            Some(durable_offset(4))
        );
    }

    /// Opens a resume through `receive_initial` with the given `(durable stream ID, offset)`
    /// cursors in the given order and returns the decoded resume, or the rejection it caused.
    async fn resume_with_cursors(
        cursors: &[(Uuid, u64)],
    ) -> Result<PublicAgentSessionResume, PublicServerMessage> {
        let keyring = keyring();
        let bindings = token_bindings(&AuthCtx::system());
        let logical_invocation_id = Uuid::from_u128(10);
        let identity = SessionAgentIdentity {
            component_id: Some(Uuid::from_u128(20)),
            component_revision: Some(12),
            agent_id: session_agent_id(),
            target: SessionInvocationTarget::Method {
                agent_type: "test-agent".to_string(),
                method: "run".to_string(),
            },
        };
        let session = SessionTokenPayload {
            application: "app".to_string(),
            environment: "env".to_string(),
            agent: encode_session_agent_identity(&identity).unwrap(),
            idempotency_key: InvocationId(Uuid::from_u128(5)).to_string(),
            logical_invocation_id,
            attachment_id: Uuid::from_u128(1),
            expected_attachment_generation: 1,
            callee_incarnation: Uuid::from_u128(4),
            stream_key_id: keyring.active_key_id().to_string(),
        };
        let session_token = keyring
            .sign(&bindings, &InvocationSessionTokenPayload::Session(session))
            .unwrap();
        let output_cursors = cursors
            .iter()
            .map(|&(stream_id, offset)| {
                keyring
                    .sign(
                        &bindings,
                        &InvocationSessionTokenPayload::Cursor(CursorTokenPayload {
                            parent_logical_invocation_id: logical_invocation_id,
                            output_durable_stream_id: stream_id,
                            durable_offset: durable_offset(offset),
                        }),
                    )
                    .unwrap()
            })
            .collect();
        let message = PublicClientMessage::ResumeAttach {
            attempt_id: "00000000-0000-4000-8000-000000000002".parse().unwrap(),
            operation: PublicResumeOperation::Takeover,
            output_cursors,
            session_token,
            version: 1,
        };
        let budgets = SessionBudgets::new();
        let message = Message::text(encode_client_text(&message).unwrap());
        let admission = budgets
            .admit_inbound_frame(message_size(&message))
            .await
            .unwrap();
        let websocket = futures::stream::iter(vec![Ok(AdmittedMessage { message, admission })]);
        futures::pin_mut!(websocket);
        let (sender, mut receiver) = mpsc::channel(1);
        let outbound = Outbound {
            sender,
            budgets: budgets.clone(),
        };
        match receive_initial(
            &mut websocket,
            &outbound,
            &keyring,
            &bindings,
            session_environment_id(),
        )
        .await
        {
            Ok(Some(InitialMessage::Resume { resume, .. })) => Ok(resume),
            Ok(_) => panic!("resume message was not decoded as a resume"),
            Err(()) => {
                let Message::Text(text) = receiver.recv().await.unwrap().message else {
                    panic!("rejection was not text")
                };
                Err(
                    golem_common::model::invocation_session_public::decode_server_text(
                        text.as_bytes(),
                    )
                    .unwrap(),
                )
            }
        }
    }

    /// The trusted request the worker service builds for `resume`, with `cursors` in place of
    /// the adapter's.
    fn trusted_resume_request(
        resume: &PublicAgentSessionResume,
        cursors: Vec<StreamCursor>,
    ) -> InvocationRequest {
        InvocationRequest {
            request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
                idempotency_key: idempotency_key(),
                agent_id: Some(proto_agent_id()),
                environment_id: Some(EnvironmentId {
                    value: Some(proto_uuid(30)),
                }),
                attachment_id: Some(resume.session.attachment_id.into()),
                attempt_id: Some(resume.attempt_id.into()),
                expected_callee_fingerprint: Some(resume.session.callee_incarnation.into()),
                expected_epoch: resume.session.expected_attachment_generation,
                operation: resume.operation as i32,
                cursors,
                auth_ctx: None,
                caller: Some(golem_common::model::caller::Caller::anonymous().into()),
            })),
        }
    }

    #[test]
    async fn resume_cursors_are_sorted_by_durable_stream_id() {
        // Durable IDs chosen so that neither the client's order nor an order by the low half
        // alone is the protocol's `(high_bits, low_bits)` order.
        let low_high = Uuid::from_u64_pair(0, 9);
        let high_low = Uuid::from_u64_pair(1, 2);
        let high_high = Uuid::from_u64_pair(1, 5);
        let client_order = [(low_high, 9), (high_high, 5), (high_low, 2)];

        let resume = resume_with_cursors(&client_order).await.unwrap();

        let decoded: Vec<(Uuid, Vec<u8>)> = resume
            .cursors
            .iter()
            .map(|cursor| {
                (
                    Uuid::from(cursor.stream_id.unwrap()),
                    cursor.last_observed_offset.clone().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            decoded,
            vec![
                (low_high, durable_offset(9)),
                (high_low, durable_offset(2)),
                (high_high, durable_offset(5)),
            ]
        );

        InvocationSessionState::default()
            .validate_trusted_request(&trusted_resume_request(&resume, resume.cursors.clone()))
            .expect("the protocol accepts the adapter's cursor order");

        let mut unsorted = resume.cursors.clone();
        unsorted.swap(0, 1);
        assert_eq!(
            InvocationSessionState::default()
                .validate_trusted_request(&trusted_resume_request(&resume, unsorted))
                .unwrap_err(),
            "resume cursors must be unique and sorted by durable stream ID"
        );
    }

    #[test]
    async fn resume_rejects_two_cursors_for_the_same_durable_stream() {
        let stream = Uuid::from_u64_pair(1, 2);
        let Err(rejection) = resume_with_cursors(&[(stream, 2), (stream, 5)]).await else {
            panic!("duplicate durable stream cursors were accepted")
        };
        assert!(
            matches!(
                rejection,
                PublicServerMessage::InvocationRejected {
                    code: PublicErrorCode::InvalidCursor,
                    ..
                }
            ),
            "{rejection:?}"
        );
    }

    #[test]
    fn native_tool_result_preserves_validation_error_kinds() {
        use golem_api_grpc::proto::golem::worker::{
            PublicExternalToolResult, PublicToolError, PublicToolRpcError,
            public_external_tool_result, public_tool_error, public_tool_rpc_error,
        };
        let cases = [
            (
                public_tool_error::Error::InvalidToolName("missing".into()),
                "invalid-tool-name",
            ),
            (
                public_tool_error::Error::InvalidInput("wrong type".into()),
                "invalid-input",
            ),
            (
                public_tool_error::Error::ConstraintViolation("outside range".into()),
                "constraint-violation",
            ),
            (
                public_tool_error::Error::InvalidResult("wrong result".into()),
                "invalid-result",
            ),
        ];
        for (error, expected_code) in cases {
            let frames = translate_result(
                &mut AdapterState::new(),
                InvocationSessionResult {
                    result: Some(invocation_session_result::Result::ToolResult(
                        PublicExternalToolResult {
                            result: Some(public_external_tool_result::Result::Error(
                                PublicToolRpcError {
                                    error: Some(public_tool_rpc_error::Error::RemoteToolError(
                                        PublicToolError { error: Some(error) },
                                    )),
                                },
                            )),
                        },
                    )),
                    ..Default::default()
                },
                &keyring(),
            )
            .unwrap();
            let Message::Text(text) = &frames[0].message else {
                panic!("expected text result")
            };
            let PublicServerMessage::InvocationResult { result, .. } =
                golem_common::model::invocation_session_public::decode_server_text(text.as_bytes())
                    .unwrap()
            else {
                panic!("expected invocation result")
            };
            let PublicInvocationResult::ToolFailure {
                code,
                message,
                custom_error,
            } = *result
            else {
                panic!("expected tool failure")
            };
            assert_eq!(code, expected_code);
            assert!(message.is_some());
            assert!(custom_error.is_none());
        }
    }

    #[test]
    fn a_session_start_on_an_address_that_is_not_an_agent_is_a_validation_error() {
        let (code, _) = public_start_error(PublicAgentSessionStartError::Worker(
            WorkerServiceError::GolemError(WorkerExecutorError::NotAnAgent {
                agent_id: session_agent_id(),
            }),
        ));
        assert_eq!(code, PublicErrorCode::ValidationError);
    }
}

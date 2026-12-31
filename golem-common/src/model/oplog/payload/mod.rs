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

pub mod denied;
pub mod egress_auth;
pub mod external_durable_stream;
pub mod public_egress;
pub mod tool_attachment;
pub mod types;

#[cfg(test)]
mod tests;

use crate::base_model::oplog::attachment::{
    ByteStreamCloseCause, ByteStreamFailure, ToolAttachmentId,
};
use crate::base_model::oplog::secret::{SecretStandInIdentity, SecretStandInRef};
use crate::model::agent::AgentTypeName;
use crate::model::agent::{ResolvedRevert, RevertWorkerTarget};
use crate::model::agent_secret::AgentSecretRevision;
use crate::model::card::ScopeCard;
use crate::model::component::ComponentRevision;
use crate::model::durable_stream::{LocalStreamReaderId, StreamInvocationId};
use crate::model::entity::{EntityCallMode, ToolInputDecodeFailure};
use crate::model::environment::EnvironmentId;
use crate::model::oplog::payload::external_durable_stream::{
    DurableStreamAppendPayload, DurableStreamAppendReceipt, DurableStreamAuth, DurableStreamBatch,
    DurableStreamCheckpoint, DurableStreamError, DurableStreamReaderOptions,
    DurableStreamTransport, DurableStreamWriterOptions,
};
use crate::model::oplog::payload::types::{
    FileSystemError, ObjectMetadata, PermissionCardDeriveError, PermissionCardRevokeError,
    SecretEgressError, SecretMacAlgorithm, SecretMacVerdict, SecretRevealAudit, SecretRevealError,
    SecretSignatureEncoding, SecretSubstitution, SecretVerifyMacError, SerializableDateTime,
    SerializableDnsError, SerializableDnsRecord, SerializableDnsRecordType,
    SerializableFileLockError, SerializableFileStat, SerializableP3FileSystemError,
    SerializableP3IpSocketAddress, SerializableP3SocketErrorCode, SerializableP3UdpDatagram,
    SerializableP3UdpEndpoint, SerializablePermissionCardLiveness, SerializablePermissionError,
    SerializableSocketError, SerializableTcpStreamError, SerializableToolDiscoverySnapshot,
    SerializableWebsocketError, SerializableWebsocketMessage,
    SerializableWebsocketReconstructionPolicy,
};
use crate::model::oplog::types::{
    AgentMetadataForGuests, SerializableDbColumn, SerializableDbResult, SerializableDbValue,
    SerializableHttpErrorCode, SerializableInvocationStatus, SerializableIpAddresses,
    SerializableP3HttpBodyChunk, SerializableP3HttpClientSend, SerializableP3HttpClientSendResult,
    SerializableP3HttpConsumeBodyResult, SerializableP3HttpRequestBodyFrame,
    SerializableP3HttpWriteOutcome, SerializableP3IpNameLookupError, SerializableP3TcpChunk,
    SerializableRdbmsError, SerializableRdbmsRequest, SerializableRpcError,
    SerializableToolInvocationResult, SerializableToolOperationTerminal, SerializableToolRpcError,
};
use crate::model::oplog::{CardInstallFailure, PayloadId};
use crate::model::retry_policy::{NamedRetryPolicy, PredicateValue, RetryPolicy};
use crate::model::{
    AgentFingerprint, AgentId, ComponentId, ForkResult, InvocationId, InvocationRequestKey,
    OplogIndex, OwnedInvocationId, PromiseId, ScanCursor,
};
use crate::oplog_payload;
use crate::schema::{RegisteredAgentTypeSchema, SchemaGraph, SchemaValue, TypedSchemaValue};
use crate::serialization::serialize;
use desert_rust::{
    BinaryCodec, BinaryDeserializer, BinaryInput, BinaryOutput, BinarySerializer,
    DeserializationContext, SerializationContext,
};
use golem_api_grpc::proto::golem::worker::UpdateMode;
use std::fmt::Debug;
use std::sync::Arc;
use tool_attachment::{
    ToolAttachmentCreated, ToolAttachmentTerminalOutcome, ToolAttachmentWriteOutcome,
    ToolAttachmentWriteRequest,
};
use uuid::Uuid;

pub type AgentsPage = (Option<ScanCursor>, Vec<AgentMetadataForGuests>);

/// The exact RPC lookup selection. The schema comes from the immutable component revision;
/// ownership fields remain recorded because registry lookups can return mutable account data.
#[derive(
    Clone,
    Debug,
    PartialEq,
    BinaryCodec,
    golem_schema_derive::IntoSchema,
    golem_schema_derive::FromSchema,
)]
pub struct RpcAgentTypeReference {
    pub agent_type_name: AgentTypeName,
    pub type_id: crate::model::type_id::TypeId,
    pub implemented_by: crate::model::agent::RegisteredAgentTypeImplementer,
}

impl From<&crate::model::agent::RegisteredAgentType> for RpcAgentTypeReference {
    fn from(registered: &crate::model::agent::RegisteredAgentType) -> Self {
        Self {
            agent_type_name: registered.agent_type.type_name.clone(),
            type_id: registered.type_id,
            implemented_by: registered.implemented_by.clone(),
        }
    }
}

/// Identifies a quota token in the oplog of the worker that holds it.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    BinaryCodec,
    golem_schema_derive::IntoSchema,
    golem_schema_derive::FromSchema,
)]
pub enum QuotaTokenId {
    CreatedAt(OplogIndex),
    LocalTransfer(uuid::Uuid),
    InvocationInput {
        invocation_start: OplogIndex,
        ordinal: u64,
    },
    RpcReply {
        call_start: OplogIndex,
        ordinal: u64,
    },
    ToolReply {
        call_start: OplogIndex,
        response_slot: u64,
        ordinal: u64,
    },
    EntityInput {
        entity_start: OplogIndex,
        ordinal: u64,
    },
    MiddlewareParameters {
        entity_start: OplogIndex,
        ordinal: u64,
    },
    StreamItem {
        reader: LocalStreamReaderId,
        read_ordinal: u64,
        ordinal: u64,
    },
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    BinaryCodec,
    golem_schema_derive::IntoSchema,
    golem_schema_derive::FromSchema,
)]
pub struct QuotaSplitCredit {
    pub parent_expected_use: u64,
    pub parent_credit: i64,
    pub child_credit: i64,
    pub credit_at_seconds: i64,
    pub credit_at_nanos: i32,
}

oplog_payload! {
    HostRequest => {
        NoInput {},
        BlobStoreContainer {
            container: String
        },
        BlobStoreContainerAndObject {
            container: String,
            object: String
        },
        BlobStoreContainerAndObjects {
            container: String,
            objects: Vec<String>
        },
        BlobStoreGetData {
            container: String,
            object: String,
            begin: u64,
            end: u64,
        },
        BlobStoreWriteData {
            container: String,
            object: String,
            length: u64
        },
        BlobStoreCopyOrMove {
            source_container: String,
            source_object: String,
            target_container: String,
            target_object: String
        },
        MonotonicClockDuration {
            duration_in_nanos: u64
        },
        FileSystemPath {
            path: String
        },
        GolemApiAgentId {
            agent_id: AgentId
        },
        GolemApiComponentSlug {
            component_slug: String
        },
        GolemApiForkAgent {
            source_agent_id: AgentId,
            target_agent_id: AgentId,
            oplog_index_cut_off: OplogIndex
        },
        GolemApiPromiseId {
            promise_id: PromiseId
        },
        GolemApiRevertAgent {
            agent_id: AgentId,
            target: RevertWorkerTarget,
            resolved_revert: Option<ResolvedRevert>
        },
        GolemApiUpdateAgent {
            agent_id: AgentId,
            target_revision: ComponentRevision,
            mode: UpdateMode
        },
        GolemAgentGetConfigValue {
            path: Vec<String>,
            expected_type: SchemaGraph
        },
        DurableStreamReaderOpen {
            options: DurableStreamReaderOptions,
            auth: Option<DurableStreamAuth>,
        },
        DurableStreamWriterOpen {
            options: DurableStreamWriterOptions,
            auth: Option<DurableStreamAuth>,
        },
        DurableStreamRead {
            resource_id: String,
            options: DurableStreamReaderOptions,
            auth: Option<DurableStreamAuth>,
            substitutions: Vec<SecretSubstitution>,
            checkpoint: DurableStreamCheckpoint,
            transport: DurableStreamTransport,
            content_type: Option<String>,
        },
        DurableStreamAppend {
            resource_id: String,
            options: DurableStreamWriterOptions,
            auth: Option<DurableStreamAuth>,
            substitutions: Vec<SecretSubstitution>,
            payload: DurableStreamAppendPayload,
            sequence: u64,
            close: bool,
        },
        GolemAgentGetAgentType {
            agent_type_name: AgentTypeName
        },
        GolemRdbmsRequest {
            request: Option<SerializableRdbmsRequest>
        },
        GolemRpcInvoke {
            remote_agent_id: AgentId,
            request_key: InvocationRequestKey,
            method_name: String,
            input: SchemaValue,
            #[schema(skip)]
            logical_streaming_origin: Option<StreamInvocationId>,
            #[schema(skip)]
            #[transient(None::<AgentTypeName>)]
            remote_agent_type: Option<AgentTypeName>, // enriched field, only filled when exposed as public oplog entry
            #[transient(None::<TypedSchemaValue>)]
            #[schema(skip)]
            remote_agent_parameters: Option<TypedSchemaValue>, // enriched field, only filled when exposed as public oplog entry
            #[schema(skip)]
            scope_card: Option<ScopeCard>,
            /// The call-tree ancestry that the call carries to its target. Empty for a call that
            /// creates no invocation, such as a lookup.
            #[schema(skip)]
            ancestors: crate::base_model::InvocationAncestors,
        },
        GolemRpcScheduledInvocation {
            remote_agent_id: AgentId,
            request_key: InvocationRequestKey,
            method_name: String,
            input: SchemaValue,
            datetime: SerializableDateTime,
            #[schema(skip)]
            #[transient(None::<AgentTypeName>)]
            remote_agent_type: Option<AgentTypeName>, // enriched field, only filled when exposed as public oplog entry
            #[schema(skip)]
            #[transient(None::<TypedSchemaValue>)]
            remote_agent_parameters: Option<TypedSchemaValue>, // enriched field, only filled when exposed as public oplog entry
        },
        GolemRpcInvocationHandle {
            invocation_id: OwnedInvocationId
        },
        KVBucket {
            bucket: String
        },
        KVBucketAndKey {
            bucket: String,
            key: String
        },
        KVBucketAndKeys {
            bucket: String,
            keys: Vec<String>
        },
        KVBucketKeyAndSize {
            bucket: String,
            key: String,
            length: usize
        },
        KVBucketAndKeySizePairs {
            bucket: String,
            keys: Vec<(String, usize)>,
        },
        PollCount {
            count: usize
        },
        RandomBytes {
            length: u64
        },
        SocketsResolveName {
            name: String
        },
        P3SocketsResolveName {
            name: String
        },
        NetworkDnsResolve {
            name: String,
            record_type: SerializableDnsRecordType,
        },
        FileLockAcquire {
            path: String,
        },
        WebsocketConnect {
            url: String,
            headers: Option<Vec<(String, String)>>,
            reconstruction_policy: SerializableWebsocketReconstructionPolicy,
            substitutions: Vec<SecretSubstitution>,
            /// The error of a connect that was refused when it started. It never connects.
            refused: Option<SerializableWebsocketError>,
        },
        WebsocketSend {
            message: SerializableWebsocketMessage,
        },
        WebsocketReceive {},
        WebsocketReceiveWithTimeout {
            timeout_ms: u64,
        },
        WebsocketClose {
            code: Option<u16>,
            reason: Option<String>,
        },
        QuotaTokenRequest {
            resource_name: String,
            expected_use: u64,
        },
        QuotaReserveRequest {
            token: Option<QuotaTokenId>,
            amount: u64,
        },
        QuotaCommitRequest {
            token: Option<QuotaTokenId>,
            reserve_start: OplogIndex,
            used: u64,
        },
        QuotaSplitRequest {
            parent: Option<QuotaTokenId>,
            child_expected_use: u64,
        },
        QuotaMergeRequest {
            survivor: Option<QuotaTokenId>,
            other: Option<QuotaTokenId>,
        },
        PermissionCardDerive {
            card: Vec<u8>,
            provenance: Vec<u8>,
        },
        PermissionCardRevoke {
            card_id: Uuid,
        },
        PermissionCardLiveness {
            card_id: Uuid,
        },
        /// The invocation that a card operation decides for, and the ids of the cards behind the
        /// handles that it decides on, in argument order. `invocation_id` is the ID of the agent
        /// or entity invocation that the deciding host call is attributed to, or `None` for work
        /// that no invocation is attributed to.
        PermissionCardDecision {
            invocation_id: Option<InvocationId>,
            card_ids: Vec<Uuid>,
        },
        PermissionCardTransfer {
            transfer_id: Uuid,
            source_card: Vec<u8>,
            installed_card: Vec<u8>,
            installed_card_provenance: Option<Vec<u8>>,
            target_agent_id: AgentId,
        },
        GolemRetryPolicyByName {
            name: String
        },
        GolemRetryNextDelay {
            policy: String,
            state: Vec<u8>,
            elapsed: u64,
            verb: String,
            noun_uri: String,
            properties: Vec<(String, PredicateValue)>
        },
        GolemRetryResolvePolicy {
            verb: String,
            noun_uri: String,
            properties: Vec<(String, PredicateValue)>
        },
        GolemRpcCreate {
            remote_agent_id: AgentId
        },
        GolemRpcGetById {
            remote_agent_id: AgentId,
            agent_type_name: AgentTypeName
        },
        GolemRpcCreateAgent {
            agent_type_name: crate::model::agent::AgentTypeName,
            keyed: bool
        },
        GolemRpcBindSelf {
            remote_agent_id: AgentId,
            target_environment_id: EnvironmentId,
            fingerprint: AgentFingerprint
        },
        GolemContextSpanResource {
            creation_index: Option<OplogIndex>
        },
        GolemContextSpanAttributes {
            creation_index: Option<OplogIndex>,
            attributes: Vec<(String, crate::model::invocation_context::AttributeValue)>
        },
        KVCacheKey {
            key: String
        },
        KVCacheKeyValueAndTtl {
            key: String,
            length: usize,
            ttl_ms: Option<u32>
        },
        KVCacheKeyAndTtl {
            key: String,
            ttl_ms: Option<u32>
        },
        MonotonicClockTimestamp {
            nanos: u64
        },
        P3SocketsUdpSend {
            remote_address: Option<SerializableP3IpSocketAddress>
        },
        P3HttpClientSend {
            request: SerializableP3HttpClientSend
        },
        P3HttpRequestBodyWrite {
            sequence: u64,
            offered: u64,
            outcome: SerializableP3HttpWriteOutcome,
        },
        /// Payload of a `HostStreamFrame` hint oplog entry recording one frame of a
        /// P3 HTTP outgoing request body. Not a host-call request: these frames are
        /// persisted as standalone hint entries under the send's `Start`, never as a
        /// `Start`/`End` payload pair.
        P3HttpClientRequestBodyFrame {
            frame: SerializableP3HttpRequestBodyFrame
        },
        GolemApiCard {
            card_id: Uuid
        },
        SecretReveal {
            identity: SecretStandInIdentity,
            expected_type: SchemaGraph
        },
        SecretDisguise {
            identity: SecretStandInIdentity,
            config_key: Option<Vec<String>>,
        },
        SecretVerifyMac {
            identity: SecretStandInIdentity,
            config_key: Option<Vec<String>>,
            algorithm: SecretMacAlgorithm,
            encoding: Option<SecretSignatureEncoding>,
        },
        GolemToolGetTool {
            name: String
        },
        McpToolCall {
            input: TypedSchemaValue
        },
        McpToolPresence {
            upstream_tool_name: String
        },
        GolemApiOplogRead {
            agent_id: AgentId,
            next_oplog_index: OplogIndex,
            query: Option<String>,
            page_size: usize,
            current_component_revision: Option<ComponentRevision>
        },
        GolemApiOplogEnrich {
            environment_id: EnvironmentId,
            agent_id: AgentId,
            entries: Vec<(u64, Vec<u8>)>,
            component_revision: u64
        },
        ConfigGet {
            key: String,
        },
        ConfigGetAll {
            entries: Vec<(String, String)>,
        },
        P3SocketsConnect {
            remote_address: SerializableP3IpSocketAddress
        },
        P3SocketsBind {
            local_address: SerializableP3IpSocketAddress
        },
        SocketsTcpBind {
            local_address: SerializableP3IpSocketAddress
        },
        SocketsTcpConnect {
            remote_address: SerializableP3IpSocketAddress
        },
        SocketsUdpBind {
            local_address: SerializableP3IpSocketAddress
        },
        SocketsUdpStream {
            remote_address: Option<SerializableP3IpSocketAddress>
        },
        SocketsUdpReceive {
            max_results: u64
        },
        SocketsUdpSend {
            /// The destination of each datagram; the datagrams themselves are never stored.
            remote_addresses: Vec<Option<SerializableP3IpSocketAddress>>
        },
        GolemToolInvoke {
            tool_name: String,
            command_path: Vec<String>,
            args: Vec<String>,
            input: TypedSchemaValue,
            has_stdin: bool,
            #[schema(skip)]
            ancestors: crate::base_model::InvocationAncestors,
        },
        GolemToolSchedule {
            invocation: HostRequestGolemToolInvoke,
            scheduled_time: SerializableDateTime,
        },
        GolemApiGetAgents {
            agent_type_name: AgentTypeName,
        },
        CliEnvironmentGetEnvironment {
            environment: Vec<(String, String)>
        },
        GolemToolResponseSecretHoldAdmission {
            value: types::RecordedSecretHoldValue,
        },
        GolemToolAwaitInvokeResults {
            /// The entity invocation `Start` of each accepted call whose result the guest awaits.
            invocations: Vec<OplogIndex>,
        },
        GolemToolCancel {
            invocation: OplogIndex,
        },
        EntityInvocation {
            metadata: Vec<u8>,
            input: TypedSchemaValue,
            stream_session_idempotency_key: InvocationId,
        },
        GolemToolInvocationRejected {
            attempt_ordinal: u64,
            tool_name: String,
            command_path: Vec<String>,
            input: Option<TypedSchemaValue>,
            input_decode_failure: Option<ToolInputDecodeFailure>,
            has_stdin: bool,
            has_stdout: bool,
            has_stderr: bool,
            call_mode: EntityCallMode,
            error: SerializableToolRpcError,
        },
        GolemAgentGetAgentTypeByAgentId {
            agent_id: AgentId
        },
        ToolAttachmentWrite { request: ToolAttachmentWriteRequest },
        ToolAttachmentEndpoint { attachment: ToolAttachmentId, operation_ordinal: u64 },
        ToolAttachmentFail { attachment: ToolAttachmentId, operation_ordinal: u64, reason: ByteStreamFailure },
        ToolAttachmentFinish { attachment: ToolAttachmentId, operation_ordinal: u64 },
        FileSystemPermissionCheck {
            /// The `(verb, guest path)` pairs that the check covers.
            requests: Vec<(String, String)>
        },
        SocketsTcpConnectPermissionCheck {
            /// The remote socket address of the connect.
            address: String
        },
        SocketsUdpPermissionCheck {
            addresses: Vec<String>
        },
        GolemRpcPrepareInvocation {
            invocation_start_index: OplogIndex,
            remote_agent_id: AgentId,
            method_name: String,
            request_key: InvocationRequestKey,
        },
    }
}

oplog_payload! {
    HostResponse => {
        BlobStoreUnit {
            result: Result<(), String>,
        },
        BlobStoreGetData {
            result: Result<Vec<u8>, String>,
        },
        BlobStoreListObjects {
            result: Result<Vec<String>, String>
        },
        BlobStoreContains {
            result: Result<bool, String>
        },
        BlobStoreObjectMetadata {
            result: Result<ObjectMetadata, String>
        },
        BlobStoreTimestamp {
            result: Result<u64, String>
        },
        BlobStoreOptionalTimestamp {
            result: Result<Option<u64>, String>
        },
        MonotonicClockTimestamp {
            nanos: u64
        },
        WallClock {
            time: SerializableDateTime,
        },
        FileSystemStat {
            result: Result<SerializableFileStat, FileSystemError>,
        },
        GolemAgentGetConfigValue {
            result: Result<SchemaValue, String>,
        },
        DurableStreamResource {
            resource_id: String,
        },
        DurableStreamRead {
            result: Result<DurableStreamBatch, DurableStreamError>,
        },
        DurableStreamAppend {
            result: Result<DurableStreamAppendReceipt, DurableStreamError>,
        },
        GolemAgentWebhookUrl {
            result: Result<String, String>
        },
        GolemAgentCancelRequested {
            requested: bool
        },
        GolemAgentLookupAgentId {
            result: Result<Option<AgentId>, SerializableRpcError>
        },
        GolemApiAgentMetadata {
            result: Result<Option<AgentMetadataForGuests>, String>
        },
        GolemApiSelfAgentMetadata {
            result: Result<AgentMetadataForGuests, String>
        },
        GolemApiComponentId {
            result: Result<Option<ComponentId>, String>
        },
        GolemApiFork {
            /// The fork target. Absent when the fork was denied.
            forked_agent_id: Option<AgentId>,
            result: Result<ForkResult, String>,
        },
        GolemApiIdempotencyKey {
            uuid: Uuid
        },
        GolemApiPromiseId {
            promise_id: PromiseId
        },
        GolemApiPromiseCompletion {
            completed: bool
        },
        GolemApiPromiseResult {
            result: Option<Vec<u8>>
        },
        GolemApiUnit {
            result: Result<(), String>,
        },
        GolemAgentAgentTypes {
            result: Result<Vec<RegisteredAgentTypeSchema>, String>
        },
        GolemAgentAgentType {
            result: Result<Option<RegisteredAgentTypeSchema>, String>,
            /// The type ID of the found agent type, which the IDs of its agents carry.
            type_id: Option<crate::model::type_id::TypeId>
        },
        GolemRdbmsColumns {
            result: Result<Vec<SerializableDbColumn>, SerializableRdbmsError>
        },
        GolemRdbmsTransactionTerminal {
            outcome: types::SerializableRdbmsTransactionTerminal
        },
        GolemRdbmsRowCount {
            result: Result<u64, SerializableRdbmsError>
        },
        GolemRdbmsResult {
            result: Result<SerializableDbResult, SerializableRdbmsError>
        },
        GolemRdbmsResultChunk {
            result: Result<Option<Vec<Vec<SerializableDbValue>>>, SerializableRdbmsError>
        },
        GolemRdbmsRequest {
            request: Result<SerializableRdbmsRequest, SerializableRdbmsError>
        },
        GolemRpcInvokeAndAwait {
            result: types::RecordedRpcResult
        },
        GolemRpcInvocationAccepted {
            result: Result<OwnedInvocationId, SerializableRpcError>
        },
        GolemRpcInvocationStatus {
            result: Result<SerializableInvocationStatus, SerializableRpcError>
        },
        GolemRpcInvocationAwait {
            result: Result<types::RecordedInvocationOutput, SerializableRpcError>
        },
        GolemRpcInvocationCancel {
            result: Result<bool, SerializableRpcError>
        },
        GolemRpcUnit {},
        KVGet {
            result: Result<Option<Vec<u8>>, String>
        },
        KVGetMany {
            result: Result<Vec<Option<Vec<u8>>>, String>
        },
        KVDelete {
            result: Result<bool, String>
        },
        KVKeys {
            result: Result<Vec<String>, String>
        },
        KVUnit {
            result: Result<(), String>
        },
        CacheAdmissionUnit {},
        PollReady {
            result: Result<bool, String>
        },
        PollResult {
            result: Result<Vec<u32>, String>
        },
        RandomBytes {
            bytes: Vec<u8>
        },
        RandomU64 {
            value: u64
        },
        RandomSeed {
            lo: u64,
            hi: u64
        },
        P3MonotonicClockUnit {},
        SocketsResolveName {
            result: Result<SerializableIpAddresses, SerializableSocketError>
        },
        P3SocketsResolveName {
            result: Result<SerializableIpAddresses, SerializableP3IpNameLookupError>
        },
        NetworkDnsResolve {
            result: Result<Vec<SerializableDnsRecord>, SerializableDnsError>
        },
        FileLockAcquire {
            result: Result<(), SerializableFileLockError>
        },
        WebsocketConnectResponse {
            result: Result<(), SerializableWebsocketError>,
        },
        WebsocketSendResponse {
            result: Result<(), SerializableWebsocketError>,
        },
        WebsocketReceiveResponse {
            result: Result<SerializableWebsocketMessage, SerializableWebsocketError>,
        },
        WebsocketReceiveWithTimeoutResponse {
            result: Result<Option<SerializableWebsocketMessage>, SerializableWebsocketError>,
        },
        WebsocketCloseResponse {
            result: Result<(), SerializableWebsocketError>,
        },
        /// Persisted when a quota-token is constructed.
        /// Credit value is always 0 on a fresh acquire, but the timestamp is the
        /// starting point for credit accrual and must be restored on replay.
        QuotaTokenAcquired {
            credit_at_seconds: i64,
            credit_at_nanos: i32,
        },
        /// Persisted when reserve is called.
        QuotaReserveResult {
            /// The full result of the reserve call.
            result: crate::model::quota::ReserveResult,
            /// Credit value on the LeaseInterest after this reserve (for replay).
            credit_after: i64,
            credit_at_seconds: i64,
            credit_at_nanos: i32,
        },
        /// Persisted when commit is called.
        QuotaCommitResult {
            /// Credit value on the LeaseInterest after this commit (for replay).
            credit_after: i64,
            credit_at_seconds: i64,
            credit_at_nanos: i32,
        },
        QuotaSplitResult {
            result: Result<QuotaSplitCredit, u64>,
        },
        QuotaMergeResult {
            expected_use: u64,
            credit: i64,
            credit_at_seconds: i64,
            credit_at_nanos: i32,
        },
        PermissionCardDerived {
            result: Result<Vec<u8>, PermissionCardDeriveError>,
        },
        PermissionCardLiveness {
            liveness: SerializablePermissionCardLiveness,
        },
        /// The authorization decision of a card operation. `Ok` holds the serialized data that
        /// the operation continues with, as the decision saw it.
        PermissionCardDecision {
            result: Result<Vec<u8>, SerializablePermissionError>,
        },
        PermissionCardsRevoked {
            result: Result<Vec<Uuid>, PermissionCardRevokeError>,
        },
        PermissionCardTransferComplete {
            result: Result<(), PermissionCardDeriveError>,
        },
        GolemRetryPolicies {
            policies: Vec<NamedRetryPolicy>
        },
        GolemRetryNamedPolicy {
            policy: Option<NamedRetryPolicy>
        },
        GolemRetryResolvedPolicy {
            result: Result<Option<RetryPolicy>, String>
        },
        GolemRetryNextDelay {
            result: Result<(Vec<u8>, Option<u64>), String>
        },
        GolemRpcCreate {
            result: Result<AgentFingerprint, SerializableRpcError>,
            target_environment_id: EnvironmentId
        },
        GolemRpcCreated {
            result: Result<(AgentId, AgentFingerprint), SerializableRpcError>,
            /// The deployed agent type that the live call looked up, so replay binds the client
            /// to the same type without a registry lookup.
            agent_type: Option<RpcAgentTypeReference>,
            target_environment_id: EnvironmentId
        },
        P3KeyvalueIncomingValueStream {
            contents: Vec<u8>
        },
        P3BlobstoreIncomingValueStream {
            contents: Vec<u8>
        },
        P3SocketsUdpSend {
            result: Result<(), SerializableP3SocketErrorCode>,
            endpoint: Option<SerializableP3UdpEndpoint>,
        },
        P3SocketsUdpReceive {
            result: Result<SerializableP3UdpDatagram, SerializableP3SocketErrorCode>,
            endpoint: Option<SerializableP3UdpEndpoint>,
        },
        P3FileSystemStat {
            result: Result<SerializableFileStat, SerializableP3FileSystemError>,
        },
        P3HttpClientSendResult {
            result: SerializableP3HttpClientSendResult
        },
        P3HttpClientConsumeBodyResult {
            result: SerializableP3HttpConsumeBodyResult
        },
        P3HttpClientConsumeBodyChunk {
            chunk: SerializableP3HttpBodyChunk
        },
        P3SocketsTcpSend {
            result: Result<(), SerializableP3SocketErrorCode>
        },
        P3SocketsTcpReceive {
            result: Result<(), SerializableP3SocketErrorCode>
        },
        P3SocketsTcpReceiveChunk {
            chunk: SerializableP3TcpChunk
        },
        P3SocketsTcpSendChunk {
            result: Result<u64, SerializableP3SocketErrorCode>
        },
        P3SocketsTcpAcquire {
            result: Result<(), SerializableP3SocketErrorCode>
        },
        P3HttpClientRequestBodyTransmission {
            result: Result<(), SerializableHttpErrorCode>
        },
        P3HttpRequestBodyWrite {},
        SecretRevealed {
            secret_id: Uuid,
            resolved_at: SerializableDateTime,
            result: Result<AgentSecretRevision, SecretRevealError>,
            audit: SecretRevealAudit,
        },
        SecretDisguised {
            result: Result<SecretStandInRef, SecretEgressError>,
        },
        SecretMacVerified {
            result: Result<SecretMacVerdict, SecretVerifyMacError>,
        },
        GolemApiCard {
            result: Result<Uuid, String>
        },
        GolemApiInstallCard {
            result: Result<(), CardInstallFailure>,
        },
        GolemToolTools {
            result: Result<SerializableToolDiscoverySnapshot, String>
        },
        GolemToolTool {
            result: Result<SerializableToolDiscoverySnapshot, String>
        },
        McpToolCall {
            result: Result<Vec<u8>, SerializableToolRpcError>
        },
        McpToolPresence {
            result: Result<bool, SerializableToolRpcError>
        },
        GolemApiOplogChunk {
            result: Result<Option<Vec<u8>>, String>,
            next_oplog_index: OplogIndex,
            current_component_revision: ComponentRevision,
            /// The last entry that a guest search reads. The first page of the search fixes it
            /// and replay restores it. `None` for a `get-oplog` read.
            last_oplog_index: Option<OplogIndex>,
            /// The incarnation of the agent that the read reads. The first batch fixes it and
            /// replay restores it. A later batch of another incarnation fails as not found.
            fingerprint: Option<AgentFingerprint>,
        },
        GolemApiOplogEntries {
            result: Result<Vec<u8>, String>
        },
        ConfigGetResponse {
            result: Result<Option<String>, String>,
        },
        ConfigGetAllResponse {
            result: Result<Vec<(String, String)>, String>,
        },
        P3SocketsUdpConnect {
            result: Result<(), SerializableP3SocketErrorCode>,
            endpoint: Option<SerializableP3UdpEndpoint>,
            disconnected: bool,
        },
        /// `local_address` is the native local address that the disconnect left, when it is not
        /// the one the entry derives: a rebuilt socket keeps the port it was bound on.
        P3SocketsUdpDisconnect {
            result: Result<(), SerializableP3SocketErrorCode>,
            local_address: Option<SerializableP3IpSocketAddress>,
        },
        P3SocketsTcpConnect {
            result: Result<(SerializableP3IpSocketAddress, SerializableP3IpSocketAddress), SerializableP3SocketErrorCode>,
            closed: bool,
        },
        P3SocketsBind {
            result: Result<SerializableP3IpSocketAddress, SerializableP3SocketErrorCode>
        },
        SocketsTcpBind {
            result: Result<SerializableP3IpSocketAddress, SerializableSocketError>
        },
        SocketsTcpStartConnect {
            result: Result<(), SerializableSocketError>
        },
        SocketsTcpFinishConnect {
            /// The local and remote addresses of the connection.
            result: Result<(SerializableP3IpSocketAddress, SerializableP3IpSocketAddress), SerializableSocketError>
        },
        /// The bytes that a P2 TCP input stream read.
        SocketsTcpStreamRead {
            result: Result<Vec<u8>, SerializableTcpStreamError>
        },
        /// A byte count of a P2 TCP stream: the bytes skipped or written, or the write permit.
        SocketsTcpStreamCount {
            result: Result<u64, SerializableTcpStreamError>
        },
        SocketsTcpStreamFlush {
            result: Result<(), SerializableTcpStreamError>
        },
        SocketsUdpBind {
            result: Result<SerializableP3IpSocketAddress, SerializableSocketError>
        },
        /// `lost` is set when the call found that the socket could not get its recorded local
        /// address back after a reconstruction.
        /// `local_address` is the new native local address when the call changed it, as P3 UDP
        /// records an endpoint change: the interface address that a connect selects for a
        /// wildcard bind, or a port that a failed connect released. `disconnected` is set, as in
        /// `P3SocketsUdpConnect`, when a failed call left the socket disconnected.
        SocketsUdpStream {
            result: Result<(), SerializableSocketError>,
            lost: bool,
            local_address: Option<SerializableP3IpSocketAddress>,
            disconnected: bool,
        },
        /// `local_address` is the new native local address when the call changed it: the port
        /// that an endpoint rebuild on port 0 selected.
        SocketsUdpReceive {
            result: Result<Vec<SerializableP3UdpDatagram>, SerializableSocketError>,
            lost: bool,
            local_address: Option<SerializableP3IpSocketAddress>,
        },
        /// `local_address` is as in `SocketsUdpReceive`.
        SocketsUdpCheckSend {
            result: Result<u64, SerializableSocketError>,
            lost: bool,
            local_address: Option<SerializableP3IpSocketAddress>,
        },
        /// The number of datagrams sent. `local_address` is the new native local address when
        /// the send changed it: after a disconnect released the port, the send binds a new one.
        SocketsUdpSend {
            result: Result<u64, SerializableSocketError>,
            lost: bool,
            local_address: Option<SerializableP3IpSocketAddress>,
        },
        P3FileSystemWriteAdmission {
            result: Result<(), SerializableP3FileSystemError>,
        },
        GolemToolInvokeResult {
            result: Result<SerializableToolInvocationResult, SerializableToolRpcError>
        },
        GolemToolStartPreparation {
            result: Result<Vec<u8>, SerializableToolRpcError>
        },
        GolemToolInvocationAccepted {
            result: Result<OwnedInvocationId, SerializableRpcError>
        },
        GolemApiAgents {
            result: Result<AgentsPage, String>
        },
        CliEnvironmentGetEnvironment {
            environment: Vec<(String, String)>
        },
        GolemToolResponseSecretHoldAdmission {
            admitted: bool,
        },
        GolemToolAwaitInvokeResults {},
        GolemToolCancel {},
        EntityInvocation {
            terminal: SerializableToolOperationTerminal
        },
        ToolAttachmentCreated { created: ToolAttachmentCreated },
        ToolAttachmentWrite { outcome: ToolAttachmentWriteOutcome },
        ToolAttachmentTerminalResult { outcome: ToolAttachmentTerminalOutcome },
        ToolAttachmentClosed { cause: ByteStreamCloseCause },
        PermissionCheck {
            /// `Err` holds the reason of a denial.
            result: Result<(), String>
        },
        /// The wallet a `self-wallet` call observed: each listed persistent card serialized as a
        /// `StoredCard`, in the order the guest received them, and the serialized `ScopeCard`
        /// lent to the invocation when it was listed.
        PermissionWallet {
            cards: Vec<Vec<u8>>,
            scope_card: Option<Vec<u8>>,
        },
        /// The wallet version a `self-version` call observed.
        PermissionWalletVersion {
            wallet_id_hash: Vec<u8>,
            generation: u64,
        },
        GolemRpcPrepareInvocation {
            result: Result<AgentFingerprint, SerializableRpcError>,
        },
        GolemRpcResolvedAgentType {
            result: Result<Option<RpcAgentTypeReference>, String>
        },
    }
}

pub trait HostPayloadPair: Send + 'static {
    type Req: Into<HostRequest> + TryFrom<HostRequest, Error = String> + Send + 'static;
    type Resp: Into<HostResponse> + TryFrom<HostResponse, Error = String> + Send + 'static;

    const INTERFACE: &'static str;
    const FUNCTION: &'static str;
    const FQFN: &'static str;

    const HOST_FUNCTION_NAME: host_functions::HostFunctionName;

    /// Recovers a typed response from the [`HostResponse`] produced from that same response.
    fn unwrap_own_response(response: HostResponse) -> Self::Resp {
        Self::Resp::try_from(response).unwrap_or_else(|error| {
            unreachable!(
                "host response created for {} could not be converted back: {error}",
                Self::FQFN
            )
        })
    }

    /// The response of a call that the host denied before it ran, built from the recorded
    /// request and the recorded `Start` denial. `None` for a function the host never denies.
    fn denied_response(_request: &Self::Req, _denial: &str) -> Option<Self::Resp> {
        None
    }
}

/// A host function the host can deny before it runs. A denied call records the denial in its
/// `Start`, and its response depends only on the request and the denial, so recovery of an
/// incomplete denied call produces the same response without running the operation.
pub trait DeniablePair: HostPayloadPair {
    fn denied(request: &Self::Req, denial: &str) -> Self::Resp;
}

pub mod host_functions {
    use super::denied;
    use crate::host_payload_pairs;

    host_payload_pairs! {
        (RdbmsMysqlDbConnectionExecute => "rdbms::mysql::db-connection", "execute", GolemRdbmsRequest, GolemRdbmsRowCount, denied = denied::rdbms::row_count),
        (RdbmsMysqlDbConnectionQuery => "rdbms::mysql::db-connection", "query", GolemRdbmsRequest, GolemRdbmsResult, denied = denied::rdbms::result),
        (RdbmsMysqlDbConnectionQueryStream => "rdbms::mysql::db-connection", "query-stream", NoInput, GolemRdbmsRequest, denied = denied::rdbms::request),
        (RdbmsMysqlDbResultStreamGetColumns => "rdbms::mysql::db-result-stream", "get-columns", NoInput, GolemRdbmsColumns),
        (RdbmsMysqlDbResultStreamGetNext => "rdbms::mysql::db-result-stream", "get-next", NoInput, GolemRdbmsResultChunk),
        (RdbmsMysqlDbTransactionQuery => "rdbms::mysql::db-transaction", "query", GolemRdbmsRequest, GolemRdbmsResult, denied = denied::rdbms::result),
        (RdbmsMysqlDbTransactionExecute => "rdbms::mysql::db-transaction", "execute", GolemRdbmsRequest, GolemRdbmsRowCount, denied = denied::rdbms::row_count),
        (RdbmsMysqlDbTransactionQueryStream => "rdbms::mysql::db-transaction", "query-stream", NoInput, GolemRdbmsRequest, denied = denied::rdbms::request),
        (RdbmsPostgresDbConnectionExecute => "rdbms::postgres::db-connection", "execute", GolemRdbmsRequest, GolemRdbmsRowCount, denied = denied::rdbms::row_count),
        (RdbmsPostgresDbConnectionQuery => "rdbms::postgres::db-connection", "query", GolemRdbmsRequest, GolemRdbmsResult, denied = denied::rdbms::result),
        (RdbmsPostgresDbConnectionQueryStream => "rdbms::postgres::db-connection", "query-stream", NoInput, GolemRdbmsRequest, denied = denied::rdbms::request),
        (RdbmsPostgresDbResultStreamGetColumns => "rdbms::postgres::db-result-stream", "get-columns", NoInput, GolemRdbmsColumns),
        (RdbmsPostgresDbResultStreamGetNext => "rdbms::postgres::db-result-stream", "get-next", NoInput, GolemRdbmsResultChunk),
        (RdbmsPostgresDbTransactionQuery => "rdbms::postgres::db-transaction", "query", GolemRdbmsRequest, GolemRdbmsResult, denied = denied::rdbms::result),
        (RdbmsPostgresDbTransactionExecute => "rdbms::postgres::db-transaction", "execute", GolemRdbmsRequest, GolemRdbmsRowCount, denied = denied::rdbms::row_count),
        (RdbmsPostgresDbTransactionQueryStream => "rdbms::postgres::db-transaction", "query-stream", NoInput, GolemRdbmsRequest, denied = denied::rdbms::request),
        (RdbmsIgnite2DbConnectionExecute => "rdbms::ignite2::db-connection", "execute", GolemRdbmsRequest, GolemRdbmsRowCount, denied = denied::rdbms::row_count),
        (RdbmsIgnite2DbConnectionQuery => "rdbms::ignite2::db-connection", "query", GolemRdbmsRequest, GolemRdbmsResult, denied = denied::rdbms::result),
        (RdbmsIgnite2DbConnectionQueryStream => "rdbms::ignite2::db-connection", "query-stream", NoInput, GolemRdbmsRequest, denied = denied::rdbms::request),
        (RdbmsIgnite2DbResultStreamGetColumns => "rdbms::ignite2::db-result-stream", "get-columns", NoInput, GolemRdbmsColumns),
        (RdbmsIgnite2DbResultStreamGetNext => "rdbms::ignite2::db-result-stream", "get-next", NoInput, GolemRdbmsResultChunk),
        (RdbmsIgnite2DbTransactionQuery => "rdbms::ignite2::db-transaction", "query", GolemRdbmsRequest, GolemRdbmsResult, denied = denied::rdbms::result),
        (RdbmsIgnite2DbTransactionExecute => "rdbms::ignite2::db-transaction", "execute", GolemRdbmsRequest, GolemRdbmsRowCount, denied = denied::rdbms::row_count),
        (RdbmsIgnite2DbTransactionQueryStream => "rdbms::ignite2::db-transaction", "query-stream", NoInput, GolemRdbmsRequest, denied = denied::rdbms::request),
        (KeyvalueEventualGet => "keyvalue::eventual", "get", KVBucketAndKey, KVGet, denied = denied::keyvalue::eventual_get),
        (KeyvalueEventualSet => "keyvalue::eventual", "set", KVBucketKeyAndSize, KVUnit, denied = denied::keyvalue::eventual_set),
        (KeyvalueEventualDelete => "keyvalue::eventual", "delete", KVBucketAndKey, KVUnit, denied = denied::keyvalue::eventual_delete),
        (KeyvalueEventualExists => "keyvalue::eventual", "exists", KVBucketAndKey, KVDelete, denied = denied::keyvalue::eventual_exists),
        (KeyvalueEventualBatchGetMany => "keyvalue::eventual_batch", "get_many", KVBucketAndKeys, KVGetMany, denied = denied::keyvalue::eventual_get_many),
        (KeyvalueEventualBatchGetKeys => "keyvalue::eventual_batch", "get_keys", KVBucket, KVKeys, denied = denied::keyvalue::eventual_get_keys),
        (KeyvalueEventualBatchSetMany => "keyvalue::eventual_batch", "set_many", KVBucketAndKeySizePairs, KVUnit, denied = denied::keyvalue::eventual_set_many),
        (KeyvalueEventualBatchDeleteMany => "keyvalue::eventual_batch", "delete_many", KVBucketAndKeys, KVUnit, denied = denied::keyvalue::eventual_delete_many),
        (RandomInsecureSeedInsecureSeed => "random::insecure_seed", "insecure_seed", NoInput, RandomSeed),
        (RandomInsecureGetInsecureRandomBytes => "random::insecure", "get_insecure_random_bytes", RandomBytes, RandomBytes),
        (RandomInsecureGetInsecureRandomU64 => "random::insecure", "get_insecure_random_u64", NoInput, RandomU64),
        (RandomGetRandomBytes => "random", "get_random_bytes", RandomBytes, RandomBytes),
        (RandomGetRandomU64 => "random", "get_random_u64", NoInput, RandomU64),
        (GolemRpcWasmRpcInvokeAndAwaitResult => "golem::rpc::wasm-rpc", "invoke_and_await", GolemRpcInvoke, GolemRpcInvokeAndAwait, denied = denied::rpc::invoke_and_await),
        (GolemRpcWasmRpcTrigger => "golem::rpc::wasm-rpc", "trigger", GolemRpcInvoke, GolemRpcInvocationAccepted, denied = denied::rpc::invocation_accepted),
        (GolemRpcWasmRpcSchedule => "golem::rpc::wasm-rpc", "schedule", GolemRpcScheduledInvocation, GolemRpcInvocationAccepted, denied = denied::rpc::invocation_accepted),
        (GolemRpcInvocationStatus => "golem::rpc::invocation", "status", GolemRpcInvocationHandle, GolemRpcInvocationStatus),
        (GolemRpcInvocationAwait => "golem::rpc::invocation", "await", GolemRpcInvocationHandle, GolemRpcInvocationAwait),
        (GolemRpcInvocationCancel => "golem::rpc::invocation", "cancel", GolemRpcInvocationHandle, GolemRpcInvocationCancel),
        (IoPollReady => "io::poll::pollable", "ready", NoInput, PollReady),
        (IoPollPoll => "io::poll", "poll", PollCount, PollResult),
        (WallClockNow => "wall_clock", "now", NoInput, WallClock),
        (WallClockResolution => "wall_clock", "resolution", NoInput, WallClock),
        (MonotonicClockNow => "monotonic_clock", "now", NoInput, MonotonicClockTimestamp),
        (MonotonicClockResolution => "monotonic_clock", "resolution", NoInput, MonotonicClockTimestamp),
        (MonotonicClockSubscribeDuration => "monotonic_clock", "subscribe_duration", MonotonicClockDuration, MonotonicClockTimestamp),
        (P3MonotonicClockWaitFor => "clocks::monotonic-clock", "wait-for", MonotonicClockDuration, P3MonotonicClockUnit),
        (BlobstoreBlobstoreCreateContainer => "blobstore::blobstore", "create_container", BlobStoreContainer, BlobStoreTimestamp, denied = denied::blobstore::timestamp),
        (BlobstoreBlobstoreGetContainer => "blobstore::blobstore", "get_container", BlobStoreContainer, BlobStoreOptionalTimestamp, denied = denied::blobstore::optional_timestamp),
        (BlobstoreBlobstoreDeleteContainer => "blobstore::blobstore", "delete_container", BlobStoreContainer, BlobStoreUnit, denied = denied::blobstore::unit),
        (BlobstoreBlobstoreContainerExists => "blobstore::blobstore", "container_exists", BlobStoreContainer, BlobStoreContains, denied = denied::blobstore::contains),
        (BlobstoreBlobstoreCopyObject => "blobstore::blobstore", "copy_object", BlobStoreCopyOrMove, BlobStoreUnit, denied = denied::blobstore::unit),
        (BlobstoreBlobstoreMoveObject => "blobstore::blobstore", "move_object", BlobStoreCopyOrMove, BlobStoreUnit, denied = denied::blobstore::unit),
        (BlobstoreContainerGetData => "blobstore::container", "get_data", BlobStoreGetData, BlobStoreGetData, denied = denied::blobstore::get_data),
        (BlobstoreContainerWriteData => "blobstore::container", "write_data", BlobStoreWriteData, BlobStoreUnit, denied = denied::blobstore::unit),
        (BlobstoreContainerListObject => "blobstore::container", "list_object", BlobStoreContainer, BlobStoreListObjects, denied = denied::blobstore::list_objects),
        (BlobstoreContainerDeleteObject => "blobstore::container", "delete_object", BlobStoreContainerAndObject, BlobStoreUnit, denied = denied::blobstore::unit),
        (BlobstoreContainerDeleteObjects => "blobstore::container", "delete_objects", BlobStoreContainerAndObjects, BlobStoreUnit, denied = denied::blobstore::unit),
        (BlobstoreContainerHasObject => "blobstore::container", "has_object", BlobStoreContainerAndObject, BlobStoreContains, denied = denied::blobstore::contains),
        (BlobstoreContainerObjectInfo => "blobstore::container", "object_info", BlobStoreContainerAndObject, BlobStoreObjectMetadata, denied = denied::blobstore::object_metadata),
        (BlobstoreContainerClear => "blobstore::container", "clear", BlobStoreContainer, BlobStoreUnit, denied = denied::blobstore::unit),
        (FilesystemTypesDescriptorStat => "filesystem::types::descriptor", "stat", FileSystemPath, FileSystemStat, denied = denied::filesystem::stat),
        (FilesystemTypesDescriptorStatAt => "filesystem::types::descriptor", "stat_at", FileSystemPath, FileSystemStat, denied = denied::filesystem::stat),
        (SocketsIpNameLookupResolveAddresses => "sockets::ip_name_lookup", "resolve_addresses", SocketsResolveName, SocketsResolveName, denied = denied::sockets::resolve_name),
        (P3SocketsIpNameLookupResolveAddresses => "sockets::ip-name-lookup", "resolve-addresses", P3SocketsResolveName, P3SocketsResolveName, denied = denied::sockets::p3_resolve_name),
        (GolemNetworkDnsResolve => "golem::network::dns", "resolve", NetworkDnsResolve, NetworkDnsResolve, denied = denied::sockets::dns_resolve),
        (GolemFileLockAcquire => "golem::file-lock::locks", "acquire", FileLockAcquire, FileLockAcquire),
        (GolemAgentGetAllAgentTypes => "golem::agent", "get_all_agent_types", NoInput, GolemAgentAgentTypes),
        (GolemAgentGetAgentType => "golem::agent", "get_agent_type", GolemAgentGetAgentType, GolemAgentAgentType),
        (GolemAgentCreateWebhook => "golem::agent", "create_webhook", GolemApiPromiseId, GolemAgentWebhookUrl, denied = denied::golem_api::webhook_url),
        (GolemAgentGetConfigValue => "golem::agent", "get_config_value", GolemAgentGetConfigValue, GolemAgentGetConfigValue),
        (GolemAgentIsCancelRequested => "golem::agent::invocation-context", "is-cancel-requested", NoInput, GolemAgentCancelRequested),
        (GolemAgentCancelRequested => "golem::agent::invocation-context", "cancel-requested", NoInput, GolemAgentCancelRequested),
        (GolemAgentDurableStreamReaderOpen => "golem::agent::durable-streams::durable-stream-reader", "open", DurableStreamReaderOpen, DurableStreamResource),
        (GolemAgentDurableStreamWriterOpen => "golem::agent::durable-streams::durable-stream-writer", "open", DurableStreamWriterOpen, DurableStreamResource),
        (GolemAgentDurableStreamReaderRead => "golem::agent::durable-streams::durable-stream-reader", "read", DurableStreamRead, DurableStreamRead),
        (GolemAgentDurableStreamWriterAppend => "golem::agent::durable-streams::durable-stream-writer", "append", DurableStreamAppend, DurableStreamAppend),
        (GolemApiCreatePromise => "golem::api", "create_promise", NoInput, GolemApiPromiseId),
        (GolemApiCompletePromise => "golem::api", "complete_promise", GolemApiPromiseId, GolemApiPromiseCompletion),
        (GolemApiGenerateIdempotencyKey => "golem::api", "generate_idempotency-key", NoInput, GolemApiIdempotencyKey),
        (GolemApiUpdateWorker => "golem::api", "update_worker", GolemApiUpdateAgent, GolemApiUnit, denied = denied::golem_api::unit),
        (GolemApiGetSelfMetadata => "golem::api", "get_self_metadata", NoInput, GolemApiSelfAgentMetadata, denied = denied::golem_api::self_metadata),
        (GolemApiGetAgentMetadata => "golem::api", "get_agent_metadata", GolemApiAgentId, GolemApiAgentMetadata, denied = denied::golem_api::agent_metadata),
        (GolemApiGetPromiseResult => "golem::api", "get_promise_result", NoInput, GolemApiPromiseResult),
        (GolemApiForkWorker => "golem::api", "fork_worker", GolemApiForkAgent, GolemApiUnit, denied = denied::golem_api::unit),
        (GolemApiRevertWorker => "golem::api", "revert_worker", GolemApiRevertAgent, GolemApiUnit, denied = denied::golem_api::unit),
        (GolemApiResolveComponentId => "golem::api", "resolve_component_id", GolemApiComponentSlug, GolemApiComponentId),
        (GolemApiFork => "golem::api", "fork", NoInput, GolemApiFork, denied = denied::golem_api::fork),
        (WebsocketClientConnect => "golem:websocket/client", "connect", WebsocketConnect, WebsocketConnectResponse),
        (WebsocketClientSend => "golem:websocket/client", "send", WebsocketSend, WebsocketSendResponse),
        (WebsocketClientReceive => "golem:websocket/client", "receive", WebsocketReceive, WebsocketReceiveResponse),
        (WebsocketClientReceiveWithTimeout => "golem:websocket/client", "receive-with-timeout", WebsocketReceiveWithTimeout, WebsocketReceiveWithTimeoutResponse),
        (WebsocketClientClose => "golem:websocket/client", "close", WebsocketClose, WebsocketCloseResponse),
        (GolemQuotaTokenNew => "golem::quota::quota-token", "[constructor]quota-token", QuotaTokenRequest, QuotaTokenAcquired),
        (GolemQuotaTokenReserve => "golem::quota::quota-token", "reserve", QuotaReserveRequest, QuotaReserveResult),
        (GolemQuotaReservationCommit => "golem::quota::reservation", "commit", QuotaCommitRequest, QuotaCommitResult),
        (GolemQuotaTokenSplit => "golem::quota::quota-token", "split", QuotaSplitRequest, QuotaSplitResult),
        (GolemQuotaTokenMerge => "golem::quota::quota-token", "merge", QuotaMergeRequest, QuotaMergeResult),
        (GolemApiRetryGetRetryPolicies => "golem::api::retry", "get_retry_policies", NoInput, GolemRetryPolicies),
        (GolemApiRetryGetRetryPolicyByName => "golem::api::retry", "get_retry_policy_by_name", GolemRetryPolicyByName, GolemRetryNamedPolicy),
        (GolemApiRetryResolveRetryPolicy => "golem::api::retry", "resolve_retry_policy", GolemRetryResolvePolicy, GolemRetryResolvedPolicy),
        (GolemApiRetryNextRetryDelay => "golem::api::retry", "next_retry_delay", GolemRetryNextDelay, GolemRetryNextDelay),
        (GolemRpcWasmRpcUpsert => "golem::rpc::wasm-rpc", "upsert", GolemRpcCreate, GolemRpcCreate),
        (GolemRpcWasmRpcGetById => "golem::rpc::wasm-rpc", "get-by-id", GolemRpcGetById, GolemRpcCreated),
        (GolemRpcWasmRpcCreate => "golem::rpc::wasm-rpc", "create", GolemRpcCreateAgent, GolemRpcCreated),
        (GolemRpcWasmRpcBindSelf => "golem::rpc::wasm-rpc", "bind-self", GolemRpcBindSelf, GolemRpcUnit),
        (GolemContextStartSpan => "golem::api::context", "start-span", NoInput, GolemApiUnit),
        (GolemContextSpanFinish => "golem::api::context::span", "finish", GolemContextSpanResource, GolemApiUnit),
        (GolemContextSpanSetAttributes => "golem::api::context::span", "set-attributes", GolemContextSpanAttributes, GolemApiUnit),
        (P3KeyvalueCacheGetAdmission => "keyvalue::cache", "get-admission", KVCacheKey, CacheAdmissionUnit),
        (P3KeyvalueCacheGet => "keyvalue::cache", "get", KVCacheKey, KVGet, denied = denied::keyvalue::kv_get),
        (P3KeyvalueCacheExistsAdmission => "keyvalue::cache", "exists-admission", KVCacheKey, CacheAdmissionUnit),
        (P3KeyvalueCacheExists => "keyvalue::cache", "exists", KVCacheKey, KVDelete, denied = denied::keyvalue::kv_delete),
        (P3KeyvalueCacheSetAdmission => "keyvalue::cache", "set-admission", KVCacheKeyValueAndTtl, CacheAdmissionUnit),
        (P3KeyvalueCacheSet => "keyvalue::cache", "set", KVCacheKeyValueAndTtl, KVUnit, denied = denied::keyvalue::kv_unit),
        (P3KeyvalueCacheGetOrSetAdmission => "keyvalue::cache", "get-or-set-admission", KVCacheKey, CacheAdmissionUnit),
        (P3KeyvalueCacheGetOrSet => "keyvalue::cache", "get-or-set", KVCacheKey, KVGet, denied = denied::keyvalue::kv_get),
        (P3KeyvalueCacheDeleteAdmission => "keyvalue::cache", "delete-admission", KVCacheKey, CacheAdmissionUnit),
        (P3KeyvalueCacheDelete => "keyvalue::cache", "delete", KVCacheKey, KVUnit, denied = denied::keyvalue::kv_unit),
        (P3KeyvalueCacheVacancyFillAdmission => "keyvalue::cache::vacancy", "vacancy-fill-admission", KVCacheKeyAndTtl, CacheAdmissionUnit),
        (P3KeyvalueCacheVacancyFill => "keyvalue::cache::vacancy", "vacancy-fill", KVCacheKeyAndTtl, KVUnit),
        (P3KeyvalueTypesIncomingValueConsumeAsync => "keyvalue::types::incoming_value", "incoming_value_consume_async", NoInput, P3KeyvalueIncomingValueStream),
        (P3BlobstoreTypesIncomingValueConsumeAsync => "blobstore::types::incoming_value", "incoming_value_consume_async", NoInput, P3BlobstoreIncomingValueStream),
        (P3SystemClockNow => "clocks::system-clock", "now", NoInput, WallClock),
        (P3SystemClockGetResolution => "clocks::system-clock", "get-resolution", NoInput, MonotonicClockTimestamp),
        (P3MonotonicClockNow => "clocks::monotonic-clock", "now", NoInput, MonotonicClockTimestamp),
        (P3MonotonicClockGetResolution => "clocks::monotonic-clock", "get-resolution", NoInput, MonotonicClockTimestamp),
        (P3MonotonicClockWaitUntil => "clocks::monotonic-clock", "wait-until", MonotonicClockTimestamp, P3MonotonicClockUnit),
        (P3RandomRandomGetRandomBytes => "random::random", "get-random-bytes", RandomBytes, RandomBytes),
        (P3RandomRandomGetRandomU64 => "random::random", "get-random-u64", NoInput, RandomU64),
        (P3RandomInsecureGetInsecureRandomBytes => "random::insecure", "get-insecure-random-bytes", RandomBytes, RandomBytes),
        (P3RandomInsecureGetInsecureRandomU64 => "random::insecure", "get-insecure-random-u64", NoInput, RandomU64),
        (P3RandomInsecureSeedGetInsecureSeed => "random::insecure-seed", "get-insecure-seed", NoInput, RandomSeed),
        (P3FilesystemTypesDescriptorStat => "filesystem::types::descriptor", "stat-async", FileSystemPath, P3FileSystemStat, denied = denied::filesystem::p3_stat),
        (P3FilesystemTypesDescriptorStatAt => "filesystem::types::descriptor", "stat-at", FileSystemPath, P3FileSystemStat, denied = denied::filesystem::p3_stat),
        (P3SocketsTypesTcpSocketSend => "sockets::types::tcp-socket", "send", NoInput, P3SocketsTcpSend),
        (P3SocketsTypesTcpSocketReceive => "sockets::types::tcp-socket", "receive", NoInput, P3SocketsTcpReceive),
        (P3SocketsTypesTcpSocketReceiveChunk => "sockets::types::tcp-socket", "receive-chunk", NoInput, P3SocketsTcpReceiveChunk),
        (P3SocketsTypesTcpSocketSendAcquire => "sockets::types::tcp-socket", "send-acquire", NoInput, P3SocketsTcpAcquire),
        (P3SocketsTypesTcpSocketReceiveAcquire => "sockets::types::tcp-socket", "receive-acquire", NoInput, P3SocketsTcpAcquire),
        (P3SocketsTypesTcpSocketSendChunk => "sockets::types::tcp-socket", "send-chunk", NoInput, P3SocketsTcpSendChunk),
        (P3SocketsTypesUdpSocketSend => "sockets::types::udp-socket", "send", P3SocketsUdpSend, P3SocketsUdpSend, denied = denied::sockets::p3_udp_send),
        (P3SocketsTypesUdpSocketReceive => "sockets::types::udp-socket", "receive", NoInput, P3SocketsUdpReceive),
        (P3HttpClientSend => "http::client", "send", P3HttpClientSend, P3HttpClientSendResult, denied = denied::http::p3_send),
        (P3HttpClientConsumeBody => "http::types::response", "consume-body", NoInput, P3HttpClientConsumeBodyResult),
        (P3HttpClientConsumeBodyChunk => "http::types::response", "consume-body-chunk", NoInput, P3HttpClientConsumeBodyChunk),
        (P3HttpClientRequestBodyTransmission => "http::types::request", "body-transmission", NoInput, P3HttpClientRequestBodyTransmission),
        (P3HttpRequestContentsWrite => "http::types::request", "contents-write", P3HttpRequestBodyWrite, P3HttpRequestBodyWrite),
        (P3HttpRequestTrailersWrite => "http::types::request", "trailers-write", P3HttpRequestBodyWrite, P3HttpRequestBodyWrite),
        (GolemSecretsReveal => "golem::secrets::reveal", "reveal", SecretReveal, SecretRevealed),
        (GolemSecretsDisguise => "golem::secrets::disguise", "disguise", SecretDisguise, SecretDisguised),
        (GolemSecretsVerifyMac => "golem::secrets::verify-mac", "verify-mac", SecretVerifyMac, SecretMacVerified),
        (GolemApiDeriveCard => "golem::api", "derive-card", GolemApiCard, GolemApiCard),
        (GolemApiInstallCard => "golem::api", "install-card", GolemApiCard, GolemApiInstallCard),
        (GolemPermissionsDerivePersist => "golem::permissions::derive", "persist-derived-card", PermissionCardDerive, PermissionCardDerived),
        (GolemPermissionsRevokePersist => "golem::permissions::revoke", "persist-revoked-cards", PermissionCardRevoke, PermissionCardsRevoked),
        (GolemPermissionsCardLiveness => "golem::permissions::types", "card-liveness", PermissionCardLiveness, PermissionCardLiveness),
        (GolemPermissionsInstallTransfer => "golem::permissions::wallet", "install-card-transfer", PermissionCardTransfer, PermissionCardTransferComplete),
        (GolemPermissionsInspectDecision => "golem::permissions::inspect", "inspect-card-decision", PermissionCardDecision, PermissionCardDecision),
        (GolemPermissionsDeriveDecision => "golem::permissions::derive", "derive-decision", PermissionCardDecision, PermissionCardDecision),
        (GolemPermissionsDeriveFromWalletDecision => "golem::permissions::derive", "derive-from-wallet-decision", PermissionCardDecision, PermissionCardDecision),
        (GolemPermissionsDeriveScopeDecision => "golem::permissions::derive", "derive-scope-decision", PermissionCardDecision, PermissionCardDecision),
        (GolemPermissionsInstallDecision => "golem::permissions::wallet", "install-card-decision", PermissionCardDecision, PermissionCardDecision),
        (GolemToolGetAllTools => "golem::tool::host", "get_all_tools", NoInput, GolemToolTools),
        (GolemToolGetTool => "golem::tool::host", "get_tool", GolemToolGetTool, GolemToolTool),
        (RdbmsMysqlDbConnectionBeginTransaction => "rdbms::mysql::db-connection", "begin-transaction", NoInput, GolemRdbmsRowCount, denied = denied::rdbms::row_count),
        (RdbmsPostgresDbConnectionBeginTransaction => "rdbms::postgres::db-connection", "begin-transaction", NoInput, GolemRdbmsRowCount, denied = denied::rdbms::row_count),
        (RdbmsIgnite2DbConnectionBeginTransaction => "rdbms::ignite2::db-connection", "begin-transaction", NoInput, GolemRdbmsRowCount, denied = denied::rdbms::row_count),
        (GolemApiGetOplogNext => "golem::api::get-oplog", "get-next", GolemApiOplogRead, GolemApiOplogChunk, denied = denied::golem_api::oplog_chunk),
        (GolemApiSearchOplogNext => "golem::api::search-oplog", "get-next", GolemApiOplogRead, GolemApiOplogChunk, denied = denied::golem_api::oplog_chunk),
        (GolemApiEnrichOplogEntries => "golem::api::oplog", "enrich-oplog-entries", GolemApiOplogEnrich, GolemApiOplogEntries, denied = denied::golem_api::oplog_entries),
        (WasiConfigGet => "wasi:config/store", "get", ConfigGet, ConfigGetResponse, denied = denied::golem_api::config_get),
        (WasiConfigGetAll => "wasi:config/store", "get-all", ConfigGetAll, ConfigGetAllResponse),
        (P3FilesystemTypesDescriptorWriteViaStream => "filesystem::types::descriptor", "write-via-stream", NoInput, P3FileSystemWriteAdmission, denied = denied::filesystem::p3_write_admission),
        (P3FilesystemTypesDescriptorAppendViaStream => "filesystem::types::descriptor", "append-via-stream", NoInput, P3FileSystemWriteAdmission, denied = denied::filesystem::p3_write_admission),
        (P3SocketsTypesTcpSocketConnect => "sockets::types::tcp-socket", "connect", P3SocketsConnect, P3SocketsTcpConnect, denied = denied::sockets::p3_tcp_connect),
        (P3SocketsTypesTcpSocketBind => "sockets::types::tcp-socket", "bind", P3SocketsBind, P3SocketsBind),
        (P3SocketsTypesUdpSocketConnect => "sockets::types::udp-socket", "connect", P3SocketsConnect, P3SocketsUdpConnect, denied = denied::sockets::p3_udp_connect),
        (P3SocketsTypesUdpSocketBind => "sockets::types::udp-socket", "bind", P3SocketsBind, P3SocketsBind),
        (P3SocketsTypesUdpSocketDisconnect => "sockets::types::udp-socket", "disconnect", NoInput, P3SocketsUdpDisconnect),
        (GolemToolRpcInvokeAndAwait => "golem::tool::host::tool-rpc", "invoke-and-await", GolemToolInvoke, GolemToolInvokeResult),
        (GolemToolStartPreparation => "golem::tool::internal", "prepare-start", GolemToolGetTool, GolemToolStartPreparation),
        (GolemToolRpcTrigger => "golem::tool::host::tool-rpc", "trigger", GolemToolInvoke, GolemToolInvocationAccepted),
        (GolemToolRpcSchedule => "golem::tool::host::tool-rpc", "schedule", GolemToolSchedule, GolemToolInvocationAccepted),
        (GolemApiGetAgents => "golem::api::get-agents", "get-next", GolemApiGetAgents, GolemApiAgents, denied = denied::golem_api::agents),
        (WasiCliEnvironmentGetEnvironment => "cli::environment", "get-environment", CliEnvironmentGetEnvironment, CliEnvironmentGetEnvironment),
        (GolemRpcWasmRpcPrepareInvocation => "golem::rpc::wasm-rpc", "prepare-invocation", GolemRpcPrepareInvocation, GolemRpcPrepareInvocation),
        (GolemToolResponseSecretHoldAdmission => "golem::tool::internal", "response-secret-hold-admission", GolemToolResponseSecretHoldAdmission, GolemToolResponseSecretHoldAdmission),
        (GolemToolAwaitInvokeResults => "golem::tool::internal", "await-invoke-results", GolemToolAwaitInvokeResults, GolemToolAwaitInvokeResults),
        (GolemToolCancel => "golem::tool::internal", "cancel", GolemToolCancel, GolemToolCancel),
        (GolemEntityInvoke => "golem::entity", "invoke", EntityInvocation, EntityInvocation),
        (GolemToolInvocationRejected => "golem::tool::internal", "invocation-rejected", GolemToolInvocationRejected, EntityInvocation),
        (McpToolCall => "golem::tool::mcp", "call", McpToolCall, McpToolCall),
        (McpToolPresence => "golem::tool::mcp", "presence", McpToolPresence, McpToolPresence),
        (GolemAgentGetAgentTypeByAgentId => "golem::agent", "get_agent_type_by_agent_id", GolemAgentGetAgentTypeByAgentId, GolemAgentAgentType),
        (GolemAgentLookupAgentId => "golem::agent", "lookup_agent_id", GolemApiAgentId, GolemAgentLookupAgentId),
        (GolemToolCreateStdin => "golem::tool::host", "create-stdin", NoInput, ToolAttachmentCreated),
        (GolemToolCreateOutput => "golem::tool::host", "create-output", NoInput, ToolAttachmentCreated),
        (GolemToolStdinWrite => "golem::tool::host::tool-stdin-writer", "write", ToolAttachmentWrite, ToolAttachmentWrite),
        (GolemToolStdinFinish => "golem::tool::host::tool-stdin-writer", "finish", ToolAttachmentFinish, ToolAttachmentTerminalResult),
        (GolemToolStdinFail => "golem::tool::host::tool-stdin-writer", "fail", ToolAttachmentFail, ToolAttachmentTerminalResult),
        (GolemToolStdinWait => "golem::tool::host::tool-stdin-closed", "wait", ToolAttachmentEndpoint, ToolAttachmentClosed),
        (GolemToolOutputWrite => "golem::tool::streams::tool-output-writer", "write", ToolAttachmentWrite, ToolAttachmentWrite),
        (GolemToolOutputFinish => "golem::tool::streams::tool-output-writer", "finish", ToolAttachmentFinish, ToolAttachmentTerminalResult),
        (GolemToolOutputFail => "golem::tool::streams::tool-output-writer", "fail", ToolAttachmentFail, ToolAttachmentTerminalResult),
        (FilesystemPermissionCheck => "filesystem::permissions", "check", FileSystemPermissionCheck, PermissionCheck, denied = denied::filesystem::permission_check),
        (SocketsTcpConnectPermissionCheck => "sockets::tcp::permissions", "check-connect", SocketsTcpConnectPermissionCheck, PermissionCheck, denied = denied::filesystem::permission_check),
        (SocketsUdpPermissionCheck => "sockets::udp::permissions", "check", SocketsUdpPermissionCheck, PermissionCheck, denied = denied::filesystem::permission_check),
        (SocketsTcpStartBind => "sockets::tcp", "start_bind", SocketsTcpBind, SocketsTcpBind),
        (SocketsTcpStartConnect => "sockets::tcp", "start_connect", SocketsTcpConnect, SocketsTcpStartConnect),
        (SocketsTcpFinishConnect => "sockets::tcp", "finish_connect", NoInput, SocketsTcpFinishConnect),
        (SocketsTcpInputStreamRead => "sockets::tcp::input_stream", "read", NoInput, SocketsTcpStreamRead),
        (SocketsTcpInputStreamBlockingRead => "sockets::tcp::input_stream", "blocking_read", NoInput, SocketsTcpStreamRead),
        (SocketsTcpInputStreamSkip => "sockets::tcp::input_stream", "skip", NoInput, SocketsTcpStreamCount),
        (SocketsTcpInputStreamBlockingSkip => "sockets::tcp::input_stream", "blocking_skip", NoInput, SocketsTcpStreamCount),
        (SocketsTcpOutputStreamCheckWrite => "sockets::tcp::output_stream", "check_write", NoInput, SocketsTcpStreamCount),
        (SocketsTcpOutputStreamWriteReady => "sockets::tcp::output_stream", "write_ready", NoInput, SocketsTcpStreamCount),
        (SocketsTcpOutputStreamWrite => "sockets::tcp::output_stream", "write", NoInput, SocketsTcpStreamCount),
        (SocketsTcpOutputStreamBlockingWriteAndFlush => "sockets::tcp::output_stream", "blocking_write_and_flush", NoInput, SocketsTcpStreamCount),
        (SocketsTcpOutputStreamWriteZeroes => "sockets::tcp::output_stream", "write_zeroes", NoInput, SocketsTcpStreamCount),
        (SocketsTcpOutputStreamBlockingWriteZeroesAndFlush => "sockets::tcp::output_stream", "blocking_write_zeroes_and_flush", NoInput, SocketsTcpStreamCount),
        (SocketsTcpOutputStreamFlush => "sockets::tcp::output_stream", "flush", NoInput, SocketsTcpStreamFlush),
        (SocketsTcpOutputStreamBlockingFlush => "sockets::tcp::output_stream", "blocking_flush", NoInput, SocketsTcpStreamFlush),
        (SocketsUdpStartBind => "sockets::udp", "start_bind", SocketsUdpBind, SocketsUdpBind),
        (SocketsUdpStream => "sockets::udp", "stream", SocketsUdpStream, SocketsUdpStream),
        (SocketsUdpReceive => "sockets::udp", "receive", SocketsUdpReceive, SocketsUdpReceive),
        (SocketsUdpCheckSend => "sockets::udp", "check_send", NoInput, SocketsUdpCheckSend),
        (SocketsUdpSend => "sockets::udp", "send", SocketsUdpSend, SocketsUdpSend),
        (GolemPermissionsSelfWallet => "golem::permissions::wallet", "self-wallet", NoInput, PermissionWallet),
        (GolemPermissionsSelfVersion => "golem::permissions::wallet", "self-version", NoInput, PermissionWalletVersion),
        (GolemRpcResolveAgentType => "golem::rpc::wasm-rpc", "resolve-agent-type", GolemAgentGetAgentType, GolemRpcResolvedAgentType)
    }
}

pub enum OplogPayload<T: BinaryCodec + Debug + Clone + PartialEq> {
    Inline(Box<T>),
    SerializedInline {
        bytes: Vec<u8>,
        /// In-memory cache of the deserialized value. Not serialized to disk/network.
        cached: Option<Arc<T>>,
    },
    External {
        payload_id: PayloadId,
        md5_hash: Vec<u8>,
        /// In-memory cache of the deserialized value. Not serialized to disk/network.
        cached: Option<Arc<T>>,
    },
}

impl<T: BinaryCodec + Debug + Clone + PartialEq> Clone for OplogPayload<T> {
    fn clone(&self) -> Self {
        match self {
            OplogPayload::Inline(v) => OplogPayload::Inline(v.clone()),
            OplogPayload::SerializedInline { bytes, cached } => OplogPayload::SerializedInline {
                bytes: bytes.clone(),
                cached: cached.clone(),
            },
            OplogPayload::External {
                payload_id,
                md5_hash,
                cached,
            } => OplogPayload::External {
                payload_id: payload_id.clone(),
                md5_hash: md5_hash.clone(),
                cached: cached.clone(),
            },
        }
    }
}

impl<T: BinaryCodec + Debug + Clone + PartialEq> PartialEq for OplogPayload<T> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (OplogPayload::Inline(a), OplogPayload::Inline(b)) => a == b,
            (
                OplogPayload::SerializedInline { bytes: a, .. },
                OplogPayload::SerializedInline { bytes: b, .. },
            ) => a == b,
            (
                OplogPayload::External {
                    payload_id: a_id,
                    md5_hash: a_md5,
                    ..
                },
                OplogPayload::External {
                    payload_id: b_id,
                    md5_hash: b_md5,
                    ..
                },
            ) => a_id == b_id && a_md5 == b_md5,
            _ => false,
        }
    }
}

impl<T: BinaryCodec + Debug + Clone + PartialEq> Eq for OplogPayload<T> {}

impl<T: BinaryCodec + Debug + Clone + PartialEq> Debug for OplogPayload<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OplogPayload::Inline(v) => f.debug_tuple("Inline").field(v).finish(),
            OplogPayload::SerializedInline { bytes, cached } => f
                .debug_struct("SerializedInline")
                .field("bytes_len", &bytes.len())
                .field("cached", &cached.is_some())
                .finish(),
            OplogPayload::External {
                payload_id,
                md5_hash,
                cached,
            } => f
                .debug_struct("External")
                .field("payload_id", payload_id)
                .field("md5_hash", md5_hash)
                .field("cached", &cached.is_some())
                .finish(),
        }
    }
}

impl<T: BinaryCodec + Debug + Clone + PartialEq> OplogPayload<T> {
    /// Keep the stored representation without pinning the writer's decoded value in a projection.
    pub fn reference(&self) -> Self {
        match self {
            Self::Inline(value) => match serialize(value) {
                Ok(bytes) => Self::SerializedInline {
                    bytes,
                    cached: None,
                },
                // Preserve a serialization failure for the writer to report.
                Err(_) => self.clone(),
            },
            Self::SerializedInline { bytes, .. } => Self::SerializedInline {
                bytes: bytes.clone(),
                cached: None,
            },
            Self::External {
                payload_id,
                md5_hash,
                ..
            } => Self::External {
                payload_id: payload_id.clone(),
                md5_hash: md5_hash.clone(),
                cached: None,
            },
        }
    }

    pub fn try_into_raw(self) -> Result<RawOplogPayload, String> {
        match self {
            OplogPayload::Inline(data) => {
                let bytes = serialize(&data)?;
                Ok(RawOplogPayload::SerializedInline(bytes))
            }
            OplogPayload::SerializedInline { bytes, .. } => {
                Ok(RawOplogPayload::SerializedInline(bytes))
            }
            OplogPayload::External {
                payload_id,
                md5_hash,
                ..
            } => Ok(RawOplogPayload::External {
                payload_id,
                md5_hash,
            }),
        }
    }
}

impl<T: BinaryCodec + Debug + Clone + PartialEq> BinarySerializer for OplogPayload<T> {
    fn serialize<Output: BinaryOutput>(
        &self,
        context: &mut SerializationContext<Output>,
    ) -> desert_rust::Result<()> {
        match self {
            OplogPayload::Inline(value) => {
                context.write_u8(0);
                let bytes = serialize(value).map_err(desert_rust::Error::SerializationFailure)?;
                bytes.serialize(context)
            }
            OplogPayload::SerializedInline { bytes, .. } => {
                context.write_u8(0);
                bytes.serialize(context)
            }
            OplogPayload::External {
                payload_id,
                md5_hash,
                ..
            } => {
                context.write_u8(1);
                payload_id.serialize(context)?;
                md5_hash.serialize(context)
            }
        }
    }
}

impl<T: BinaryCodec + Debug + Clone + PartialEq> BinaryDeserializer for OplogPayload<T> {
    fn deserialize(context: &mut DeserializationContext<'_>) -> desert_rust::Result<Self> {
        let tag = context.read_u8()?;
        match tag {
            0 => {
                let bytes = Vec::<u8>::deserialize(context)?;
                Ok(Self::SerializedInline {
                    bytes,
                    cached: None,
                })
            }
            1 => {
                let payload_id = PayloadId::deserialize(context)?;
                let md5_hash = Vec::<u8>::deserialize(context)?;
                Ok(Self::External {
                    payload_id,
                    md5_hash,
                    cached: None,
                })
            }
            other => Err(desert_rust::Error::DeserializationFailure(format!(
                "Invalid tag for OplogPayload: {other}"
            ))),
        }
    }
}

/// Untyped version of OplogPayload
pub enum RawOplogPayload {
    SerializedInline(Vec<u8>),
    External {
        payload_id: PayloadId,
        md5_hash: Vec<u8>,
    },
}

impl RawOplogPayload {
    pub fn into_payload<T: BinaryCodec + Debug + Clone + PartialEq>(
        self,
    ) -> Result<OplogPayload<T>, String> {
        match self {
            RawOplogPayload::SerializedInline(bytes) => Ok(OplogPayload::SerializedInline {
                bytes,
                cached: None,
            }),
            RawOplogPayload::External {
                payload_id,
                md5_hash,
            } => Ok(OplogPayload::External {
                payload_id,
                md5_hash,
                cached: None,
            }),
        }
    }

    pub fn into_payload_with_cache<T: BinaryCodec + Debug + Clone + PartialEq>(
        self,
        cached: Arc<T>,
    ) -> Result<OplogPayload<T>, String> {
        match self {
            RawOplogPayload::SerializedInline(bytes) => Ok(OplogPayload::SerializedInline {
                bytes,
                cached: Some(cached),
            }),
            RawOplogPayload::External {
                payload_id,
                md5_hash,
            } => Ok(OplogPayload::External {
                payload_id,
                md5_hash,
                cached: Some(cached),
            }),
        }
    }
}

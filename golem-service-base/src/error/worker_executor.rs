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
use golem_api_grpc::proto::golem;
use golem_common::SafeDisplay;
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::deployment::DeploymentRevision;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::error::ApiErrorDetails;
use golem_common::model::oplog::{AgentError, ReplayDivergence};
use golem_common::model::quota::ResourceName;
use golem_common::model::{
    AgentId, BackgroundFailure, InterruptKind, OplogIndex, PromiseId, ShardId, Timestamp,
};
use prost::Message;
use std::collections::HashSet;
use std::error::Error;
use std::fmt::{Display, Formatter};
use tonic::Status;

#[derive(Debug, Clone, PartialEq, Eq, Hash, BinaryCodec)]
#[desert(evolution())]
pub enum WorkerExecutorError {
    InvalidRequest {
        details: String,
    },
    AgentAlreadyExists {
        agent_id: AgentId,
    },
    CreateIdempotencyKeyConflict {
        agent_id: AgentId,
    },
    /// The agent at the ID that a key derives has another key. The request did not act on it.
    AgentKeyCollision {
        agent_id: AgentId,
        requested_key: String,
    },
    AgentNotFound {
        agent_id: AgentId,
    },
    NotAnAgent {
        agent_id: AgentId,
    },
    AgentCreationFailed {
        agent_id: AgentId,
        details: String,
    },
    FailedToResumeAgent {
        agent_id: AgentId,
        reason: Box<WorkerExecutorError>,
    },
    ComponentNotFound {
        component_id: ComponentId,
    },
    ComponentDownloadFailed {
        component_id: ComponentId,
        component_revision: ComponentRevision,
        reason: String,
    },
    ComponentParseFailed {
        component_id: ComponentId,
        component_revision: ComponentRevision,
        reason: String,
    },
    GetCurrentVersionOfComponentFailed {
        component_id: ComponentId,
        reason: String,
    },
    PromiseNotFound {
        promise_id: PromiseId,
    },
    PromiseDropped {
        promise_id: PromiseId,
    },
    PromiseAlreadyCompleted {
        promise_id: PromiseId,
    },
    Interrupted {
        kind: InterruptKind,
    },
    ParamTypeMismatch {
        details: String,
    },
    NoValueInMessage,
    ValueMismatch {
        details: String,
    },
    UnexpectedOplogEntry {
        divergence: Box<ReplayDivergence>,
    },
    /// The golem runtime encountered an error while exeucting the user error. Difference to ComponentTrapped is that the user component did not directly error here.
    Runtime {
        details: String,
    },
    /// Durable recovery data was temporarily unavailable. The worker must discard the current
    /// runtime and reconstruct the same invocation without consuming its semantic retry budget.
    RecoveryRequired {
        details: String,
        retry_from: Option<OplogIndex>,
    },
    InvalidShardId {
        shard_id: ShardId,
        shard_ids: Vec<ShardId>,
    },
    InvalidAccount,
    /// The worker failed with a TrapType::Error in a previous attempt
    PreviousInvocationFailed {
        error: AgentError,
        stderr: String,
    },
    PreviousInvocationExited,
    Unknown {
        details: String,
    },
    ShardingNotReady,
    FileSystemError {
        path: String,
        reason: String,
    },
    /// The worker failed with a TrapType::Error
    InvocationFailed {
        error: AgentError,
        stderr: String,
    },
    /// A read-only agent method attempted to perform a write side effect. This is the
    /// `WorkerExecutorError` counterpart of `GolemSpecificWasmTrap::WorkerReadOnlyViolation`
    /// — `Durability::new` produces it for every `Write*` durable function type when the
    /// worker is in read-only invocation strictness mode, and `TrapType::from_error`
    /// converts it back into an `AgentError::ReadOnlyViolation`.
    ReadOnlyViolation {
        method: String,
        host_function: String,
    },
    PermissionDenied {
        details: String,
    },
    /// A write to the agent's oplog was refused by the storage because the shard epoch this
    /// executor asserted is behind the one recorded for the oplog: another executor owns the
    /// shard now. Typed so the invocation loop can stop the agent cleanly instead of treating
    /// it as a runtime failure to retry; crosses the wire as `ShardingNotReady`, which the
    /// worker service already answers by refreshing its routing table and retrying.
    OplogFenced {
        agent_id: AgentId,
        expected_epoch: u64,
        actual_epoch: Option<u64>,
    },
    /// The component service did not answer: a transport error or an error of the service
    /// itself. A later request can succeed.
    ComponentServiceUnavailable {
        component_id: ComponentId,
        component_revision: Option<ComponentRevision>,
        reason: String,
    },
    /// The component service refused the request. The same request gets the same answer.
    ComponentServiceRefused {
        component_id: ComponentId,
        component_revision: Option<ComponentRevision>,
        kind: ComponentServiceRefusal,
        reason: String,
    },
    /// The agent's oplog failed, or a read reached below its retained start: the oplog does not
    /// give the entries that a replay, a recovery or a read needs. The operation that reads fails.
    /// When that operation is the start or the replay of the agent, the agent fails and does not
    /// run, and its oplog is left as it is. The failure tells why.
    OplogFailed {
        agent_id: AgentId,
        failure: OplogFailure,
    },
    /// An oplog read refuses its cursor, because the cursor did not come from a page of this
    /// read. The caller starts again without a cursor.
    StaleCursor {
        agent_id: AgentId,
        next_oplog_index: OplogIndex,
        reason: StaleCursorReason,
    },
    /// The invocation was cancelled before it started (pending or scheduled). Its outcome is
    /// `cancelled`; reusing its key returns this again and never runs it.
    InvocationCancelled,
    /// The agent is a never-live sandbox fork. It runs only to replay its history for a pending
    /// automatic update, so it refuses new work and the reads that need a running instance:
    /// wallet reads, and file reads and listings in `Live` mode. Other file reads and listings
    /// give its filesystem snapshot.
    AgentNeverLive {
        agent_id: AgentId,
    },
    /// A never-live agent reached a host call or a native operation that would execute now and
    /// can reach a peer. The boundary names the host function or the native operation. It is
    /// raised as a trap and fails the update as not replayable.
    NeverLiveEffectRefused {
        boundary: String,
    },
    /// The target agent has as many due pending invocations as its pending bound allows. The
    /// request was not accepted; the caller may retry it after `retry_after_seconds`.
    PendingBoundFull {
        agent_id: AgentId,
        retry_after_seconds: u64,
    },
    /// The call would wait for an invocation of its target that the call itself descends from,
    /// so it would never run. The request was not accepted, or was ended before it started.
    ReentrantCall {
        details: String,
    },
    /// A revert of the target agent removed the reservation of the dispatched awaited call. The
    /// request was not accepted; the caller may reserve and dispatch it again.
    AwaitedRpcReservationLost {
        agent_id: AgentId,
    },
    /// A tool invocation named the deployment revision that it expects, and admission selected
    /// the tool from another deployment revision. Nothing was accepted.
    DeploymentRevisionMismatch {
        expected: DeploymentRevision,
        actual: DeploymentRevision,
    },
    /// A tool invocation refused provisioned files, and the tool that admission selected, or a
    /// middleware in its chain, provisions files. Nothing was accepted.
    ToolProvisionsFiles {
        tool_name: String,
    },
}

/// Why the oplog of an agent failed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, BinaryCodec)]
#[desert(evolution())]
pub enum OplogFailure {
    /// A source of the oplog failed or gave corrupt data, or an archive layer did not store its
    /// entries. Crosses the wire as `RuntimeError` with the text of the error.
    Failed { details: String },
    /// The read reaches below the retained start of the oplog, where the oplog gives no entries.
    /// Crosses the wire as `OplogExpired`.
    Expired { retained_start: OplogIndex },
}

/// Why an oplog read refuses a cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, BinaryCodec)]
#[desert(evolution())]
pub enum StaleCursorReason {
    /// The cursor points past the last entry of the oplog. A page hands out a cursor only while
    /// the oplog has entries after it, and the oplog only grows, so the cursor did not come from
    /// a page of this oplog: the agent was deleted and created again since, or the cursor was
    /// made up.
    PastEnd { last_oplog_index: OplogIndex },
    /// The cursor came from the pages of another query: a search of another query, a search for
    /// a read without a query, or a read without a query for a search. Or it came from the pages
    /// of another incarnation of the agent, which was deleted and created again under the same ID.
    QueryMismatch,
}

/// Why the component service refused a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, BinaryCodec)]
#[desert(evolution())]
pub enum ComponentServiceRefusal {
    Unauthorized,
    CouldNotAuthenticate,
    BadRequest,
    LimitExceeded,
    /// The component service has no binary for the revision.
    MissingBinary,
    Other,
}

impl Display for ComponentServiceRefusal {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unauthorized => "unauthorized",
            Self::CouldNotAuthenticate => "could not authenticate",
            Self::BadRequest => "bad request",
            Self::LimitExceeded => "limit exceeded",
            Self::MissingBinary => "missing binary",
            Self::Other => "other",
        })
    }
}

impl From<ComponentServiceRefusal> for golem::worker::v1::ComponentServiceRefusal {
    fn from(value: ComponentServiceRefusal) -> Self {
        match value {
            ComponentServiceRefusal::Unauthorized => Self::Unauthorized,
            ComponentServiceRefusal::CouldNotAuthenticate => Self::CouldNotAuthenticate,
            ComponentServiceRefusal::BadRequest => Self::BadRequest,
            ComponentServiceRefusal::LimitExceeded => Self::LimitExceeded,
            ComponentServiceRefusal::MissingBinary => Self::MissingBinary,
            ComponentServiceRefusal::Other => Self::Other,
        }
    }
}

/// A refusal without a kind decodes as `Other`.
impl From<golem::worker::v1::ComponentServiceRefusal> for ComponentServiceRefusal {
    fn from(value: golem::worker::v1::ComponentServiceRefusal) -> Self {
        match value {
            golem::worker::v1::ComponentServiceRefusal::Unspecified => Self::Other,
            golem::worker::v1::ComponentServiceRefusal::Unauthorized => Self::Unauthorized,
            golem::worker::v1::ComponentServiceRefusal::CouldNotAuthenticate => {
                Self::CouldNotAuthenticate
            }
            golem::worker::v1::ComponentServiceRefusal::BadRequest => Self::BadRequest,
            golem::worker::v1::ComponentServiceRefusal::LimitExceeded => Self::LimitExceeded,
            golem::worker::v1::ComponentServiceRefusal::MissingBinary => Self::MissingBinary,
            golem::worker::v1::ComponentServiceRefusal::Other => Self::Other,
        }
    }
}

/// The component and revision of a component service error, as `id` or `id#revision`.
struct ComponentRef<'a>(&'a ComponentId, Option<&'a ComponentRevision>);

impl Display for ComponentRef<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self.1 {
            Some(revision) => write!(f, "{}#{revision}", self.0),
            None => write!(f, "{}", self.0),
        }
    }
}

impl WorkerExecutorError {
    /// Whether this error is a refusal of a never-live agent: a refused peer effect, or the end
    /// of its replay where a live continuation would begin.
    pub fn is_never_live_refusal(&self) -> bool {
        matches!(
            self,
            Self::NeverLiveEffectRefused { .. }
                | Self::Interrupted {
                    kind: InterruptKind::NeverLive
                }
        )
    }

    pub fn failed_to_resume_worker(agent_id: AgentId, reason: WorkerExecutorError) -> Self {
        Self::FailedToResumeAgent {
            agent_id,
            reason: Box::new(reason),
        }
    }

    pub fn worker_creation_failed(agent_id: AgentId, details: impl Into<String>) -> Self {
        Self::AgentCreationFailed {
            agent_id,
            details: details.into(),
        }
    }

    pub fn worker_not_found(agent_id: AgentId) -> Self {
        Self::AgentNotFound { agent_id }
    }

    pub fn worker_already_exists(agent_id: AgentId) -> Self {
        Self::AgentAlreadyExists { agent_id }
    }

    pub fn component_download_failed(
        component_id: ComponentId,
        component_revision: ComponentRevision,
        reason: impl Into<String>,
    ) -> Self {
        Self::ComponentDownloadFailed {
            component_id,
            component_revision,
            reason: reason.into(),
        }
    }

    pub fn invalid_request(details: impl Into<String>) -> Self {
        Self::InvalidRequest {
            details: details.into(),
        }
    }

    pub fn permission_denied(details: impl Into<String>) -> Self {
        Self::PermissionDenied {
            details: details.into(),
        }
    }

    pub fn reentrant_call(agent_id: &AgentId) -> Self {
        Self::ReentrantCall {
            details: format!(
                "the call to agent {agent_id} would wait for an invocation it descends from"
            ),
        }
    }

    pub fn oplog_fenced(agent_id: AgentId, expected_epoch: u64, actual_epoch: Option<u64>) -> Self {
        Self::OplogFenced {
            agent_id,
            expected_epoch,
            actual_epoch,
        }
    }

    pub fn invalid_shard_id(shard_id: ShardId, shard_ids: HashSet<ShardId>) -> Self {
        Self::InvalidShardId {
            shard_id,
            shard_ids: shard_ids.into_iter().collect(),
        }
    }

    pub fn runtime(details: impl Into<String>) -> Self {
        Self::Runtime {
            details: details.into(),
        }
    }

    pub fn recovery_required(details: impl Into<String>) -> Self {
        Self::RecoveryRequired {
            details: details.into(),
            retry_from: None,
        }
    }

    pub fn recovery_required_from(details: impl Into<String>, retry_from: OplogIndex) -> Self {
        Self::RecoveryRequired {
            details: details.into(),
            retry_from: Some(retry_from),
        }
    }

    pub fn oplog_failed(agent_id: AgentId, details: impl Into<String>) -> Self {
        Self::OplogFailed {
            agent_id,
            failure: OplogFailure::Failed {
                details: details.into(),
            },
        }
    }

    pub fn oplog_expired(agent_id: AgentId, retained_start: OplogIndex) -> Self {
        Self::OplogFailed {
            agent_id,
            failure: OplogFailure::Expired { retained_start },
        }
    }

    /// A replay divergence at `oplog_index` between two steps that only a text describes.
    pub fn unexpected_oplog_entry(
        oplog_index: OplogIndex,
        expected: impl Into<String>,
        got: impl Into<String>,
    ) -> Self {
        Self::replay_divergence(ReplayDivergence::described(oplog_index, expected, got))
    }

    pub fn replay_divergence(divergence: ReplayDivergence) -> Self {
        Self::UnexpectedOplogEntry {
            divergence: Box::new(divergence),
        }
    }

    pub fn unknown(details: impl Into<String>) -> Self {
        Self::Unknown {
            details: details.into(),
        }
    }
}

impl Display for WorkerExecutorError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRequest { details } => {
                write!(f, "Invalid request: {details}")
            }
            Self::AgentAlreadyExists { agent_id } => {
                write!(f, "Worker already exists: {agent_id}")
            }
            Self::CreateIdempotencyKeyConflict { agent_id } => {
                write!(
                    f,
                    "Create idempotency key conflicts with the stored request for {agent_id}"
                )
            }
            Self::AgentKeyCollision {
                agent_id,
                requested_key,
            } => {
                write!(
                    f,
                    "Agent {agent_id} has another key than the requested {requested_key}"
                )
            }
            Self::AgentNotFound { agent_id } => {
                write!(f, "Worker not found: {agent_id}")
            }
            Self::NotAnAgent { agent_id } => write!(f, "Not an agent: {agent_id}"),
            Self::AgentCreationFailed { agent_id, details } => {
                write!(f, "Failed to create worker: {agent_id}: {details}")
            }
            Self::FailedToResumeAgent { agent_id, reason } => {
                write!(f, "Failed to resume worker: {agent_id}: {reason}")
            }
            Self::ComponentNotFound { component_id } => {
                write!(f, "Component for id {component_id} not found")
            }
            Self::ComponentDownloadFailed {
                component_id,
                component_revision,
                reason,
            } => {
                write!(
                    f,
                    "Failed to download component: {component_id}#{component_revision}: {reason}"
                )
            }
            Self::ComponentParseFailed {
                component_id,
                component_revision,
                reason,
            } => {
                write!(
                    f,
                    "Failed to parse downloaded component: {component_id}#{component_revision}: {reason}"
                )
            }
            Self::GetCurrentVersionOfComponentFailed {
                component_id,
                reason,
            } => {
                write!(
                    f,
                    "Failed to get current version of component {component_id}: {reason}"
                )
            }
            Self::PromiseNotFound { promise_id } => {
                write!(f, "Promise not found: {promise_id}")
            }
            Self::PromiseDropped { promise_id } => {
                write!(f, "Promise dropped: {promise_id}")
            }
            Self::PromiseAlreadyCompleted { promise_id } => {
                write!(f, "Promise already completed: {promise_id}")
            }
            Self::Interrupted { kind } => {
                write!(f, "{kind}")
            }
            Self::ParamTypeMismatch { details } => {
                write!(f, "Parameter type mismatch: {details}")
            }
            Self::NoValueInMessage => {
                write!(f, "No value in message")
            }
            Self::ValueMismatch { details } => {
                write!(f, "Value mismatch: {details}")
            }
            Self::UnexpectedOplogEntry { divergence } => {
                write!(f, "{divergence}")
            }
            Self::Runtime { details } => {
                write!(f, "Runtime error: {details}")
            }
            Self::RecoveryRequired { details, .. } => {
                write!(f, "Runtime reconstruction required: {details}")
            }
            Self::InvalidShardId {
                shard_id,
                shard_ids,
            } => {
                write!(f, "{shard_id} is not in shards {shard_ids:?}")
            }
            Self::InvalidAccount => {
                write!(f, "Invalid account")
            }
            Self::PreviousInvocationFailed { error, stderr } => {
                write!(f, "Previous invocation failed: {}", error.to_string(stderr))
            }
            Self::PreviousInvocationExited => {
                write!(f, "The previously invoked function exited")
            }
            Self::Unknown { details } => {
                write!(f, "Unknown error: {details}")
            }
            Self::ShardingNotReady => {
                write!(f, "Sharding not ready")
            }
            Self::FileSystemError { path, reason } => {
                write!(
                    f,
                    "Failed to access file in worker filesystem {path}: {reason}"
                )
            }
            Self::InvocationFailed { error, stderr } => {
                write!(f, "Component trapped: {}", error.to_string(stderr))
            }
            Self::ReadOnlyViolation {
                method,
                host_function,
            } => {
                write!(
                    f,
                    "Read-only agent method '{method}' attempted side effect via '{host_function}'"
                )
            }
            Self::PermissionDenied { details } => {
                write!(f, "Permission denied: {details}")
            }
            Self::OplogFenced {
                agent_id,
                expected_epoch,
                actual_epoch,
            } => match actual_epoch {
                Some(actual) => write!(
                    f,
                    "Oplog write for {agent_id} fenced: this executor asserted shard epoch \
                     {expected_epoch}, the stored epoch is {actual}"
                ),
                None => write!(
                    f,
                    "Oplog write for {agent_id} fenced: this executor asserted shard epoch \
                     {expected_epoch}, but no epoch is stored for the oplog"
                ),
            },
            Self::ComponentServiceUnavailable {
                component_id,
                component_revision,
                reason,
            } => write!(
                f,
                "The component service is unavailable for {}: {reason}",
                ComponentRef(component_id, component_revision.as_ref())
            ),
            Self::ComponentServiceRefused {
                component_id,
                component_revision,
                kind,
                reason,
            } => write!(
                f,
                "The component service refused {} ({kind}): {reason}",
                ComponentRef(component_id, component_revision.as_ref())
            ),
            Self::OplogFailed {
                agent_id,
                failure: OplogFailure::Failed { details },
            } => write!(f, "The oplog of {agent_id} failed: {details}"),
            Self::OplogFailed {
                agent_id,
                failure: OplogFailure::Expired { retained_start },
            } => write!(
                f,
                "The oplog of {agent_id} expired: it starts at index {retained_start}"
            ),
            Self::StaleCursor {
                agent_id,
                next_oplog_index,
                reason: StaleCursorReason::PastEnd { last_oplog_index },
            } => write!(
                f,
                "Stale oplog cursor: it points to index {next_oplog_index}, but the oplog of \
                 {agent_id} ends at index {last_oplog_index}"
            ),
            Self::StaleCursor {
                agent_id,
                next_oplog_index,
                reason: StaleCursorReason::QueryMismatch,
            } => write!(
                f,
                "Stale oplog cursor: the cursor to index {next_oplog_index} of the oplog of \
                 {agent_id} comes from the pages of another query or of another incarnation \
                 of the agent"
            ),
            Self::InvocationCancelled => write!(f, "Invocation was cancelled"),
            Self::AgentNeverLive { agent_id } => write!(
                f,
                "Agent {agent_id} is a never-live sandbox fork. It does not accept invocations, \
                 and its wallet and its live files cannot be read; a file read or a listing gives \
                 the files of its filesystem snapshot."
            ),
            Self::NeverLiveEffectRefused { boundary } => write!(
                f,
                "A never-live agent cannot execute {boundary}: replaying its history needs an \
                 effect on a peer"
            ),
            Self::PendingBoundFull {
                agent_id,
                retry_after_seconds,
            } => write!(
                f,
                "Agent {agent_id} has too many pending invocations; retry after \
                 {retry_after_seconds} seconds"
            ),
            Self::ReentrantCall { details } => write!(f, "Reentrant call: {details}"),
            Self::AwaitedRpcReservationLost { agent_id } => write!(
                f,
                "Agent {agent_id} has no reservation for the dispatched awaited call"
            ),
            Self::DeploymentRevisionMismatch { expected, actual } => write!(
                f,
                "The tool invocation expects deployment revision {expected}, but the tool is \
                 selected from deployment revision {actual}"
            ),
            Self::ToolProvisionsFiles { tool_name } => write!(
                f,
                "The tool invocation refuses provisioned files, but tool '{tool_name}' or a \
                 middleware in its chain provisions files"
            ),
        }
    }
}

impl SafeDisplay for WorkerExecutorError {
    fn to_safe_string(&self) -> String {
        self.to_string()
    }
}

impl Error for WorkerExecutorError {
    fn description(&self) -> &str {
        match self {
            Self::InvalidRequest { .. } => "Invalid request",
            Self::AgentAlreadyExists { .. } => "Worker already exists",
            Self::CreateIdempotencyKeyConflict { .. } => "Create idempotency key conflict",
            Self::AgentKeyCollision { .. } => "Agent key collision",
            Self::AgentNotFound { .. } => "Worker not found",
            Self::NotAnAgent { .. } => "Not an agent",
            Self::AgentCreationFailed { .. } => "Failed to create worker",
            Self::FailedToResumeAgent { .. } => "Failed to resume worker",
            Self::ComponentNotFound { .. } => "Component not found",
            Self::ComponentDownloadFailed { .. } => "Failed to download component",
            Self::ComponentParseFailed { .. } => "Failed to parse downloaded component",
            Self::GetCurrentVersionOfComponentFailed { .. } => {
                "Failed to get current version of component"
            }
            Self::PromiseNotFound { .. } => "Promise not found",
            Self::PromiseDropped { .. } => "Promise dropped",
            Self::PromiseAlreadyCompleted { .. } => "Promise already completed",
            Self::Interrupted { .. } => "Interrupted",
            Self::ParamTypeMismatch { .. } => "Parameter type mismatch",
            Self::NoValueInMessage => "No value in message",
            Self::ValueMismatch { .. } => "Value mismatch",
            Self::UnexpectedOplogEntry { .. } => "Unexpected oplog entry",
            Self::InvalidShardId { .. } => "Invalid shard",
            Self::InvalidAccount => "Invalid account",
            Self::Runtime { .. } => "Runtime error",
            Self::RecoveryRequired { .. } => "Runtime reconstruction required",
            Self::InvocationFailed { .. } => "The invoked function failed",
            Self::PreviousInvocationFailed { .. } => "The previously invoked function failed",
            Self::PreviousInvocationExited => "The previously invoked function exited",
            Self::Unknown { .. } => "Unknown error",
            Self::ShardingNotReady => "Sharding not ready",
            Self::FileSystemError { .. } => "File system error",
            Self::ReadOnlyViolation { .. } => "Read-only agent method attempted a side effect",
            Self::PermissionDenied { .. } => "Permission denied",
            Self::OplogFenced { .. } => "Oplog write fenced: the shard has a new owner",
            Self::ComponentServiceUnavailable { .. } => "Component service unavailable",
            Self::ComponentServiceRefused { .. } => "Component service refused the request",
            Self::OplogFailed { .. } => "Oplog failed",
            Self::StaleCursor { .. } => "Stale oplog cursor",
            Self::InvocationCancelled => "Invocation cancelled",
            Self::AgentNeverLive { .. } => "Agent is a never-live sandbox fork",
            Self::NeverLiveEffectRefused { .. } => "A never-live agent refused a peer effect",
            Self::PendingBoundFull { .. } => "Too many pending invocations",
            Self::ReentrantCall { .. } => "Reentrant call",
            Self::AwaitedRpcReservationLost { .. } => "Awaited call lost its reservation",
            Self::DeploymentRevisionMismatch { .. } => "Deployment revision mismatch",
            Self::ToolProvisionsFiles { .. } => "Tool provisions files",
        }
    }
}

impl ApiErrorDetails for WorkerExecutorError {
    fn trace_error_kind(&self) -> &'static str {
        match self {
            Self::InvalidRequest { .. } => "InvalidRequest",
            Self::AgentAlreadyExists { .. } => "AgentAlreadyExists",
            Self::CreateIdempotencyKeyConflict { .. } => "CreateIdempotencyKeyConflict",
            Self::AgentKeyCollision { .. } => "AgentKeyCollision",
            Self::AgentNotFound { .. } => "AgentNotFound",
            Self::NotAnAgent { .. } => "NotAnAgent",
            Self::AgentCreationFailed { .. } => "AgentCreationFailed",
            Self::FailedToResumeAgent { .. } => "FailedToResumeAgent",
            Self::ComponentNotFound { .. } => "ComponentNotFound",
            Self::ComponentDownloadFailed { .. } => "ComponentDownloadFailed",
            Self::ComponentParseFailed { .. } => "ComponentParseFailed",
            Self::GetCurrentVersionOfComponentFailed { .. } => "GetCurrentVersionOfComponentFailed",
            Self::PromiseNotFound { .. } => "PromiseNotFound",
            Self::PromiseDropped { .. } => "PromiseDropped",
            Self::PromiseAlreadyCompleted { .. } => "PromiseAlreadyCompleted",
            Self::Interrupted { .. } => "Interrupted",
            Self::ParamTypeMismatch { .. } => "ParamTypeMismatch",
            Self::NoValueInMessage => "NoValueInMessage",
            Self::ValueMismatch { .. } => "ValueMismatch",
            Self::UnexpectedOplogEntry { .. } => "UnexpectedOplogEntry",
            Self::InvalidShardId { .. } => "InvalidShardId",
            Self::InvalidAccount => "InvalidAccount",
            Self::Runtime { .. } => "Runtime",
            Self::RecoveryRequired { .. } => "RecoveryRequired",
            Self::InvocationFailed { .. } => "InvocationFailed",
            Self::PreviousInvocationFailed { .. } => "PreviousInvocationFailed",
            Self::PreviousInvocationExited => "PreviousInvocationExited",
            Self::Unknown { .. } => "Unknown",
            Self::ShardingNotReady => "ShardingNotReady",
            Self::FileSystemError { .. } => "FileSystemError",
            Self::ReadOnlyViolation { .. } => "ReadOnlyViolation",
            Self::PermissionDenied { .. } => "PermissionDenied",
            Self::OplogFenced { .. } => "OplogFenced",
            Self::ComponentServiceUnavailable { .. } => "ComponentServiceUnavailable",
            Self::ComponentServiceRefused { .. } => "ComponentServiceRefused",
            Self::OplogFailed { .. } => "OplogFailed",
            Self::StaleCursor { .. } => "StaleCursor",
            Self::InvocationCancelled => "InvocationCancelled",
            Self::AgentNeverLive { .. } => "AgentNeverLive",
            Self::NeverLiveEffectRefused { .. } => "NeverLiveEffectRefused",
            Self::PendingBoundFull { .. } => "PendingBoundFull",
            Self::ReentrantCall { .. } => "ReentrantCall",
            Self::AwaitedRpcReservationLost { .. } => "AwaitedRpcReservationLost",
            Self::DeploymentRevisionMismatch { .. } => "DeploymentRevisionMismatch",
            Self::ToolProvisionsFiles { .. } => "ToolProvisionsFiles",
        }
    }

    fn is_expected(&self) -> bool {
        match self {
            Self::AgentAlreadyExists { .. }
            | Self::CreateIdempotencyKeyConflict { .. }
            | Self::AgentKeyCollision { .. }
            | Self::AgentNotFound { .. }
            | Self::NotAnAgent { .. }
            | Self::PromiseNotFound { .. }
            | Self::PromiseDropped { .. }
            | Self::PromiseAlreadyCompleted { .. }
            | Self::Interrupted { .. }
            | Self::InvalidShardId { .. }
            | Self::OplogFenced { .. }
            | Self::StaleCursor { .. }
            | Self::InvocationCancelled
            | Self::AgentNeverLive { .. }
            | Self::PendingBoundFull { .. }
            | Self::ReentrantCall { .. }
            | Self::AwaitedRpcReservationLost { .. }
            | Self::DeploymentRevisionMismatch { .. }
            | Self::ToolProvisionsFiles { .. }
            | Self::ComponentNotFound { .. } => true,
            Self::InvalidRequest { .. }
            | Self::AgentCreationFailed { .. }
            | Self::FailedToResumeAgent { .. }
            | Self::ComponentDownloadFailed { .. }
            | Self::ComponentServiceUnavailable { .. }
            | Self::ComponentServiceRefused { .. }
            | Self::ComponentParseFailed { .. }
            | Self::GetCurrentVersionOfComponentFailed { .. }
            | Self::ParamTypeMismatch { .. }
            | Self::NoValueInMessage
            | Self::ValueMismatch { .. }
            | Self::UnexpectedOplogEntry { .. }
            | Self::InvalidAccount
            | Self::Runtime { .. }
            | Self::RecoveryRequired { .. }
            | Self::InvocationFailed { .. }
            | Self::PreviousInvocationFailed { .. }
            | Self::PreviousInvocationExited
            | Self::Unknown { .. }
            | Self::ShardingNotReady
            | Self::FileSystemError { .. }
            | Self::ReadOnlyViolation { .. }
            | Self::PermissionDenied { .. }
            | Self::NeverLiveEffectRefused { .. }
            | Self::OplogFailed { .. } => false,
        }
    }

    fn take_cause(&mut self) -> Option<anyhow::Error> {
        None
    }
}

impl From<InterruptKind> for WorkerExecutorError {
    fn from(kind: InterruptKind) -> Self {
        Self::Interrupted { kind }
    }
}

impl From<anyhow::Error> for WorkerExecutorError {
    fn from(error: anyhow::Error) -> Self {
        if let Some(kind) = error.root_cause().downcast_ref::<InterruptKind>() {
            return Self::Interrupted { kind: *kind };
        }
        // Preserve the original `WorkerExecutorError` if it survives in the
        // error chain so callers like `TrapType::from_error` can still
        // classify replay-corruption variants (`UnexpectedOplogEntry`, ...)
        // as non-retriable instead of collapsing everything to a generic
        // `Runtime` message.
        //
        // We have to look in two places: anyhow can hold the original error
        // directly (when it was constructed via `anyhow::Error::new(we)`), or
        // — when we round-trip through `wasmtime::Error` — anyhow holds a
        // `Box<dyn StdError + Send + Sync>` whose concrete content is the
        // original `WorkerExecutorError`. The latter happens because
        // `From<wasmtime::Error> for anyhow::Error` uses
        // `anyhow::Error::from_boxed`, which erases the inner TypeId from
        // anyhow's vtable but keeps the original value inside the box.
        if let Some(we) = error.downcast_ref::<WorkerExecutorError>() {
            return we.clone();
        }
        if let Some(boxed) =
            error.downcast_ref::<Box<dyn std::error::Error + Send + Sync + 'static>>()
            && let Some(we) = boxed.downcast_ref::<WorkerExecutorError>()
        {
            return we.clone();
        }
        Self::runtime(format!("{error:#?}"))
    }
}

impl From<std::io::Error> for WorkerExecutorError {
    fn from(value: std::io::Error) -> Self {
        Self::Unknown {
            details: format!("{value}"),
        }
    }
}

impl From<WorkerExecutorError> for Status {
    fn from(value: WorkerExecutorError) -> Self {
        match value {
            error @ (WorkerExecutorError::PreviousInvocationFailed { .. }
            | WorkerExecutorError::NotAnAgent { .. }
            | WorkerExecutorError::CreateIdempotencyKeyConflict { .. }
            | WorkerExecutorError::InvocationCancelled
            | WorkerExecutorError::PendingBoundFull { .. }
            | WorkerExecutorError::ReentrantCall { .. }
            | WorkerExecutorError::AwaitedRpcReservationLost { .. }
            | WorkerExecutorError::AgentKeyCollision { .. }
            | WorkerExecutorError::AgentNeverLive { .. }
            | WorkerExecutorError::NeverLiveEffectRefused { .. }
            | WorkerExecutorError::DeploymentRevisionMismatch { .. }
            | WorkerExecutorError::ToolProvisionsFiles { .. }
            | WorkerExecutorError::AgentAlreadyExists { .. }) => {
                let code = match error {
                    WorkerExecutorError::AgentAlreadyExists { .. } => tonic::Code::AlreadyExists,
                    WorkerExecutorError::PendingBoundFull { .. } => tonic::Code::ResourceExhausted,
                    _ => tonic::Code::FailedPrecondition,
                };
                let message = error.to_string();
                let details = golem::worker::v1::WorkerExecutionError::from(error).encode_to_vec();
                Self::with_details(code, message, details.into())
            }
            error @ (WorkerExecutorError::StaleCursor { .. }
            | WorkerExecutorError::OplogFailed {
                failure: OplogFailure::Expired { .. },
                ..
            }) => {
                let message = error.to_string();
                let details = golem::worker::v1::WorkerExecutionError::from(error).encode_to_vec();
                Self::with_details(tonic::Code::InvalidArgument, message, details.into())
            }
            WorkerExecutorError::InvalidRequest { details } => Self::invalid_argument(details),
            WorkerExecutorError::PromiseNotFound { promise_id } => {
                Self::not_found(format!("Promise not found: {promise_id}"))
            }
            WorkerExecutorError::AgentNotFound { agent_id } => {
                Self::not_found(format!("Worker not found: {agent_id}"))
            }
            WorkerExecutorError::ParamTypeMismatch { details } => {
                Self::invalid_argument(format!("Parameter type mismatch: {details}"))
            }
            WorkerExecutorError::NoValueInMessage => {
                Self::invalid_argument("No value in message".to_string())
            }
            WorkerExecutorError::ValueMismatch { details } => {
                Self::invalid_argument(format!("Value mismatch: {details}"))
            }
            WorkerExecutorError::Unknown { details } => Self::unknown(details),
            WorkerExecutorError::PermissionDenied { details } => Self::permission_denied(details),
            _ => Self::internal(format!("{value}")),
        }
    }
}

impl WorkerExecutorError {
    pub fn from_status_details(status: &Status) -> Option<Self> {
        golem::worker::v1::WorkerExecutionError::decode(status.details())
            .ok()?
            .try_into()
            .ok()
    }
}

/// A background failure is reported as the error that a fresh invocation of the failed agent gets.
impl From<BackgroundFailure> for WorkerExecutorError {
    fn from(value: BackgroundFailure) -> Self {
        match value {
            BackgroundFailure::Trapped { error, stderr } => {
                WorkerExecutorError::PreviousInvocationFailed { error, stderr }
            }
            BackgroundFailure::Exited => WorkerExecutorError::PreviousInvocationExited,
        }
    }
}

impl TryFrom<WorkerExecutorError> for BackgroundFailure {
    type Error = WorkerExecutorError;

    fn try_from(value: WorkerExecutorError) -> Result<Self, Self::Error> {
        match value {
            WorkerExecutorError::PreviousInvocationFailed { error, stderr } => {
                Ok(BackgroundFailure::Trapped { error, stderr })
            }
            WorkerExecutorError::PreviousInvocationExited => Ok(BackgroundFailure::Exited),
            other => Err(other),
        }
    }
}

impl From<WorkerExecutorError> for golem::worker::v1::WorkerExecutionError {
    fn from(value: WorkerExecutorError) -> Self {
        match value {
            WorkerExecutorError::InvalidRequest { details } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::InvalidRequest(
                        golem::worker::v1::InvalidRequest { details },
                    ),
                ),
            },
            WorkerExecutorError::AgentAlreadyExists { agent_id } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::AgentAlreadyExists(
                        golem::worker::v1::AgentAlreadyExists {
                            agent_id: Some(agent_id.into()),
                        },
                    ),
                ),
            },
            WorkerExecutorError::CreateIdempotencyKeyConflict { agent_id } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::CreateIdempotencyKeyConflict(
                        golem::worker::v1::CreateIdempotencyKeyConflict {
                            agent_id: Some(agent_id.into()),
                        },
                    ),
                ),
            },
            WorkerExecutorError::NotAnAgent { agent_id } => Self {
                error: Some(golem::worker::v1::worker_execution_error::Error::NotAnAgent(
                    golem::worker::v1::NotAnAgent { agent_id: Some(agent_id.into()) },
                )),
            },
            WorkerExecutorError::AgentKeyCollision {
                agent_id,
                requested_key,
            } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::AgentKeyCollision(
                        golem::worker::v1::AgentKeyCollision {
                            agent_id: Some(agent_id.into()),
                            requested_key,
                        },
                    ),
                ),
            },
            WorkerExecutorError::AgentNotFound { agent_id } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::AgentNotFound(
                        golem::worker::v1::AgentNotFound {
                            agent_id: Some(agent_id.into()),
                        },
                    ),
                ),
            },
            WorkerExecutorError::AgentCreationFailed { agent_id, details } => Self {
                    error: Some(
                        golem::worker::v1::worker_execution_error::Error::AgentCreationFailed(
                            golem::worker::v1::AgentCreationFailed {
                                agent_id: Some(agent_id.into()),
                                details,
                            },
                        ),
                    ),
                },
            WorkerExecutorError::FailedToResumeAgent { agent_id, reason } =>
                Self {
                    error: Some(
                        golem::worker::v1::worker_execution_error::Error::FailedToResumeAgent(
                            Box::new(golem::worker::v1::FailedToResumeAgent {
                                agent_id: Some(agent_id.into()),
                                reason: Some(Box::new((*reason).clone().into())),
                            }),
                        ),
                    ),
                },
            WorkerExecutorError::ComponentNotFound {
                component_id,
            } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::ComponentNotFound(
                        golem::worker::v1::ComponentNotFound {
                            component_id: Some(component_id.into()),
                        },
                    ),
                ),
            },
            WorkerExecutorError::ComponentDownloadFailed {
                component_id,
                component_revision,
                reason,
            } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::ComponentDownloadFailed(
                        golem::worker::v1::ComponentDownloadFailed {
                            component_id: Some(component_id.into()),
                            component_revision: component_revision.into(),
                            reason,
                        },
                    ),
                ),
            },
            WorkerExecutorError::ComponentParseFailed {
                component_id,
                component_revision,
                reason,
            } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::ComponentParseFailed(
                        golem::worker::v1::ComponentParseFailed {
                            component_id: Some(component_id.into()),
                            component_revision: component_revision.into(),
                            reason,
                        },
                    ),
                ),
            },
            WorkerExecutorError::GetCurrentVersionOfComponentFailed {
                component_id,
                reason,
            } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::GetCurrentVersionOfComponentFailed(
                        golem::worker::v1::GetCurrentVersionOfComponentFailed {
                            component_id: Some(component_id.into()),
                            reason,
                        },
                    ),
                ),
            },
            WorkerExecutorError::PromiseNotFound { promise_id } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::PromiseNotFound(
                        golem::worker::v1::PromiseNotFound {
                            promise_id: Some(promise_id.into()),
                        },
                    ),
                ),
            },
            WorkerExecutorError::PromiseDropped { promise_id } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::PromiseDropped(
                        golem::worker::v1::PromiseDropped {
                            promise_id: Some(promise_id.into()),
                        },
                    ),
                ),
            },
            WorkerExecutorError::PromiseAlreadyCompleted { promise_id } => Self {
                    error: Some(
                        golem::worker::v1::worker_execution_error::Error::PromiseAlreadyCompleted(
                            golem::worker::v1::PromiseAlreadyCompleted {
                                promise_id: Some(promise_id.into()),
                            },
                        ),
                    ),
                },
            WorkerExecutorError::Interrupted { kind } => Self {
                error: Some(golem::worker::v1::worker_execution_error::Error::Interrupted(
                    golem::worker::v1::Interrupted {
                        recover_immediately: kind == InterruptKind::Restart,
                    },
                )),
            },
            WorkerExecutorError::ParamTypeMismatch { details } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::ParamTypeMismatch(
                        golem::worker::v1::ParamTypeMismatch { details },
                    ),
                ),
            },
            WorkerExecutorError::NoValueInMessage => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::NoValueInMessage(
                        golem::worker::v1::NoValueInMessage {},
                    ),
                ),
            },
            WorkerExecutorError::ValueMismatch { details } => Self {
                error: Some(golem::worker::v1::worker_execution_error::Error::ValueMismatch(
                    golem::worker::v1::ValueMismatch { details },
                )),
            },
            WorkerExecutorError::UnexpectedOplogEntry { divergence } => {
                let divergence = divergence.into_proto_keeping_structure();
                Self {
                    error: Some(
                        golem::worker::v1::worker_execution_error::Error::UnexpectedOplogEntry(
                            golem::worker::v1::UnexpectedOplogEntry {
                                divergence: Some(divergence),
                            },
                        ),
                    ),
                }
            }
            WorkerExecutorError::Runtime { details } => Self {
                error: Some(golem::worker::v1::worker_execution_error::Error::RuntimeError(
                    golem::worker::v1::RuntimeError { details },
                )),
            },
            WorkerExecutorError::RecoveryRequired { details, .. } => Self {
                error: Some(golem::worker::v1::worker_execution_error::Error::RuntimeError(
                    golem::worker::v1::RuntimeError { details },
                )),
            },
            WorkerExecutorError::InvalidShardId {
                shard_id,
                shard_ids,
            } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::InvalidShardId(
                        golem::worker::v1::InvalidShardId {
                            shard_id: Some(shard_id.into()),
                            shard_ids: shard_ids
                                .into_iter()
                                .map(|shard_id| shard_id.into())
                                .collect(),
                        },
                    ),
                ),
            },
            WorkerExecutorError::InvalidAccount => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::InvalidAccount(
                        golem::worker::v1::InvalidAccount {},
                    ),
                ),
            },
            WorkerExecutorError::PreviousInvocationFailed { error, stderr } => Self {
                error: Some(golem::worker::v1::worker_execution_error::Error::PreviousInvocationFailed(
                    golem::worker::v1::PreviousInvocationFailed {
                        error: Some(error.into()),
                        stderr
                    }
                ))
            },
            WorkerExecutorError::PreviousInvocationExited => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::PreviousInvocationExited(
                        golem::worker::v1::PreviousInvocationExited {},
                    ),
                ),
            },
            WorkerExecutorError::Unknown { details } => Self {
                error: Some(golem::worker::v1::worker_execution_error::Error::Unknown(
                    golem::worker::v1::UnknownError { details },
                )),
            },
            WorkerExecutorError::ShardingNotReady => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::ShardingNotReady(
                        golem::worker::v1::ShardingNotReady {},
                    ),
                ),
            },
            WorkerExecutorError::FileSystemError { path, reason } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::FileSystemError(
                        golem::worker::v1::FileSystemError { path, reason },
                    ),
                ),
            },
            WorkerExecutorError::InvocationFailed { error, stderr } => Self {
                error: Some(golem::worker::v1::worker_execution_error::Error::InvocationFailed(
                    golem::worker::v1::InvocationFailed {
                        error: Some(error.into()),
                        stderr
                    }
                ))
            },
            // `ReadOnlyViolation` is an in-process marker that `Durability::new` uses
            // to signal a read-only host trap; it is recovered from the anyhow chain by
            // `TrapType::from_error` before reaching gRPC, so we fall back to the generic
            // `RuntimeError` envelope here for completeness.
            WorkerExecutorError::ReadOnlyViolation {
                method,
                host_function,
            } => Self {
                error: Some(golem::worker::v1::worker_execution_error::Error::RuntimeError(
                    golem::worker::v1::RuntimeError {
                        details: format!(
                            "Read-only agent method '{method}' attempted side effect via '{host_function}'"
                        ),
                    },
                )),
            },
            WorkerExecutorError::OplogFailed {
                agent_id,
                failure: OplogFailure::Expired { retained_start },
            } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::OplogExpired(
                        golem::worker::v1::OplogExpired {
                            agent_id: Some(agent_id.into()),
                            retained_start: retained_start.into(),
                        },
                    ),
                ),
            },
            failed @ WorkerExecutorError::OplogFailed { .. } => Self {
                error: Some(golem::worker::v1::worker_execution_error::Error::RuntimeError(
                    golem::worker::v1::RuntimeError {
                        details: failed.to_string(),
                    },
                )),
            },
            WorkerExecutorError::PermissionDenied { details } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::PermissionDenied(
                        golem::worker::v1::PermissionDenied { details },
                    ),
                ),
            },
            WorkerExecutorError::InvocationCancelled => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::InvocationCancelled(
                        golem::worker::v1::InvocationCancelled {},
                    ),
                ),
            },
            WorkerExecutorError::PendingBoundFull {
                agent_id,
                retry_after_seconds,
            } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::PendingBoundFull(
                        golem::worker::v1::PendingBoundFull {
                            agent_id: Some(agent_id.into()),
                            retry_after_seconds,
                        },
                    ),
                ),
            },
            WorkerExecutorError::AwaitedRpcReservationLost { agent_id } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::AwaitedRpcReservationLost(
                        golem::worker::v1::AwaitedRpcReservationLost {
                            agent_id: Some(agent_id.into()),
                        },
                    ),
                ),
            },
            WorkerExecutorError::ReentrantCall { details } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::ReentrantCall(
                        golem::worker::v1::ReentrantCall { details },
                    ),
                ),
            },
            // The client cannot act on the epochs; what it can do is what it does for a lapsed
            // lease - refresh its routing table and retry on the owner. A fence can land in the
            // middle of an invocation, and the retry is still one invocation, not a second: the
            // worker service sends it under the same idempotency key, the new owner finds the key
            // in the oplog it took over if the invocation got that far, and answers from it.
            WorkerExecutorError::OplogFenced { .. } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::ShardingNotReady(
                        golem::worker::v1::ShardingNotReady {},
                    ),
                ),
            },
            WorkerExecutorError::ComponentServiceUnavailable {
                component_id,
                component_revision,
                reason,
            } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::ComponentServiceUnavailable(
                        golem::worker::v1::ComponentServiceUnavailable {
                            component_id: Some(component_id.into()),
                            component_revision: component_revision.map(Into::into),
                            reason,
                        },
                    ),
                ),
            },
            WorkerExecutorError::ComponentServiceRefused {
                component_id,
                component_revision,
                kind,
                reason,
            } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::ComponentServiceRefused(
                        golem::worker::v1::ComponentServiceRefused {
                            component_id: Some(component_id.into()),
                            component_revision: component_revision.map(Into::into),
                            kind: golem::worker::v1::ComponentServiceRefusal::from(kind) as i32,
                            reason,
                        },
                    ),
                ),
            },
            WorkerExecutorError::StaleCursor {
                agent_id,
                next_oplog_index,
                reason,
            } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::StaleCursor(
                        golem::worker::v1::StaleCursor {
                            agent_id: Some(agent_id.into()),
                            next_oplog_index: next_oplog_index.into(),
                            reason: Some(match reason {
                                StaleCursorReason::PastEnd { last_oplog_index } => {
                                    golem::worker::v1::stale_cursor::Reason::PastEnd(
                                        golem::worker::v1::StaleCursorPastEnd {
                                            last_oplog_index: last_oplog_index.into(),
                                        },
                                    )
                                }
                                StaleCursorReason::QueryMismatch => {
                                    golem::worker::v1::stale_cursor::Reason::QueryMismatch(
                                        golem::worker::v1::StaleCursorQueryMismatch {},
                                    )
                                }
                            }),
                        },
                    ),
                ),
            },
            WorkerExecutorError::AgentNeverLive { agent_id } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::AgentNeverLive(
                        golem::worker::v1::AgentNeverLive {
                            agent_id: Some(agent_id.into()),
                        },
                    ),
                ),
            },
            WorkerExecutorError::NeverLiveEffectRefused { boundary } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::NeverLiveEffectRefused(
                        golem::worker::v1::NeverLiveEffectRefused { boundary },
                    ),
                ),
            },
            WorkerExecutorError::DeploymentRevisionMismatch { expected, actual } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::DeploymentRevisionMismatch(
                        golem::worker::v1::DeploymentRevisionMismatch {
                            expected: expected.get(),
                            actual: actual.get(),
                        },
                    ),
                ),
            },
            WorkerExecutorError::ToolProvisionsFiles { tool_name } => Self {
                error: Some(
                    golem::worker::v1::worker_execution_error::Error::ToolProvisionsFiles(
                        golem::worker::v1::ToolProvisionsFiles { tool_name },
                    ),
                ),
            },
        }
    }
}

impl TryFrom<golem::worker::v1::WorkerExecutionError> for WorkerExecutorError {
    type Error = String;

    fn try_from(value: golem::worker::v1::WorkerExecutionError) -> Result<Self, Self::Error> {
        match value.error {
            None => Err("Unknown error".to_string()),
            Some(golem::worker::v1::worker_execution_error::Error::InvalidRequest(
                invalid_request,
            )) => Ok(Self::InvalidRequest {
                details: invalid_request.details,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::AgentAlreadyExists(
                worker_already_exists,
            )) => Ok(Self::AgentAlreadyExists {
                agent_id: worker_already_exists
                    .agent_id
                    .ok_or("Missing agent_id")?
                    .try_into()?,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::CreateIdempotencyKeyConflict(
                conflict,
            )) => Ok(Self::CreateIdempotencyKeyConflict {
                agent_id: conflict.agent_id.ok_or("Missing agent_id")?.try_into()?,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::NotAnAgent(error)) => Ok(Self::NotAnAgent {
                agent_id: error.agent_id.ok_or("Missing agent_id")?.try_into()?,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::AgentKeyCollision(
                collision,
            )) => Ok(Self::AgentKeyCollision {
                agent_id: collision.agent_id.ok_or("Missing agent_id")?.try_into()?,
                requested_key: collision.requested_key,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::AgentNotFound(
                worker_not_found,
            )) => Ok(Self::AgentNotFound {
                agent_id: worker_not_found
                    .agent_id
                    .ok_or("Missing agent_id")?
                    .try_into()?,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::AgentCreationFailed(
                worker_creation_failed,
            )) => Ok(Self::AgentCreationFailed {
                agent_id: worker_creation_failed
                    .agent_id
                    .ok_or("Missing agent_id")?
                    .try_into()?,
                details: worker_creation_failed.details,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::FailedToResumeAgent(
                failed_to_resume_worker,
            )) => Ok(Self::FailedToResumeAgent {
                agent_id: failed_to_resume_worker
                    .agent_id
                    .ok_or("Missing agent_id")?
                    .try_into()?,
                reason: Box::new(
                    (*failed_to_resume_worker.reason.ok_or("Missing reason")?).try_into()?,
                ),
            }),
            Some(golem::worker::v1::worker_execution_error::Error::ComponentNotFound(
                component_not_found,
            )) => Ok(Self::ComponentNotFound {
                component_id: component_not_found
                    .component_id
                    .ok_or("Missing component_id")?
                    .try_into()?
            }),
            Some(golem::worker::v1::worker_execution_error::Error::ComponentDownloadFailed(
                component_download_failed,
            )) => Ok(Self::ComponentDownloadFailed {
                component_id: component_download_failed
                    .component_id
                    .ok_or("Missing component_id")?
                    .try_into()?,
                component_revision: component_download_failed.component_revision.try_into()?,
                reason: component_download_failed.reason,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::ComponentServiceUnavailable(
                unavailable,
            )) => Ok(Self::ComponentServiceUnavailable {
                component_id: unavailable
                    .component_id
                    .ok_or("Missing component_id")?
                    .try_into()?,
                component_revision: unavailable
                    .component_revision
                    .map(TryInto::try_into)
                    .transpose()?,
                reason: unavailable.reason,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::ComponentServiceRefused(
                refused,
            )) => Ok(Self::ComponentServiceRefused {
                component_id: refused
                    .component_id
                    .ok_or("Missing component_id")?
                    .try_into()?,
                component_revision: refused
                    .component_revision
                    .map(TryInto::try_into)
                    .transpose()?,
                kind: golem::worker::v1::ComponentServiceRefusal::try_from(refused.kind)
                    .map_err(|error| error.to_string())?
                    .into(),
                reason: refused.reason,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::ComponentParseFailed(
                component_parse_failed,
            )) => Ok(Self::ComponentParseFailed {
                component_id: component_parse_failed
                    .component_id
                    .ok_or("Missing component_id")?
                    .try_into()?,
                component_revision: component_parse_failed.component_revision.try_into()?,
                reason: component_parse_failed.reason,
            }),
            Some(
                golem::worker::v1::worker_execution_error::Error::GetCurrentVersionOfComponentFailed(
                    get_current_version_of_component_failed,
                ),
            ) => Ok(Self::GetCurrentVersionOfComponentFailed {
                component_id: get_current_version_of_component_failed
                    .component_id
                    .ok_or("Missing component_id")?
                    .try_into()?,
                reason: get_current_version_of_component_failed.reason,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::PromiseNotFound(
                promise_not_found,
            )) => Ok(Self::PromiseNotFound {
                promise_id: promise_not_found
                    .promise_id
                    .ok_or("Missing promise_id")?
                    .try_into()?,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::PromiseDropped(
                promise_dropped,
            )) => Ok(Self::PromiseDropped {
                promise_id: promise_dropped
                    .promise_id
                    .ok_or("Missing promise_id")?
                    .try_into()?,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::PromiseAlreadyCompleted(
                promise_already_completed,
            )) => Ok(Self::PromiseAlreadyCompleted {
                promise_id: promise_already_completed
                    .promise_id
                    .ok_or("Missing promise_id")?
                    .try_into()?,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::Interrupted(interrupted)) => {
                Ok(Self::Interrupted {
                    kind: if interrupted.recover_immediately {
                        InterruptKind::Restart
                    } else {
                        InterruptKind::Interrupt(Timestamp::now_utc())
                    },
                })
            }
            Some(golem::worker::v1::worker_execution_error::Error::ParamTypeMismatch(_)) => {
                Ok(Self::ParamTypeMismatch {
                    details: "".to_string(),
                })
            }
            Some(golem::worker::v1::worker_execution_error::Error::NoValueInMessage(_)) => {
                Ok(Self::NoValueInMessage)
            }
            Some(golem::worker::v1::worker_execution_error::Error::ValueMismatch(
                value_mismatch,
            )) => Ok(Self::ValueMismatch {
                details: value_mismatch.details,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::UnexpectedOplogEntry(
                unexpected_oplog_entry,
            )) => Ok(Self::replay_divergence(
                unexpected_oplog_entry
                    .divergence
                    .ok_or("Missing field: divergence")?
                    .try_into()?,
            )),
            Some(golem::worker::v1::worker_execution_error::Error::InvalidShardId(
                invalid_shard_id,
            )) => Ok(Self::InvalidShardId {
                shard_id: invalid_shard_id.shard_id.ok_or("Missing shard_id")?.into(),
                shard_ids: invalid_shard_id
                    .shard_ids
                    .into_iter()
                    .map(|id| id.into())
                    .collect(),
            }),
            Some(golem::worker::v1::worker_execution_error::Error::InvalidAccount(_)) => {
                Ok(Self::InvalidAccount)
            }
            Some(golem::worker::v1::worker_execution_error::Error::RuntimeError(runtime_error)) => {
                Ok(Self::Runtime {
                    details: runtime_error.details,
                })
            }
            Some(golem::worker::v1::worker_execution_error::Error::PreviousInvocationFailed(
                inner,
            )) => Ok(Self::PreviousInvocationFailed {
                error: inner.error.ok_or("no trap_cause field")?.try_into()?,
                stderr: inner.stderr,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::PreviousInvocationExited(_)) => {
                Ok(Self::PreviousInvocationExited)
            }
            Some(golem::worker::v1::worker_execution_error::Error::Unknown(unknown_error)) => {
                Ok(Self::Unknown {
                    details: unknown_error.details,
                })
            }
            Some(golem::worker::v1::worker_execution_error::Error::ShardingNotReady(_)) => {
                Ok(Self::ShardingNotReady)
            }
            Some(golem::worker::v1::worker_execution_error::Error::FileSystemError(
                file_system_error,
            )) => Ok(Self::FileSystemError {
                path: file_system_error.path,
                reason: file_system_error.reason,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::InvocationFailed(inner)) => {
                Ok(Self::InvocationFailed {
                    error: inner.error.ok_or("no trap_cause field")?.try_into()?,
                    stderr: inner.stderr,
                })
            }
            Some(golem::worker::v1::worker_execution_error::Error::PermissionDenied(error)) => {
                Ok(Self::PermissionDenied {
                    details: error.details,
                })
            }
            Some(golem::worker::v1::worker_execution_error::Error::OplogExpired(error)) => {
                Ok(Self::OplogFailed {
                    agent_id: error.agent_id.ok_or("Missing agent_id")?.try_into()?,
                    failure: OplogFailure::Expired {
                        retained_start: OplogIndex::from_u64(error.retained_start),
                    },
                })
            }
            Some(golem::worker::v1::worker_execution_error::Error::StaleCursor(error)) => {
                Ok(Self::StaleCursor {
                    agent_id: error.agent_id.ok_or("Missing agent_id")?.try_into()?,
                    next_oplog_index: OplogIndex::from_u64(error.next_oplog_index),
                    reason: match error.reason.ok_or("Missing reason")? {
                        golem::worker::v1::stale_cursor::Reason::PastEnd(past_end) => {
                            StaleCursorReason::PastEnd {
                                last_oplog_index: OplogIndex::from_u64(past_end.last_oplog_index),
                            }
                        }
                        golem::worker::v1::stale_cursor::Reason::QueryMismatch(_) => {
                            StaleCursorReason::QueryMismatch
                        }
                    },
                })
            }
            Some(golem::worker::v1::worker_execution_error::Error::InvocationCancelled(_)) => {
                Ok(Self::InvocationCancelled)
            }
            Some(golem::worker::v1::worker_execution_error::Error::AgentNeverLive(error)) => {
                Ok(Self::AgentNeverLive {
                    agent_id: error.agent_id.ok_or("Missing agent_id")?.try_into()?,
                })
            }
            Some(golem::worker::v1::worker_execution_error::Error::NeverLiveEffectRefused(
                error,
            )) => Ok(Self::NeverLiveEffectRefused {
                boundary: error.boundary,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::PendingBoundFull(error)) => {
                Ok(Self::PendingBoundFull {
                    agent_id: error
                        .agent_id
                        .ok_or("Missing agent_id")?
                        .try_into()?,
                    retry_after_seconds: error.retry_after_seconds,
                })
            }
            Some(
                golem::worker::v1::worker_execution_error::Error::AwaitedRpcReservationLost(error),
            ) => Ok(Self::AwaitedRpcReservationLost {
                agent_id: error.agent_id.ok_or("Missing agent_id")?.try_into()?,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::ReentrantCall(error)) => {
                Ok(Self::ReentrantCall {
                    details: error.details,
                })
            }
            Some(golem::worker::v1::worker_execution_error::Error::DeploymentRevisionMismatch(
                error,
            )) => Ok(Self::DeploymentRevisionMismatch {
                expected: DeploymentRevision::try_from(error.expected)?,
                actual: DeploymentRevision::try_from(error.actual)?,
            }),
            Some(golem::worker::v1::worker_execution_error::Error::ToolProvisionsFiles(error)) => {
                Ok(Self::ToolProvisionsFiles {
                    tool_name: error.tool_name,
                })
            }
        }
    }
}

#[derive(Debug, Clone, PartialOrd, PartialEq, Eq, Hash)]
pub enum GolemSpecificWasmTrap {
    WorkerOutOfMemory,
    WorkerExceededMemoryLimit,
    WorkerExceededTableLimit,
    WorkerExceededHttpCallLimit,
    WorkerExceededRpcCallLimit,
    WorkerMonthlyHttpCallBudgetExhausted,
    WorkerMonthlyRpcCallBudgetExhausted,
    AgentTerminatedByQuota {
        environment_id: EnvironmentId,
        resource_name: ResourceName,
    },
    AgentThrottledByQuota {
        environment_id: EnvironmentId,
        resource_name: ResourceName,
        timestamp: Timestamp,
        retry_at: Option<jiff::Timestamp>,
    },
    /// A read-only agent method attempted to perform a side effect (outgoing HTTP or RPC)
    /// while the worker context's invocation strictness mode was set to `ReadOnly`.
    WorkerReadOnlyViolation {
        method: String,
        host_function: String,
    },
}

impl Display for GolemSpecificWasmTrap {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WorkerOutOfMemory => write!(f, "Worker cannot acquire more memory"),
            Self::WorkerExceededMemoryLimit => write!(f, "Worker exceeded plan memory limits"),
            Self::WorkerExceededTableLimit => {
                write!(f, "Worker exceeded plan function table limits")
            }
            Self::WorkerExceededHttpCallLimit => {
                write!(f, "Worker exceeded per-invocation HTTP call limit")
            }
            Self::WorkerExceededRpcCallLimit => {
                write!(f, "Worker exceeded per-invocation RPC call limit")
            }
            Self::WorkerMonthlyHttpCallBudgetExhausted => {
                write!(f, "Worker exhausted monthly HTTP call budget")
            }
            Self::WorkerMonthlyRpcCallBudgetExhausted => {
                write!(f, "Worker exhausted monthly RPC call budget")
            }
            Self::AgentTerminatedByQuota {
                environment_id,
                resource_name,
            } => {
                write!(
                    f,
                    "Agent was stopped by quota {environment_id}/{resource_name} with terminate enforcement action"
                )
            }
            Self::AgentThrottledByQuota {
                environment_id,
                resource_name,
                ..
            } => {
                write!(
                    f,
                    "Agent was throttled by quota {environment_id}/{resource_name} with throttle enforcement action"
                )
            }
            Self::WorkerReadOnlyViolation {
                method,
                host_function,
            } => {
                write!(
                    f,
                    "Read-only agent method '{method}' attempted side effect via '{host_function}'"
                )
            }
        }
    }
}

impl Error for GolemSpecificWasmTrap {}

#[cfg(feature = "worker-executor")]
mod service {
    use super::WorkerExecutorError;

    impl From<WorkerExecutorError> for wasmtime_wasi::p2::StreamError {
        fn from(value: WorkerExecutorError) -> Self {
            // Preserve the original `WorkerExecutorError` in the anyhow chain so
            // `TrapType::from_error` can still recognise variants like
            // `ReadOnlyViolation` after a stream-path round trip. `wasmtime::Error::new`
            // (effectively `anyhow::Error::new`) keeps the typed error reachable via
            // `root_cause().downcast_ref::<WorkerExecutorError>()`, whereas
            // `wasmtime::Error::msg(value.to_string())` would discard the type.
            Self::Trap(wasmtime::Error::new(value))
        }
    }

    impl From<WorkerExecutorError> for wasmtime_wasi::p2::SocketError {
        fn from(value: WorkerExecutorError) -> Self {
            Self::trap(value)
        }
    }
}

#[cfg(test)]
mod read_only_violation_trap_tests {
    use super::*;
    use test_r::test;

    #[test]
    fn worker_failures_round_trip_through_grpc_status_details() {
        for expected in [
            WorkerExecutorError::PreviousInvocationFailed {
                error: AgentError::Unknown("guest failure".to_string()),
                stderr: "guest stderr".to_string(),
            },
            WorkerExecutorError::CreateIdempotencyKeyConflict {
                agent_id: golem_common::model::AgentId::from_parts(7, 1),
            },
            WorkerExecutorError::AgentKeyCollision {
                agent_id: golem_common::model::AgentId::from_parts(7, 3),
                requested_key: "Cart(\"a\")".to_string(),
            },
            WorkerExecutorError::InvocationCancelled,
            WorkerExecutorError::AgentNeverLive {
                agent_id: golem_common::model::AgentId::from_parts(7, 4),
            },
            WorkerExecutorError::NeverLiveEffectRefused {
                boundary: "golem::rpc::wasm-rpc::invoke-and-await".to_string(),
            },
            WorkerExecutorError::reentrant_call(&golem_common::model::AgentId::from_parts(7, 4)),
            WorkerExecutorError::DeploymentRevisionMismatch {
                expected: DeploymentRevision::new(3).unwrap(),
                actual: DeploymentRevision::new(4).unwrap(),
            },
            WorkerExecutorError::ToolProvisionsFiles {
                tool_name: "reader".to_string(),
            },
        ] {
            let status: Status = expected.clone().into();
            assert_eq!(status.code(), tonic::Code::FailedPrecondition);
            assert_eq!(
                WorkerExecutorError::from_status_details(&status),
                Some(expected)
            );
        }
        let expected = WorkerExecutorError::PendingBoundFull {
            agent_id: golem_common::model::AgentId::from_parts(7, 5),
            retry_after_seconds: 3,
        };
        let status: Status = expected.clone().into();
        assert_eq!(status.code(), tonic::Code::ResourceExhausted);
        assert_eq!(
            WorkerExecutorError::from_status_details(&status),
            Some(expected)
        );
        let expected = WorkerExecutorError::worker_already_exists(
            golem_common::model::AgentId::from_parts(7, 2),
        );
        let status: Status = expected.clone().into();
        assert_eq!(status.code(), tonic::Code::AlreadyExists);
        assert_eq!(
            WorkerExecutorError::from_status_details(&status),
            Some(expected)
        );
        assert!(
            WorkerExecutorError::from_status_details(&Status::internal("plain error")).is_none()
        );
    }

    #[test]
    fn a_stale_cursor_keeps_its_reason_and_indices_through_grpc() {
        for reason in [
            StaleCursorReason::PastEnd {
                last_oplog_index: OplogIndex::from_u64(17),
            },
            StaleCursorReason::QueryMismatch,
        ] {
            let expected = WorkerExecutorError::StaleCursor {
                agent_id: AgentId::from_parts(7, 3),
                next_oplog_index: OplogIndex::from_u64(42),
                reason,
            };

            let status: Status = expected.clone().into();

            assert_eq!(status.code(), tonic::Code::InvalidArgument);
            assert_eq!(
                WorkerExecutorError::from_status_details(&status),
                Some(expected.clone())
            );
            assert_eq!(
                WorkerExecutorError::try_from(golem::worker::v1::WorkerExecutionError::from(
                    expected.clone()
                )),
                Ok(expected)
            );
        }
    }

    #[path = "retention/tests.rs"]
    mod retention;

    #[test]
    fn trap_display_includes_method_and_host_function() {
        let trap = GolemSpecificWasmTrap::WorkerReadOnlyViolation {
            method: "lookup".to_string(),
            host_function: "http::outgoing_handler::handle".to_string(),
        };

        let rendered = trap.to_string();

        assert!(
            rendered.contains("lookup"),
            "expected method name in display, got: {rendered}"
        );
        assert!(
            rendered.contains("http::outgoing_handler::handle"),
            "expected host function in display, got: {rendered}"
        );
    }
}

#[cfg(test)]
mod component_service_refusal_tests {
    use super::*;
    use test_r::test;

    fn refused(kind: ComponentServiceRefusal) -> WorkerExecutorError {
        WorkerExecutorError::ComponentServiceRefused {
            component_id: ComponentId(uuid::Uuid::nil()),
            component_revision: None,
            kind,
            reason: "refused".to_string(),
        }
    }

    /// Every kind of a refusal keeps its kind through the gRPC message, and a message without a
    /// kind decodes as `Other`.
    #[test]
    fn a_refusal_keeps_its_kind_through_grpc_and_no_kind_is_other() {
        let kinds = [
            ComponentServiceRefusal::Unauthorized,
            ComponentServiceRefusal::CouldNotAuthenticate,
            ComponentServiceRefusal::BadRequest,
            ComponentServiceRefusal::LimitExceeded,
            ComponentServiceRefusal::MissingBinary,
            ComponentServiceRefusal::Other,
        ];
        let round_trips = kinds.map(|kind| {
            WorkerExecutorError::try_from(golem::worker::v1::WorkerExecutionError::from(refused(
                kind,
            )))
        });
        let mut without_kind = golem::worker::v1::WorkerExecutionError::from(refused(
            ComponentServiceRefusal::Unauthorized,
        ));
        if let Some(golem::worker::v1::worker_execution_error::Error::ComponentServiceRefused(
            refused,
        )) = without_kind.error.as_mut()
        {
            refused.kind = 0;
        }

        assert_eq!(round_trips, kinds.map(|kind| Ok(refused(kind))));
        assert_eq!(
            WorkerExecutorError::try_from(without_kind),
            Ok(refused(ComponentServiceRefusal::Other))
        );
    }
}

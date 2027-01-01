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

pub mod attachment;
pub mod multipart;
mod oplog_macro;
pub(crate) mod public_types;
mod replay_divergence;
pub mod secret;

use crate::base_model::agent::{AgentMode, AgentTypeName, OwnerKind};
use crate::base_model::caller::PublicCaller;
use crate::base_model::component::ComponentRevision;
#[cfg(feature = "full")]
use crate::base_model::durable_stream::{
    StreamItemsRecord, StreamRegisteredRecord, StreamSessionRecord, StreamTerminalRecord,
};
use crate::base_model::environment::EnvironmentId;
use crate::base_model::regions::OplogRegion;
use crate::base_model::webhook::{PendingInvocationRemovalReason, WebhookKind, WebhookOptions};
use crate::base_model::{
    AgentFingerprint, AgentId, InvocationId, OplogIndex, Timestamp, TransactionId,
};
#[cfg(feature = "full")]
use crate::base_model::{InvocationAncestors, InvocationCreationRecord};
use crate::model::account::AccountId;
#[cfg(feature = "full")]
use crate::model::card::{CardHolder, InvocationWalletPin, StoredCard};
use crate::model::card::{CardId, PublicCardHolder, PublicInvocationWalletPin};
use crate::oplog_entry;
use crate::schema::{SchemaGraph, TypedSchemaValue};
pub use public_types::*;
pub use replay_divergence::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Imports only used by the raw oplog entries - not generated unless the 'full' feature is enabled.
#[cfg(feature = "full")]
mod raw_imports {
    pub use crate::base_model::caller::Caller;
    pub use crate::base_model::component::PluginInstallationId;
    pub use crate::base_model::invocation_context::TraceId;

    pub use crate::model::entity::EntityCreationRecord;
    pub use crate::model::oplog::{AwaitedRpcRecord, payload};

    pub use crate::model::oplog::raw_types::*;
    pub use crate::model::retry_policy::{NamedRetryPolicy, RetryPolicyState};
    pub use crate::model::{InvocationRequestOperation, StoredAgentInvocationPayload};
    pub use crate::resource_runtime::ResourceTypeId;

    pub use std::collections::HashSet;
}

#[cfg(feature = "full")]
use raw_imports::*;

// Generates two primary types:
// - OplogEntry
//
// binary serializable, the actual representation in the oplog.
// the generated enum type contains constructor functions and helpers (timestamp, is_hint, rounded)
//
// - PublicOplogEntry
//
// the oplog representation presented to users through queries, with enriched information
// with JSON and poem codecs and (hand-written) lucene query matching
//
// The macro's DSL requires the following items for each oplog entry to be specified:
// - hint: false|true
// - raw: fields of the OplogEntry case
// - public: fields of the PublicOplogEntry case
oplog_entry! {
    /// The first entry of every oplog
    Create {
        hint: false
        wit_raw_type: "raw-create-parameters"
        wit_public_type: "create-parameters"
        raw {
            parameters: Box<CreateParameters>
        }
        public {
            agent_id: AgentId,
            agent_type_name: Option<AgentTypeName>,
            owner_kind: OwnerKind,
            agent_mode: AgentMode,
            component_revision: ComponentRevision,
            env: BTreeMap<String, String>,
            created_by: AccountId,
            environment_id: EnvironmentId,
            parent: Option<AgentId>,
            component_size: u64,
            initial_total_linear_memory_size: u64,
            initial_active_plugins: BTreeSet<PluginInstallationDescription>,
            local_agent_config: Vec<PublicTypedAgentConfigEntry>,
            instance_id: Uuid,
            never_live: bool,
            standalone_tool: Option<PublicStandaloneToolInvocation>
        }
    },
    /// Marks the start of a durable host call (or scope such as a batched-write).
    ///
    /// A `Start` is identified by its own `OplogIndex`. It is paired either with a
    /// matching `End` (successful completion) or a matching `Cancelled` (the call was
    /// dropped before completion); both reference this `Start` via `start_index`.
    ///
    /// `parent_start_index` is the `OplogIndex` of the enclosing scope's `Start`, if any.
    /// `observational_owner` is the `Start` index of a custom durable invocation whose physical
    /// call tree is recorded for observability but does not participate in replay. It is absent
    /// for ordinary replayable calls.
    /// `request` is `Some(...)` for real host calls and `None` for scopes that have no
    /// host-level request payload (batched-write, future transaction scopes).
    /// `denial` is the reason the host denied the call before it ran. A denied call never runs
    /// its operation: its `End` holds the denied response, and recovery of a `Start` without a
    /// terminal completes it with that response.
    Start {
        hint: false
        wit_raw_type: "raw-start-parameters"
        wit_public_type: "start-parameters"
        raw {
            parent_start_index: Option<OplogIndex>,
            function_name: payload::host_functions::HostFunctionName,
            invocation_id: Option<DurableInvocationId>,
            observational_owner: Option<OplogIndex>,
            request: Option<payload::OplogPayload<payload::HostRequest>>,
            durable_function_type: DurableFunctionType,
            span_started: Option<Box<SpanStarted>>,
            denial: Option<String>,
            creation_record: Option<Box<EntityCreationRecord>>,
            /// The `ToolResultContract` entry with the schema of the tool result in `request`.
            /// Few entries have one, so the box keeps every entry small.
            tool_contract: Option<Box<OplogIndex>>,
        }
        public {
            parent_start_index: Option<OplogIndex>,
            function_name: String,
            invocation_id: Option<DurableInvocationId>,
            observational_owner: Option<OplogIndex>,
            request: Option<TypedSchemaValue>,
            durable_function_type: PublicDurableFunctionType,
            span_started: Option<PublicSpanStarted>,
            denial: Option<String>,
        }
    },
    /// Marks the successful completion of a durable host call (or scope) started by the
    /// `Start` at `start_index`.
    ///
    /// `response` is `Some(...)` for real host calls and `None` for scopes (batched-write,
    /// future transaction scopes). `forced_commit` requests the oplog to commit immediately
    /// after this entry is appended (currently only used for scope ends that today drive
    /// `CommitLevel::Always`).
    End {
        hint: false
        wit_raw_type: "raw-end-parameters"
        wit_public_type: "end-parameters"
        raw {
            start_index: OplogIndex,
            response: Option<payload::OplogPayload<payload::HostResponse>>,
            forced_commit: bool,
            span_finished: Option<SpanFinished>,
            span_attributes: Option<SpanAttributes>,
            /// The `ToolResultContract` entry with the schema of the tool result in `response`.
            tool_contract: Option<OplogIndex>,
        }
        public {
            start_index: OplogIndex,
            response: Option<TypedSchemaValue>,
            forced_commit: bool,
            span_finished: Option<PublicSpanFinished>,
            span_attributes: Option<PublicSpanAttributes>,
        }
    },
    /// Marks that a durable host call started by the `Start` at `start_index` was
    /// cancelled (e.g. dropped from a `select!`) before producing a final response.
    ///
    /// `partial` optionally carries any partial response captured before cancellation
    /// (e.g. partially read bytes from a stream).
    Cancelled {
        hint: false
        wit_raw_type: "raw-cancelled-parameters"
        wit_public_type: "cancelled-parameters"
        raw {
            start_index: OplogIndex,
            partial: Option<payload::OplogPayload<payload::HostResponse>>,
            span_finished: Option<SpanFinished>,
            awaited_rpc_binding: Option<OplogIndex>,
        }
        public {
            start_index: OplogIndex,
            partial: Option<TypedSchemaValue>,
            span_finished: Option<PublicSpanFinished>,
        }
    },
    /// The agent has been invoked
    #[desert(evolution())]
    AgentInvocationStarted {
        hint: false
        wit_raw_type: "raw-agent-invocation-started-parameters"
        wit_public_type: "agent-invocation-started-parameters"
        raw {
            invocation_id: InvocationId,
            operation: Box<InvocationRequestOperation>,
            payload: payload::OplogPayload<StoredAgentInvocationPayload>,
            trace_id: TraceId,
            trace_states: Vec<String>,
            invocation_context: Vec<SpanData>,
            wallet_pin: Box<InvocationWalletPin>,
            ancestors: Box<InvocationAncestors>,
        }
        public {
            invocation_id: InvocationId,
            invocation: PublicAgentInvocation,
            wallet_pin: PublicInvocationWalletPin,
            ancestors: Vec<PublicAgentAncestors>,
        }
    },
    /// The export of a method whose result type contains streams returned, before its drain ended.
    AgentInvocationReturned {
        hint: true
        wit_raw_type: "raw-agent-invocation-returned-parameters"
        wit_public_type: "agent-invocation-returned-parameters"
        raw {
            invocation_id: InvocationId,
            result: payload::OplogPayload<ReturnedValue>,
            method_name: Option<String>,
            component_revision: ComponentRevision,
        }
        public {
            invocation_id: InvocationId,
            result: TypedSchemaValue,
            method_name: Option<String>,
            component_revision: ComponentRevision,
        }
    },
    /// The agent has completed an invocation
    ///
    /// `awaits_settlement` is set when the result was recorded at the export's return: the
    /// invocation's background work drains after this entry, and `AgentInvocationSettled`
    /// closes the invocation.
    AgentInvocationFinished {
        hint: false
        wit_raw_type: "raw-agent-invocation-finished-parameters"
        wit_public_type: "agent-invocation-finished-parameters"
        raw {
            invocation_id: InvocationId,
            result: FinishedResult,
            method_name: Option<String>,
            consumed_fuel: i64,
            component_revision: ComponentRevision,
            awaits_settlement: bool,
            /// The `ToolResultContract` entry with the schema of the tool result in `result`.
            tool_contract: Option<OplogIndex>,
        }
        public {
            invocation_id: InvocationId,
            result: PublicAgentInvocationResult,
            method_name: Option<String>,
            consumed_fuel: i64,
            component_revision: ComponentRevision,
            /// An `AgentInvocationSettled` entry closes the invocation; when false, this entry
            /// closes it.
            awaits_settlement: bool,
        }
    },
    /// A method returned an error, completing only this invocation.
    ///
    /// `awaits_settlement` is set when the error was recorded at the export's return: the
    /// invocation's background work drains after this entry, and `AgentInvocationSettled`
    /// closes the invocation.
    AgentInvocationFailed {
        hint: false
        wit_raw_type: "raw-agent-invocation-failed-parameters"
        wit_public_type: "agent-invocation-failed-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            invocation_id: InvocationId,
            error: AgentError,
            start_index: OplogIndex,
            awaits_settlement: bool,
        }
        public {
            invocation_id: InvocationId,
            error: String,
            start_index: OplogIndex,
            /// An `AgentInvocationSettled` entry closes the invocation; when false, this entry
            /// closes it, unless an entity body recorded it (entity attribution): such an entry
            /// ends only that entity body.
            awaits_settlement: bool,
        }
    },
    /// The background work of an agent invocation ended after its result was recorded.
    AgentInvocationSettled {
        hint: true
        wit_raw_type: "raw-agent-invocation-settled-parameters"
        wit_public_type: "agent-invocation-settled-parameters"
        raw {
            invocation_id: InvocationId,
            consumed_fuel: i64,
        }
        public {
            invocation_id: InvocationId,
            consumed_fuel: i64,
        }
    },
    /// Worker suspended
    Suspend {
        hint: true
        wit_raw_type: "timestamp"
        wit_public_type: "timestamp"
        raw {}
        public {}
    },
    /// Worker failed
    Error {
        hint: true
        wit_raw_type: "raw-error-parameters"
        wit_public_type: "error-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            kind: OplogErrorKind,
            /// The invocation whose work failed; `None` for a `Recovery` error, and for an `Invocation` error recorded while no invocation runs.
            invocation_id: Option<InvocationId>,
            error: AgentError,
            /// Points to the oplog index where the retry should start from.
            /// When counting the number of retries for a specific error, the error entries are grouped by this index.
            retry_from: OplogIndex,
            /// Optional semantic retry state. When present, this allows exact reconstruction
            /// of semantic retry policies without count-based replay.
            retry_policy_state: Option<RetryPolicyState>,
            /// The wall-clock time the failed host call retries at, for an in-function retry.
            /// Repair of the call's incomplete `Start` waits until this time before it runs again.
            retry_at: Option<Timestamp>,
            /// The `Start` of the host call that waits until `retry_at`. Its terminal ends the
            /// deadline, which then applies to no other call of the same retry point.
            retrying_start_index: Option<OplogIndex>,
        }
        public {
            kind: OplogErrorKind,
            invocation_id: Option<InvocationId>,
            error: String,
            retry_from: OplogIndex,
            retry_policy_state: Option<PublicRetryPolicyState>,
            retry_at: Option<Timestamp>,
            retrying_start_index: Option<OplogIndex>,
        }
    },
    /// A previously failed startup or replay completed successfully.
    RecoverySucceeded {
        hint: true
        wit_raw_type: "timestamp"
        wit_public_type: "timestamp"
        raw {}
        public {}
    },
    /// Indicates that the worker has been interrupted at this point.
    /// Only used to recompute the worker's (cached) status, has no effect on execution.
    Interrupted {
        hint: true
        wit_raw_type: "timestamp"
        wit_public_type: "timestamp"
        raw {}
        public {}
    },
    /// Indicates that the worker has been exited using WASI's exit function.
    Exited {
        hint: true
        wit_raw_type: "timestamp"
        wit_public_type: "timestamp"
        raw {}
        public {}
    },
    /// An invocation request arrived while the worker was busy
    PendingAgentInvocation {
        hint: true
        wit_raw_type: "raw-pending-agent-invocation-parameters"
        wit_public_type: "pending-agent-invocation-parameters"
        raw {
            not_before: Option<Timestamp>,
            invocation_id: InvocationId,
            operation: Box<InvocationRequestOperation>,
            payload: payload::OplogPayload<StoredAgentInvocationPayload>,
            trace_id: TraceId,
            trace_states: Vec<String>,
            invocation_context: Vec<SpanData>,
            ancestors: Box<InvocationAncestors>,
            caller_waits: bool,
            creation_record: Option<Box<InvocationCreationRecord>>,
        }
        public {
            invocation: PublicAgentInvocation,
            not_before: Option<Timestamp>,
            ancestors: Vec<PublicAgentAncestors>,
        }
    },
    /// An update request arrived and will be applied as soon the worker restarts
    ///
    /// For automatic updates worker is expected to immediately get interrupted and restarted after inserting this entry.
    /// For manual updates, this entry is only inserted when the worker is idle, and it is also restarted.
    ///
    /// `requester` is who asked for the update: the caller of the update request. Every
    /// `PendingUpdate` of one update attempt has the same requester. It is never the caller of the
    /// update's snapshot save or load.
    PendingUpdate {
        hint: true
        wit_raw_type: "raw-pending-update-parameters"
        wit_public_type: "pending-update-parameters"
        raw {
            description: UpdateDescription,
            update_attempt_index: Option<OplogIndex>,
            requester: Box<Caller>,
        }
        public {
            target_revision: ComponentRevision,
            description: PublicUpdateDescription,
            update_attempt_index: OplogIndex,
            requester: PublicCaller,
        }
    },
    /// An update was successfully applied
    SuccessfulUpdate {
        hint: true
        wit_raw_type: "raw-successful-update-parameters"
        wit_public_type: "successful-update-parameters"
        raw {
            target_revision: ComponentRevision,
            new_component_size: u64,
            new_total_linear_memory_size: Option<u64>,
            new_active_plugins: HashSet<PluginInstallationId>,
            snapshot_assisted_details: Option<SnapshotAssistedUpdateDetails>,
            /// The bootstrap range of the target revision: the entries of the durable calls that
            /// its core initializer claimed while the update instantiated it, its own block for a
            /// snapshot-based update and the selected record's block for a snapshot-assisted one.
            bootstrap: Option<OplogRegion>,
        }
        public {
            target_revision: ComponentRevision,
            new_component_size: u64,
            new_active_plugins: BTreeSet<PluginInstallationDescription>,
            snapshot_assisted_details: Option<PublicSnapshotAssistedUpdateDetails>,
            bootstrap: Option<OplogRegion>,
        }
    },
    /// An update failed to be applied
    FailedUpdate {
        hint: true
        wit_raw_type: "failed-update-parameters"
        wit_public_type: "failed-update-parameters"
        raw {
            target_revision: ComponentRevision,
            details: Option<String>,
            snapshot_assisted_details: Option<FailedSnapshotAssistedUpdateDetails>,
            update_attempt_index: Option<OplogIndex>,
            snapshot_fault: Option<SnapshotFault>,
            /// Why the update failed.
            failure_class: UpdateFailureClass,
            /// The first divergence from the recorded history, when the replay of the target
            /// diverged at a recorded entry.
            divergence: Option<Box<ReplayDivergence>>,
        }
        public {
            target_revision: ComponentRevision,
            details: Option<String>,
            snapshot_assisted_details: Option<PublicFailedSnapshotAssistedUpdateDetails>,
            update_attempt_index: Option<OplogIndex>,
            failure_class: UpdateFailureClass,
            divergence: Option<Box<ReplayDivergence>>,
        }
    },
    /// Increased allocated linear memory and GC heap capacity
    GrowMemory {
        hint: true
        wit_raw_type: "grow-memory-parameters"
        wit_public_type: "grow-memory-parameters"
        raw {
            delta: u64
        }
        public {
            delta: u64
        }
    },
    /// Replaced the reload requirement with the allocation reconstructed by the primary Store
    MemorySizeReconciled {
        hint: true
        wit_raw_type: "memory-size-reconciled-parameters"
        wit_public_type: "memory-size-reconciled-parameters"
        raw {
            bytes: u64
        }
        public {
            bytes: u64
        }
    },
    /// Created a resource instance
    CreateResource {
        hint: true
        wit_raw_type: "raw-create-resource-parameters"
        wit_public_type: "create-resource-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            id: AgentResourceId,
            resource_type_id: ResourceTypeId,
        }
        public {
            id: AgentResourceId,
            name: String,
            owner: String
        }
    },
    /// Dropped a resource instance
    DropResource {
        hint: true
        wit_raw_type: "raw-drop-resource-parameters"
        wit_public_type: "drop-resource-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            id: AgentResourceId,
            resource_type_id: ResourceTypeId,
        }
        public {
            id: AgentResourceId,
            name: String,
            owner: String
        }
    },
    /// The worker emitted a log message
    Log {
        hint: true
        wit_raw_type: "raw-log-parameters"
        wit_public_type: "log-parameters"
        raw {
            /// The entity `Start` that encloses the writer.
            parent_start_index: Option<OplogIndex>,
            /// The `AgentInvocationStarted` of the agent invocation that wrote the line with no enclosing entity `Start`, as a guest read records it.
            invocation: Option<OplogIndex>,
            level: LogLevel,
            context: String,
            message: String,
            trace_context: Option<LogTraceContext>,
        }
        public {
            invocation_id: Option<InvocationId>,
            level: LogLevel,
            context: String,
            message: String,
            trace_context: Option<LogTraceContext>,
        }
    },
    /// Marks the point where the worker was restarted from clean initial state
    Restart {
        hint: true
        wit_raw_type: "timestamp"
        wit_public_type: "timestamp"
        raw {}
        public {}
    },
    /// Marks that an unfinished durable invocation was admitted to resume. `requester` is who
    /// asked for the start with a management resume; a start that no resume asked for has none.
    Resumed {
        hint: true
        wit_raw_type: "raw-resumed-parameters"
        wit_public_type: "resumed-parameters"
        raw {
            requester: Option<Box<Caller>>,
        }
        public {
            requester: Option<PublicCaller>,
        }
    },
    /// Activates a plugin for the worker. `requester` is who asked for the activation.
    ActivatePlugin {
        hint: true
        wit_raw_type: "raw-activate-plugin-parameters"
        wit_public_type: "activate-plugin-parameters"
        raw {
            installation_id: PluginInstallationId,
            requester: Box<Caller>,
        }
        public {
            plugin: PluginInstallationDescription,
            requester: PublicCaller,
        }
    },
    /// Deactivates a plugin for the worker. `requester` is who asked for the deactivation.
    DeactivatePlugin {
        hint: true
        wit_raw_type: "raw-deactivate-plugin-parameters"
        wit_public_type: "deactivate-plugin-parameters"
        raw {
            installation_id: PluginInstallationId,
            requester: Box<Caller>,
        }
        public {
            plugin: PluginInstallationDescription,
            requester: PublicCaller,
        }
    },
    /// Drops an oplog region after an external revert request. `requester` is who asked for the
    /// revert.
    Revert {
        hint: true
        wit_raw_type: "raw-revert-parameters"
        wit_public_type: "revert-parameters"
        raw {
            dropped_region: OplogRegion,
            /// The component revision that the agent runs the entries after the revert with: the
            /// revision in effect at the end of the retained history.
            restored_revision: ComponentRevision,
            requester: Box<Caller>,
        }
        public {
            dropped_region: OplogRegion,
            restored_revision: ComponentRevision,
            requester: PublicCaller,
        }
    },
    /// Removes a pending invocation from the invocation queue. `requester` is who asked for the
    /// cancel; a withdrawal that no one asked for, such as internal cleanup, has none. A removal
    /// reason is present only when Golem removed a webhook delivery; an ordinary cancellation or
    /// rejection has none.
    CancelPendingInvocation {
        hint: true
        wit_raw_type: "raw-cancel-pending-invocation-parameters"
        wit_public_type: "cancel-pending-invocation-parameters"
        raw {
            invocation_id: InvocationId,
            requester: Option<Box<Caller>>,
            removal_reason: Option<PendingInvocationRemovalReason>,
        }
        public {
            invocation_id: InvocationId,
            requester: Option<PublicCaller>,
            removal_reason: Option<PendingInvocationRemovalReason>,
        }
    },
    /// Marks the beginning of a remote transaction
    BeginRemoteTransaction {
        hint: true
        wit_raw_type: "raw-begin-remote-transaction-parameters"
        wit_public_type: "begin-remote-transaction-parameters"
        raw {
            transaction_id: TransactionId,
            /// The transaction scope Start that owns this marker.
            original_begin_index: OplogIndex,
        }
        public {
            transaction_id: TransactionId
        }
    },
    /// Marks the point before a remote transaction is committed
    PreCommitRemoteTransaction {
        hint: true
        wit_raw_type: "remote-transaction-parameters"
        wit_public_type: "remote-transaction-parameters"
        raw {
            begin_index: OplogIndex,
        }
        public {
            begin_index: OplogIndex,
        }
    },
    /// Marks the point before a remote transaction is rolled back
    PreRollbackRemoteTransaction {
        hint: true
        wit_raw_type: "remote-transaction-parameters"
        wit_public_type: "remote-transaction-parameters"
        raw {
            begin_index: OplogIndex,
        }
        public {
            begin_index: OplogIndex,
        }
    },
    /// Marks the point after a remote transaction is committed
    CommittedRemoteTransaction {
        hint: true
        wit_raw_type: "remote-transaction-parameters"
        wit_public_type: "remote-transaction-parameters"
        raw {
            begin_index: OplogIndex,
        }
        public {
            begin_index: OplogIndex,
        }
    },
    /// Marks the point after a remote transaction is rolled back
    RolledBackRemoteTransaction {
        hint: true
        wit_raw_type: "remote-transaction-parameters"
        wit_public_type: "remote-transaction-parameters"
        raw {
            begin_index: OplogIndex,
        }
        public {
            begin_index: OplogIndex,
        }
    },
    /// A snapshot of the agent's state
    #[desert(evolution())]
    Snapshot {
        hint: true
        wit_raw_type: "raw-snapshot-parameters"
        wit_public_type: "snapshot-parameters"
        raw {
            data: payload::OplogPayload<Vec<u8>>,
            mime_type: String,
            active_cards: Vec<StoredCard>,
            wallet_generation: u64,
            /// The filesystem snapshot that the executor captured with this application
            /// snapshot. `None` means that the executor made no filesystem capture. The
            /// filesystem snapshot is usable only after a `SnapshotConfirmed` entry with the
            /// same name.
            filesystem_snapshot: Option<FilesystemSnapshotName>,
            /// The bootstrap range of the generation that took the snapshot: the entries of the
            /// durable calls that the core initializer of the running revision made, live or in
            /// replay. `None` when the initializer made no durable call.
            bootstrap: Option<OplogRegion>,
            /// The number of invocations with tasks that were alive and waited only on in-guest
            /// state when the snapshot was taken. The snapshot does not hold those tasks.
            parked_invocations: u32,
        }
        public {
            data: PublicSnapshotData,
            filesystem_snapshot: Option<String>,
            bootstrap: Option<OplogRegion>,
            parked_invocations: u32,
        }
    },
    /// Checkpoint for oplog processor plugin delivery tracking
    OplogProcessorCheckpoint {
        hint: true
        wit_raw_type: "raw-oplog-processor-checkpoint-parameters"
        wit_public_type: "oplog-processor-checkpoint-parameters"
        raw {
            installation_id: PluginInstallationId,
            source_component_revision: ComponentRevision,
            target_agent_id: AgentId,
            confirmed_up_to: OplogIndex,
            sending_up_to: OplogIndex,
            last_batch_start: OplogIndex,
            delivery: Option<Vec<u8>>,
        }
        public {
            plugin: PluginInstallationDescription,
            source_component_revision: ComponentRevision,
            target_agent_id: AgentId,
            confirmed_up_to: OplogIndex,
            sending_up_to: OplogIndex,
            last_batch_start: OplogIndex,
        }
    },
    /// Sets or overwrites a named retry policy (persisted to oplog). `invocation_id` is the
    /// durable invocation id of the guest import that made the change, as a `Start` records it:
    /// replay hands each change to the invocation that made it.
    SetRetryPolicy {
        hint: false
        wit_raw_type: "set-retry-policy-parameters"
        wit_public_type: "set-retry-policy-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            invocation_id: Option<DurableInvocationId>,
            policy: Box<NamedRetryPolicy>,
        }
        public {
            invocation_id: Option<DurableInvocationId>,
            policy: PublicNamedRetryPolicy,
        }
    },
    /// Removes a named retry policy by name (persisted to oplog). `invocation_id` as for
    /// `SetRetryPolicy`.
    RemoveRetryPolicy {
        hint: false
        wit_raw_type: "remove-retry-policy-parameters"
        wit_public_type: "remove-retry-policy-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            invocation_id: Option<DurableInvocationId>,
            name: String,
        }
        public {
            invocation_id: Option<DurableInvocationId>,
            name: String,
        }
    },
    /// Durable queue entry for pending permission-card work.
    CardEventQueued {
        hint: true
        wit_raw_type: "raw-card-event-queued-parameters"
        wit_public_type: "card-event-queued-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            event: Box<QueuedCardEvent>,
        }
        public {
            event: PublicQueuedCardEvent,
        }
    },
    /// Records successful installation of a permission card into the agent wallet.
    #[desert(evolution())]
    CardInstalled {
        hint: true
        wit_raw_type: "raw-card-installed-parameters"
        wit_public_type: "card-installed-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            queued_event_index: Option<OplogIndex>,
            card: Box<StoredCard>,
            wallet_generation: u64,
        }
        public {
            queued_event_index: Option<OplogIndex>,
            card_id: CardId,
            wallet_generation: u64,
        }
    },
    /// Records failed installation of a permission card into the agent wallet.
    CardInstallFailed {
        hint: true
        wit_raw_type: "card-install-failed-parameters"
        wit_public_type: "card-install-failed-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            queued_event_index: OplogIndex,
            card_id: CardId,
            reason: CardInstallFailure,
        }
        public {
            queued_event_index: OplogIndex,
            card_id: CardId,
            reason: CardInstallFailure,
        }
    },
    /// Records that a permission card used by the agent has been revoked.
    #[desert(evolution())]
    CardRevoked {
        hint: true
        wit_raw_type: "card-revoked-parameters"
        wit_public_type: "card-revoked-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            queued_event_index: OplogIndex,
            card_id: CardId,
            wallet_generation: u64,
        }
        public {
            queued_event_index: OplogIndex,
            card_id: CardId,
            wallet_generation: u64,
        }
    },
    /// Records that a permission card used by the agent has expired.
    #[desert(evolution())]
    CardExpired {
        hint: true
        wit_raw_type: "card-expired-parameters"
        wit_public_type: "card-expired-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            card_id: CardId,
            wallet_generation: u64,
        }
        public {
            card_id: CardId,
            wallet_generation: u64,
        }
    },
    /// Records a permission card derived by the running agent.
    #[desert(evolution())]
    CardDerived {
        hint: true
        wit_raw_type: "raw-card-derived-parameters"
        wit_public_type: "card-derived-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            card: Box<StoredCard>,
            wallet_generation: u64,
            /// The transfer that derived the card as the installed child of a polymorphic source.
            transfer_id: Option<Uuid>,
        }
        public {
            card_id: CardId,
            parent_ids: Vec<CardId>,
            wallet_generation: u64,
        }
    },
    /// Records a source wallet's durable permission-card transfer intent.
    ///
    /// This entry is written only to the source agent's oplog. `source_wallet_generation` is the
    /// source wallet's new generation after recording the pending transfer.
    /// A concrete source card leaves the source wallet at this point, while a polymorphic source
    /// remains so that the target can receive a monomorphic child. Retry identity and payload are
    /// pinned by the preceding queued transfer event. No entry may advance another wallet's
    /// generation.
    #[desert(evolution())]
    CardTransferStarted {
        hint: true
        wit_raw_type: "raw-card-transfer-started-parameters"
        wit_public_type: "card-transfer-started-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            transfer_id: Uuid,
            card_id: CardId,
            source_holder: CardHolder,
            target_holder: CardHolder,
            source_wallet_generation: u64,
        }
        public {
            /// Identifies a transfer intent recorded by its source agent.
            transfer_id: Uuid,
            card_id: CardId,
            target_holder: PublicCardHolder,
            /// New generation of the source wallet that owns this oplog entry.
            source_wallet_generation: u64,
        }
    },
    /// Records a target wallet's durable admission of a transferred permission card.
    ///
    /// This entry is written only to the target agent's oplog. `target_wallet_generation` is the
    /// target wallet's new generation after admission. No entry may advance another wallet's
    /// generation.
    #[desert(evolution())]
    CardTransferred {
        hint: true
        wit_raw_type: "raw-card-transferred-parameters"
        wit_public_type: "card-transferred-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            transfer_id: Uuid,
            source_card_id: CardId,
            installed_card_id: CardId,
            target_holder: CardHolder,
            card: Box<StoredCard>,
            target_wallet_generation: u64,
        }
        public {
            /// Identifies a target admission recorded by the target agent.
            transfer_id: Uuid,
            /// Source card identity.
            source_card_id: CardId,
            installed_card_id: CardId,
            target_holder: PublicCardHolder,
            /// New generation of the target wallet that owns this oplog entry.
            target_wallet_generation: u64,
        }
    },
    /// Records an atomic revocation of a permission-card DAG subtree.
    ///
    /// `affected_wallets` describes cascade impact but does not authorize this entry to mutate
    /// those wallets. `local_wallet_generation` is the new generation of the wallet owning this
    /// oplog. Each other affected agent records its own local entry.
    #[desert(evolution())]
    CardRevokedCascade {
        hint: true
        wit_raw_type: "raw-card-revoked-cascade-parameters"
        wit_public_type: "card-revoked-cascade-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            revoked_card_ids: Vec<CardId>,
            affected_wallets: Vec<CardHolder>,
            local_wallet_generation: u64,
        }
        public {
            revoked_card_ids: Vec<CardId>,
            /// New generation of the wallet that owns this oplog entry.
            local_wallet_generation: u64,
        }
    },
    /// Records the source wallet's durable receipt of a target admission.
    ///
    /// This terminal entry is written only to the source agent's oplog after the target's durable
    /// transfer receipt is acknowledged. It closes the matching pending transfer without changing
    /// target state or any wallet generation.
    CardTransferConfirmed {
        hint: true
        wit_raw_type: "raw-card-transfer-confirmed-parameters"
        wit_public_type: "card-transfer-confirmed-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            transfer_id: Uuid,
            source_card_id: CardId,
            installed_card_id: CardId,
            target_holder: CardHolder,
        }
        public {
            /// Identifies a target-admission receipt recorded by the source agent.
            transfer_id: Uuid,
            source_card_id: CardId,
            installed_card_id: CardId,
            target_holder: PublicCardHolder,
        }
    },
    /// A durably recorded frame of a host-owned stream (e.g. the outgoing request body of a
    /// P3 HTTP `client::send`), attached to the durable host call identified by
    /// `parent_start_index` (its `Start` entry's index). `kind` selects which of the owning
    /// call's streams the frame belongs to and determines how `payload` is interpreted.
    ///
    /// Frames are hints: the replay cursor skips them, they take part in no `Start`/terminal
    /// pairing or claim resolution, and interrupted recordings need no closing entry. Consumers
    /// find a stream's frames by scanning the oplog for `HostStreamFrame` entries with a matching
    /// `parent_start_index` and `kind`.
    HostStreamFrame {
        hint: true
        wit_raw_type: "raw-host-stream-frame-parameters"
        wit_public_type: "host-stream-frame-parameters"
        raw {
            parent_start_index: OplogIndex,
            kind: HostStreamKind,
            payload: payload::OplogPayload<payload::HostRequest>,
        }
        public {
            parent_start_index: OplogIndex,
            kind: HostStreamKind,
            payload: TypedSchemaValue,
        }
    },
    /// A consumed tool attachment read. Metadata remains inline so reconstruction can
    /// index read boundaries without downloading bytes. Only an original data observation
    /// owns a payload; re-observations refer to their original observation instead.
    /// Guest observations reserve their replay boundary despite being hint entries.
    ToolAttachmentRead {
        hint: true
        wit_raw_type: "raw-tool-attachment-read-parameters"
        wit_public_type: "tool-attachment-read-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            observation: Box<attachment::ToolAttachmentReadObservation>,
            payload: Option<payload::OplogPayload<Vec<u8>>>,
        }
        public {
            observation: TypedSchemaValue,
            payload: Option<Vec<u8>>,
        }
    },
    /// An effective tool attachment control transition with no byte payload.
    ToolAttachmentControl {
        hint: true
        wit_raw_type: "raw-tool-attachment-control-parameters"
        wit_public_type: "tool-attachment-control-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            attachment: attachment::ToolAttachmentId,
            transition: attachment::ToolAttachmentControl,
        }
        public {
            attachment: TypedSchemaValue,
            transition: TypedSchemaValue,
        }
    },
    /// Registers a durable stream before its handle can be observed.
    StreamRegistered {
        hint: true
        wit_raw_type: "raw-durable-stream-record-parameters"
        wit_public_type: "durable-stream-record-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            record: payload::OplogPayload<StreamRegisteredRecord>,
            summary: Option<DurableStreamEventSummary>,
        }
        public {
            record: TypedSchemaValue,
        }
    },
    /// Records one complete stream value or an ordered packed-u8 batch before publication.
    StreamItems {
        hint: true
        wit_raw_type: "raw-durable-stream-record-parameters"
        wit_public_type: "durable-stream-record-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            record: payload::OplogPayload<StreamItemsRecord>,
            summary: Option<DurableStreamEventSummary>,
        }
        public {
            record: TypedSchemaValue,
        }
    },
    /// Records a stream's unique terminal.
    StreamTerminal {
        hint: true
        wit_raw_type: "raw-durable-stream-record-parameters"
        wit_public_type: "durable-stream-record-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            record: payload::OplogPayload<StreamTerminalRecord>,
            summary: Option<DurableStreamEventSummary>,
        }
        public {
            record: TypedSchemaValue,
        }
    },
    /// Records durable Stream Session preparation, attachment, ingress, consumer-journal, result,
    /// and completion facts.
    StreamSession {
        hint: true
        wit_raw_type: "raw-stream-session-parameters"
        wit_public_type: "durable-stream-record-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            record: payload::OplogPayload<StreamSessionRecord>,
            summary: Option<DurableStreamEventSummary>,
            /// The `ToolResultContract` entry with the schema of the tool result in `record`.
            tool_contract: Option<OplogIndex>,
        }
        public {
            record: TypedSchemaValue,
        }
    },
    /// Marks that the successful completion (`End`) of the durable host call started by the
    /// `Start` at `start_index` was persisted, but its response was never delivered to the
    /// guest: the guest dropped the call's completion future (e.g. as the loser of a `select!`)
    /// after the `End` was already appended.
    ///
    /// During replay the recorded `End` for such a call must not be resolved to the guest;
    /// the call parks unresolved so the deterministic guest drops it at the same point it did
    /// live. The marker is a hint entry: it always lies physically *after* the `End` it
    /// describes (its exact position depends on drop-event drain timing), so the replay cursor
    /// skips it positionally and instead collects all markers in an upfront oplog scan,
    /// consulting that map when the `End` is resolved.
    CompletionDiscarded {
        hint: true
        wit_raw_type: "raw-completion-discarded-parameters"
        wit_public_type: "completion-discarded-parameters"
        raw {
            start_index: OplogIndex,
        }
        public {
            start_index: OplogIndex,
        }
    },
    /// Marks the point where the successful completion (`End`) of the durable host call started
    /// by the `Start` at `start_index` was delivered to the guest. Unlike `End`, this is a guest
    /// execution boundary: replay may prepare the recorded host result earlier, but must not hand
    /// it to the guest until this marker, so callbacks run in their recorded order.
    ///
    /// The marker is a hint entry and always lies physically after its `End`. Replay indexes it
    /// before resolving the `End`; only the matching completion may consume it at its physical
    /// position, and later oplog entries remain blocked until the result crosses to the guest.
    CompletionDelivered {
        hint: true
        wit_raw_type: "raw-completion-delivered-parameters"
        wit_public_type: "completion-delivered-parameters"
        raw {
            start_index: OplogIndex,
        }
        public {
            start_index: OplogIndex,
        }
    },
    /// Marks where the ordering point `point` of the filesystem operation anchored at the `Start`
    /// at `anchor` took place: its effect on the agent's shared filesystem, or the delivery of
    /// its result to the guest. No file data is recorded. Replay runs the ordering point only
    /// when this marker is at the head of the cursor, so effects on the shared filesystem replay
    /// in their recorded order across overlapping invocations and tool bodies. The points of
    /// one anchor are numbered from zero in the order the operation reaches them.
    ///
    /// The marker is a hint entry that the cursor reserves for its anchor's owner: replay never
    /// skips it positionally. A marker that is missing at the natural replay tail continues
    /// live.
    FilesystemOrderingPoint {
        hint: true
        wit_raw_type: "raw-filesystem-ordering-point-parameters"
        wit_public_type: "filesystem-ordering-point-parameters"
        raw {
            anchor: OplogIndex,
            point: u64,
        }
        public {
            anchor: OplogIndex,
            point: u64,
        }
    },
    /// Records a request to cancel the running invocation `invocation_id` cooperatively. The
    /// request is a flag on the invocation, never a state: the invocation keeps running until
    /// its code ends it. The worker appends it at any point relative to the entries of the
    /// Stores, so replay does not consume it at its position: recovery collects the requests
    /// up front. A request after the invocation's `AgentInvocationSettled`, or after a terminal
    /// that no `AgentInvocationSettled` follows, changes nothing.
    InvocationCancelRequested {
        hint: true
        wit_raw_type: "invocation-cancel-requested-parameters"
        wit_public_type: "invocation-cancel-requested-parameters"
        raw {
            invocation_id: InvocationId,
            entity_parent_start_index: Option<OplogIndex>,
        }
        public {
            invocation_id: InvocationId,
            entity_parent_start_index: Option<OplogIndex>,
        }
    },
    /// Internal preparation and protection of an awaited RPC. Public rendering omits the proof
    /// and the bound authority and input; the raw record remains available to recovery.
    AwaitedRpc {
        hint: true
        wit_raw_type: "raw-awaited-rpc-parameters"
        wit_public_type: "awaited-rpc-parameters"
        raw {
            record: payload::OplogPayload<AwaitedRpcRecord>,
        }
        public {
            invocation_id: InvocationId,
            record_kind: String,
        }
    },
    /// Marks where the cancel request of the invocation `invocation_id` was delivered to the
    /// guest Store that `entity_parent_start_index` names: the guest's cancel futures resolve at
    /// this point. One Store records at most one marker per invocation.
    ///
    /// The marker is a hint entry that the cursor reserves for the delivery of its invocation:
    /// replay never skips it positionally. A request whose marker is missing at the natural
    /// replay tail is delivered live while its invocation is still open.
    InvocationCancelDelivered {
        hint: true
        wit_raw_type: "raw-invocation-cancel-delivered-parameters"
        wit_public_type: "invocation-cancel-delivered-parameters"
        raw {
            invocation_id: InvocationId,
            entity_parent_start_index: Option<OplogIndex>,
        }
        public {
            invocation_id: InvocationId,
        }
    },
    /// Records that the store holds the filesystem snapshot with the given name. The `Snapshot`
    /// entry that carries the same name is usable as a replay baseline from this point. The
    /// position of this entry in the oplog carries no other meaning.
    SnapshotConfirmed {
        hint: true
        wit_raw_type: "snapshot-confirmed-parameters"
        wit_public_type: "snapshot-confirmed-parameters"
        raw {
            filesystem_snapshot: FilesystemSnapshotName,
        }
        public {
            filesystem_snapshot: String,
        }
    },
    /// Records that the guest released a host resource whose only durable content is its
    /// span, and that the span closed. The release itself is not a durable call: replay neither
    /// claims nor requires this entry, so a guest may release the resource at another point
    /// when it replays.
    SpanClosed {
        hint: true
        wit_raw_type: "raw-span-closed-parameters"
        wit_public_type: "span-closed-parameters"
        raw {
            entity_parent_start_index: Option<OplogIndex>,
            /// The `Start` of the durable call that opened the span.
            resource_start_index: Option<OplogIndex>,
            span_finished: SpanFinished,
        }
        public {
            resource_start_index: Option<OplogIndex>,
            span_finished: PublicSpanFinished,
        }
    },
    /// Commits a holder-bound secret stand-in before any caller can observe it.
    SecretStandInCreated {
        hint: true
        wit_raw_type: "raw-secret-stand-in-created-parameters"
        wit_public_type: "secret-stand-in-created-parameters"
        raw {
            mapping: Box<secret::SecretStandInMapping>,
        }
        public {
            secret: String,
        }
    },
    /// Records that an agent, suspended while it waits on the result of one of this agent's
    /// invocations, asked to be woken when that result is committed. A wake is a hint: it only
    /// activates the waiter, which reads the result itself.
    RpcWaiterRegistered {
        hint: true
        wit_raw_type: "rpc-waiter-registered-parameters"
        wit_public_type: "rpc-waiter-registered-parameters"
        raw {
            invocation_id: InvocationId,
            waiter_agent_id: AgentId,
            waiter_environment_id: EnvironmentId,
            waiter_fingerprint: AgentFingerprint,
        }
        public {
            invocation_id: InvocationId,
            waiter_agent_id: AgentId,
            waiter_environment_id: EnvironmentId,
            waiter_fingerprint: AgentFingerprint,
        }
    },
    /// Records that the waiters registered on the invocation before this entry are no longer
    /// registered: they were woken after its result was committed, or the entry replaces a
    /// registration that a fork copied.
    RpcWaitersWoken {
        hint: true
        wit_raw_type: "rpc-waiters-woken-parameters"
        wit_public_type: "rpc-waiters-woken-parameters"
        raw {
            invocation_id: InvocationId,
        }
        public {
            invocation_id: InvocationId,
        }
    },
    /// Replaces the rejected periodic snapshot indexes of this agent incarnation.
    PeriodicSnapshotRejections {
        hint: true
        wit_raw_type: "raw-periodic-snapshot-rejections-parameters"
        wit_public_type: "periodic-snapshot-rejections-parameters"
        raw {
            fingerprint: AgentFingerprint,
            indexes: Vec<OplogIndex>,
        }
        public {
            indexes: Vec<OplogIndex>,
        }
    },
    /// Records an accepted simulated crash and who requested it. It is committed when the
    /// interrupt queue accepts the crash's restart, before the restart, and changes no status.
    SimulatedCrash {
        hint: true
        wit_raw_type: "raw-simulated-crash-parameters"
        wit_public_type: "simulated-crash-parameters"
        raw {
            requester: Box<Caller>,
        }
        public {
            requester: PublicCaller,
        }
    },
    /// Records an accepted management resume that writes no `Resumed`, and who requested it. It
    /// is committed under the instance lock before the resume starts or wakes the agent, and
    /// changes no status.
    ResumeRequested {
        hint: true
        wit_raw_type: "raw-resume-requested-parameters"
        wit_public_type: "resume-requested-parameters"
        raw {
            requester: Box<Caller>,
        }
        public {
            requester: PublicCaller,
        }
    },
    /// Creates the webhook `number` of the owner. The webhook is open until a `WebhookClosed`
    /// entry closes it, and a one-shot webhook is used by its first accepted request.
    WebhookCreated {
        hint: true
        wit_raw_type: "raw-webhook-created-parameters"
        wit_public_type: "webhook-created-parameters"
        raw {
            number: u64,
            kind: WebhookKind,
            options: Box<WebhookOptions>,
            /// The card that gives its creator `send` on the webhook.
            creation_card: Option<Box<StoredCard>>,
        }
        public {
            number: u64,
            kind: WebhookKind,
            options: WebhookOptions,
            creation_card_id: Option<CardId>,
        }
    },
    /// Creates the promise `number` of the owner, with the schema of its value. The promise
    /// belongs to the owner; the invocation that created it is recorded for information only.
    PromiseCreated {
        hint: true
        wit_raw_type: "raw-promise-created-parameters"
        wit_public_type: "promise-created-parameters"
        raw {
            number: u64,
            schema: payload::OplogPayload<SchemaGraph>,
            creating_invocation_id: InvocationId,
            /// The card that gives its creator `send` on the promise.
            creation_card: Option<Box<StoredCard>>,
        }
        public {
            number: u64,
            schema: SchemaGraph,
            creating_invocation_id: InvocationId,
            creation_card_id: Option<CardId>,
        }
    },
    /// Closes the webhook `number`: it accepts no more requests.
    WebhookClosed {
        hint: true
        wit_raw_type: "webhook-closed-parameters"
        wit_public_type: "webhook-closed-parameters"
        raw {
            number: u64,
        }
        public {
            number: u64,
        }
    },
    /// The value sent to the promise `number`. Only the first send to a promise is accepted.
    PromiseCompleted {
        hint: true
        wit_raw_type: "raw-promise-completed-parameters"
        wit_public_type: "promise-completed-parameters"
        raw {
            number: u64,
            value: payload::OplogPayload<TypedSchemaValue>,
        }
        public {
            number: u64,
            value: TypedSchemaValue,
        }
    },
    /// Opens or closes the gate of the webhook `number`. While the gate is closed, the next
    /// delivery of the webhook stays pending.
    WebhookGate {
        hint: true
        wit_raw_type: "webhook-gate-parameters"
        wit_public_type: "webhook-gate-parameters"
        raw {
            number: u64,
            open: bool,
        }
        public {
            number: u64,
            open: bool,
        }
    },
    /// The declared result schema of a tool. The entries whose `tool_contract` names this entry
    /// hold results of this schema and store only their values.
    ///
    /// The entry always lies before the first entry that names it, so a crash can leave a contract
    /// that no entry names, but never a name without its contract. An owner can hold the same
    /// contract more than once.
    ToolResultContract {
        hint: true
        wit_raw_type: "raw-tool-result-contract-parameters"
        wit_public_type: "tool-result-contract-parameters"
        raw {
            /// `ToolResultContract::digest` of `contract`.
            digest: [u8; 32],
            contract: payload::OplogPayload<ToolResultContract>,
        }
        public {
            /// `None` when the tool declares no result.
            result: Option<SchemaGraph>,
        }
    },
    /// Starts the drain of the manual update that `update_attempt_index` admitted without waking
    /// the agent. It is committed when the agent wakes for the first time after the admission, and
    /// every later start of the agent keeps its deadline. The request of an update that wakes the
    /// agent holds the deadline itself.
    UpdateDrainStarted {
        hint: true
        wit_raw_type: "update-drain-started-parameters"
        wit_public_type: "update-drain-started-parameters"
        raw {
            /// The `PendingAgentInvocation` of the update.
            update_attempt_index: OplogIndex,
            /// The update fails when the agent is not idle by then.
            deadline: Timestamp,
        }
        public {
            update_attempt_index: OplogIndex,
            deadline: Timestamp,
        }
    }
}

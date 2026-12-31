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

use super::drop_events::AccessDropEventDrainGuard;
use super::*;
use crate::durable_host::IdempotencyKeyPosition;
use crate::durable_host::LiveAuthorizationPermit;
use crate::durable_host::durability::GuestImportIdentity;
use crate::durable_host::replay_state::{HostInternalCalls, ReplayStartClaimOutcome, StartClaim};
use crate::services::shutdown::join_or_park_at_runtime_shutdown;
use crate::workerctx::ReplayAdmissionStage;
use futures::future::BoxFuture;
use golem_common::SafeDisplay;
use golem_common::model::card::PermissionTarget;
use golem_common::model::entity::EntityCreationRecord;
use golem_common::model::entity::{AgentEntity, OwnerRuntime};
use golem_common::model::oplog::DurableInvocationId;
use golem_common::model::oplog::payload::types::SerializableToolAdmissionRefusal;
use golem_service_base::model::auth::AuthCtx;
use std::sync::atomic::AtomicBool;

mod access_start;
mod cancel;
mod claims;
mod completion_replay;
mod execution;
mod start;
mod state;
mod terminal;
pub use terminal::EffectRead;
mod tool_observer;
pub(crate) use access_start::access_invocation_id;
pub(in crate::durable_host::concurrent) use access_start::guest_import_invocation_id;
pub(crate) use access_start::import_invocation_id;
pub(crate) use access_start::reserve_invocation_id_before_await;
pub(crate) use access_start::resolve_current_observational_owner;
pub(crate) use access_start::resolve_observational_owner;
use cancel::ReplayDropRegistration;
pub(crate) use claims::admission_refusal_before_start;
pub(crate) use claims::finish_prepared_access_to_live;
pub(crate) use claims::finish_prepared_access_to_live_at;
use claims::publish_incomplete_replay_tail_access;
pub(in crate::durable_host::concurrent) use claims::publish_incomplete_replay_tail_at;
pub(crate) use claims::reproduce_incomplete_start_refusal;
pub(in crate::durable_host::concurrent) use completion_replay::classify_replay_resolution;
use completion_replay::expect_cancelled_resolution;
pub(in crate::durable_host::concurrent) use execution::ambient_trap_context;
pub use state::{CallRecording, ResolvingReplay, SessionState};
#[cfg(test)]
use terminal::encode_response;
pub(crate) use terminal::end_durable_function_access;
pub(crate) use terminal::end_durable_function_initiation;
pub(crate) use terminal::finish_span_in_memory;
pub(crate) use terminal::record_released_resource_span;
#[cfg(test)]
use terminal::response_has_bounded_encoding_stack;
pub(crate) use tool_observer::ToolObserverReplayWait;

/// Compile-time policy describing what happens when a [`DurableCallSession`] is dropped without being
/// explicitly finished or cancelled.
pub trait DropPolicy: Send + 'static {
    /// Store-local calls may settle by cancellation when their tool body permanently traps.
    /// Independently supervised calls retain their own terminal selection.
    const CANCEL_ON_TOOL_TRAP: bool = false;

    fn unfinished_drop(call: DroppedCall, sink: Option<&UnboundedSender<DropEvent>>);

    fn production_drop_sink(
        sink: Option<UnboundedSender<DropEvent>>,
    ) -> Option<UnboundedSender<DropEvent>> {
        let _ = sink;
        None
    }
}

/// Drop policy for calls that may legitimately be cancelled (dropped from a `select!`, etc.).
pub struct Cancellable;

/// Drop policy for idempotent calls whose unfinished live execution should be retried from the
/// committed `Start` during replay instead of recorded as a terminal cancellation.
pub struct LeaveIncompleteOnDrop;

/// Drop policy for calls that must always be finished or explicitly cancelled. Dropping one
/// unfinished is a bug (default-deny).
pub struct NotCancellable;

/// Host-owned span bookkeeping. Notifications do not select call outcomes or affect replay
/// matching; they transfer the tracing ownership of records selected by the ordinary call path.
pub trait CallSpanObserver: std::fmt::Debug + Send + Sync {
    fn started(self: Arc<Self>, index: OplogIndex, entry: &OplogEntry, replay: bool);
    fn closed(&self, finished: &golem_common::model::oplog::SpanFinished);
}

/// The state machine for one durable host call.
///
/// Created by [`DurableCallSession::start`], which eagerly appends the call's `Start` (live) or
/// claims it from the oplog (replay). The call is finished with [`DurableCallSession::complete`]
/// (live) / [`DurableCallSession::replay`] (replay), or cancelled with
/// [`DurableCallSession::cancel`]. All terminal methods consume the session so a call cannot be
/// finished twice; an unfinished drop runs the `P` drop policy.
pub struct DurableCallSession<Pair: HostPayloadPair, P: DropPolicy> {
    pub(super) start_idx: OplogIndex,
    start: Option<RecordedRequest>,
    state: SessionState<P>,
    /// Span closed by a guest cancellation of this call, including a dropped host future.
    pub(super) cancellation_span_id: Option<SpanId>,
    pub(super) span_observer: Option<Arc<dyn CallSpanObserver>>,
    cancellation_recorder: Option<Arc<CancellationRecorder>>,
    /// Whether the call was started with [`AccessClaimOptions::host_internal_calls`], which
    /// [`Self::invoke_host_internal_access`] requires of the owner of a host-internal call.
    pub(super) host_internal_calls: bool,
    /// Initiation-time execution metadata owned by this call.
    pub(super) execution_scope: CallExecutionScope,
    /// In-function retry decision logic. Also the home of the call's `DurableFunctionType` and
    /// captured `DurableExecutionState`.
    pub(super) retry: InFunctionRetryController,
    /// The readiness future is Send but need not be Sync; sessions can still be shared by reference.
    pub(super) scope_replay_recovery: std::sync::Mutex<ScopeReplayRecovery>,
    /// Shared signal for process-equivalent executor teardown. An unfinished call dropped after
    /// this signal is intentionally left incomplete for replay rather than treated as guest
    /// cancellation or a host-call programming error.
    pub(super) executor_shutdown: tokio_util::sync::CancellationToken,
    pub(super) runtime_teardown: Arc<dyn Fn() -> bool + Send + Sync>,
    pub(super) tool_trap_disposal: Arc<AtomicBool>,
    /// An accepted entity Start whose body has not transferred to an independent supervisor.
    pub(super) entity_admission: bool,
    /// Whether switching this call to live execution requires a recovered, synchronized agent
    /// permission-card authority boundary.
    pub(super) requires_agent_authority: bool,
    /// The authority snapshot captured at the same boundary that admitted live execution.
    /// Replay handles acquire it only if an incomplete call switches back to live execution.
    pub(super) agent_auth_ctx: Option<AuthCtx>,
    /// Policy-controlled sink for unfinished drops, from [`DropPolicy::production_drop_sink`]:
    /// the worker's dropped-call event sender for `Cancellable`/`LeaveIncompleteOnDrop`, `None`
    /// for `NotCancellable`. Unit tests attach their own sink to observe drop events.
    pub(super) drop_sink: Option<UnboundedSender<DropEvent>>,
    /// Policy-independent sink for `CleanupAfterTerminal` events: a torn terminal (the completion
    /// future dropped while the spawned terminal append is still pending) must hand its join +
    /// in-flight permit to the next drain even for policies whose `production_drop_sink` is `None`
    /// (e.g. `NotCancellable`).
    pub(super) cleanup_sink: Option<UnboundedSender<DropEvent>>,
    pub(super) _phantom: PhantomData<(Pair, P)>,
}

#[derive(Debug)]
pub struct LiveCallPermit(Arc<AtomicUsize>);

impl LiveCallPermit {
    pub(crate) fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(counter)
    }

    /// Counts the call on `counter` from now on instead of on its current counter.
    fn count_on(&mut self, counter: &Arc<AtomicUsize>) {
        if !Arc::ptr_eq(&self.0, counter) {
            *self = Self::new(counter.clone());
        }
    }
}

impl Clone for LiveCallPermit {
    /// Cloning takes an additional permit on the same counter, so the call stays counted as
    /// in-flight until *every* holder (the handle itself, a queued drop event, a terminal guard)
    /// has been dropped.
    fn clone(&self) -> Self {
        Self::new(self.0.clone())
    }
}

impl Drop for LiveCallPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug, Clone)]
pub(super) struct BegunCallExecutionScope {
    pub(super) entity_parent_start_index: Option<OplogIndex>,
    /// Explicit parent, or the calling Store's entity parent, captured at initiation.
    pub(super) parent_start_index: Option<OplogIndex>,
    /// Custom durable invocation whose physical execution this call observes. Captured once at
    /// initiation so asynchronous continuations never depend on ambient task context.
    pub(super) observational_owner: Option<OplogIndex>,
    /// Invocation id of the guest call, recorded in every `Start` of the call; see
    /// [`InvocationIdSource`].
    pub(super) invocation_id: Option<DurableInvocationId>,
    /// The entity logical position of the call's idempotency key. A Store-holding call takes it
    /// when it begins, in guest call order, so live execution and replay agree on it. `None`
    /// outside an entity Store with logical key positions, and for accessor calls.
    pub(super) logical_key_position: Option<OplogIndex>,
    /// The agent invocation that runs when the call begins. The call's retry errors name it, also
    /// when the call outlives it.
    pub(super) agent_invocation: Option<golem_common::model::InvocationId>,
}

impl BegunCallExecutionScope {
    pub(super) fn finish(self, start_idx: OplogIndex) -> CallExecutionScope {
        CallExecutionScope {
            entity_parent_start_index: self.entity_parent_start_index,
            retry_from: self
                .observational_owner
                .or(self.parent_start_index)
                .unwrap_or(start_idx),
            durable_scope: self.parent_start_index,
            observational_owner: self.observational_owner,
            invocation_id: self.invocation_id,
            logical_key_position: self.logical_key_position,
            agent_invocation: self.agent_invocation,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct CallExecutionScope {
    pub(super) entity_parent_start_index: Option<OplogIndex>,
    /// The retry point owned by this in-flight call: the enclosing durable scope `Start` if present,
    /// otherwise the host-call `Start` itself.
    pub(super) retry_from: OplogIndex,
    /// The enclosing durable scope, if this call belongs to one.
    #[allow(dead_code)]
    pub(super) durable_scope: Option<OplogIndex>,
    /// Custom durable invocation that owns this observational call, if any.
    pub(super) observational_owner: Option<OplogIndex>,
    /// Invocation id of the guest call; see [`BegunCallExecutionScope::invocation_id`].
    pub(super) invocation_id: Option<DurableInvocationId>,
    /// See [`BegunCallExecutionScope::logical_key_position`].
    pub(super) logical_key_position: Option<OplogIndex>,
    /// See [`BegunCallExecutionScope::agent_invocation`].
    pub(super) agent_invocation: Option<golem_common::model::InvocationId>,
}

impl CallExecutionScope {
    /// The retry point to attach to a trap raised by this call: the owning custom invocation for
    /// an observational call, otherwise its enclosing durable scope `Start` or its own `Start`. This mirrors
    /// [`ScopedRetryHost::retry_point`] so a hard (non-semantic) trap groups exactly like an
    /// inline/semantic retry would.
    pub(super) fn trap_retry_point(&self) -> OplogIndex {
        self.observational_owner.unwrap_or(self.retry_from)
    }
}

pub(crate) struct PreparedContextStart<Pair: HostPayloadPair, P: DropPolicy, Ctx: WorkerCtx> {
    prepared: BegunCall<Pair, P, Ctx>,
}

/// The request of an accessor call's `Start`.
enum AccessRequest<Req, T: 'static, D: HasData + ?Sized + 'static, Ctx: WorkerCtx> {
    /// A request known when the call is made.
    Ready(Req),
    /// A request built between the durable-scope open and the `Start` write or claim; see
    /// [`DurableCallSession::start_access_with`].
    Built(AccessRequestBuilder<Req, T, D, Ctx>),
    /// A request derived from the call's own `Start` index; see
    /// [`DurableCallSession::start_access_with_agent_authority_and_indexed_request`].
    Indexed(BuildIndexedRequestCallback<Req>),
}

/// The request a live call's `Start` records, resolved after the call's admission.
enum StartRequest<Req> {
    Ready(Req),
    Indexed(BuildIndexedRequestCallback<Req>),
}

/// Builds a call's request and span metadata from the assigned durable `Start` index during the
/// oplog's serialized writer step. The flag tells whether the `Start` records a denial, so a
/// denied call can leave out its input. A replaying call claims its recorded `Start` and never
/// builds them.
type BuildIndexedRequestCallback<Req> = Box<
    dyn FnOnce(
            OplogIndex,
            bool,
        ) -> Result<
            (Req, Option<golem_common::model::oplog::SpanStarted>),
            WorkerExecutorError,
        > + Send,
>;

type AccessRequestBuilder<Req, T, D, Ctx> = Box<
    dyn for<'a> FnOnce(
            AccessStartContext,
            super::initiation_owner::InitiationRequestContext<'a, T, D, Ctx>,
        ) -> BoxFuture<'a, wasmtime::Result<Req>>
        + Send,
>;

/// The identity of an accessor call, captured in the call that makes it before its first
/// `await`: the custom invocation that observes it and the invocation id its records carry.
struct AccessCallIdentity {
    custom_invocation_scope: Option<CustomInvocationScope>,
    invocation_id: Option<DurableInvocationId>,
}

/// How far the guest's call took an owned start before it handed the start to its task.
enum OwnedStartStage<Pair: HostPayloadPair, P: DropPolicy, Ctx: WorkerCtx> {
    /// A live call, prepared in the guest's call.
    Prepared(Box<PreparedContextStart<Pair, P, Ctx>>),
    /// A replayed call. Its task processes the pending replay events before it prepares the call.
    Identified {
        identity: AccessCallIdentity,
        function_type: DurableFunctionType,
        claim_options: Box<AccessClaimOptions>,
    },
}

/// The owned store task that starts an accessor call made by the guest; see
/// [`DurableCallSession::start_access_with_options`]. Its tail-work activity keeps invocation
/// settlement waiting until the `Start` is recorded and, when the guest dropped the call, its
/// session is dropped.
struct OwnedAccessStart<
    Pair: HostPayloadPair,
    P: DropPolicy,
    T: 'static,
    D: HasData + ?Sized + 'static,
    Ctx: WorkerCtx,
> {
    stage: OwnedStartStage<Pair, P, Ctx>,
    get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
    requires_agent_authority: bool,
    request: AccessRequest<Pair::Req, T, D, Ctx>,
    build_span: Option<BuildSpanCallback>,
    span_observer: Option<Arc<dyn CallSpanObserver>>,
    started: oneshot::Sender<wasmtime::Result<DurableCallSession<Pair, P>>>,
    _activity: crate::durable_host::tail_work::TailActivity,
}

/// The owned store task of [`DurableCallSession::claim_replay_access_with_options`] for a claim
/// made by the guest. Like [`OwnedAccessStart`], it always claims the recorded `Start`.
struct OwnedReplayClaim<Pair: HostPayloadPair, P: DropPolicy, T: 'static, Ctx: WorkerCtx> {
    identity: AccessCallIdentity,
    function_type: DurableFunctionType,
    claim_options: AccessClaimOptions,
    get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
    claimed: oneshot::Sender<
        Result<ReplayAccessStartOutcome<DurableCallSession<Pair, P>>, WorkerExecutorError>,
    >,
    _activity: crate::durable_host::tail_work::TailActivity,
}

/// The first phase of a durable call: admitted, with its initiation-time scope captured, before
/// its host-call `Start` is claimed or appended. [`Self::resolve_against_history`] claims the
/// recorded `Start` or continues live at the replay tail; the accessor, context and direct
/// (Store-holding) start paths all produce and resolve this type.
pub(crate) struct BegunCall<Pair: HostPayloadPair, P: DropPolicy, Ctx: WorkerCtx> {
    is_live: bool,
    unpersisted: bool,
    requires_agent_authority: bool,
    oplog: Arc<dyn Oplog>,
    public_state: PublicDurableWorkerState<Ctx>,
    store_replay_state: StoreReplayState,
    tool_entity: bool,
    tool_operation: Option<crate::durable_host::tool::operation::OwnerToolOperation>,
    admission_boundary: Option<SerializableToolAdmissionRefusal>,
    replay_state: crate::durable_host::replay_state::ReplayState,
    linear_memory: crate::services::linear_memory::LinearMemoryTracker,
    execution_scope: BegunCallExecutionScope,
    retry: InFunctionRetryController,
    drop_sink: Option<UnboundedSender<DropEvent>>,
    cleanup_sink: Option<UnboundedSender<DropEvent>>,
    claim_options: AccessClaimOptions,
    /// The worker's in-flight live host call counter, kept so `execute_access_start` can take a
    /// permit when a replayed scope switches to live mid-start.
    live_host_calls: Arc<AtomicUsize>,
    /// Taken at prepare time — synchronously with worker state, *before* any oplog entry of this
    /// call is appended — so boundary checks can never observe zero calls between this call's
    /// `Start` append and its handle construction in `finish_access_start`. `Some` for live calls,
    /// `None` on replay.
    live_call_permit: Option<LiveCallPermit>,
    /// The agent authority a direct call captured at admission or at the replay tail.
    agent_auth_ctx: Option<AuthCtx>,
    _phantom: PhantomData<(Pair, P)>,
}

/// Options of a concurrent accessor call that shape its durable records and their replay claim.
///
/// Accessor host calls run concurrently, so their oplog `Start` entries are appended in
/// scheduling order, which replay does not reproduce. Replay pairs each call with its own records
/// by the invocation id the records carry (see [`InvocationIdSource`]).
#[derive(Default)]
pub struct AccessClaimOptions {
    /// User-defined function name for a direct native custom invocation.
    pub custom_function_name: Option<String>,
    /// Installs deferred replay-drop ownership before an owned session can be handed over.
    pub replay_drop: Option<ReplayDropRegistration>,
    /// The function of the `Start` a tool invocation records instead of its accepted entity
    /// invocation `Start` when it rejects the call before dispatch. Replay claims either one, as a
    /// historical reconstruction claim.
    pub(crate) tool_rejection_function_name: Option<HostFunctionName>,
    /// Explicit durable parent. When set, it overrides the calling Store's entity parent.
    pub(crate) parent_start_index: Option<OplogIndex>,
    /// Ownership propagated from a resource created by an earlier observational call. When absent,
    /// initiation captures the current custom-invocation task context.
    pub(crate) observational_owner: Option<OplogIndex>,
    /// A background observation whose Start is recorded only when its input is ready.
    pub(crate) deferred_observation: bool,
    pub(crate) scope_replay_recovery: ScopeReplayRecovery,
    /// Set by a durable scope owner that re-executes its effect call-locally (see
    /// [`ScopeReplayRecovery::Reexecute`]) on the children it records inside that scope: a child
    /// whose `Start` is recorded without a terminal is then completed live under that `Start`.
    pub(crate) incomplete_repair_authorized_by_scope: bool,
    pub(crate) host_internal_owner: Option<HostInternalCallOwner>,
    pub(crate) require_recorded_start: bool,
    /// The call makes host-internal calls under its own `Start` (see
    /// [`DurableCallSession::invoke_host_internal_access`]). When the call's recorded terminal is
    /// a `Cancelled` without a partial result, the replay claim drains their records, because a
    /// replayed call parks at that terminal and never makes them again.
    pub(crate) host_internal_calls: HostInternalCalls,
    /// Opts audited host-internal observations into inert replay when completed tool
    /// reconstruction parks an outer guest call that has no recorded terminal.
    pub(crate) abandon_incomplete_host_internal_calls: bool,
    /// The invocation id this call records in its `Start`s and claims them by on replay.
    pub(crate) invocation_id: InvocationIdSource,
    /// The denial a live call records in its `Start` (see [`OplogEntry::Start`]). A call that
    /// claims a recorded `Start` ignores it and uses the recorded denial.
    pub(crate) denial: Option<String>,
    /// Supplies the creation record that a live tool invocation records in its `Start`. A call
    /// that claims a recorded `Start` never runs it.
    pub(crate) creation_record: Option<CreationRecordSource>,
    pub(crate) permission_check: Option<AccessPermissionCheck>,
}

/// Gives the creation record of a tool invocation from its `Start` index, inside the serialized
/// oplog step that appends the `Start`.
pub(crate) type CreationRecordSource = Box<
    dyn FnOnce(OplogIndex) -> Result<Option<EntityCreationRecord>, WorkerExecutorError>
        + Send
        + Sync,
>;

/// The permission targets of a call. A denial in place of the targets is recorded as it is.
pub(crate) enum PermissionTargets {
    Ready(Result<Vec<PermissionTarget>, String>),
    /// Targets that need a lookup, such as the owner of another agent. They are resolved only when
    /// a claim resolves to new work, so a replayed or repaired call never looks them up. The
    /// mutex makes the targets `Sync`, as statements that hold their claim options across an
    /// await need; only the call's initiation takes the lookup out.
    Deferred(std::sync::Mutex<DeferredPermissionTargets>),
}

type DeferredPermissionTargets =
    BoxFuture<'static, Result<Result<Vec<PermissionTarget>, String>, WorkerExecutorError>>;

impl PermissionTargets {
    pub(crate) fn deferred(
        lookup: impl Future<Output = Result<Result<Vec<PermissionTarget>, String>, WorkerExecutorError>>
        + Send
        + 'static,
    ) -> Self {
        Self::Deferred(std::sync::Mutex::new(Box::pin(lookup)))
    }
}

/// The decision of an [`AccessPermissionCheck`]: `None` when the call claimed a recorded `Start`,
/// which keeps its recorded decision.
pub(crate) type PermissionDecision =
    oneshot::Receiver<Option<Result<LiveAuthorizationPermit, String>>>;

/// Authorization owned by call initiation, evaluated only after a claim resolves to new work.
pub(crate) struct AccessPermissionCheck {
    targets: PermissionTargets,
    describe_denial: Option<Box<dyn FnOnce(String) -> String + Send + Sync>>,
    /// The scope card that the call lends. A live call decides the lend at a synchronized
    /// card-event boundary before it authorizes its targets, and records a refusal as its denial.
    lend: Option<crate::durable_host::permissions::LentScopeHandle>,
    decision: oneshot::Sender<Option<Result<LiveAuthorizationPermit, String>>>,
}

impl AccessPermissionCheck {
    pub(crate) fn new(
        targets: Result<Vec<PermissionTarget>, String>,
    ) -> (Self, PermissionDecision) {
        Self::with_targets(PermissionTargets::Ready(targets))
    }

    pub(crate) fn with_targets(targets: PermissionTargets) -> (Self, PermissionDecision) {
        let (decision, receive) = oneshot::channel();
        (
            Self {
                targets,
                describe_denial: None,
                lend: None,
                decision,
            },
            receive,
        )
    }

    /// Words the denial of an authorization the check made. A denial given as the targets'
    /// error is already worded and is recorded as it is.
    pub fn map_denial(
        mut self,
        describe: impl FnOnce(String) -> String + Send + Sync + 'static,
    ) -> Self {
        self.describe_denial = Some(Box::new(describe));
        self
    }

    /// Makes the live decision also decide the lend of `lent`; see
    /// [`crate::durable_host::permissions::decide_scope_card_lend`].
    pub(crate) fn lending(
        mut self,
        lent: Option<crate::durable_host::permissions::LentScopeHandle>,
    ) -> Self {
        self.lend = lent;
        self
    }
}

impl AccessClaimOptions {
    fn function_name<Pair: HostPayloadPair>(&self) -> HostFunctionName {
        match &self.custom_function_name {
            Some(name) => HostFunctionName::Custom(name.clone()),
            None => Pair::HOST_FUNCTION_NAME,
        }
    }

    fn authorizes_incomplete_repair(&self, entity_parent: Option<OplogIndex>) -> bool {
        // Entity lineage records ancestry, not a protocol parent. An explicit owner must
        // decide repair even when its index happens to equal the entity's Start.
        self.incomplete_repair_authorized_by_scope
            || (self.parent_start_index.is_none()
                && self.host_internal_owner.is_none()
                && entity_parent.is_some())
    }
}

/// Where an accessor call gets the invocation id it records in its `Start`s.
///
/// A guest import call that makes durable calls reserves an identity in guest call order (see
/// [`crate::durable_host::durability::GuestImportNumbering`]). Replay claims a call's `Start`s by
/// that id. Calls observed inside a custom durable invocation record none: replay
/// never claims them.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum InvocationIdSource {
    /// The id of the guest import the call's accessor belongs to. A call made by a task that is
    /// not a guest import fails: such a task must say where its id comes from.
    #[default]
    GuestImport,
    /// The id of the guest import that issued this call, looked up by that import with
    /// [`access_invocation_id`] or [`import_invocation_id`] and passed to the task that makes the
    /// call. `None` means the import is not identified by an invocation id.
    Reserved(Option<DurableInvocationId>),
    /// The issuing guest import ran inside the custom durable invocation whose `Start` is at this
    /// index. The call records no id and records this index as its observational owner. A task
    /// that the import spawns cannot read the guest's custom-invocation context, so the import
    /// captures the owner when it is called.
    Observed(OplogIndex),
    /// The call is made by a host task that no single guest import issued. It records no id, and
    /// replay claims it in oplog order.
    HostTask,
}

impl InvocationIdSource {
    /// The id passed from the issuing guest import, or `None` for any other source.
    pub(crate) fn reserved(self) -> Option<DurableInvocationId> {
        match self {
            Self::Reserved(invocation_id) => invocation_id,
            Self::GuestImport | Self::Observed(_) | Self::HostTask => None,
        }
    }

    /// The custom durable invocation that the issuing guest import ran inside, if it captured one.
    pub(crate) fn observational_owner(self) -> Option<OplogIndex> {
        match self {
            Self::Observed(owner) => Some(owner),
            Self::GuestImport | Self::Reserved(_) | Self::HostTask => None,
        }
    }
}

/// An internal call belongs to the outer call, not to a guest completion. Keeping the outer
/// session alive covers cancellation even after the internal result has been consumed.
pub(crate) struct HostInternalCallOwner {
    start_index: OplogIndex,
    execution_scope: CallExecutionScope,
    declared: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AccessResultDestination {
    Guest,
    Host,
}

type ScopeReplayReadiness = futures::future::Shared<
    Pin<Box<dyn Future<Output = Result<ScopeReplayDecision, WorkerExecutorError>> + Send>>,
>;

#[derive(Clone, Copy)]
pub(crate) enum ScopeReplayDecision {
    Reexecute,
    CompleteWithLoss,
}

#[derive(Clone, Default)]
pub(crate) enum ScopeReplayRecovery {
    #[default]
    Default,
    /// The owner completes the original call with typed protocol loss, without a new effect.
    CompleteWithLoss,
    Reexecute {
        readiness: ScopeReplayReadiness,
        loss_may_start_child: bool,
    },
}

#[cfg(test)]
pub use tests::{live_unfinished_handle, live_unfinished_handle_with_counter};

/// A call's own Start, retained by reconnectable resources without fetching the payload.
#[derive(Clone, Debug)]
pub struct RecordedRequest {
    index: OplogIndex,
    entry: Arc<OplogEntry>,
}

impl RecordedRequest {
    fn new(index: OplogIndex, mut entry: OplogEntry) -> Self {
        // Reconnectable resources can outlive the call. Keep the encoded request or blob
        // reference without pinning the writer's decoded payload for their lifetime.
        if let OplogEntry::Start {
            request:
                Some(
                    OplogPayload::SerializedInline { cached, .. }
                    | OplogPayload::External { cached, .. },
                ),
            ..
        } = &mut entry
        {
            *cached = None;
        }
        Self {
            index,
            entry: Arc::new(entry),
        }
    }

    pub fn payload_for<Pair: HostPayloadPair>(
        &self,
    ) -> Result<OplogPayload<HostRequest>, WorkerExecutorError> {
        if let OplogEntry::Start { function_name, .. } = &*self.entry
            && *function_name != Pair::HOST_FUNCTION_NAME
        {
            return Err(WorkerExecutorError::unexpected_oplog_entry(
                self.index,
                function_name.to_string(),
                Pair::FQFN,
            ));
        }
        self.payload()
    }

    pub fn payload(&self) -> Result<OplogPayload<HostRequest>, WorkerExecutorError> {
        match &*self.entry {
            OplogEntry::Start {
                request: Some(request),
                ..
            } => Ok(request.clone()),
            _ => Err(WorkerExecutorError::unexpected_oplog_entry(
                self.index,
                "Start with request",
                "missing durable call request",
            )),
        }
    }

    fn has_creation_record(&self) -> bool {
        matches!(
            &*self.entry,
            OplogEntry::Start {
                creation_record: Some(_),
                ..
            }
        )
    }

    fn span(&self) -> Option<&golem_common::model::oplog::SpanStarted> {
        match &*self.entry {
            OplogEntry::Start { span_started, .. } => span_started.as_deref(),
            _ => None,
        }
    }
}

struct ExecutedAccessStart<Pair: HostPayloadPair, P: DropPolicy> {
    start_idx: OplogIndex,
    start: Option<RecordedRequest>,
    state: SessionState<P>,
    replay_drop: Option<ReplayDropRegistration>,
    requires_agent_authority: bool,
    agent_auth_ctx: Option<AuthCtx>,
    execution_scope: CallExecutionScope,
    retry: InFunctionRetryController,
    scope_replay_recovery: ScopeReplayRecovery,
    drop_sink: Option<UnboundedSender<DropEvent>>,
    cleanup_sink: Option<UnboundedSender<DropEvent>>,
    _phantom: PhantomData<(Pair, P)>,
}

/// Owns the accepted Start across both sides of the metadata oneshot handoff.
struct AcceptedAccessStart<P: DropPolicy> {
    result: Option<(RecordedRequest, PendingUpload)>,
    call: Option<DroppedCall>,
    marker: Arc<AtomicBool>,
    sink: Option<UnboundedSender<DropEvent>>,
    cleanup_sink: Option<UnboundedSender<DropEvent>>,
    teardown: TeardownProbe,
    _policy: PhantomData<P>,
}

impl<P: DropPolicy> Drop for AcceptedAccessStart<P> {
    fn drop(&mut self) {
        if let Some(call) = self.call.take() {
            if (P::CANCEL_ON_TOOL_TRAP || call.entity_admission)
                && self.marker.load(Ordering::Acquire)
            {
                Cancellable::unfinished_drop(call, self.cleanup_sink.as_ref());
            } else if !self.teardown.is_tearing_down() {
                P::unfinished_drop(call, self.sink.as_ref());
            }
        }
    }
}

/// Context handed to the request builder of [`DurableCallSession::start_access_with`], before the
/// host-call `Start` is written.
pub struct AccessStartContext {
    /// Whether the call executes live (the built request will be persisted) or replays (the built
    /// request is discarded; the builder still runs for its positional replay side effects).
    pub(crate) is_live: bool,
    pub(crate) is_denied: bool,
}

pub enum ReplayAccessStartOutcome<H> {
    Claimed(H),
    ReplayEnded,
}

/// Builds a call's span metadata from the assigned durable `Start` index during the oplog's
/// serialized writer step.
pub(crate) type BuildSpanCallback = Box<
    dyn FnOnce(OplogIndex) -> Result<golem_common::model::oplog::SpanStarted, WorkerExecutorError>
        + Send,
>;

#[allow(clippy::large_enum_variant)]
pub(crate) enum ResolvedCall<Pair: HostPayloadPair, P: DropPolicy, Ctx: WorkerCtx> {
    Replay(DurableCallSession<Pair, P>),
    Live(BegunCall<Pair, P, Ctx>),
}

fn is_write_side_effect_for_access(function_type: &DurableFunctionType) -> bool {
    matches!(
        function_type,
        DurableFunctionType::WriteLocal | DurableFunctionType::WriteRemote
    )
}

struct ContextRetryHost<'a, Ctx: WorkerCtx> {
    task: TaskRetryContext<Ctx>,
    execution_state: &'a (dyn Fn() -> DurableExecutionState + Send + Sync),
}

pub(super) struct ScopedRetryHost<'a, H> {
    inner: &'a mut H,
    execution_scope: &'a CallExecutionScope,
}

impl<Pair: HostPayloadPair, P: DropPolicy> DurableCallSession<Pair, P> {
    pub fn is_live(&self) -> bool {
        self.state.is_executing()
    }

    /// The invocation id recorded in the `Start`s of this call.
    pub(crate) fn invocation_id(&self) -> Option<DurableInvocationId> {
        self.execution_scope.invocation_id
    }

    pub(crate) fn is_persisted(&self) -> bool {
        self.state.has_recorded_start()
    }

    /// Counts the live permit of this call on `counter` instead of the in-flight host calls.
    pub(crate) fn count_permit_on(&mut self, counter: &Arc<AtomicUsize>) {
        self.state.count_permit_on(counter);
    }

    pub(crate) fn take_historical_reconstruction(&mut self) -> Option<HistoricalReconstruction> {
        self.state.take_historical_reconstruction()
    }

    async fn uploaded_request(&self) -> Result<RecordedRequest, WorkerExecutorError> {
        // Live RPCs can inspect the request before the terminal waits for the blob upload.
        self.state.request_upload().wait().await.map_err(|err| {
            WorkerExecutorError::runtime(format!(
                "failed to serialize and store durable call request: {err}"
            ))
        })?;
        self.recorded_request_ref()
    }

    pub async fn recorded_request<Ctx: WorkerCtx>(
        &self,
        ctx: &DurableWorkerCtx<Ctx>,
    ) -> Result<Pair::Req, WorkerExecutorError>
    where
        Pair::Req: TryFrom<HostRequest, Error = String>,
    {
        Self::load_recorded_request(
            self.uploaded_request().await?,
            ctx.state.oplog.clone(),
            ctx.state.owned_agent_id.agent_id,
        )
        .await
    }

    pub(crate) async fn recorded_request_access<T, D, Ctx>(
        &self,
        store: &impl DurableAccess<T, D>,
        get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
    ) -> Result<Pair::Req, WorkerExecutorError>
    where
        T: 'static,
        D: HasData + ?Sized,
        Ctx: WorkerCtx,
        Pair::Req: TryFrom<HostRequest, Error = String>,
    {
        Self::recorded_request_at_access(self.uploaded_request().await?, store, get_ctx).await
    }

    pub(crate) async fn recorded_request_at_access<T, D, Ctx>(
        start: RecordedRequest,
        store: &impl DurableAccess<T, D>,
        get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
    ) -> Result<Pair::Req, WorkerExecutorError>
    where
        T: 'static,
        D: HasData + ?Sized,
        Ctx: WorkerCtx,
        Pair::Req: TryFrom<HostRequest, Error = String>,
    {
        let (oplog, agent_id) = store.with(|mut access| {
            let ctx = get_ctx(access.data_mut());
            (ctx.state.oplog.clone(), ctx.state.owned_agent_id.agent_id)
        });
        Self::load_recorded_request(start, oplog, agent_id).await
    }

    async fn load_recorded_request(
        start: RecordedRequest,
        oplog: Arc<dyn crate::services::oplog::Oplog>,
        agent_id: golem_common::model::AgentId,
    ) -> Result<Pair::Req, WorkerExecutorError>
    where
        Pair::Req: TryFrom<HostRequest, Error = String>,
    {
        let start_idx = start.index;
        let request = start.payload()?;
        let request = download_recorded_request(&*oplog, &agent_id, start_idx, request).await?;
        Pair::Req::try_from(request).map_err(|actual| {
            WorkerExecutorError::unexpected_oplog_entry(start_idx, Pair::FQFN.to_string(), actual)
        })
    }

    pub fn recorded_request_ref(&self) -> Result<RecordedRequest, WorkerExecutorError> {
        self.start.clone().ok_or_else(|| {
            WorkerExecutorError::runtime(format!(
                "{} has no recorded Start at {}",
                Pair::FQFN,
                self.start_idx
            ))
        })
    }

    pub fn recorded_span_started(&self) -> Option<golem_common::model::oplog::SpanStarted> {
        self.start.as_ref()?.span().cloned()
    }

    pub fn recorded_denial(&self) -> Result<bool, WorkerExecutorError> {
        Ok(matches!(
            &*self.recorded_request_ref()?.entry,
            OplogEntry::Start {
                denial: Some(_),
                ..
            }
        ))
    }

    pub fn fork_owner(
        &self,
    ) -> Result<crate::services::worker_fork::ForkCallOwner, WorkerExecutorError> {
        match &*self.recorded_request_ref()?.entry {
            OplogEntry::Start {
                parent_start_index,
                invocation_id,
                observational_owner,
                ..
            } => Ok(crate::services::worker_fork::ForkCallOwner {
                parent_start_index: *parent_start_index,
                invocation_id: *invocation_id,
                observational_owner: *observational_owner,
            }),
            _ => Err(WorkerExecutorError::runtime("missing fork Start")),
        }
    }

    pub(crate) fn require_incomplete_repair_readiness(
        &mut self,
        readiness: impl Future<Output = Result<(), WorkerExecutorError>> + Send + 'static,
    ) {
        *self.scope_replay_recovery.get_mut().unwrap() =
            ScopeReplayRecovery::reexecute_when(readiness);
    }

    pub(super) fn child_replay_recovery(&self) -> ScopeReplayRecovery {
        self.scope_replay_recovery.lock().unwrap().for_child()
    }

    pub fn start_index(&self) -> OplogIndex {
        self.start_idx
    }

    /// The inputs of this call's idempotency key.
    pub(crate) fn idempotency_key_position<Ctx: WorkerCtx>(
        &self,
        ctx: &DurableWorkerCtx<Ctx>,
    ) -> IdempotencyKeyPosition {
        ctx.idempotency_key_position(self.execution_scope.logical_key_position)
    }

    pub fn agent_auth_ctx(&self) -> &AuthCtx {
        self.agent_auth_ctx
            .as_ref()
            .expect("agent authority context requested from a call without live agent authority")
    }

    pub fn take_agent_auth_ctx(&mut self) -> AuthCtx {
        self.agent_auth_ctx
            .take()
            .expect("agent authority context requested from a call without live agent authority")
    }

    pub(crate) fn observational_owner(&self) -> Option<OplogIndex> {
        self.execution_scope.observational_owner
    }

    pub(crate) fn is_observational(&self) -> bool {
        self.observational_owner().is_some()
    }

    pub(crate) fn close_span_on_cancellation(&mut self, span_id: SpanId) {
        self.cancellation_span_id = Some(span_id);
    }
}

/// The recorded response payload a replayed delivery decodes.
#[derive(Debug)]
pub(super) enum ReplayedPayload {
    /// A successful `End`'s response (which must be present; see
    /// [`completion_replay::decode_completed_response`]).
    Completed(Option<OplogPayload<HostResponse>>),
    /// A `Cancelled` entry's partial response.
    CancelledPartial(OplogPayload<HostResponse>),
}

/// A recorded terminal that never reached the guest in the recorded run. What to do with it is
/// each replay path's policy: the direct path treats it as replay divergence (see
/// [`Self::direct_divergence_error`]), the accessor path parks so the deterministic guest drops
/// the future at the same point it did live, and the deferred-accessor path re-delivers a
/// discarded completion to the caller's deterministic post-`End` continuation.
#[derive(Debug)]
pub(super) enum UndeliveredTerminal {
    /// `Cancelled { partial: None }`: the call's future was dropped mid-flight (e.g. the loser
    /// of a guest `race`/`select!`) without ever returning a value.
    CancelledWithoutPartial { cancelled_idx: OplogIndex },
    /// A successful `End` (at `end_idx`) whose completion the guest discarded before delivery
    /// (recorded by the `CompletionDiscarded` marker at `marker_idx`), carrying the persisted
    /// response the deferred-delivery replay path decodes and re-delivers.
    CompletionDiscarded {
        end_idx: OplogIndex,
        marker_idx: OplogIndex,
        response: Option<OplogPayload<HostResponse>>,
    },
}

/// Mode-independent classification of a replayed durable-call resolution outcome, as produced by
/// [`classify_replay_resolution`]. This is the single transition model shared by the direct,
/// accessor, and deferred-accessor replay paths; the classification is total, and each path
/// expresses its own policy for the [`Self::Undelivered`] case by matching at the call site (see
/// [`UndeliveredTerminal`]).
#[derive(Debug)]
pub(super) enum ReplayedResolution {
    /// The recorded run delivered (or, for a markerless completed `End`, must still deliver)
    /// this payload to the guest: decode it, close the durable scope, run its deterministic
    /// post-`End` continuation, then gate the guest handoff according to the
    /// [`ReplayDeliveryDisposition`].
    Delivered(ReplayedPayload, ReplayDeliveryDisposition),
    /// The recorded terminal never reached the guest.
    Undelivered(UndeliveredTerminal),
    /// The call's `Start` was committed but its terminal never was: candidate for live repair
    /// (re-execution) when the function type allows it.
    Incomplete,
}

type EncodedResponse<Resp> = Box<(Box<Resp>, Vec<u8>)>;

/// Reads the request of the durable call whose `Start` is at `start_idx` in the oplog of
/// `agent_id`. A request that does not read makes that oplog unreadable at `start_idx`, with its
/// read class.
async fn download_recorded_request(
    oplog: &dyn Oplog,
    agent_id: &golem_common::model::AgentId,
    start_idx: OplogIndex,
    request: OplogPayload<HostRequest>,
) -> Result<HostRequest, WorkerExecutorError> {
    use crate::services::oplog::UnreadableOplog;

    oplog
        .download_payload_classified(request)
        .await
        .map_err(|error| {
            UnreadableOplog::of_payload(agent_id, "durable call request", start_idx, error).into()
        })
}

#[cfg(test)]
mod response_encoding_tests;

#[cfg(test)]
mod tests;

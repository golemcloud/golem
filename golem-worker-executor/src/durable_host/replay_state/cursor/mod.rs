mod attachments;
mod commit;
mod facts;
mod history;
mod io;
mod metadata;
mod reads;
mod retained;
mod selection;
mod settling;
pub use metadata::ReplayRead;
pub use reads::ReplayedInvocationResult;

pub(super) use commit::is_auto_skippable_hint;
pub use facts::{ClaimDelta, ClaimFacts};
pub use history::{AttachmentSlot, CallPin, FrameRef, FrameStore, ReplayHistory};
#[cfg(test)]
pub use metadata::read_error_tests::{append, open_primary_oplog};
use retained::host_internal_calls_are_replay_inert;
pub(super) use selection::{
    head_owner, is_custom_invocation_start, is_entity_invocation_start, scope_entry_owner,
    start_parent, terminal_kind, terminal_start_index,
};
#[cfg(test)]
pub(super) use selection::{missing_start_waits_for, nearest_active_body};
pub(super) use settling::historical_reconstruction_owner_failure;

use super::claims::{AdmissionRefusal, RecordedStart, StartClaim, matching_admission_refusal};
use super::{
    AbandonedStarts, AgentInvocationResult, AgentInvocationStartedEntry, Arc, AtomicBool,
    AtomicOplogIndex, AtomicReplayTransitionPhase, AtomicUsize, BlockedOn, BootstrapTail,
    BoundaryKind, CHUNK_SIZE, CancelDeliveries, CompletionMarker, CompletionMarkers, CursorState,
    DeletedRegions, DurableInvocationId, EntityAttribution, Future, GuestReadOrder, HashMap,
    HashSet, Hasher, HostFunctionName, InvocationBoundaries, InvocationContextStack,
    InvocationOverlap, LivePublicationOutcome, LogLevel, MetroHash128, MissingStart, Mutex,
    MutexGuard, Notify, Oplog, OplogEntry, OplogIndex, OplogOps, OplogRegion, OplogScopeProjection,
    Ordering, OrderingPoints, OwnedAgentId, PublishedPosition, QuotaClass, RecordedBoundary,
    ReplayCallHandle, ReplayCursor, ReplayDivergence, ReplayEvent, ReplayOverlap, ReplayStarts,
    ReplayState, ReplayStep, ReplayToLiveOutcome, ReplayTransitionPhase, Resolution, RetainedStart,
    RetainedStartCounts, ScannedRecoveryMetadata, SettledAt, StartClaimAttempt,
    StreamObservationOwner, StreamObservationPositions, TerminalRead, ToolAttachmentReconstruction,
    TransactionMarkers, WalkPark, WorkerExecutorError, debug, warn,
};
#[cfg(any(test, feature = "test-utils"))]
use super::{CardId, StoredCard};
use super::{ExportReturned, is_invocation_terminal_of, primary_invocation_terminal_id};
use crate::durable_host::PositionalRead;
use crate::durable_host::tool::operation::OwnerToolOperation;
use crate::services::oplog::UnreadableOplog;
use golem_common::model::oplog::payload::types::{
    SerializableToolAdmissionRefusal, SerializableToolPositionalRequest,
};

type PositionalAdmission = (OwnerToolOperation, SerializableToolPositionalRequest);

/// An in-progress cursor-advance transaction. Holds [`ReplayCursor::state`] for its whole lifetime
/// and is the only type permitted to advance the physical reader. Retained claims can separately
/// publish their claimed position in `last_replayed_non_hint_index`. Its methods may `await` oplog
/// reads / payload downloads while the lock is held (exactly as the old marker lock did), but they
/// never `await` a resolver receiver and never call a `ReplayState` method that re-acquires the
/// lock. It accumulates whether cursor progress should be signalled; the public entry point notifies
/// (via [`ReplayCursor::finish_tx`]) after the guard is dropped.
pub(super) struct CursorTx<'a> {
    pub(super) cursor: &'a ReplayCursor,
    pub st: io::TransactionState<'a, CursorState>,
    /// Normally released with the transaction. Consuming a `CompletionDelivered` marker transfers
    /// it to the matching [`ReplayDeliveryBarrier`] so no later transaction can advance first.
    advance_gate: Option<tokio::sync::OwnedMutexGuard<()>>,
    /// Set when this transaction's positional read parked at a `CompletionDelivered` marker.
    /// Optional readers use it to distinguish that global barrier from an ordinary predicate
    /// mismatch, which may be returned to their caller immediately.
    pub(super) blocked_on_completion_delivery: bool,
    /// Set when this transaction claimed a retained `Start` whose terminal the cursor had already
    /// committed: the claim was resolved on the spot, so no resolver awaiter remains for it.
    resolved_retained_claim: Option<OplogIndex>,
    prefetch: Option<retained::Prefetch>,
    /// Set while this transaction commits a retained `Start` or its attached terminal: the replay
    /// events recorded meanwhile (by the entry itself and the hints skipped after it) are deferred
    /// to that `Start` ([`RetainedStart::deferred_events`]) instead of being published. Holds the
    /// retained `Start` index and the index of the entry currently being committed past.
    retaining_for: Option<(OplogIndex, OplogIndex)>,
    notify_progress: bool,
}

/// Retained-record bookkeeping only. This capability cannot read or commit the physical head,
/// acquire an advance gate, or publish live. Lookahead for resolver prefetch is non-consuming.
pub(super) struct RetainedClaims<'a> {
    pub(super) cursor: &'a ReplayCursor,
    pub(super) st: &'a mut CursorState,
    resolved_retained_claim: &'a mut Option<OplogIndex>,
    prefetch: &'a mut Option<retained::Prefetch>,
    notify_progress: &'a mut bool,
}

/// What a cursor read does with an unclaimed durable-call `Start`.
enum UnclaimedStarts<'a> {
    /// Commit past the `Start` and retain it for its owner's claim (positional consumers, terminal
    /// drains, tail waits: readers that must not park on another operation's record).
    Retain,
    /// Leave the `Start` at the head and return `None` (a claim's head fast path: the head is
    /// simply not this claim's `Start`).
    Leave,
    /// Like `Leave`, but reserve a matching call before committing its Start.
    Claim(&'a mut Option<crate::durable_host::concurrent::ReplayCallBytes>),
}

/// The invocation-boundary rules a cursor read applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundaryRead {
    /// No invocation-boundary rule. The terminal of an open invocation whose export returned
    /// stays at the head for the open-anchor reader.
    None,
    /// The read of the terminal of an open invocation that records its result at the export's
    /// return. Retained `Start`s stay retained for the background work of the invocation.
    OpenAnchor,
    /// A walk to the end of an invocation whose guest tasks exited. It tolerates live-only
    /// abandoned durable-call records (see [`AbandonedStarts`]). With `settlement_after`, the
    /// anchor of an invocation that records its result at the export's return, the walk goes to
    /// the `AgentInvocationSettled` of that invocation after its background work ended: it stops
    /// once the cursor passed its settlement (any settlement in serial history, which rejects a
    /// foreign settlement), and a body that can
    /// still claim a retained `Start` keeps the delivery marker of that `Start` at the head.
    /// Without it the walk goes to the terminal of an invocation.
    ToleratingAbandoned {
        settlement_after: Option<OplogIndex>,
    },
}

impl BoundaryRead {
    fn tolerates_abandoned(self) -> bool {
        matches!(self, Self::ToleratingAbandoned { .. })
    }
}

/// The divergence of a read at an invocation boundary: the recorded history holds what
/// `recorded` describes at `oplog_index`, where the replay reached the end of the invocation.
pub(super) fn boundary_divergence(
    oplog_index: OplogIndex,
    recorded: String,
) -> WorkerExecutorError {
    WorkerExecutorError::replay_divergence(ReplayDivergence {
        oplog_index,
        expected: ReplayStep::described(recorded),
        actual: ReplayStep::invocation_end(),
        mismatched: Vec::new(),
        replay_start: None,
    })
}

/// Which unconditional positional reader parked, for [`CursorTx::check_parked_positional_read`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PositionalReader {
    /// A Store's ordinary positional read while its guest replays.
    Ordinary,
    /// The primary Store's walk to `AgentInvocationFinished` after the replayed guest produced
    /// its invocation result.
    InvocationBoundary,
}

/// The Store whose replay consumes an entry left at the cursor head, as the entry itself records
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HeadOwner {
    /// The entry does not record which Store appended it. A top-level `Start` is such an entry.
    Unattributed,
    /// The primary agent Store appended the entry.
    Agent,
    /// The entity body whose invocation `Start` is at this index appended the entry.
    EntityBody(OplogIndex),
    /// A nested `Start`: the durable call, scope or entity invocation whose `Start` is at this
    /// index owns it.
    ParentStart(OplogIndex),
}

/// What [`CursorTx::decide_missing_start`] does with the entry at the cursor head.
enum SiblingRecord {
    /// A `Start` that a concurrent guest call recorded: the cursor retains it for its owner.
    Retain(OplogIndex, Box<OplogEntry>),
    /// A record of the body of a retained entity invocation, which that body consumes once its
    /// invocation is claimed.
    BodyOfRetainedInvocation,
    /// Not a record of a concurrent guest call.
    None,
}

/// What the cursor knows about an entry that a scan passes at or after the cursor head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HeadDrainFacts {
    /// The entry is a `Start` that a claim already took ahead of the cursor.
    pub(super) claimed_ahead: bool,
    /// The entry is an `End` or `Cancelled` that a registered awaiter owns.
    pub(super) awaited_terminal: bool,
    /// A native guest read must acknowledge this active observation before advancement.
    pub(super) guest_observation: bool,
}

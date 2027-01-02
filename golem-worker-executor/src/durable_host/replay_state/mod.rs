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

use crate::durable_host::QuotaClass;
use crate::durable_host::attribution::ExportReturned;
use crate::durable_host::concurrent::{ReplayCallHandle, Resolution, ResolutionOutcome};
use crate::services::oplog::{Oplog, OplogOps};
use golem_common::model::card::{CardHolder, CardId, InvocationWalletPin, StoredCard};
use golem_common::model::component::ComponentRevision;
use golem_common::model::durable_stream::StreamAttachmentKey;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::{
    AtomicOplogIndex, DurableFunctionType, DurableInvocationId, EntityAttribution, LogLevel,
    OplogEntry, OplogIndex, OplogScopeProjection, ReplayDivergence, ReplayHostCall, ReplayStep,
    StartIdentityField,
};
use golem_common::model::regions::{DeletedRegions, OplogRegion};
use golem_common::model::{
    AgentFingerprint, AgentId, AgentInvocationPayload, AgentInvocationResult, OwnedAgentId,
    StreamId, Timestamp,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use metrohash::MetroHash128;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::hash::Hasher;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use tokio::sync::oneshot;
use tokio::sync::{Mutex, MutexGuard, Notify};
use tracing::{debug, warn};
use uuid::Uuid;

const CHUNK_SIZE: u64 = 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum ReplayEvent {
    Projected {
        event: Box<ReplayEvent>,
        receipt: crate::worker::owner_wallet::WalletReplayReceipt,
    },
    ReplayFinished,
    UpdateReplayed {
        new_revision: ComponentRevision,
    },
    InvocationWalletPinned {
        oplog_index: OplogIndex,
        wallet_pin: InvocationWalletPin,
    },
    CardInstalled {
        card: StoredCard,
        wallet_generation: u64,
    },
    CardDerived {
        card: StoredCard,
        wallet_generation: u64,
    },
    CardTransferStarted {
        transfer_id: Uuid,
        card_id: CardId,
        source_holder: CardHolder,
        target_holder: CardHolder,
        source_wallet_generation: u64,
    },
    CardTransferred {
        transfer_id: Uuid,
        source_card_id: CardId,
        installed_card_id: CardId,
        target_holder: CardHolder,
        card: StoredCard,
        target_wallet_generation: u64,
    },
    CardTransferConfirmed {
        transfer_id: Uuid,
        source_card_id: CardId,
        installed_card_id: CardId,
        target_holder: CardHolder,
    },
    CardRevokedCascade {
        card_ids: Vec<CardId>,
        local_wallet_generation: u64,
    },
    CardRevoked {
        card_id: CardId,
        wallet_generation: u64,
    },
    CardExpired {
        card_id: CardId,
        wallet_generation: u64,
    },
}

impl ReplayEvent {
    pub(crate) fn kind(&self) -> &Self {
        match self {
            Self::Projected { event, .. } => event.kind(),
            event => event,
        }
    }

    pub(crate) fn into_projection(
        self,
    ) -> (
        Self,
        Option<crate::worker::owner_wallet::WalletReplayReceipt>,
    ) {
        match self {
            Self::Projected { event, receipt } => (*event, Some(receipt)),
            event => (event, None),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgentInvocationStartedEntry {
    pub oplog_index: OplogIndex,
    pub idempotency_key: golem_common::model::InvocationId,
    pub invocation_payload: AgentInvocationPayload,
    pub invocation_context: InvocationContextStack,
    pub wallet_pin: InvocationWalletPin,
    pub ancestors: golem_common::base_model::InvocationAncestors,
}

/// A claimed `Start`: the replay handle for the claimed call plus the identity (`function_name`,
/// `durable_function_type`, `timestamp`) read from its `Start` entry. A replayed custom durable
/// invocation uses these fields to reconstruct the persisted invocation it returns to the guest.
pub struct ClaimedConcurrentStart {
    pub handle: ReplayCallHandle,
    pub function_name: HostFunctionName,
    pub durable_function_type: DurableFunctionType,
    pub timestamp: Timestamp,
}

struct SelectedStart {
    index: OplogIndex,
    revision: u64,
    entry: Result<(Box<OplogEntry>, tokio::sync::OwnedSemaphorePermit), WorkerExecutorError>,
}
/// Internal claim result. `Missing` is a completed semantic search with no matching `Start`;
/// payload loading and decoding failures remain errors and must not enter missing-claim recovery.
enum StartClaimAttempt {
    Load(OplogIndex, u64),
    Claimed(ReplayCallHandle, Box<OplogEntry>),
    Blocked(BlockedOn),
    Missing,
}

/// The decision on a `Start` claim that found no match, taken after the cursor moved past the
/// records of other owners ([`CursorTx::decide_missing_start`]).
enum MissingStart {
    /// The cursor reached the replay target: the call has no recorded `Start` and continues live.
    ReplayEnded,
    /// The cursor stopped at an entry that its owner can still consume.
    Blocked(BlockedOn),
}

/// Why a claim cannot be decided in its current cursor transaction, and therefore what it waits
/// for before it runs again.
enum BlockedOn {
    /// The cursor must move first: a reserved `CompletionDelivered` marker bounds the claim.
    CursorProgress,
    /// No matching `Start` was found, but the entry at the cursor head belongs to an entity body
    /// that is still active. The body, or the supervisor that drains its recorded terminal, can
    /// still consume that entry, so the missing `Start` is decided only after the cursor moves or
    /// the set of active bodies changes. The receiver was subscribed before the body was found
    /// active, so a body that settles afterwards always wakes the claim.
    ActiveBody(tokio::sync::watch::Receiver<HashSet<OplogIndex>>),
    /// The entry at the cursor head belongs to an entity body that is still active, or to the work
    /// that follows the terminal of an entity whose reconstruction is still held. Both receivers
    /// were subscribed before the entry was found, as for [`BlockedOn::ActiveBody`].
    Reconstruction {
        bodies: tokio::sync::watch::Receiver<HashSet<OplogIndex>>,
        fences: tokio::sync::watch::Receiver<HashSet<OplogIndex>>,
    },
}

impl BlockedOn {
    async fn wait(self, progress: std::pin::Pin<&mut tokio::sync::futures::Notified<'_>>) {
        match self {
            Self::CursorProgress => progress.await,
            Self::ActiveBody(mut bodies) => {
                tokio::select! {
                    _ = progress => {}
                    _ = bodies.changed() => {}
                }
            }
            Self::Reconstruction {
                mut bodies,
                mut fences,
            } => {
                tokio::select! {
                    _ = progress => {}
                    _ = bodies.changed() => {}
                    _ = fences.changed() => {}
                }
            }
        }
    }
}

mod abandoned;
mod claims;
mod cursor;
mod http;
mod owners;
mod resolution;
mod starts;

use abandoned::AbandonedStarts;
pub(crate) use claims::{
    CustomStartClaimOutcome, HostInternalCalls, ReplayStartClaimOutcome, StartClaim,
};
pub use cursor::{CallPin, FrameRef, FrameStore, ReplayRead};
pub use http::{HttpFrameIndex, HttpRequestFrames};
pub use resolution::OrderingPointReplay;
pub(crate) use starts::ReplayStarts;

/// Whether the invocations of the replayed agent may overlap in one Store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvocationOverlap {
    /// The agent type is serial: its invocations run one at a time, so an entry of another
    /// invocation at the head of a reader is a divergence.
    Serial,
    /// The agent type is not serial: a reader waits at the head for an entry that another open
    /// invocation can still consume.
    Overlapping,
}

impl InvocationOverlap {
    /// The overlap of the invocations of an agent of `agent_type`. An owner without an agent type
    /// (a component baseline or an oplog processor) is serial.
    pub fn of_agent_type(agent_type: Option<&golem_common::schema::AgentTypeSchema>) -> Self {
        match agent_type {
            Some(agent_type) if !agent_type.serial => Self::Overlapping,
            _ => Self::Serial,
        }
    }
}

/// The overlap of the replayed agent's invocations in each component revision that replay
/// passes through. Replay starts in the mode of the revision it starts at, and switches at every
/// `SuccessfulUpdate` it consumes to the mode of the update's target revision: the history after
/// an update was recorded under that revision's `serial` flag. Replay fails at an update whose
/// target revision has no mode here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayOverlap {
    initial: InvocationOverlap,
    updates: std::collections::BTreeMap<ComponentRevision, InvocationOverlap>,
}

impl ReplayOverlap {
    /// Serial from the start, for a history that contains no update.
    pub const SERIAL: Self = Self {
        initial: InvocationOverlap::Serial,
        updates: std::collections::BTreeMap::new(),
    };

    /// The mode `initial` of the revision replay starts at, and the mode of the target revision
    /// of every update the history can contain.
    pub fn new(
        initial: InvocationOverlap,
        updates: std::collections::BTreeMap<ComponentRevision, InvocationOverlap>,
    ) -> Self {
        Self { initial, updates }
    }

    /// The mode replay starts in.
    pub fn initial(&self) -> InvocationOverlap {
        self.initial
    }

    /// The mode of the history after a `SuccessfulUpdate` to `target`.
    fn after_update(
        &self,
        index: OplogIndex,
        target: ComponentRevision,
    ) -> Result<InvocationOverlap, WorkerExecutorError> {
        self.updates.get(&target).copied().ok_or_else(|| {
            WorkerExecutorError::runtime(format!(
                "the SuccessfulUpdate at {index} targets component revision {target}, whose \
                 invocation overlap was not resolved before replay"
            ))
        })
    }
}

#[derive(Debug, Clone)]
pub struct ReplayState {
    cursor: Arc<ReplayCursor>,
}

impl ReplayState {
    pub(super) fn register_quota_token(
        &self,
        id: golem_common::model::oplog::payload::QuotaTokenId,
        token: &crate::durable_host::quota::types::QuotaTokenHandle,
    ) -> Result<(), WorkerExecutorError> {
        self.cursor
            .quota_credit
            .lock()
            .unwrap()
            .register(id, token, self.is_live_published())
    }
}

impl ReplayState {
    /// Hides the host calls in progress in `resident_work` until this cursor publishes live, so
    /// that a call which replay repeats never looks like live work of the owner. A cursor of a
    /// never-live owner never shows them.
    pub fn show_host_calls_when_live(&self, resident_work: crate::worker::ResidentWork) {
        if self.is_live_published() {
            resident_work.publish_live();
        } else {
            resident_work.begin_replay();
        }
        let attached = self.cursor.resident_work.set(resident_work);
        debug_assert!(attached.is_ok(), "a cursor replays one owner");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplayToLiveRole {
    PrimaryAgent,
    NonPrimary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplayToLiveOutcome {
    Live {
        replay_target: OplogIndex,
    },
    ReplayResumed,
    /// The never-live owner's replay ended at the target. Replay events are released, but the
    /// cursor never becomes live.
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LivePublicationOutcome {
    Published,
    AlreadyLiveAtSameTarget,
    AlreadyEndedAtSameTarget,
    ReconstructionClaimsActive,
    OwnerFailed,
    ReplayResumed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum ReplayTransitionPhase {
    Replaying = 0,
    Settling = 1,
    Live = 2,
    /// The terminal phase of a never-live owner: settled like `Live`, but never live.
    Ended = 3,
}

#[derive(Debug)]
struct AtomicReplayTransitionPhase(AtomicU8);

impl AtomicReplayTransitionPhase {
    fn replaying() -> Self {
        Self(AtomicU8::new(ReplayTransitionPhase::Replaying as u8))
    }

    fn load(&self) -> ReplayTransitionPhase {
        match self.0.load(Ordering::Acquire) {
            0 => ReplayTransitionPhase::Replaying,
            1 => ReplayTransitionPhase::Settling,
            2 => ReplayTransitionPhase::Live,
            3 => ReplayTransitionPhase::Ended,
            _ => unreachable!("invalid replay transition phase"),
        }
    }

    fn begin_settling(&self) {
        let _ = self.0.compare_exchange(
            ReplayTransitionPhase::Replaying as u8,
            ReplayTransitionPhase::Settling as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    fn publish_live(&self) {
        self.0
            .store(ReplayTransitionPhase::Live as u8, Ordering::Release);
    }

    fn end_replay(&self) {
        self.0
            .store(ReplayTransitionPhase::Ended as u8, Ordering::Release);
    }

    fn resume_replay(&self) {
        self.0
            .store(ReplayTransitionPhase::Replaying as u8, Ordering::Release);
    }
}

/// The completion-delivery markers, keyed by the `Start` they refer to, with the positions of the
/// `CompletionDelivered` markers in oplog order, so a claim can ask whether a delivery boundary
/// lies in a range without visiting every marker.
#[derive(Debug, Default)]
struct CompletionMarkers {
    by_start: HashMap<OplogIndex, CompletionMarker>,
    delivered_at: std::collections::BTreeSet<OplogIndex>,
}

impl CompletionMarkers {
    fn get(&self, start_index: &OplogIndex) -> Option<&CompletionMarker> {
        self.by_start.get(start_index)
    }

    /// Records `marker` for the `Start` at `start_index` and returns the marker it replaced.
    fn insert(
        &mut self,
        start_index: OplogIndex,
        marker: CompletionMarker,
    ) -> Option<CompletionMarker> {
        let previous = self.by_start.insert(start_index, marker);
        if let Some(CompletionMarker::Delivered(index)) = previous {
            self.delivered_at.remove(&index);
        }
        if let CompletionMarker::Delivered(index) = marker {
            self.delivered_at.insert(index);
        }
        previous
    }

    fn is_empty(&self) -> bool {
        self.by_start.is_empty()
    }

    fn iter(&self) -> impl Iterator<Item = (&OplogIndex, &CompletionMarker)> {
        self.by_start.iter()
    }

    /// Drops the markers recorded after `target`.
    fn truncate_after(&mut self, target: OplogIndex) {
        self.by_start.retain(|_, marker| marker.index() <= target);
        self.delivered_at.retain(|index| *index <= target);
    }

    /// The `CompletionDelivered` positions in `range`, in oplog order.
    fn delivered_in(
        &self,
        range: impl std::ops::RangeBounds<OplogIndex>,
    ) -> impl Iterator<Item = OplogIndex> + '_ {
        self.delivered_at.range(range).copied()
    }
}
type TransactionMarkers = HashMap<OplogIndex, std::collections::BTreeMap<OplogIndex, OplogEntry>>;
/// The owner of a guest-consumed stream journal record: the scope `Start` that encloses the
/// read, and the agent invocation that made a read with no enclosing `Start`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StreamObservationOwner {
    parent: Option<OplogIndex>,
    invocation: Option<OplogIndex>,
}

type StreamObservationPositions = std::collections::BTreeMap<OplogIndex, StreamObservationOwner>;
type InvocationBoundaries = std::collections::BTreeMap<OplogIndex, RecordedBoundary>;
/// The visible `FilesystemOrderingPoint` markers, keyed by their anchor `Start` and point.
type OrderingPoints = HashMap<(OplogIndex, u64), OplogIndex>;
/// The visible `InvocationCancelDelivered` markers, keyed by their invocation and the entity
/// body Store that recorded them (`None` for the primary Store).
type CancelDeliveries =
    HashMap<(golem_common::model::InvocationId, Option<OplogIndex>), OplogIndex>;

/// The first visible `AttachmentActivated` record of each durable stream that the agent produces.
///
/// A fork copies these records with the stream IDs of its source, which derive from the identity
/// of the source, while its own streams have IDs of the fork. Only the position of a stream's
/// registration is the same in both, so a lookup starts from that position.
#[derive(Debug, Default)]
struct StreamActivations {
    first: HashMap<StreamId, OplogIndex>,
    /// The agent and the agents that it was forked from, as far as they recorded an activation.
    producers: HashSet<(EnvironmentId, AgentId, AgentFingerprint)>,
}

impl StreamActivations {
    fn record(&mut self, key: &StreamAttachmentKey, index: OplogIndex) {
        self.first.entry(key.stream_id).or_insert(index);
        self.producers.insert((
            key.producer_environment_id,
            key.producer,
            key.expected_producer_fingerprint,
        ));
    }

    /// Adds the records of a later range.
    fn extend(&mut self, later: Self) {
        for (stream_id, index) in later.first {
            self.first.entry(stream_id).or_insert(index);
        }
        self.producers.extend(later.producers);
    }

    fn truncate_after(&mut self, target: OplogIndex) {
        self.first.retain(|_, index| *index <= target);
    }

    fn first_of_stream_registered_at(&self, registration: OplogIndex) -> Option<OplogIndex> {
        self.producers
            .iter()
            .filter_map(|(environment_id, producer, fingerprint)| {
                let stream_id =
                    StreamId::derive(*environment_id, producer, *fingerprint, registration);
                self.first.get(&stream_id).copied()
            })
            .min()
    }
}

/// An invocation boundary in [`InvocationBoundaries`]: its kind and the invocation it belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RecordedBoundary {
    kind: BoundaryKind,
    /// Whether the invocation settles at this entry: at its `AgentInvocationSettled`, or at a
    /// terminal that awaits no settlement.
    settles: bool,
    invocation_id: golem_common::model::InvocationId,
}

/// The kind of a [`RecordedBoundary`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundaryKind {
    /// An `AgentInvocationStarted`.
    Started,
    /// An `AgentInvocationFinished`.
    Finished,
    /// An `AgentInvocationFailed` that no entity body recorded.
    LocalFailure,
    /// An `AgentInvocationSettled`.
    Settled,
}

/// Where [`ReplayState::walk_to_settlement`] found the end of an invocation's background
/// work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettledAt {
    /// The `AgentInvocationSettled` of the invocation is at this index.
    Recorded(OplogIndex),
    /// The replay range ends before the invocation's `AgentInvocationSettled`. The live run
    /// appends it.
    ReplayTail,
}

/// The entry at which a settlement walk ([`ReplayState::walk_to_settlement`]) waits for other
/// work of the agent, while it does. The driver of the Store reads it to decide the walk when the
/// agent is idle.
#[derive(Debug, Default)]
pub(crate) struct WalkPark(std::sync::atomic::AtomicU64);

impl WalkPark {
    pub(crate) fn index(&self) -> Option<OplogIndex> {
        match self.0.load(std::sync::atomic::Ordering::Acquire) {
            0 => None,
            index => Some(OplogIndex::from_u64(index)),
        }
    }

    fn set(&self, index: Option<OplogIndex>) {
        self.0.store(
            index.map_or(0, |index| index.as_u64()),
            std::sync::atomic::Ordering::Release,
        );
    }
}

/// Where the recorded terminal of a replayed invocation lies
/// ([`ReplayState::get_oplog_entry_agent_invocation_terminal_in_open_anchor`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalRead {
    /// At the export's return: the background work of the invocation replays meanwhile.
    AtReturn,
    /// After the invocation's own work ended (a method that uses streams), while other
    /// invocations of the agent may still replay.
    AfterOwnWork,
}

/// The recovery metadata that one scan of a visible oplog range collects.
struct ScannedRecoveryMetadata {
    history: cursor::ReplayHistory,
    completion_markers: CompletionMarkers,
    ordering_points: OrderingPoints,
    cancel_deliveries: CancelDeliveries,
    stream_activations: StreamActivations,
    stream_observations: StreamObservationPositions,
    transaction_markers: TransactionMarkers,
    claim_delta: cursor::ClaimDelta,
    invocation_boundaries: InvocationBoundaries,
}

/// The consuming invocation whose earlier retained Starts must be claimed before a native read
/// is delivered, including host-internal descendants of its imports. An open import that resolves
/// before it claims those descendants is the exception.
#[derive(Clone)]
pub(super) struct GuestReadOrder {
    pub anchor: OplogIndex,
}

/// Storage coordinates only; neither a Start claim nor permission to publish an effect.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HistoricalAttachmentWrite {
    pub(crate) start: OplogIndex,
    pub(crate) end: golem_common::model::oplog::attachment::AcceptedAttachmentWriteEnd,
    pub(crate) original_typed_read: Option<OplogIndex>,
}

pub(crate) struct AttachmentRangeValidation {
    index: OplogIndex,
    observation: golem_common::model::oplog::attachment::ToolAttachmentReadObservation,
    digest: [u8; 32],
}

#[derive(Debug, Clone)]
struct AttachmentStartOwnership {
    parent: Option<OplogIndex>,
    observational_owner: Option<OplogIndex>,
    custom_root: bool,
    retained: Option<Arc<cursor::AttachmentSlot>>,
}

#[derive(Debug, Default, Clone)]
struct ToolAttachmentReconstruction {
    starts: std::collections::BTreeMap<OplogIndex, AttachmentStartOwnership>,
    custom_subtree_members: HashSet<OplogIndex>,
    accepted: HashMap<OplogIndex, OplogIndex>,
    accepted_by_operation: HashMap<
        (
            golem_common::model::oplog::attachment::ToolAttachmentId,
            u64,
        ),
        Option<OplogIndex>,
    >,
    completed: HashSet<OplogIndex>,
    boundaries: HashSet<OplogIndex>,
    requests: HashMap<
        OplogIndex,
        golem_common::model::oplog::payload::tool_attachment::ToolAttachmentWriteRequest,
    >,
    terminal_requests:
        HashMap<OplogIndex, golem_common::model::oplog::attachment::ToolAttachmentId>,
    history: golem_common::model::oplog::attachment::ToolAttachmentHistory,
    source_observations: HashMap<OplogIndex, Vec<OplogIndex>>,
    resident: HashMap<
        golem_common::model::oplog::attachment::ToolAttachmentId,
        super::tool::attachment::WeakAttachmentController,
    >,
    crossed_controls: HashSet<OplogIndex>,
    controls_by_attachment:
        HashMap<golem_common::model::oplog::attachment::ToolAttachmentId, Vec<OplogIndex>>,
    pending_writes: HashMap<
        golem_common::model::oplog::attachment::ToolAttachmentId,
        std::collections::BTreeSet<OplogIndex>,
    >,
    logical_observations: HashMap<
        (
            golem_common::model::oplog::attachment::ToolAttachmentId,
            golem_common::model::InvocationId,
            u64,
        ),
        (OplogIndex, Option<OplogIndex>),
    >,
}

impl ToolAttachmentReconstruction {
    fn retain_attachment_owners(
        &mut self,
        history: &cursor::ReplayHistory,
    ) -> Result<(), WorkerExecutorError> {
        // Only attachment operations and their ancestors need ownership after replay.
        // Stage their slots before publication, while reservation can still fail.
        let mut pending: Vec<_> = self
            .requests
            .keys()
            .chain(self.terminal_requests.keys())
            .copied()
            .collect();
        for control in self.history.controls.values() {
            pending.extend(control.producer_start);
            pending.extend(control.entity_parent_start);
        }
        while let Some(index) = pending.pop() {
            if let Some(owner) = self.starts.get_mut(&index)
                && owner.retained.is_none()
            {
                owner.retained = Some(history.attachment_slot()?);
                pending.extend(owner.parent);
                pending.extend(owner.observational_owner);
            }
        }
        Ok(())
    }

    fn retire_unreferenced_owners(&mut self) {
        self.starts.retain(|_, owner| owner.retained.is_some());
        self.custom_subtree_members
            .retain(|index| self.starts.contains_key(index));
        self.custom_subtree_members.shrink_to_fit();
    }

    fn retain(&mut self, visible: impl Fn(OplogIndex) -> bool) {
        self.crossed_controls.retain(|index| visible(*index));
        self.boundaries.retain(|index| visible(*index));
        self.starts.retain(|index, _| visible(*index));
        self.accepted
            .retain(|start, end| visible(*start) && visible(*end));
        self.completed
            .retain(|start| self.accepted.contains_key(start));
        for (end, write) in &mut self.history.writes {
            write.retained &=
                visible(*end) && visible(write.start) && visible(write.attachment.creation_start);
        }
        for (index, control) in &mut self.history.controls {
            control.retained &= visible(*index)
                && control.producer_start.is_none_or(&visible)
                && control.entity_parent_start.is_none_or(&visible)
                && visible(control.attachment.creation_start);
        }
        self.index_logical_observations();
    }

    fn truncate(&mut self, target: OplogIndex) {
        self.retain(|index| index <= target);
        self.requests.retain(|index, _| *index <= target);
        self.terminal_requests.retain(|index, _| *index <= target);
        self.history.writes.retain(|index, _| *index <= target);
        self.history
            .observations
            .retain(|index, _| *index <= target);
        self.history.controls.retain(|index, _| *index <= target);
        self.index_logical_observations();
    }

    fn index_logical_observations(&mut self) {
        use golem_common::model::oplog::attachment::ToolAttachmentReadOutcome;

        self.logical_observations.clear();
        self.source_observations.clear();
        self.controls_by_attachment.clear();
        self.pending_writes.clear();
        self.accepted_by_operation.clear();
        self.custom_subtree_members.clear();
        // Custom bodies own reconstruction of their observational effects. Their old
        // descendants are replay-inert even when the custom root reexecutes live.
        for (index, ownership) in &self.starts {
            if ownership.custom_root
                || ownership
                    .parent
                    .is_some_and(|parent| self.custom_subtree_members.contains(&parent))
                || ownership
                    .observational_owner
                    .is_some_and(|owner| self.custom_subtree_members.contains(&owner))
            {
                self.custom_subtree_members.insert(*index);
            }
        }
        for (index, control) in &self.history.controls {
            if control.retained
                && !control
                    .producer_start
                    .is_some_and(|start| self.custom_subtree_members.contains(&start))
                && !control
                    .entity_parent_start
                    .is_some_and(|start| self.custom_subtree_members.contains(&start))
            {
                self.controls_by_attachment
                    .entry(control.attachment)
                    .or_default()
                    .push(*index);
            }
        }
        for (start, end) in &self.accepted {
            if self.custom_subtree_members.contains(start) {
                continue;
            }
            let request = &self.requests[start];
            self.accepted_by_operation
                .entry((request.attachment, request.operation_ordinal))
                .and_modify(|entry| *entry = None)
                .or_insert(Some(*start));
            if !self.completed.contains(start) {
                let attachment = self.history.writes[end].attachment;
                self.pending_writes
                    .entry(attachment)
                    .or_default()
                    .insert(*end);
            }
        }
        for (index, read) in &self.history.observations {
            if self.history.source_was_removed(read) {
                continue;
            }
            let key = (read.attachment, read.logical_invocation, read.ordinal);
            if read.reobserves.is_none() {
                self.logical_observations.insert(key, (*index, None));
                if let ToolAttachmentReadOutcome::TypedChunk(end)
                | ToolAttachmentReadOutcome::RawBytes { end, .. } = read.outcome
                {
                    self.source_observations
                        .entry(end.0)
                        .or_default()
                        .push(*index);
                }
            }
            if self.boundaries.contains(index)
                && let Some((_, boundary)) = self.logical_observations.get_mut(&key)
            {
                *boundary = Some(*index);
            }
        }
    }

    fn refresh_controller(
        &self,
        attachment: golem_common::model::oplog::attachment::ToolAttachmentId,
    ) -> Result<(), WorkerExecutorError> {
        let Some(controller) = self
            .resident
            .get(&attachment)
            .and_then(|weak| weak.upgrade())
        else {
            return Ok(());
        };
        for index in self
            .controls_by_attachment
            .get(&attachment)
            .into_iter()
            .flatten()
        {
            if !self.crossed_controls.contains(index) {
                continue;
            }
            let pending = self
                .pending_writes
                .get(&attachment)
                .is_some_and(|writes| writes.range(..*index).next().is_some());
            controller
                .restore_control(&self.history.controls[index].transition, *index, pending)
                .map_err(|error| {
                    WorkerExecutorError::runtime(format!(
                        "cannot restore attachment control at {index}: {error}"
                    ))
                })?;
        }
        Ok(())
    }

    fn pending_under(&self, root: OplogIndex, before: Option<OplogIndex>) -> bool {
        self.accepted.iter().any(|(start, end)| {
            if before.is_some_and(|marker| *end >= marker)
                || self.completed.contains(start)
                || self.custom_subtree_members.contains(start)
            {
                return false;
            }
            let mut current = Some(*start);
            while let Some(index) = current {
                if index == root {
                    return true;
                }
                current = self
                    .starts
                    .get(&index)
                    .and_then(|ownership| ownership.parent);
            }
            false
        })
    }
}

/// The shared replay cursor: the position reached in the oplog, the target it replays up to, and
/// every piece of state mutated while advancing it.
///
/// Advancing the physical reader is a multi-`await` read-modify-commit transaction (oplog reads,
/// payload downloads), not a single CAS. [`Self::tx`] acquires both the advance gate and
/// [`Self::state`] for a [`cursor::CursorTx`]. Retained claims need only `state`: they use history
/// already passed by the reader and cannot advance it or publish live.
///
/// Hot, read-only position queries (`at_replay_tail`, `last_replayed_index`, …) read [`Self::position`]
/// and [`Self::replay_target`] without taking the lock. Physical and claimed-position publication
/// happens while `state` is held; retained claims can publish `last_replayed_non_hint_index`
/// without moving the physical reader. `replay_target` is set at phase boundaries
/// (`set_replay_target`, before replay resumes) rather than during an advance.
#[derive(Debug)]
struct ReplayCursor {
    history: cursor::ReplayHistory,
    target_update: Mutex<()>,
    owned_agent_id: OwnedAgentId,
    oplog: Arc<dyn Oplog>,
    open_calls: Arc<owners::OpenCalls>,
    wallet: Option<Arc<crate::worker::owner_wallet::OwnerWallet>>,
    quota_credit: std::sync::Mutex<crate::durable_host::quota::types::QuotaReplayState>,
    /// The resident work of the owner that this cursor replays; see
    /// [`ReplayState::show_host_calls_when_live`].
    resident_work: std::sync::OnceLock<crate::worker::ResidentWork>,
    /// `Some` for a cursor over the bootstrap block of a core initializer: it records no replay
    /// events, and its live switch publishes only its own phase.
    bootstrap: Option<BootstrapTail>,
    /// The owner is a never-live sandbox fork: the cursor ends in `Ended` and never publishes
    /// live.
    never_live: bool,
    /// Set while the core initializer runs on this main cursor. A never-live owner refuses to
    /// end its replay then, since the history before the update point has not replayed.
    initializer_running: AtomicBool,
    owner_tool_operations: Arc<crate::durable_host::tool::operation::OwnerToolOperations>,
    /// Serializes every cursor-advance transaction. A transaction that consumes a
    /// `CompletionDelivered` marker transfers this guard to the matching replay delivery token;
    /// no later oplog entry can be consumed until the actual guest-delivery boundary acknowledges
    /// and releases it.
    advance_gate: Arc<tokio::sync::Mutex<()>>,
    /// A suspended positional transaction or a marked claim awaiting materialization.
    /// State-only retained claims can still progress, but no new advance may begin.
    buffered_reads: AtomicUsize,
    /// Distinguishes an unacknowledged guest delivery from an ordinary cursor transaction.
    delivery_in_progress: AtomicBool,
    /// The reads of invocation terminals in progress ([`TerminalReadInProgress`]). A read can
    /// consume its terminal, and with it the hints after it, before its invocation receives the
    /// terminal, so the replay of a busy period is not drained while one runs.
    terminal_reads: AtomicUsize,
    /// Set when replay cannot reproduce a recorded successful delivery (for example, the guest
    /// cancels the completion after its delivery marker was consumed). Every subsequent cursor
    /// transaction fails with this same deterministic replay error.
    delivery_failure: std::sync::Mutex<Option<WorkerExecutorError>>,
    /// Guest-consumed journal positions, with their durable scope owner. Host projections are
    /// ordinary hints; guest records reserve the cursor until the native read observer fires.
    stream_observations: std::sync::Mutex<StreamObservationPositions>,
    /// Whether the agent's invocations may overlap in one Store, in each revision replay passes
    /// through.
    overlap: ReplayOverlap,
    /// The visible invocation boundaries up to the replay target, with their invocation ids: the
    /// `AgentInvocationStarted` entries, the invocation terminals and the
    /// `AgentInvocationSettled` entries. Built and kept in sync with the
    /// visible prefix by the same scans as the delivery markers; an entry in a deleted region is
    /// not visible. A delivery wait looks up its invocation boundary here instead of reading the
    /// oplog, and the settlement walks find the `AgentInvocationSettled` entries the cursor passed
    /// here.
    invocation_boundaries: std::sync::Mutex<InvocationBoundaries>,
    /// Published physical and claimed positions. Lock-free reads; writes hold `state`.
    position: PublishedPosition,
    /// The oplog index replay runs up to. Read lock-free everywhere; set at phase boundaries via
    /// [`ReplayState::set_replay_target`] (and clamped to the current head when switching to live),
    /// not as part of a cursor-advance transaction.
    replay_target: AtomicOplogIndex,
    /// Cursor exhaustion is published before historical reconstruction validation so resolver
    /// incompletes can wake without exposing live owner admission. Only the primary transition
    /// publishes `Live`, after every completed reconstruction fence validates.
    transition_phase: AtomicReplayTransitionPhase,
    /// The cursor lock. Guards every piece of state a cursor-advance transaction touches, including
    /// the concurrent-replay resolver. Held across the transaction's internal `await`s (oplog reads,
    /// payload downloads), but never while a call is parked on its resolution / cursor progress — an
    /// awaiter releases it before sleeping (see [`ReplayState::await_resolution_outcome`]) — and no
    /// operation performed while it is held re-acquires it.
    state: Mutex<CursorState>,
    /// Counts of the retained entries in [`CursorState::starts`]: unclaimed `Start`s the cursor
    /// has already committed past, in total and per quota class. Written while `state` is held
    /// and read lock-free so durable-call admission and quota charging can tell "the cursor is
    /// exhausted" apart from "every recorded call has been
    /// claimed" — and whether a recorded call charged to a given quota is still waiting for its
    /// owner — without queueing on the cursor lock from a Store-holding host call.
    unclaimed_retained_starts: RetainedStartCounts,
    /// Resolver-owned reconstruction population registered atomically with entity `Start` claims.
    /// This shared view is used only for waiting and active-body subscriptions outside the cursor
    /// lock; resolver registration, incomplete release, and guard settlement own all mutations.
    reconstruction_claims: Arc<crate::durable_host::concurrent::ReconstructionClaimState>,
    /// Guest-delivery outcomes for successful durable calls, keyed by the call's `Start` index.
    /// `CompletionDiscarded` prevents replay from delivering the response; `CompletionDelivered`
    /// delays delivery until the cursor reaches the marker's physical position. The marker always
    /// lies after its `End`, so replay scans the visible replayed range (from the execution
    /// snapshot, if any) before resolving any `End`.
    /// Target growth rescans exactly the newly visible range, and live marker recording extends
    /// the same map.
    ///
    /// A `std` mutex (like `log_hashes`) rather than part of [`CursorState`]: the live marker
    /// recorder is an owned tokio task that must not queue on the cursor lock, and all accesses
    /// are short synchronous map operations that never hold the lock across an `await`.
    completion_markers: std::sync::Mutex<CompletionMarkers>,
    /// The visible `FilesystemOrderingPoint` markers, built and kept in sync with the visible
    /// prefix by the same scans as the delivery markers. An ordering point that finds its marker
    /// here replays at the marker; one that does not ran after the recorded history, so it runs
    /// live once replay is naturally exhausted.
    ordering_points: std::sync::Mutex<OrderingPoints>,
    /// The visible `InvocationCancelDelivered` markers, built and kept in sync with the visible
    /// prefix by the same scans as the delivery markers. A delivery that finds its marker here
    /// replays at the marker; one that does not took place after the recorded history.
    cancel_deliveries: std::sync::Mutex<CancelDeliveries>,
    /// The first visible attachment to each produced stream, built and kept in sync with the
    /// visible prefix by the same scans as the delivery markers.
    stream_activations: std::sync::Mutex<StreamActivations>,
    /// Transaction protocol markers are resolved by scope owner, never by cursor position.
    transaction_markers: std::sync::Mutex<TransactionMarkers>,
    /// Retained accepted output writes and their ancestor links, independent of Start claims
    /// and acknowledgment disposition. Contains no argument or output bytes.
    tool_attachment_reconstruction: std::sync::Mutex<ToolAttachmentReconstruction>,
    /// Raw validation cannot use a consumer's offered-buffer slot: a consumer may
    /// hold that slot while waiting for the producer acknowledgment being validated.
    attachment_validation_slot: tokio::sync::Semaphore,
    /// Hashes of log entries persisted since the last read non-hint oplog entry, with their
    /// number of occurrences. A counted multiset (not a set) because large or repetitive
    /// stdout/stderr output regularly produces identical consecutive log entries, each of which
    /// must be deduplicated exactly once on re-run.
    ///
    /// Deliberately *not* part of [`CursorState`]: `seen_log`/`remove_seen_log` are called from
    /// the stdio host-call path, which runs on store-keeping wasm fibers, and must never queue on
    /// the cursor lock — a transaction holds that lock across oplog IO from store-polled futures,
    /// which can deadlock the store (wasmtime#11869/#11870). This std mutex is only ever held for
    /// synchronous set operations, never across an `await`.
    log_hashes: std::sync::Mutex<HashMap<(u64, u64), usize>>,
    /// Replay events (updates, forks, replay-finished) encountered while reading the oplog,
    /// pending consumption by [`ReplayState::take_new_replay_events`].
    ///
    /// A `std` mutex (like `log_hashes`) rather than part of [`CursorState`]: the consumer is the
    /// durable-call begin path, which also runs from p2 `&mut self` host calls that hold exclusive
    /// store access and therefore must never queue on the cursor lock (a transaction holds that
    /// lock across oplog IO from store-polled futures, which can deadlock the store). Accesses are
    /// short synchronous vector operations, never held across an `await`.
    pending_replay_events: std::sync::Mutex<Vec<ReplayEvent>>,
    /// Fired (via `notify_waiters`) after a transaction that advanced the cursor, registered a
    /// resolver awaiter, or switched to live commits and releases [`Self::state`]. A durable call
    /// suspended in [`ReplayState::await_resolution_outcome`] — because its `End`/`Cancelled` is not
    /// yet at the cursor head while a concurrently-replaying sibling owns it — wakes on this to
    /// re-drive the cursor. Resolver delivery is the primary wakeup; this covers the "another
    /// consumer advanced the cursor past my blocker" case that a oneshot alone cannot.
    progress: Notify,
    /// Counts the times a `Start` claim began to wait because an active entity body owns the
    /// cursor head. Tests use it to observe that a claim is parked in that state.
    #[cfg(test)]
    active_body_waits: tokio::sync::watch::Sender<u64>,
    #[cfg(test)]
    primary_publication_gate:
        std::sync::Mutex<Option<(Arc<tokio::sync::Barrier>, Arc<tokio::sync::Barrier>)>>,
    #[cfg(test)]
    retained_claim_miss: std::sync::Mutex<Option<oneshot::Sender<()>>>,
}

/// What a bootstrap cursor does when its initializer makes a durable call after the recorded
/// block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BootstrapTail {
    /// The call diverges: the block must hold every durable call of the initializer.
    Strict,
    /// The call continues live and appends after the block.
    Live,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompletionMarker {
    Delivered(OplogIndex),
    Discarded(OplogIndex),
}

/// Ownership of the cursor gate after a guest observation record or a filesystem ordering point
/// has been consumed. Only its actual boundary may acknowledge it: the guest delivery of an
/// observation, or the end of the ordering point on the host. Later cursor transactions remain
/// blocked until then.
pub struct ReplayDeliveryBarrier {
    replay_state: ReplayState,
    boundary: String,
    gate: Option<tokio::sync::OwnedMutexGuard<()>>,
}

/// A read of an invocation terminal in progress, from its start until the read returns the
/// terminal to its invocation.
pub struct TerminalReadInProgress(ReplayState);

impl Drop for TerminalReadInProgress {
    fn drop(&mut self) {
        self.0.cursor.terminal_reads.fetch_sub(1, Ordering::AcqRel);
        self.0.cursor.progress.notify_waiters();
    }
}

impl ReplayState {
    pub fn pin_call(&self, start: OplogIndex) -> Option<Arc<CallPin>> {
        self.cursor.history.pin_call(start)
    }

    pub async fn entity_root_request(
        &self,
        index: OplogIndex,
    ) -> Result<
        golem_common::model::oplog::OplogPayload<golem_common::model::oplog::HostRequest>,
        WorkerExecutorError,
    > {
        use golem_common::model::oplog::{HostPayloadPair, host_functions::GolemEntityInvoke};
        match self.cursor.history.start(index).await? {
            OplogEntry::Start {
                function_name,
                request: Some(request),
                ..
            } if function_name == GolemEntityInvoke::HOST_FUNCTION_NAME => Ok(request),
            _ => Err(WorkerExecutorError::unexpected_oplog_entry(
                index,
                "root entity invocation Start with request",
                "invalid root entity invocation reference",
            )),
        }
    }

    /// Marks a read of an invocation terminal in progress until the returned value is dropped.
    pub fn begin_terminal_read(&self) -> TerminalReadInProgress {
        self.cursor.terminal_reads.fetch_add(1, Ordering::AcqRel);
        TerminalReadInProgress(self.clone())
    }
}

impl ReplayDeliveryBarrier {
    fn new(
        replay_state: ReplayState,
        boundary: String,
        gate: tokio::sync::OwnedMutexGuard<()>,
    ) -> Self {
        replay_state
            .cursor
            .delivery_in_progress
            .store(true, Ordering::Release);
        Self {
            replay_state,
            boundary,
            gate: Some(gate),
        }
    }

    pub(in crate::durable_host) fn acknowledge(mut self) {
        self.replay_state
            .cursor
            .delivery_in_progress
            .store(false, Ordering::Release);
        self.gate.take();
        self.replay_state.cursor.progress.notify_waiters();
    }

    pub(in crate::durable_host) fn fail(self, reason: impl Into<String>) {
        let error = WorkerExecutorError::runtime(format!(
            "replay could not reproduce {}: {}",
            self.boundary,
            reason.into()
        ));
        self.fail_with(error);
    }

    /// Fails the replay with `error`, whose type decides how the agent recovers.
    pub(in crate::durable_host) fn fail_with(mut self, error: WorkerExecutorError) {
        self.replay_state.record_delivery_failure(error);
        self.replay_state
            .cursor
            .delivery_in_progress
            .store(false, Ordering::Release);
        self.gate.take();
        self.replay_state.cursor.progress.notify_waiters();
    }
}

impl Drop for ReplayDeliveryBarrier {
    fn drop(&mut self) {
        if self.gate.is_some() {
            self.replay_state.record_delivery_failure(WorkerExecutorError::runtime(format!(
                "replay delivery barrier for {} was dropped before the recorded guest-delivery boundary",
                self.boundary
            )));
            self.replay_state
                .cursor
                .delivery_in_progress
                .store(false, Ordering::Release);
            self.gate.take();
            self.replay_state.cursor.progress.notify_waiters();
        }
    }
}

impl CompletionMarker {
    fn index(self) -> OplogIndex {
        match self {
            Self::Delivered(index) | Self::Discarded(index) => index,
        }
    }

    fn entry_name(self) -> &'static str {
        match self {
            Self::Delivered(_) => "CompletionDelivered",
            Self::Discarded(_) => "CompletionDiscarded",
        }
    }
}

/// The published, lock-free-readable cursor position. The index fields are written only while
/// [`ReplayCursor::state`] is held, through a gated transaction or a retained claim;
/// `has_seen_logs` is written only while [`ReplayCursor::log_hashes`] is held.
#[derive(Debug)]
struct PublishedPosition {
    /// The oplog index of the last replayed entry.
    last_replayed_index: AtomicOplogIndex,
    /// The oplog index of the last non-hint entry the replaying guest has logically consumed. A
    /// retained, still-unclaimed `Start` (and the terminal attached to it) is physically behind
    /// the cursor but not published here until its owner claims it: a durable call that derives
    /// its position from this index (`begin_function` without a scope) must observe the same value
    /// the live run observed as the oplog tip before its own `Start` was appended.
    last_replayed_non_hint_index: AtomicOplogIndex,
    /// Fast-path flag for [`ReplayState::seen_log`]: whether any log hint was recorded since the
    /// last non-hint entry, so the common "no logs" case avoids locking.
    has_seen_logs: AtomicBool,
}

/// The mutable state a cursor-advance transaction owns. Reachable only by locking
/// [`ReplayCursor::state`]; this is the single thing the "cursor lock" protects.
#[derive(Debug)]
struct CursorState {
    // A retained Start is not claimable until all of its trailing hints have committed.
    suspended_retention: Option<OplogIndex>,
    quota_starts: HashMap<OplogIndex, OplogEntry>,
    last_quota_credit_end: Option<OplogIndex>,
    /// Whether the invocations of the history at the cursor may overlap: the mode of the
    /// revision replay started at, or of the target of the last `SuccessfulUpdate` consumed.
    invocation_overlap: InvocationOverlap,
    skipped_regions: DeletedRegions,
    next_skipped_region: Option<OplogRegion>,
    initial_snapshot_skip_end: Option<OplogIndex>,
    entity_replay_progress: golem_common::model::EntityReplayProgress,
    entity_replay_horizon: OplogIndex,
    /// Enclosing, still-open entities of processed Starts. Protocol-parent routes survive their
    /// own terminal, but disappear once their last enclosing entity reaches its terminal.
    entity_start_routes: HashMap<OplogIndex, Vec<OplogIndex>>,
    /// Reverse routes let an entity terminal retire only that entity's subtree membership.
    entity_route_members: HashMap<OplogIndex, HashSet<OplogIndex>>,
    /// Set after consuming a `CompletionDelivered` marker. Its following hints cannot be skipped
    /// until the delivery barrier is acknowledged, because doing so would advance replay beyond
    /// the recorded guest callback boundary.
    skip_hints_after_delivery: bool,
    /// The speculative head parked by a positional reader.
    replay_buffer: ReplayBuffer,
    /// Retained Starts and claimed replay obligations, keyed by their Start index. All lifecycle
    /// mutations share the cursor lock: retention, ahead consumption, registration and terminal
    /// routing cannot race. Explicit unregistration outside a transaction re-acquires this lock.
    starts: ReplayStarts,
    /// Replay-inert subtrees. Completed custom durable invocations replay as one logical subtree:
    /// once a root `Start` is claimed, descendant `Start`s are replay-inert implementation details
    /// of that recorded operation and are drained with their terminals while resolving the root.
    /// The host-internal calls of a call that the guest cancelled before it delivered anything are
    /// drained the same way: replay parks the call at its recorded cancellation and never makes
    /// them again. Each known member maps directly to its root.
    custom_subtrees: HashMap<OplogIndex, OplogIndex>,
    /// The lifecycle of every invocation the cursor started, and the owners of the committed
    /// `Start`s.
    owners: owners::OwnerMap,
    facts: cursor::ClaimFacts,
}

/// Whether `entry` is the primary invocation terminal (`AgentInvocationFinished`, or an
/// `AgentInvocationFailed` that no entity body recorded) of `invocation_id`.
fn is_invocation_terminal_of(
    entry: &OplogEntry,
    invocation_id: &golem_common::model::InvocationId,
) -> bool {
    primary_invocation_terminal_id(entry) == Some(invocation_id)
}

fn primary_invocation_terminal_id(
    entry: &OplogEntry,
) -> Option<&golem_common::model::InvocationId> {
    match entry {
        OplogEntry::AgentInvocationFinished { invocation_id, .. }
        | OplogEntry::AgentInvocationFailed {
            entity_parent_start_index: None,
            invocation_id,
            ..
        } => Some(invocation_id),
        _ => None,
    }
}

impl CursorState {
    /// Whether `entry` is the primary invocation terminal of an open invocation that records its
    /// result at the export's return, and whose export returned. Only the open-anchor reader
    /// consumes such a terminal.
    fn is_returned_open_invocation_terminal(&self, entry: &OplogEntry) -> bool {
        primary_invocation_terminal_id(entry)
            .and_then(|id| self.owners.open_invocation(id))
            .is_some_and(|(_, open)| open.has_returned())
    }

    /// Whether the entry buffered at the cursor head is the primary invocation terminal of an
    /// open invocation whose export returned.
    fn returned_open_invocation_terminal_at_head(&self) -> bool {
        self.replay_buffer
            .front()
            .is_some_and(|(_, entry)| self.is_returned_open_invocation_terminal(entry))
    }
}

#[derive(Debug, Default)]
struct ReplayBuffer {
    head: Option<Box<((OplogIndex, OplogEntry), tokio::sync::OwnedSemaphorePermit)>>,
}

impl ReplayBuffer {
    fn front(&self) -> Option<&(OplogIndex, OplogEntry)> {
        self.head.as_deref().map(|(entry, _)| entry)
    }

    fn clear(&mut self) {
        self.head = None;
    }

    fn is_empty(&self) -> bool {
        self.head.is_none()
    }

    fn park(
        &mut self,
        index: OplogIndex,
        entry: OplogEntry,
        bytes: tokio::sync::OwnedSemaphorePermit,
    ) {
        self.head = Some(Box::new(((index, entry), bytes)));
    }
}

/// One retained entry of [`CursorState::starts`].
#[derive(Debug)]
struct RetainedStart {
    entry: OplogEntry,
    pin: Arc<CallPin>,
    buffered_bytes: Arc<std::sync::Mutex<tokio::sync::OwnedSemaphorePermit>>,
    /// Entity membership at this Start's position, independent of later route retirement.
    enclosing_entities: Vec<OplogIndex>,
    /// The committed `End`/`Cancelled` closing this `Start`, once the cursor has reached it.
    terminal: Option<(OplogIndex, OplogEntry)>,
    /// Replay events of the entries the cursor committed past on this `Start`'s behalf: the
    /// `Start` itself, its attached terminal, and the hint entries trailing each of them, keyed
    /// by the index they were recorded at. A reader that is not this call's owner must not make
    /// these effects visible: the owner observes them only once it consumes the `Start`
    /// (a `CardDerived` audit hint is looked up by the call that replays the terminal it
    /// follows), so they are published when the `Start` leaves the retained map.
    deferred_events: Vec<(OplogIndex, ReplayEvent)>,
}

/// Lock-free publication of how many retained `Start`s [`CursorState::starts`] holds, in total
/// and per [`QuotaClass`]. Copies the registry's incremental summary whenever retention changes
/// (only under a held [`ReplayCursor::state`] lock); each counter is read independently, so
/// readers see a consistent value per counter but need no snapshot across them.
#[derive(Debug, Default)]
struct RetainedStartCounts {
    total: AtomicUsize,
    http: AtomicUsize,
    rpc: AtomicUsize,
}

impl RetainedStartCounts {
    fn publish(&self, retained: &starts::RetainedSummary) {
        self.total.store(retained.total, Ordering::Release);
        self.http.store(retained.http, Ordering::Release);
        self.rpc.store(retained.rpc, Ordering::Release);
    }

    fn any(&self) -> bool {
        self.total.load(Ordering::Acquire) > 0
    }

    fn any_charged_to(&self, quota: QuotaClass) -> bool {
        let counter = match quota {
            QuotaClass::Http => &self.http,
            QuotaClass::Rpc => &self.rpc,
        };
        counter.load(Ordering::Acquire) > 0
    }
}

#[cfg(test)]
mod tests;

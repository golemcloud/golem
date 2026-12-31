//! The owners of the `Start`s a replay cursor committed.
//!
//! Every committed `Start` gets its owner from one function of its recorded fields and of the
//! owners of earlier entries ([`OwnerMap::record_owner`]):
//!
//! 1. the anchor of its invocation id, resolved through entity and custom `Start`s to an
//!    invocation, which may already have closed;
//! 2. else its `parent_start_index` or `observational_owner`;
//! 3. else [`InvocationOwner::AgentLevel`].
//!
//! A reference that does not resolve to an earlier committed entry is an [`Orphan`]: committing a
//! `Start` whose owner is an orphan is a divergence. A parent or observational owner that resolves
//! to no owner counts as pruned only when it is a committed `Start` whose owner a close dropped;
//! any other one is an orphan. A pruned reference gives way to a resolved invocation id, or, when
//! the `Start` records no invocation id, to agent-level work. It belongs to a closed invocation, so
//! every entity body on its chain ended, and a `Start` under it has no enclosing body. The work of
//! an invocation that closed counts as agent-level work for settlement: it holds idle, never the
//! settlement of another invocation. A later close therefore keeps a retained `Start` of a closed
//! invocation, and one that agent-level work recorded after the closing invocation started, for
//! that work; the live end checks them. The map is resident state derived from the recorded
//! prefix, rebuilt by every new cursor.
//!
//! A close drops the owners of its invocation's `Start`s except retained ones, and keeps no record
//! of what it dropped: whether a reference that resolves to no owner is pruned is a question about
//! the recorded prefix (is the entry a committed `Start`?), so the cursor answers it from the visible Start index
//! ([`OwnerMap::unresolved_reference`]) and passes the answer in. The entity and custom anchors
//! stay for the life of the cursor, one per entity or custom invocation: an invocation id or a
//! reference can name them after their invocation closed, and their recorded owner and
//! cancellation still decide such a `Start`.

use golem_common::model::InvocationId;
use golem_common::model::oplog::{OplogEntry, OplogIndex};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::durable_host::attribution::ExportReturned;
use crate::services::oplog::{CallTracker, CallTracking};
use std::sync::{Arc, Mutex};

use super::cursor::{boundary_divergence, is_custom_invocation_start, is_entity_invocation_start};

/// Unlike the cursor, the append owner cannot prune a completed parent's attribution:
/// a buffered child can still refer to it. This fold follows the physical horizon, even
/// when the replay target has been temporarily lowered.
#[derive(Debug, Default)]
struct CallEvidence {
    through: OplogIndex,
    invocations: BTreeMap<OplogIndex, InvocationId>,
    // Append order permits binary search. A completed Start can still acquire children,
    // but settlement needs only its invocation (NONE for agent-level work), never its body.
    starts: Vec<(OplogIndex, OplogIndex)>,
    identity_anchors: BTreeSet<OplogIndex>,
    open: BTreeMap<OplogIndex, BTreeSet<OplogIndex>>,
    unknown_owner: bool,
    /// The invocations that settled: at their `AgentInvocationSettled`, or at a terminal that
    /// awaits no settlement.
    settled: HashSet<InvocationId>,
    /// The invocations whose cancel request precedes their settlement.
    cancel_requested: HashSet<InvocationId>,
    // A push can arrive before the metadata walk has reached the registration horizon.
    pending: BTreeMap<OplogIndex, Option<CallEvent>>,
}

#[derive(Debug)]
enum CallEvent {
    Invocation(InvocationId),
    Start {
        anchor: Option<OplogIndex>,
        reference: Option<OplogIndex>,
        identity_anchor: bool,
    },
    Terminal(OplogIndex),
    CancelRequested(InvocationId),
    Settled(InvocationId),
}

impl CallEvidence {
    fn start_owner(&self, start: OplogIndex) -> Option<OplogIndex> {
        let position = self
            .starts
            .binary_search_by_key(&start, |&(index, _)| index)
            .ok()?;
        Some(self.starts[position].1)
    }

    fn resolve(&self, reference: OplogIndex, by_id: bool) -> Option<OplogIndex> {
        if self.invocations.contains_key(&reference) {
            return Some(reference);
        }
        if by_id && !self.identity_anchors.contains(&reference) {
            return None;
        }
        self.start_owner(reference)
    }

    fn apply(&mut self, index: OplogIndex, event: Option<CallEvent>) {
        self.through = index;
        match event {
            Some(CallEvent::CancelRequested(id)) => {
                if !self.settled.contains(&id) {
                    self.cancel_requested.insert(id);
                }
            }
            Some(CallEvent::Settled(id)) => {
                self.settled.insert(id);
            }
            _ if self.unknown_owner => {}
            Some(CallEvent::Invocation(id)) => {
                self.invocations.insert(index, id);
            }
            Some(CallEvent::Start {
                anchor,
                reference,
                identity_anchor,
            }) => {
                // Both references must resolve. As in OwnerMap::resolve_owner, the id
                // decides the invocation when the parent belongs to another invocation.
                let Some(parent) =
                    reference.map_or(Some(OplogIndex::NONE), |r| self.resolve(r, false))
                else {
                    self.unknown_owner = true;
                    return;
                };
                let Some(owner) = anchor.map_or(Some(parent), |a| self.resolve(a, true)) else {
                    self.unknown_owner = true;
                    return;
                };
                if owner != OplogIndex::NONE {
                    self.open.entry(owner).or_default().insert(index);
                }
                if identity_anchor {
                    self.identity_anchors.insert(index);
                }
                self.starts.push((index, owner));
            }
            Some(CallEvent::Terminal(start)) => {
                if let Some(anchor) = self.start_owner(start)
                    && let Some(open) = self.open.get_mut(&anchor)
                {
                    open.remove(&start);
                    if open.is_empty() {
                        self.open.remove(&anchor);
                    }
                }
            }
            None => {}
        }
    }
}

#[derive(Debug)]
pub struct OpenCalls {
    skipped: Vec<super::OplogRegion>,
    evidence: Mutex<CallEvidence>,
}

impl OpenCalls {
    pub fn new(regions: &super::DeletedRegions, floor: OplogIndex) -> Self {
        let mut skipped: Vec<super::OplogRegion> = Vec::new();
        for region in regions.regions() {
            if let Some(last) = skipped.last_mut()
                && region.start <= last.end
            {
                last.end = last.end.max(region.end);
            } else {
                skipped.push(region.clone());
            }
        }
        Self {
            skipped,
            evidence: Mutex::new(CallEvidence {
                through: floor.previous(),
                ..Default::default()
            }),
        }
    }

    pub fn tracker(self: &Arc<Self>) -> std::sync::Weak<dyn CallTracker> {
        Arc::downgrade(self) as std::sync::Weak<dyn CallTracker>
    }
}

impl CallTracker for OpenCalls {
    fn append(&self, index: OplogIndex, entry: &OplogEntry) {
        let mut evidence = self.evidence.lock().unwrap();
        if index <= evidence.through {
            return;
        }
        let deleted = self.skipped.last().is_some_and(|r| index <= r.end)
            && self.skipped[self.skipped.partition_point(|r| r.end < index)].start <= index;
        let event = if deleted {
            None
        } else {
            match entry {
                OplogEntry::AgentInvocationStarted { invocation_id, .. } => {
                    Some(CallEvent::Invocation(*invocation_id))
                }
                OplogEntry::Start {
                    invocation_id,
                    parent_start_index,
                    observational_owner,
                    ..
                } => Some(CallEvent::Start {
                    anchor: invocation_id.map(|id| id.anchor),
                    reference: parent_start_index.or(*observational_owner),
                    identity_anchor: is_entity_invocation_start(entry)
                        || is_custom_invocation_start(entry),
                }),
                OplogEntry::End { start_index, .. } | OplogEntry::Cancelled { start_index, .. } => {
                    Some(CallEvent::Terminal(*start_index))
                }
                OplogEntry::InvocationCancelRequested {
                    invocation_id,
                    entity_parent_start_index: None,
                    ..
                } => Some(CallEvent::CancelRequested(*invocation_id)),
                OplogEntry::AgentInvocationSettled { invocation_id, .. }
                | OplogEntry::AgentInvocationFinished {
                    invocation_id,
                    awaits_settlement: false,
                    ..
                }
                | OplogEntry::AgentInvocationFailed {
                    invocation_id,
                    entity_parent_start_index: None,
                    awaits_settlement: false,
                    ..
                } => Some(CallEvent::Settled(*invocation_id)),
                _ => None,
            }
        };
        if index != evidence.through.next() {
            evidence.pending.insert(index, event);
            return;
        }
        evidence.apply(index, event);
        while let Some((&next, _)) = evidence.pending.first_key_value()
            && next == evidence.through.next()
        {
            let (_, event) = evidence.pending.pop_first().unwrap();
            evidence.apply(next, event);
        }
    }

    fn has_open_calls(
        &self,
        horizon: OplogIndex,
        anchor: OplogIndex,
        invocation: InvocationId,
    ) -> bool {
        let evidence = self.evidence.lock().unwrap();
        evidence.through != horizon
            || evidence.unknown_owner
            || evidence.open.contains_key(&anchor)
            || evidence.invocations.get(&anchor) != Some(&invocation)
    }
}

impl super::ReplayState {
    /// Checks the visible prefix, including buffered appends, without driving the Store. The
    /// caller must keep admission of the invocation's work closed throughout this check.
    pub async fn has_open_calls_of(
        &self,
        anchor: OplogIndex,
        invocation: InvocationId,
    ) -> Result<bool, WorkerExecutorError> {
        Ok(self
            .cursor
            .oplog
            .track_calls(CallTracking::Check(
                self.cursor.open_calls.tracker(),
                anchor,
                invocation,
            ))
            .await
            .1)
    }

    /// Whether the visible history, including buffered appends, holds a cancel request of
    /// `invocation` before its settlement. Work that a settled invocation left reads its request
    /// here: the worker's registry holds only the requests of invocations that did not settle.
    pub fn cancel_requested_before_settlement(&self, invocation: InvocationId) -> bool {
        self.cursor
            .open_calls
            .evidence
            .lock()
            .unwrap()
            .cancel_requested
            .contains(&invocation)
    }
}

/// The invocation that owns a committed record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum InvocationOwner {
    /// The invocation whose `AgentInvocationStarted` is at this index.
    Anchor(OplogIndex),
    /// Root work of no invocation: recorded with no invocation id, parent or observational owner,
    /// or under a pruned parent of an invocation that closed.
    AgentLevel,
}

/// The owner of a committed `Start`: its invocation, and the nearest entity `Start` that
/// encloses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RecordOwner {
    pub(super) invocation: InvocationOwner,
    pub(super) body: Option<OplogIndex>,
}

impl RecordOwner {
    pub const AGENT_LEVEL: Self = Self {
        invocation: InvocationOwner::AgentLevel,
        body: None,
    };

    fn invocation(anchor: OplogIndex) -> Self {
        Self {
            invocation: InvocationOwner::Anchor(anchor),
            body: None,
        }
    }
}

/// A recorded reference that resolves to no earlier committed entry. Always a divergence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Orphan(pub(super) String);

/// An invocation whose `AgentInvocationStarted` the cursor committed and whose close it has not
/// reached.
#[derive(Debug)]
pub struct OpenInvocation {
    id: InvocationId,
    phase: OpenInvocationPhase,
}

/// How far an open invocation got.
#[derive(Debug)]
enum OpenInvocationPhase {
    /// The invocation closes at its terminal.
    ClosesAtTerminal,
    /// The invocation records its result at the export's return, with this return signal (set
    /// by `ReplayState::open_invocation_anchor`). It closes at its `AgentInvocationSettled` or at
    /// the replay tail.
    RecordsAtReturn(ExportReturned),
    /// The close of an invocation that records its result at the export's return began, after
    /// its primary guest tasks exited: from then on only its close consumes its records.
    Closing(ExportReturned),
}

impl OpenInvocation {
    fn new(id: InvocationId) -> Self {
        Self {
            id,
            phase: OpenInvocationPhase::ClosesAtTerminal,
        }
    }

    pub fn id(&self) -> &InvocationId {
        &self.id
    }

    /// Whether the invocation records its result at the export's return.
    pub fn records_result_at_return(&self) -> bool {
        self.export_returned().is_some()
    }

    /// The return signal of an invocation that records its result at the export's return.
    pub fn export_returned(&self) -> Option<&ExportReturned> {
        match &self.phase {
            OpenInvocationPhase::ClosesAtTerminal => None,
            OpenInvocationPhase::RecordsAtReturn(export_returned)
            | OpenInvocationPhase::Closing(export_returned) => Some(export_returned),
        }
    }

    /// Whether the invocation records its result at the export's return, and its export
    /// returned.
    pub fn has_returned(&self) -> bool {
        self.export_returned()
            .is_some_and(ExportReturned::is_marked)
    }

    /// Makes the invocation record its result at the export's return, with the return signal
    /// `export_returned`. Returns `false` when it already does.
    pub fn record_result_at_return(&mut self, export_returned: ExportReturned) -> bool {
        match self.phase {
            OpenInvocationPhase::ClosesAtTerminal => {
                self.phase = OpenInvocationPhase::RecordsAtReturn(export_returned);
                true
            }
            OpenInvocationPhase::RecordsAtReturn(_) | OpenInvocationPhase::Closing(_) => false,
        }
    }

    /// Begins the close of an invocation that records its result at the export's return: its
    /// primary guest tasks exited.
    pub fn begin_close(&mut self) {
        let phase = std::mem::replace(&mut self.phase, OpenInvocationPhase::ClosesAtTerminal);
        self.phase = match phase {
            OpenInvocationPhase::RecordsAtReturn(export_returned)
            | OpenInvocationPhase::Closing(export_returned) => {
                OpenInvocationPhase::Closing(export_returned)
            }
            OpenInvocationPhase::ClosesAtTerminal => OpenInvocationPhase::ClosesAtTerminal,
        };
    }

    /// Whether a guest read of the invocation can still consume its records: its close has not
    /// begun.
    fn can_still_consume(&self) -> bool {
        !matches!(self.phase, OpenInvocationPhase::Closing(_))
    }
}

/// A committed `Start` that identities and references can name besides an invocation anchor.
#[derive(Debug, Clone, Copy)]
enum AnchorKind {
    /// The `Start` of an entity invocation. `cancelled` is set once its recorded `Cancelled`
    /// terminal is committed.
    Entity { owner: RecordOwner, cancelled: bool },
    /// The root `Start` of a custom durable invocation.
    Custom { owner: RecordOwner },
}

/// The lifecycle of every invocation the cursor started, and the owners of the committed
/// `Start`s.
#[derive(Debug, Default)]
pub(super) struct OwnerMap {
    /// The invocations whose `AgentInvocationStarted` the cursor committed and whose close it did
    /// not reach, by anchor. Every committed invocation is in this map or in
    /// [`Self::closed_invocations`].
    open_invocations: BTreeMap<OplogIndex, OpenInvocation>,
    /// The invocations whose close the cursor reached: the entry that closed each, by anchor.
    closed_invocations: BTreeMap<OplogIndex, OplogIndex>,
    /// Every committed entity `Start` and custom root `Start`, one per entity or custom
    /// invocation, for the life of the cursor: invocation ids and references name them after their
    /// invocation closed.
    identity_anchors: BTreeMap<OplogIndex, AnchorKind>,
    /// The owners of the committed `Start`s of open invocations and of agent-level work, and of
    /// the `Start`s of closed invocations that a close kept because they were retained (see
    /// [`Self::forget_released`]).
    owners: BTreeMap<OplogIndex, RecordOwner>,
}

impl OwnerMap {
    /// The owner of the `Start` `entry` at `index`, from its recorded fields and the owners of
    /// the entries committed before it. A parent or observational owner that resolves to no owner
    /// gives way to a resolved invocation id, or with no invocation id to agent-level work, when it
    /// is `pruned`: a committed `Start` whose owner a close dropped. Any other one, such as a
    /// later entry, an entry in a deleted region or an earlier entry that is no `Start`, is an
    /// [`Orphan`].
    pub(super) fn record_owner(
        &self,
        index: OplogIndex,
        entry: &OplogEntry,
        pruned: bool,
    ) -> Result<RecordOwner, Orphan> {
        let OplogEntry::Start {
            invocation_id,
            parent_start_index,
            observational_owner,
            ..
        } = entry
        else {
            return Err(Orphan(format!("the entry at {index} is not a Start")));
        };
        self.resolve_owner(
            index,
            invocation_id.map(|id| id.anchor),
            parent_start_index.or(*observational_owner),
            pruned,
        )
    }

    fn resolve_owner(
        &self,
        index: OplogIndex,
        anchor: Option<OplogIndex>,
        reference: Option<OplogIndex>,
        pruned: bool,
    ) -> Result<RecordOwner, Orphan> {
        match anchor {
            Some(anchor) => match (self.resolve(index, anchor, true), reference) {
                (Err(orphan), _) => Err(orphan),
                (Ok(by_id), None) => Ok(by_id),
                (Ok(by_id), Some(reference)) => match self.resolve(index, reference, false) {
                    Ok(by_reference) if by_reference.invocation == by_id.invocation => {
                        Ok(RecordOwner {
                            invocation: by_id.invocation,
                            body: by_id.body.max(by_reference.body),
                        })
                    }
                    Err(orphan) if !pruned => Err(orphan),
                    _ => Ok(by_id),
                },
            },
            None => match reference {
                Some(reference) => match self.resolve(index, reference, false) {
                    Err(_) if pruned => Ok(RecordOwner::AGENT_LEVEL),
                    resolved => resolved,
                },
                None => Ok(RecordOwner::AGENT_LEVEL),
            },
        }
    }

    /// Resolves `reference`, recorded by the `Start` at `index` as an invocation id anchor
    /// (`by_id`) or as a parent or observational owner.
    fn resolve(
        &self,
        index: OplogIndex,
        reference: OplogIndex,
        by_id: bool,
    ) -> Result<RecordOwner, Orphan> {
        if reference >= index {
            return Err(Orphan(format!(
                "the Start at {index} references the later entry {reference}"
            )));
        }
        if self.is_invocation(reference) {
            return Ok(RecordOwner::invocation(reference));
        }
        match self.identity_anchors.get(&reference) {
            Some(AnchorKind::Entity { owner, .. }) => Ok(RecordOwner {
                invocation: owner.invocation,
                body: Some(reference),
            }),
            Some(AnchorKind::Custom { owner }) => Ok(*owner),
            None if by_id => Err(Orphan(format!(
                "the invocation id of the Start at {index} is anchored at {reference}, which is \
                 no committed invocation, entity or custom Start"
            ))),
            None => self.owners.get(&reference).copied().ok_or_else(|| {
                Orphan(format!(
                    "the Start at {index} references {reference}, which is no committed Start of \
                     an open invocation"
                ))
            }),
        }
    }

    /// The parent or observational owner of the `Start` `entry` at `index` when it is an earlier
    /// entry that resolves to no owner. It is either an orphan or a committed `Start` whose owner a
    /// close dropped; only the recorded prefix tells them apart, so the caller looks the entry up
    /// and passes the answer to [`Self::validate_start`].
    pub(super) fn unresolved_reference(
        &self,
        index: OplogIndex,
        entry: &OplogEntry,
    ) -> Option<OplogIndex> {
        let OplogEntry::Start {
            parent_start_index,
            observational_owner,
            ..
        } = entry
        else {
            return None;
        };
        let reference = parent_start_index.or(*observational_owner)?;
        (reference < index && self.resolve(index, reference, false).is_err()).then_some(reference)
    }

    /// Records the owner of the `Start` committed at `index`, whose references are no pruned
    /// `Start`s: [`Self::validate_start`], then [`Self::record_start`].
    #[cfg(test)]
    pub(super) fn commit_start(
        &mut self,
        index: OplogIndex,
        entry: &OplogEntry,
    ) -> Result<(), String> {
        let owner = self.validate_start(index, entry, false)?;
        self.record_start(index, entry, owner);
        Ok(())
    }

    /// The owner of the `Start` at `index`, without changing the map, where `pruned` tells
    /// whether its [`Self::unresolved_reference`] is a committed `Start`. Returns the divergence
    /// of an [`Orphan`], and of a `Start` recorded after the recorded `Cancelled` of its enclosing
    /// entity body.
    pub(super) fn validate_start(
        &self,
        index: OplogIndex,
        entry: &OplogEntry,
        pruned: bool,
    ) -> Result<RecordOwner, String> {
        let owner = self
            .record_owner(index, entry, pruned)
            .map_err(|Orphan(reason)| reason)?;
        if let Some(body) = owner.body
            && self.is_cancelled_entity(body)
        {
            return Err(format!(
                "the Start at {index} was recorded after the recorded cancellation of its entity \
                 body at {body}"
            ));
        }
        Ok(owner)
    }

    /// Records `owner`, which [`Self::validate_start`] returned, for the `Start` committed at
    /// `index`.
    pub(super) fn record_start(
        &mut self,
        index: OplogIndex,
        entry: &OplogEntry,
        owner: RecordOwner,
    ) {
        self.insert_owner(
            index,
            owner,
            is_entity_invocation_start(entry),
            is_custom_invocation_start(entry),
        );
    }

    fn insert_owner(&mut self, index: OplogIndex, owner: RecordOwner, entity: bool, custom: bool) {
        if entity {
            self.identity_anchors.insert(
                index,
                AnchorKind::Entity {
                    owner,
                    cancelled: false,
                },
            );
        } else if custom {
            self.identity_anchors
                .insert(index, AnchorKind::Custom { owner });
        }
        self.owners.insert(index, owner);
    }

    /// Records the `AgentInvocationStarted` of the invocation `id` committed at `index`: the
    /// invocation is open until [`Self::close`].
    pub(super) fn commit_invocation_started(&mut self, index: OplogIndex, id: InvocationId) {
        self.open_invocations.insert(index, OpenInvocation::new(id));
    }

    /// Records a committed terminal of the `Start` at `start_index`.
    pub(super) fn commit_terminal(&mut self, start_index: OplogIndex, terminal: &OplogEntry) {
        if let Some(AnchorKind::Entity { cancelled, .. }) =
            self.identity_anchors.get_mut(&start_index)
        {
            *cancelled = matches!(terminal, OplogEntry::Cancelled { .. });
        }
    }

    /// The recorded owner of the committed `Start` at `index`, while the map holds it.
    pub(super) fn owner(&self, index: OplogIndex) -> Option<RecordOwner> {
        self.owners.get(&index).copied()
    }

    /// The nearest entity body that encloses the committed `Start` at `index`, while the map
    /// holds its owner.
    pub(super) fn enclosing_body(&self, index: OplogIndex) -> Option<OplogIndex> {
        self.owner(index).and_then(|owner| owner.body)
    }

    /// The owner of the entity or custom `Start` at `index`.
    pub(super) fn anchor_owner(&self, index: OplogIndex) -> Option<RecordOwner> {
        match self.identity_anchors.get(&index)? {
            AnchorKind::Entity { owner, .. } | AnchorKind::Custom { owner } => Some(*owner),
        }
    }

    /// Whether `index` is a committed entity `Start`.
    pub(super) fn is_entity(&self, index: OplogIndex) -> bool {
        matches!(
            self.identity_anchors.get(&index),
            Some(AnchorKind::Entity { .. })
        )
    }

    /// Whether `index` is a committed entity `Start` closed by a recorded `Cancelled`.
    pub(super) fn is_cancelled_entity(&self, index: OplogIndex) -> bool {
        matches!(
            self.identity_anchors.get(&index),
            Some(AnchorKind::Entity {
                cancelled: true,
                ..
            })
        )
    }

    /// Whether an invocation started at `anchor`.
    fn is_invocation(&self, anchor: OplogIndex) -> bool {
        self.open_invocations.contains_key(&anchor) || self.closed_invocations.contains_key(&anchor)
    }

    /// Whether the invocation started at `anchor` closed.
    pub(super) fn is_closed(&self, anchor: OplogIndex) -> bool {
        self.closed_invocations.contains_key(&anchor)
    }

    /// Whether the invocation started at `anchor` is open: it started and did not close.
    pub(super) fn is_open(&self, anchor: OplogIndex) -> bool {
        self.open_invocations.contains_key(&anchor)
    }

    /// Whether the invocation started at `anchor` is open and its primary guest tasks have not
    /// exited, so a guest read of the invocation can still consume its records.
    pub fn can_still_consume(&self, anchor: OplogIndex) -> bool {
        self.open_invocations
            .get(&anchor)
            .is_some_and(OpenInvocation::can_still_consume)
    }

    /// The invocation that an invocation id anchored at `anchor` belongs to: the invocation
    /// itself, or the invocation that owns the entity or custom `Start` at `anchor`.
    pub fn invocation_of_anchor(&self, anchor: OplogIndex) -> Option<OplogIndex> {
        if self.is_invocation(anchor) {
            return Some(anchor);
        }
        match self.anchor_owner(anchor)?.invocation {
            InvocationOwner::Anchor(invocation) => Some(invocation),
            InvocationOwner::AgentLevel => None,
        }
    }

    /// The open invocation `id`, with its anchor.
    pub(super) fn open_invocation(
        &self,
        id: &InvocationId,
    ) -> Option<(OplogIndex, &OpenInvocation)> {
        self.open_invocations
            .iter()
            .find(|(_, open)| open.id == *id)
            .map(|(anchor, open)| (*anchor, open))
    }

    /// The open invocation started at `anchor`.
    pub(super) fn open_invocation_at(&self, anchor: OplogIndex) -> Option<&OpenInvocation> {
        self.open_invocations.get(&anchor)
    }

    /// The open invocation started at `anchor`, to change.
    pub(super) fn open_invocation_at_mut(
        &mut self,
        anchor: OplogIndex,
    ) -> Option<&mut OpenInvocation> {
        self.open_invocations.get_mut(&anchor)
    }

    /// The anchor of the last invocation the cursor started.
    pub(super) fn last_invocation(&self) -> Option<OplogIndex> {
        let open = self
            .open_invocations
            .last_key_value()
            .map(|(anchor, _)| *anchor);
        let closed = self
            .closed_invocations
            .last_key_value()
            .map(|(anchor, _)| *anchor);
        open.max(closed)
    }

    /// Closes the open invocation started at `anchor` at the entry at `at`, drops the owners of
    /// its `Start`s that `retained` does not hold, then [`Self::forget_released`]. Every
    /// invocation closes once.
    pub(super) fn close(
        &mut self,
        anchor: OplogIndex,
        at: OplogIndex,
        retained: impl Fn(OplogIndex) -> bool,
    ) {
        if self.open_invocations.remove(&anchor).is_some() {
            self.closed_invocations.insert(anchor, at);
            self.owners.retain(|index, owner| {
                owner.invocation != InvocationOwner::Anchor(anchor) || retained(*index)
            });
            self.forget_released(retained);
        }
    }

    /// Drops the owners that closes kept for retained `Start`s that `retained` no longer holds,
    /// when no entity body encloses the `Start`. Without a body, a later `Start` that names such a
    /// `Start` as its parent or observational owner resolves the same way whether it counts as
    /// pruned or finds the owner. With a body, the owner keeps deciding it: the body encloses the
    /// later `Start`, whose record after the body's recorded `Cancelled` is a divergence.
    pub(super) fn forget_released(&mut self, retained: impl Fn(OplogIndex) -> bool) {
        let closed_invocations = &self.closed_invocations;
        self.owners.retain(|index, owner| {
            !matches!(
                owner.invocation,
                InvocationOwner::Anchor(anchor) if closed_invocations.contains_key(&anchor)
            ) || owner.body.is_some()
                || retained(*index)
        });
    }

    /// The number of owners the map holds.
    #[cfg(test)]
    pub(super) fn owner_count(&self) -> usize {
        self.owners.len()
    }

    /// The number of entity and custom anchors the map holds.
    #[cfg(test)]
    pub(super) fn identity_anchor_count(&self) -> usize {
        self.identity_anchors.len()
    }

    /// The number of invocations whose close the map recorded.
    #[cfg(test)]
    pub(super) fn closed_invocation_count(&self) -> usize {
        self.closed_invocations.len()
    }

    /// Drops the owners and anchors of the `Start`s committed beyond `target`. Recovery sets the
    /// target before replay commits anything, so no invocation started or closed beyond it, and
    /// none is reopened.
    pub(super) fn truncate_after(&mut self, target: OplogIndex) {
        let from = target.next();
        debug_assert!(
            self.open_invocations.range(from..).next().is_none()
                && self.closed_invocations.values().all(|at| *at <= target),
            "the replay target was lowered below a committed invocation boundary"
        );
        self.identity_anchors.split_off(&from);
        self.owners.split_off(&from);
    }
}

/// What a close does with a retained `Start`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Class {
    /// Another invocation owns it, or agent-level work recorded it after the closing invocation
    /// started: it stays retained for that work. Work of a closed invocation and agent-level work
    /// hold only idle, so the live end checks them.
    Keep,
    /// The closing invocation owns it, and an entity body that can still consume it encloses it:
    /// the close waits for that body.
    Wait,
    /// The closing invocation owns it, and nothing can claim it anymore.
    Own,
}

/// Which retained `Start`s wait for an entity body at the live end of an invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LiveEndWait {
    None,
    /// A `Start` of an invocation that already closed waits.
    Closed,
    /// A `Start` that the ending invocation closes waits: the invocation stays open in the owner
    /// map.
    Ending,
}

impl super::CursorState {
    /// Whether the entity body started at `body` can still consume its records. It can while it
    /// replays or its `Start` is claimed ahead (active), and while its `Start` is retained and
    /// its dispatcher can still run (claimable). The dispatcher is the nearest body enclosing
    /// the entity `Start`, checked the same way, or else the primary Store of the owning
    /// invocation while that invocation is open and is not `exited`, the invocation whose
    /// primary guest tasks have exited.
    pub(super) fn body_can_still_consume(
        &self,
        reconstruction_claims: &crate::durable_host::concurrent::ReconstructionClaimState,
        body: OplogIndex,
        exited: Option<OplogIndex>,
    ) -> bool {
        let mut outermost = body;
        for body in self.enclosing_bodies(body) {
            if reconstruction_claims.is_body_active(body) || self.starts.is_claimed_ahead(&body) {
                return true;
            }
            if self.starts.get_retained(&body).is_none() {
                return false;
            }
            outermost = body;
        }
        match self.owners.anchor_owner(outermost) {
            Some(RecordOwner {
                invocation: InvocationOwner::Anchor(invocation),
                body: None,
            }) => self.owners.is_open(invocation) && exited != Some(invocation),
            Some(RecordOwner {
                invocation: InvocationOwner::AgentLevel,
                body: None,
            }) => exited.is_none(),
            _ => false,
        }
    }

    /// `body` and the entity bodies that enclose its entity `Start`, nearest first. Each body's
    /// dispatcher is the nearest body enclosing its `Start`; the walk ends at a body whose `Start`
    /// no earlier body encloses.
    fn enclosing_bodies(&self, body: OplogIndex) -> impl Iterator<Item = OplogIndex> + '_ {
        std::iter::successors(Some(body), move |body| {
            self.owners
                .anchor_owner(*body)
                .and_then(|owner| owner.body)
                .filter(|dispatcher| dispatcher < body)
        })
    }

    /// The entity body that a record under `reference` belongs to: `reference` itself when it is
    /// an entity `Start`, else the nearest body that encloses the committed `Start` at
    /// `reference`.
    pub(super) fn body_of(&self, reference: OplogIndex) -> Option<OplogIndex> {
        if self.owners.is_entity(reference) {
            return Some(reference);
        }
        self.owners
            .owner(reference)
            .or_else(|| self.owners.anchor_owner(reference))
            .and_then(|owner| owner.body)
    }

    /// Closes the open invocation started at `anchor` at the entry at `at`; the owners of its
    /// retained `Start`s stay ([`OwnerMap::close`]).
    pub(super) fn close_invocation(&mut self, anchor: OplogIndex, at: OplogIndex) {
        let starts = &self.starts;
        self.owners
            .close(anchor, at, |index| starts.get_retained(&index).is_some());
    }

    /// Drops the owners closes kept for `Start`s that are no longer retained
    /// ([`OwnerMap::forget_released`]).
    pub(super) fn forget_released(&mut self) {
        let starts = &self.starts;
        self.owners
            .forget_released(|index| starts.get_retained(&index).is_some());
    }

    /// Classifies the retained `Start`s recorded before `end` (all of them without `end`) for the
    /// close of the invocation started at `closing`, whose primary guest tasks have exited, and
    /// returns the invocation's own `Start`s. With no `closing` invocation every retained `Start`
    /// is its own. `on_wait` decides each `Start` under a body that can still claim it, and a
    /// `Start` that classifies as a divergence is reported as one. Every close of an invocation
    /// classifies its retained `Start`s here.
    pub(super) fn classify_retained(
        &self,
        reconstruction_claims: &crate::durable_host::concurrent::ReconstructionClaimState,
        closing: Option<OplogIndex>,
        end: Option<OplogIndex>,
        mut on_wait: impl FnMut(OplogIndex) -> Result<(), WorkerExecutorError>,
    ) -> Result<BTreeSet<OplogIndex>, WorkerExecutorError> {
        let mut own = BTreeSet::new();
        let below: Vec<OplogIndex> = self
            .starts
            .retained_keys()
            .copied()
            .filter(|index| end.is_none_or(|end| *index < end))
            .collect();
        for index in below {
            let class = match closing {
                Some(closing) => {
                    self.classify(reconstruction_claims, index, closing, Some(closing), false)
                }
                None => Ok(Class::Own),
            };
            match class {
                Ok(Class::Own) => {
                    own.insert(index);
                }
                Ok(Class::Keep) => {}
                Ok(Class::Wait) => on_wait(index)?,
                Err(divergence) => return Err(boundary_divergence(index, divergence)),
            }
        }
        Ok(own)
    }

    /// Classifies every retained `Start` for the live end of the invocation started at `ending`,
    /// whose primary guest tasks have exited, and returns the `Start`s nothing can claim anymore,
    /// and whether a `Start` that `ending` closes waits for a body. A `Start` of another open
    /// invocation stays retained for it. A `Start` of an invocation that already closed, which
    /// its close or a later one kept, is classified against that invocation, and agent-level work
    /// against `ending`. With no `ending` every retained `Start` is its own.
    pub fn classify_retained_at_live_end(
        &self,
        reconstruction_claims: &crate::durable_host::concurrent::ReconstructionClaimState,
        ending: Option<OplogIndex>,
    ) -> Result<(BTreeSet<OplogIndex>, LiveEndWait), WorkerExecutorError> {
        let Some(ending) = ending else {
            let own = self.classify_retained(reconstruction_claims, None, None, |_| Ok(()))?;
            return Ok((own, LiveEndWait::None));
        };
        let mut own = BTreeSet::new();
        let mut wait = LiveEndWait::None;
        let retained: Vec<OplogIndex> = self.starts.retained_keys().copied().collect();
        for index in retained {
            let closing = match self.owners.owner(index).map(|owner| owner.invocation) {
                Some(InvocationOwner::Anchor(owner)) if self.owners.is_closed(owner) => owner,
                _ => ending,
            };
            match self.classify(reconstruction_claims, index, closing, Some(ending), true) {
                Ok(Class::Own) => {
                    own.insert(index);
                }
                Ok(Class::Keep) => {}
                Ok(Class::Wait) if closing == ending => wait = LiveEndWait::Ending,
                Ok(Class::Wait) => wait = wait.max(LiveEndWait::Closed),
                Err(divergence) => return Err(boundary_divergence(index, divergence)),
            }
        }
        Ok((own, wait))
    }

    /// Classifies the retained `Start` at `index` for the close of the invocation started at
    /// `closing`, or for the live end when `live_end`; `exited` is the invocation whose primary
    /// guest tasks have exited. An `Err` is the divergence the `Start` is.
    fn classify(
        &self,
        reconstruction_claims: &crate::durable_host::concurrent::ReconstructionClaimState,
        index: OplogIndex,
        closing: OplogIndex,
        exited: Option<OplogIndex>,
        live_end: bool,
    ) -> Result<Class, String> {
        let Some(owner) = self.owners.owner(index) else {
            return Err(format!("the Start at {index} has no recorded owner"));
        };
        match owner.invocation {
            InvocationOwner::Anchor(other) if other != closing => Ok(Class::Keep),
            InvocationOwner::AgentLevel if index > closing && !live_end => Ok(Class::Keep),
            _ => {
                let waits = owner
                    .body
                    .into_iter()
                    .flat_map(|body| self.enclosing_bodies(body))
                    .any(|enclosing| {
                        self.body_can_still_consume(reconstruction_claims, enclosing, exited)
                    });
                Ok(if waits { Class::Wait } else { Class::Own })
            }
        }
    }
}

impl super::CursorState {
    /// The nearest entity body of a call claimed under `parent` or numbered under the anchor of
    /// `invocation_id`.
    pub(super) fn claim_nearest_body(
        &self,
        parent: Option<OplogIndex>,
        invocation_id: Option<golem_common::model::oplog::DurableInvocationId>,
    ) -> Option<OplogIndex> {
        match parent {
            Some(parent) => self.body_of(parent),
            None => invocation_id.and_then(|id| self.body_of(id.anchor)),
        }
    }

    /// The first retained `Start` whose nearest entity body is `body`.
    pub(super) fn retained_record_of_body(&self, body: OplogIndex) -> Option<OplogIndex> {
        self.starts
            .retained_keys()
            .copied()
            .find(|index| self.owners.enclosing_body(*index) == Some(body))
    }
}

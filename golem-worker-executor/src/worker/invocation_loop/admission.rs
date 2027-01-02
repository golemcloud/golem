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

//! Which pending invocation the invocation loop starts next.
//!
//! Pending invocations start in arrival order: the first due one decides, and while it waits no
//! later one starts. An invocation of an agent that is not serial starts while fewer than the
//! running bound run; a serial agent starts one only while it is idle. A pending manual update
//! drains the agent: from its acceptance no other invocation starts, also not one that arrived
//! before it, and the update starts once the agent is idle, whatever its `serial` flag. Only the
//! constructor goes first. An update whose drain timeout passes first fails
//! (`Worker::expire_update_drain`), and the invocations start again. Monthly caps are checked when
//! the selected invocation starts (`monthly_resource_admission`): a cap that suspends the agent
//! leaves it pending.
//!
//! An automatic snapshot that is due while an agent that is not serial is busy also holds
//! admission, for a bounded time: see [`SnapshotPause`].
//!
//! The constructor run and a snapshot load hold the admission gate on every agent, serial or
//! not: no invocation starts while they run, and the arriving ones stay pending. The constructor
//! run holds it until its result: after the constructor returns, its background work follows
//! the rules above. A constructor error is recorded only after its background work, so that
//! work holds the gate too. A snapshot load (on recovery, or the load of a snapshot-based manual
//! update) runs while the instance is prepared, before the loop selects any work, so the gate
//! needs no rule here.

use crate::durable_host::replay_state::InvocationOverlap;
use golem_common::base_model::{AncestorInvocation, LocalAncestors};
use golem_common::model::{
    AgentStatusRecord, InvocationId, InvocationOperation, PendingInvocationRef, PendingInvocations,
    RunningInvocations, Timestamp,
};
use std::collections::HashMap;
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::Notify;
use tokio::time::Instant;

/// What the agent runs when the loop selects its next work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Occupancy {
    /// No invocation runs and no background work is active.
    Idle,
    /// No invocation runs, but background work of an invocation that returned is active.
    BackgroundWork,
    /// This many invocations run: they started and have not returned their result.
    Running(NonZeroUsize),
    /// The constructor run started and has no result yet.
    Constructing,
}

impl Occupancy {
    /// The occupancy of an agent whose `running` invocations are folded from its oplog.
    pub fn new(running: &RunningInvocations, background_work_active: bool) -> Self {
        if running
            .executing()
            .any(|running| running.request().operation == Some(InvocationOperation::Constructor))
        {
            return Self::Constructing;
        }
        match NonZeroUsize::new(running.executing().count()) {
            Some(running) => Self::Running(running),
            None if background_work_active => Self::BackgroundWork,
            None => Self::Idle,
        }
    }

    /// The occupancy after one more invocation of `operation` starts.
    fn with_started(self, operation: Option<&InvocationOperation>) -> Self {
        match (self, operation) {
            (_, Some(InvocationOperation::Constructor)) | (Self::Constructing, _) => {
                Self::Constructing
            }
            (Self::Running(running), _) => Self::Running(running.saturating_add(1)),
            (Self::Idle | Self::BackgroundWork, _) => Self::Running(NonZeroUsize::MIN),
        }
    }
}

/// Whether an invocation of `operation` runs alone: work of the executor itself starts only while
/// no other invocation runs, and nothing starts while it runs. An external-tool invocation runs in
/// the busy period, as an agent method does.
fn runs_alone(operation: Option<&InvocationOperation>) -> bool {
    matches!(operation, Some(InvocationOperation::Internal))
}

/// Why the first due pending invocation does not start now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionWait {
    /// The running bound is full.
    RunningBoundFull,
    /// The agent is serial and not idle.
    SerialAgentBusy,
    /// The invocation is a manual update, and the agent is not idle.
    UpdateWaitsForIdle,
    /// The constructor run has no result yet.
    ConstructorRuns,
    /// The invocation runs alone, and other invocations run.
    RunsAlone,
    /// A manual update waits for the agent to become idle.
    UpdatePending,
}

/// What admission does with a new invocation request, decided in the serialized append job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendCheck {
    /// Append the request.
    Append,
    /// The request would wait for an invocation of this agent that its call tree lists, so it
    /// would never start.
    ReentrantCall,
    /// The agent has as many due pending invocations as the pending bound allows.
    PendingBoundFull,
}

/// A new invocation request, as the append checks see it.
#[derive(Debug, Clone, Copy)]
pub struct AppendRequest<'a> {
    /// The invocations of this agent that the request's call tree lists.
    pub ancestors_here: &'a LocalAncestors,
    /// What the request runs.
    pub operation: &'a InvocationOperation,
    /// Whether the caller waits for the result. A call that returns an invocation handle, such
    /// as a trigger, does not.
    pub caller_waits: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Admission<'a> {
    /// Start this pending invocation.
    Start(&'a PendingInvocationRef),
    /// The first due pending invocation waits, and every later one with it.
    Wait(AdmissionWait),
    /// No pending invocation is due.
    NothingDue,
}

/// The admission rules of one agent instance: the running bound, and whether the agent type of
/// the running component revision is serial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionPolicy {
    running_bound: NonZeroUsize,
    overlap: InvocationOverlap,
}

impl AdmissionPolicy {
    pub fn new(running_bound: NonZeroUsize, overlap: InvocationOverlap) -> Self {
        Self {
            running_bound,
            overlap,
        }
    }

    /// Whether the invocations of the agent may overlap: its agent type is not serial.
    pub fn overlapping(&self) -> bool {
        self.overlap == InvocationOverlap::Overlapping
    }

    /// The pending invocation to start next. `pending` is in arrival order.
    pub fn next<'a>(
        &self,
        pending: &'a PendingInvocations,
        occupancy: Occupancy,
        now: Timestamp,
    ) -> Admission<'a> {
        let Some(first_due) = pending.iter().find(|pending| pending.is_due(now)) else {
            return Admission::NothingDue;
        };
        let next = if first_due.operation == Some(InvocationOperation::Constructor) {
            first_due
        } else {
            pending.first_manual_update().unwrap_or(first_due)
        };
        // The loop applies a pending update before it asks, so no update is pending here.
        match self.wait(
            next.is_manual_update(),
            next.operation.as_ref(),
            occupancy,
            false,
        ) {
            Some(wait) => Admission::Wait(wait),
            None => Admission::Start(next),
        }
    }

    /// Whether a new invocation of `operation`, appended behind `pending`, would wait under the
    /// rules of [`Self::next`]: each due pending invocation ahead of it, in arrival order, either
    /// waits, and the new one waits with it, or starts and takes a running slot. `update_pending`
    /// ([`update_pending`]) waits for idle and holds them all, and so does `agent_work_runs`: a
    /// snapshot load, save or hook that runs.
    pub fn would_wait(
        &self,
        pending: &[PendingInvocationRef],
        operation: &InvocationOperation,
        update_pending: bool,
        agent_work_runs: bool,
        mut occupancy: Occupancy,
        now: Timestamp,
    ) -> bool {
        if agent_work_runs {
            return true;
        }
        for ahead in pending.iter().filter(|pending| pending.is_due(now)) {
            let operation = ahead.operation.as_ref();
            if self
                .wait(
                    ahead.is_manual_update(),
                    operation,
                    occupancy,
                    update_pending,
                )
                .is_some()
                || runs_alone(operation)
            {
                return true;
            }
            occupancy = occupancy.with_started(operation);
        }
        self.wait(false, Some(operation), occupancy, update_pending)
            .is_some()
    }

    /// What admission does with `request`, checked against the folded `status` of the agent:
    ///
    /// - A request whose call tree lists the agent and whose caller does not wait, such as a
    ///   trigger, is appended and waits for its turn: nothing waits for it, so it closes no
    ///   cycle. It counts against the pending bound only when no listed invocation occupies the
    ///   agent or is held, so a call back into the call tree never gets `PendingBoundFull`. An
    ///   `await()` on it while it would wait is refused by [`Self::await_reenters`].
    /// - On a serial agent, any other request whose call tree lists the agent is a reentrant
    ///   call: every invocation of a serial agent waits for the one before it.
    /// - A request whose call tree lists an invocation that waits in
    ///   an import is a reentrant call: that invocation does not progress until the import
    ///   returns, and the import waits for the request.
    /// - On an agent that is not serial, a listed invocation that runs, settles or has live
    ///   background work, or listed agent work that runs, occupies the agent
    ///   ([`ResidentWork::occupied_by`]). A request that occupies it and would wait is a
    ///   reentrant call; one that would not wait is appended, and never counts against the
    ///   pending bound.
    /// - Otherwise the request is refused when the agent has `pending_bound` due pending
    ///   invocations, not counting manual updates.
    pub fn check_append(
        &self,
        status: &AgentStatusRecord,
        request: AppendRequest<'_>,
        resident: &ResidentWork,
        pending_bound: NonZeroUsize,
        now: Timestamp,
    ) -> AppendCheck {
        if !request.ancestors_here.is_empty() && !request.caller_waits {
            return if resident.occupied_by(request.ancestors_here, &status.running)
                || resident.holds_any(request.ancestors_here)
                || !pending_bound_full(status, pending_bound, now)
            {
                AppendCheck::Append
            } else {
                AppendCheck::PendingBoundFull
            };
        }
        if !self.overlapping() && !request.ancestors_here.is_empty() {
            return AppendCheck::ReentrantCall;
        }
        if resident.holds_any(request.ancestors_here) {
            return AppendCheck::ReentrantCall;
        }
        if resident.occupied_by(request.ancestors_here, &status.running) {
            let occupancy =
                Occupancy::new(&status.running, status.running.settling().next().is_some());
            return if self.would_wait(
                &status.pending_invocations,
                request.operation,
                update_pending(status),
                resident.agent_work_runs(),
                occupancy,
                now,
            ) {
                AppendCheck::ReentrantCall
            } else {
                AppendCheck::Append
            };
        }
        if pending_bound_full(status, pending_bound, now) {
            AppendCheck::PendingBoundFull
        } else {
            AppendCheck::Append
        }
    }

    /// Whether an `await()` on the pending invocation `key`, from a call tree that lists
    /// `ancestors_here` on this agent, would wait for an invocation of that call tree, so it
    /// would never end. A listed invocation occupies the agent as for [`Self::check_append`].
    /// The awaited invocation then waits when the rules of [`Self::next`] hold it behind the due
    /// invocations ahead of it. A schedule that is not due yet is judged as if it were due: the
    /// awaiter waits for its deadline, and it then starts if the rules let it. An invocation
    /// that is no longer pending is not refused.
    pub fn await_reenters(
        &self,
        status: &AgentStatusRecord,
        key: &InvocationId,
        ancestors_here: &LocalAncestors,
        resident: &ResidentWork,
        now: Timestamp,
    ) -> bool {
        if resident.holds_any(ancestors_here)
            && status
                .pending_invocations
                .iter()
                .any(|pending| pending.has_idempotency_key(key))
        {
            return true;
        }
        if !resident.occupied_by(ancestors_here, &status.running) {
            return false;
        }
        let Some(position) = status
            .pending_invocations
            .iter()
            .position(|pending| pending.has_idempotency_key(key))
        else {
            return false;
        };
        let awaited = &status.pending_invocations[position];
        let Some(operation) = &awaited.operation else {
            return false;
        };
        self.would_wait(
            &status.pending_invocations[..position],
            operation,
            update_pending(status),
            resident.agent_work_runs(),
            Occupancy::new(&status.running, status.running.settling().next().is_some()),
            now,
        )
    }

    fn wait(
        &self,
        manual_update: bool,
        operation: Option<&InvocationOperation>,
        occupancy: Occupancy,
        update_pending: bool,
    ) -> Option<AdmissionWait> {
        match occupancy {
            Occupancy::Idle => return None,
            Occupancy::Constructing => return Some(AdmissionWait::ConstructorRuns),
            Occupancy::BackgroundWork | Occupancy::Running(_) => {}
        }
        if manual_update {
            return Some(AdmissionWait::UpdateWaitsForIdle);
        }
        if update_pending {
            return Some(AdmissionWait::UpdatePending);
        }
        if runs_alone(operation) && matches!(occupancy, Occupancy::Running(_)) {
            return Some(AdmissionWait::RunsAlone);
        }
        match (self.overlap, occupancy) {
            (InvocationOverlap::Serial, _) => Some(AdmissionWait::SerialAgentBusy),
            (InvocationOverlap::Overlapping, Occupancy::Running(running))
                if running >= self.running_bound =>
            {
                Some(AdmissionWait::RunningBoundFull)
            }
            (InvocationOverlap::Overlapping, _) => None,
        }
    }
}

/// Whether an update holds the start of every other invocation: an accepted manual update that
/// drains the agent, or an update that the next generation of the agent applies.
fn update_pending(status: &AgentStatusRecord) -> bool {
    !status.pending_updates.is_empty() || status.pending_invocations.first_manual_update().is_some()
}

/// The admission pause of an automatic snapshot, which is taken only while the agent is idle.
/// From its due point, no pending invocation starts until the busy period ended, and the snapshot
/// is taken, or until the pause ended, and the agent goes on without one until the next due point.
/// Requests that arrive meanwhile are accepted as pending and count against the pending bound.
/// The pause is resident: a new generation of the agent starts without one.
#[derive(Debug, Default)]
pub struct SnapshotPause {
    until: Option<Instant>,
}

/// What a due automatic snapshot does before the loop selects its next work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DueSnapshot {
    /// No snapshot is due.
    NotDue,
    /// The agent is idle: take the snapshot now.
    Take,
    /// The agent is busy: start nothing.
    HoldAdmission,
    /// The pause ended and the agent is still busy: start invocations again without a snapshot.
    GiveUp,
}

impl SnapshotPause {
    /// Marks a snapshot as due at `now`. A pause that already runs keeps its end.
    pub fn due(&mut self, now: Instant, pause: std::time::Duration) {
        // A pause whose end the clock cannot represent is as good as a very long one.
        self.until.get_or_insert_with(|| {
            now.checked_add(pause)
                .unwrap_or_else(|| now + MAX_SNAPSHOT_PAUSE)
        });
    }

    /// When the running pause ends.
    pub fn ends_at(&self) -> Option<Instant> {
        self.until
    }

    /// The step of the due snapshot at `now`. `Take` and `GiveUp` end the pause.
    pub fn step(&mut self, busy: bool, now: Instant) -> DueSnapshot {
        let step = match self.until {
            None => return DueSnapshot::NotDue,
            Some(_) if !busy => DueSnapshot::Take,
            Some(until) if now < until => return DueSnapshot::HoldAdmission,
            Some(_) => DueSnapshot::GiveUp,
        };
        self.until = None;
        step
    }
}

/// The end of a pause that the clock cannot represent.
const MAX_SNAPSHOT_PAUSE: std::time::Duration = std::time::Duration::from_secs(365 * 24 * 60 * 60);

/// What the running Store of an agent does that the folded status of the agent does not show. The
/// owner creates it once, and every clone is a view of the same work. It outlives a Store: a
/// reconstructed Store starts with no work, and shows its host calls once it publishes live.
#[derive(Debug, Clone, Default)]
pub struct ResidentWork {
    agent_work_runs: Arc<AtomicBool>,
    held: Arc<MarkedInvocations>,
    pending_host_calls: Arc<MarkedInvocations>,
}

impl ResidentWork {
    /// Marks the agent's own work as running until the returned guard drops: a snapshot load or
    /// save with its hooks.
    pub fn begin_agent_work(&self) -> AgentWorkWindow {
        self.agent_work_runs.store(true, Ordering::Release);
        AgentWorkWindow(self.agent_work_runs.clone())
    }

    /// Marks `invocation` as waiting in an import, such as `upsert` waiting for the constructor
    /// of the agent it creates, until the returned guard drops. The invocation does not progress
    /// until the import returns, so a call that descends from it and must start before the import
    /// returns never starts.
    pub fn hold(&self, invocation: InvocationId) -> MarkedInvocation {
        self.held.mark(invocation)
    }

    /// Marks `invocation` as having a host call, a timer or a host transfer in progress until the
    /// returned guard drops. For a settled invocation, that is its live background work. Work
    /// that waits only on in-guest state or for its cancel request has no mark. While the owner
    /// replays, the mark is hidden ([`Self::begin_replay`]). The caller must hold no lock that a
    /// wake of [`Self::next_host_call`] takes.
    pub fn begin_host_call(&self, invocation: InvocationId) -> MarkedInvocation {
        self.pending_host_calls.mark(invocation)
    }

    /// Hides the host calls in progress, until [`Self::publish_live`]: replay repeats calls that
    /// already ended, and the agent does not wait for them.
    pub fn begin_replay(&self) {
        self.pending_host_calls.hide();
    }

    /// Shows the host calls in progress. One that replay left incomplete goes on live, and wakes
    /// the waits of [`Self::next_host_call`] as a new one does.
    pub fn publish_live(&self) {
        self.pending_host_calls.show();
    }

    fn agent_work_runs(&self) -> bool {
        self.agent_work_runs.load(Ordering::Acquire)
    }

    /// Whether one of `ancestors_here` waits in an import; see [`Self::hold`].
    pub fn holds_any(&self, ancestors_here: &LocalAncestors) -> bool {
        self.held.marks_any_after(ancestors_here, 0)
    }

    /// Whether one of `ancestors_here` occupies the agent: a listed invocation is in `running`
    /// (it runs or settles) or settled and has live background work, or listed agent work runs.
    pub fn occupied_by(
        &self,
        ancestors_here: &LocalAncestors,
        running: &RunningInvocations,
    ) -> bool {
        ancestors_here.iter().any(|ancestor| match ancestor {
            AncestorInvocation::Invocation(id) => running.get(id).is_some(),
            AncestorInvocation::AgentWork => self.agent_work_runs(),
        }) || self.pending_host_calls.marks_any_after(ancestors_here, 0)
    }

    /// Completes when one of `ancestors_here`, without a host call in progress, starts one after
    /// this call. It never completes when `ancestors_here` lists no invocation.
    pub fn next_host_call<'a>(
        &'a self,
        ancestors_here: &'a LocalAncestors,
    ) -> impl Future<Output = ()> + Send + 'a {
        self.pending_host_calls.next_mark(ancestors_here)
    }
}

/// The agent's own work while it runs; see [`ResidentWork::begin_agent_work`].
pub struct AgentWorkWindow(Arc<AtomicBool>);

impl Drop for AgentWorkWindow {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Debug, Default)]
struct MarkedInvocations {
    marks: Mutex<Marks>,
    /// Notified when an invocation without a mark gets one, and when hidden marks show.
    newly_marked: Notify,
}

#[derive(Debug, Default)]
struct Marks {
    /// Grows each time an invocation without a mark gets one, and each time hidden marks show.
    sequence: u64,
    by_invocation: HashMap<InvocationId, Mark>,
    hidden: bool,
}

#[derive(Debug)]
struct Mark {
    count: usize,
    /// The [`Marks::sequence`] at which the invocation got its first current mark, or at which
    /// that mark showed.
    since: u64,
}

impl MarkedInvocations {
    /// The marks stay consistent when a holder of the lock panics: every change under it
    /// completes without a call that can fail. So a poisoned lock is used as it is, and a guard
    /// that drops during an unwind does not panic again.
    fn marks(&self) -> MutexGuard<'_, Marks> {
        self.marks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Marks `invocation` until the returned guard drops.
    fn mark(self: &Arc<Self>, invocation: InvocationId) -> MarkedInvocation {
        let newly_marked = {
            let mut marks = self.marks();
            let since = marks.sequence + 1;
            let mark = marks
                .by_invocation
                .entry(invocation)
                .or_insert(Mark { count: 0, since });
            mark.count += 1;
            let first = mark.count == 1;
            if first {
                marks.sequence = since;
            }
            first && !marks.hidden
        };
        if newly_marked {
            self.newly_marked.notify_waiters();
        }
        MarkedInvocation {
            marked: self.clone(),
            invocation,
        }
    }

    fn hide(&self) {
        self.marks().hidden = true;
    }

    fn show(&self) {
        {
            let mut marks = self.marks();
            if !std::mem::take(&mut marks.hidden) {
                return;
            }
            marks.sequence += 1;
            let since = marks.sequence;
            for mark in marks.by_invocation.values_mut() {
                mark.since = since;
            }
        }
        self.newly_marked.notify_waiters();
    }

    /// Completes when one of `ancestors_here` is marked and got that mark after this call.
    fn next_mark<'a>(
        &'a self,
        ancestors_here: &'a LocalAncestors,
    ) -> impl Future<Output = ()> + Send + 'a {
        let after = self.marks().sequence;
        async move {
            if !ancestors_here
                .iter()
                .any(|ancestor| matches!(ancestor, AncestorInvocation::Invocation(_)))
            {
                // Nothing here can get a mark, so the wait takes no part in the notifications.
                return std::future::pending().await;
            }
            loop {
                let mut newly_marked = std::pin::pin!(self.newly_marked.notified());
                newly_marked.as_mut().enable();
                if self.marks_any_after(ancestors_here, after) {
                    return;
                }
                newly_marked.await;
            }
        }
    }

    /// Whether one of `ancestors_here` has a mark that shows and is newer than `after`.
    fn marks_any_after(&self, ancestors_here: &LocalAncestors, after: u64) -> bool {
        let marks = self.marks();
        !marks.hidden
            && ancestors_here.iter().any(|ancestor| match ancestor {
                AncestorInvocation::Invocation(id) => marks
                    .by_invocation
                    .get(id)
                    .is_some_and(|mark| mark.since > after),
                AncestorInvocation::AgentWork => false,
            })
    }
}

/// The mark of an invocation; see [`ResidentWork::hold`] and [`ResidentWork::begin_host_call`].
pub struct MarkedInvocation {
    marked: Arc<MarkedInvocations>,
    invocation: InvocationId,
}

impl Drop for MarkedInvocation {
    fn drop(&mut self) {
        let mut marks = self.marked.marks();
        if let Some(mark) = marks.by_invocation.get_mut(&self.invocation) {
            mark.count -= 1;
            if mark.count == 0 {
                marks.by_invocation.remove(&self.invocation);
            }
        }
    }
}

/// The `await()` calls on invocation handles that wait for pending invocations of the agent,
/// with the part of each awaiter's call tree that names the agent. An await is a cycle only
/// through its own call tree, so the invocation loop refuses a cyclic awaiter alone
/// ([`Self::refuse_reentrant`]) and leaves the pending invocation for its other awaiters. The set
/// is resident: an awaiter whose wait broke awaits again and is checked again.
#[derive(Debug, Default)]
pub struct AwaitedInvocations(std::sync::Mutex<AwaitersByInvocation>);

#[derive(Debug, Default)]
struct AwaitersByInvocation {
    next: u64,
    awaiters: std::collections::BTreeMap<InvocationId, Vec<Awaiter>>,
}

#[derive(Debug)]
struct Awaiter {
    id: u64,
    ancestors_here: LocalAncestors,
    refuse: Option<tokio::sync::oneshot::Sender<()>>,
}

impl AwaitedInvocations {
    /// Marks an await on the pending invocation `invocation` from a call tree that lists
    /// `ancestors_here` on this agent, until the returned guard drops.
    pub fn begin(
        self: &std::sync::Arc<Self>,
        invocation: InvocationId,
        ancestors_here: LocalAncestors,
    ) -> Awaiting {
        let (refuse, refused) = tokio::sync::oneshot::channel();
        let mut state = self.0.lock().unwrap();
        let id = state.next;
        state.next += 1;
        state.awaiters.entry(invocation).or_default().push(Awaiter {
            id,
            ancestors_here,
            refuse: Some(refuse),
        });
        Awaiting {
            awaited: self.clone(),
            invocation,
            id,
            refused,
        }
    }

    /// Whether no await is marked.
    pub fn is_empty(&self) -> bool {
        self.0.lock().unwrap().awaiters.is_empty()
    }

    /// Refuses each await on `invocation` whose call tree `reenters` reports as occupying the
    /// agent: the invocation waits for that call tree, which waits for the await.
    pub fn refuse_reentrant(
        &self,
        invocation: &InvocationId,
        reenters: impl Fn(&LocalAncestors) -> bool,
    ) {
        let mut state = self.0.lock().unwrap();
        for awaiter in state.awaiters.get_mut(invocation).into_iter().flatten() {
            if reenters(&awaiter.ancestors_here)
                && let Some(refuse) = awaiter.refuse.take()
            {
                let _ = refuse.send(());
            }
        }
    }
}

/// An await marked in [`AwaitedInvocations`]; dropping it removes the mark.
pub struct Awaiting {
    awaited: std::sync::Arc<AwaitedInvocations>,
    invocation: InvocationId,
    id: u64,
    refused: tokio::sync::oneshot::Receiver<()>,
}

impl Awaiting {
    /// Completes when the invocation loop refuses this await as reentrant.
    pub async fn refused(&mut self) {
        if (&mut self.refused).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

impl Drop for Awaiting {
    fn drop(&mut self) {
        let mut state = self.awaited.0.lock().unwrap();
        if let Some(awaiters) = state.awaiters.get_mut(&self.invocation) {
            awaiters.retain(|awaiter| awaiter.id != self.id);
            if awaiters.is_empty() {
                state.awaiters.remove(&self.invocation);
            }
        }
    }
}

/// Whether the agent has `pending_bound` due pending invocations, not counting manual updates.
pub fn pending_bound_full(
    status: &AgentStatusRecord,
    pending_bound: NonZeroUsize,
    now: Timestamp,
) -> bool {
    status
        .pending_invocations
        .due_count_reaches(pending_bound.get(), now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::base_model::AncestorInvocation;
    use golem_common::model::component::ComponentRevision;
    use golem_common::model::{
        InvocationEnd, InvocationId, InvocationRequestRef, InvocationResultPosition, OplogIndex,
    };
    use test_r::test;
    use uuid::Uuid;

    /// Two awaits on one pending invocation: only the one whose call tree the loop finds
    /// occupying the agent is refused, so the invocation stays awaited by the other one. A
    /// dropped await leaves no mark.
    #[test]
    fn only_the_awaiter_whose_call_tree_reenters_is_refused() {
        use futures::FutureExt;

        let awaited = std::sync::Arc::new(AwaitedInvocations::default());
        let key = InvocationId(Uuid::from_u128(9));
        let occupant = AncestorInvocation::Invocation(InvocationId(Uuid::from_u128(1)));
        let mut cyclic = awaited.begin(key, LocalAncestors::from_iter([occupant]));
        let mut outside = awaited.begin(key, LocalAncestors::default());

        awaited.refuse_reentrant(&key, |ancestors_here| ancestors_here.contains(&occupant));
        assert!(cyclic.refused().now_or_never().is_some());
        assert!(
            outside.refused().now_or_never().is_none(),
            "an awaiter outside the call tree keeps waiting"
        );

        drop(outside);
        drop(cyclic);
        let mut later = awaited.begin(key, LocalAncestors::default());
        awaited.refuse_reentrant(&key, |_| true);
        assert!(later.refused().now_or_never().is_some());
        drop(later);
        assert!(awaited.0.lock().unwrap().awaiters.is_empty());
    }

    /// A wait for the next mark ignores a mark from before it, a mark of an invocation that is not
    /// listed, and a mark that dropped before the wait looked.
    #[test]
    fn a_wait_for_the_next_mark_completes_only_at_a_new_current_mark_of_a_listed_invocation() {
        use futures::FutureExt;

        let resident = ResidentWork::default();
        let (listed, other) = (
            InvocationId(Uuid::from_u128(1)),
            InvocationId(Uuid::from_u128(2)),
        );
        let ancestors = LocalAncestors::from_iter([AncestorInvocation::Invocation(listed)]);
        let earlier = resident.begin_host_call(listed);
        let mut next = std::pin::pin!(resident.next_host_call(&ancestors));
        assert!(next.as_mut().now_or_never().is_none());
        let _same = resident.begin_host_call(listed);
        let _other = resident.begin_host_call(other);
        assert!(next.as_mut().now_or_never().is_none());
        drop(_same);
        drop(earlier);
        drop(resident.begin_host_call(listed));
        assert!(next.as_mut().now_or_never().is_none());
        let _new = resident.begin_host_call(listed);
        assert!(next.as_mut().now_or_never().is_some());
        // A mark set between the creation of the wait and its first poll completes it.
        drop(_new);
        let next = resident.next_host_call(&ancestors);
        let _new = resident.begin_host_call(listed);
        assert!(next.now_or_never().is_some());
    }

    /// Replay repeats a host call that already ended, and one that goes on after it. Only the
    /// second one is still in progress when the agent goes live.
    #[test]
    fn a_host_call_of_a_replay_counts_only_when_it_goes_on_live() {
        use futures::FutureExt;

        let resident = ResidentWork::default();
        let listed = InvocationId(Uuid::from_u128(1));
        let ancestors = LocalAncestors::from_iter([AncestorInvocation::Invocation(listed)]);
        let running = RunningInvocations::default();
        let mut next = std::pin::pin!(resident.next_host_call(&ancestors));

        resident.begin_replay();
        let completed = resident.begin_host_call(listed);
        assert!(!resident.occupied_by(&ancestors, &running));
        assert!(next.as_mut().now_or_never().is_none());
        drop(completed);
        resident.publish_live();
        assert!(!resident.occupied_by(&ancestors, &running));
        assert!(next.as_mut().now_or_never().is_none());

        resident.begin_replay();
        let incomplete = resident.begin_host_call(listed);
        assert!(next.as_mut().now_or_never().is_none());
        resident.publish_live();
        assert!(resident.occupied_by(&ancestors, &running));
        assert!(next.as_mut().now_or_never().is_some());
        // Publishing again does not report the same call as a new one.
        let again = resident.next_host_call(&ancestors);
        resident.publish_live();
        assert!(again.now_or_never().is_none());
        drop(incomplete);
        assert!(!resident.occupied_by(&ancestors, &running));
    }

    #[test]
    fn a_wait_for_the_next_host_call_without_a_listed_invocation_stays_pending() {
        use futures::FutureExt;

        let resident = ResidentWork::default();
        for ancestors in [
            LocalAncestors::default(),
            LocalAncestors::from_iter([AncestorInvocation::AgentWork]),
        ] {
            let mut next = std::pin::pin!(resident.next_host_call(&ancestors));
            let _work = resident.begin_agent_work();
            let _call = resident.begin_host_call(InvocationId(Uuid::from_u128(1)));
            assert!(next.as_mut().now_or_never().is_none());
        }
    }

    fn pending(index: u64, not_before: Option<u64>) -> PendingInvocationRef {
        PendingInvocationRef {
            ancestors_here: Default::default(),
            timestamp: Timestamp::from(1000),
            not_before: not_before.map(Timestamp::from),
            oplog_index: OplogIndex::from_u64(index),
            idempotency_key: Some(InvocationId(Uuid::from_u128(index as u128))),
            manual_update_target_revision: None,
            operation: None,
            caller_waits: true,
            creation_record: None,
            drain_deadline: None,
        }
    }

    fn manual_update(index: u64) -> PendingInvocationRef {
        PendingInvocationRef {
            idempotency_key: None,
            manual_update_target_revision: Some(ComponentRevision::INITIAL),
            ..pending(index, None)
        }
    }

    /// Running invocations that started at the indices from 1 on, one per operation.
    fn started_invocations(operations: &[InvocationOperation]) -> RunningInvocations {
        let mut running = RunningInvocations::default();
        for (index, operation) in (1..).zip(operations) {
            running.start(
                InvocationId(Uuid::from_u128(index as u128)),
                InvocationRequestRef {
                    index: OplogIndex::from_u64(index),
                    accepted_at: Timestamp::from(1000),
                    operation: Some(operation.clone()),
                    creation_record: None,
                },
                Timestamp::from(1000),
            );
        }
        running
    }

    /// Records the result of the running invocation that started at `index`, to settle later.
    fn return_result(running: &mut RunningInvocations, index: u64) {
        running.end(
            &InvocationId(Uuid::from_u128(index as u128)),
            Some(InvocationResultPosition {
                stderr: Default::default(),
                terminal: OplogIndex::from_u64(index + 10),
                request: Some(OplogIndex::from_u64(index)),
                end: InvocationEnd::Completed,
                operation: None,
                accepted_at: None,
                changed_at: Timestamp::from(1500),
                creation_record: None,
            }),
        );
    }

    fn method() -> InvocationOperation {
        InvocationOperation::Method("work".to_string())
    }

    fn running(count: usize) -> Occupancy {
        Occupancy::new(&started_invocations(&vec![method(); count]), false)
    }

    const NOW: u64 = 2000;

    fn queued<const N: usize>(pending: [PendingInvocationRef; N]) -> PendingInvocations {
        Vec::from(pending).into()
    }

    fn started(admission: Admission<'_>) -> Option<u64> {
        match admission {
            Admission::Start(pending) => Some(pending.oplog_index.as_u64()),
            _ => None,
        }
    }

    #[test]
    fn a_non_serial_agent_starts_invocations_under_the_running_bound() {
        let policy = AdmissionPolicy::new(
            NonZeroUsize::new(3).unwrap(),
            InvocationOverlap::Overlapping,
        );
        let queue = queued([pending(5, None), pending(6, None)]);
        let now = Timestamp::from(NOW);
        for occupancy in [
            Occupancy::Idle,
            Occupancy::BackgroundWork,
            running(1),
            running(2),
        ] {
            assert_eq!(
                started(policy.next(&queue, occupancy, now)),
                Some(5),
                "{occupancy:?}"
            );
        }
        assert_eq!(
            policy.next(&queue, running(3), now),
            Admission::Wait(AdmissionWait::RunningBoundFull)
        );
        assert_eq!(
            policy.next(&queue, running(4), now),
            Admission::Wait(AdmissionWait::RunningBoundFull)
        );
    }

    #[test]
    fn an_external_tool_starts_beside_a_running_method_and_executor_work_runs_alone() {
        let policy = AdmissionPolicy::new(
            NonZeroUsize::new(2).unwrap(),
            InvocationOverlap::Overlapping,
        );
        let now = Timestamp::from(NOW);
        let with_operation = |operation: InvocationOperation| PendingInvocationRef {
            operation: Some(operation),
            ..pending(5, None)
        };
        let tool = queued([
            with_operation(InvocationOperation::Tool("tool:t/run".to_string())),
            pending(6, None),
        ]);
        assert_eq!(started(policy.next(&tool, running(1), now)), Some(5));
        assert_eq!(
            policy.next(&tool, running(2), now),
            Admission::Wait(AdmissionWait::RunningBoundFull)
        );
        let internal = queued([with_operation(InvocationOperation::Internal)]);
        assert_eq!(
            policy.next(&internal, running(1), now),
            Admission::Wait(AdmissionWait::RunsAlone)
        );
        assert_eq!(
            started(policy.next(&internal, Occupancy::Idle, now)),
            Some(5)
        );
    }

    #[test]
    fn a_serial_agent_starts_an_invocation_only_while_idle() {
        let policy =
            AdmissionPolicy::new(NonZeroUsize::new(32).unwrap(), InvocationOverlap::Serial);
        let queue = queued([pending(5, None)]);
        let now = Timestamp::from(NOW);
        assert_eq!(started(policy.next(&queue, Occupancy::Idle, now)), Some(5));
        for occupancy in [Occupancy::BackgroundWork, running(1)] {
            assert_eq!(
                policy.next(&queue, occupancy, now),
                Admission::Wait(AdmissionWait::SerialAgentBusy),
                "{occupancy:?}"
            );
        }
    }

    #[test]
    fn invocations_start_in_arrival_order_and_a_waiting_one_holds_the_later_ones() {
        let policy = AdmissionPolicy::new(
            NonZeroUsize::new(2).unwrap(),
            InvocationOverlap::Overlapping,
        );
        let now = Timestamp::from(NOW);
        // A scheduled invocation that is not due yet does not hold the ones behind it.
        let queue = queued([
            pending(4, Some(NOW + 1)),
            pending(5, None),
            pending(6, None),
        ]);
        assert_eq!(started(policy.next(&queue, running(1), now)), Some(5));
        assert_eq!(
            started(policy.next(&queue, running(1), Timestamp::from(NOW + 1))),
            Some(4)
        );
        // A manual update waits for idle; the invocation that arrived after it waits with it,
        // although the running bound has room for it.
        // One that arrived before the update waits too, except the constructor.
        for queue in [
            [manual_update(5), pending(6, None)],
            [pending(4, None), manual_update(5)],
        ] {
            let queue = queued(queue);
            assert_eq!(
                policy.next(&queue, running(1), now),
                Admission::Wait(AdmissionWait::UpdateWaitsForIdle)
            );
            assert_eq!(
                policy.next(&queue, Occupancy::BackgroundWork, now),
                Admission::Wait(AdmissionWait::UpdateWaitsForIdle)
            );
            assert_eq!(started(policy.next(&queue, Occupancy::Idle, now)), Some(5));
        }
        let constructor = PendingInvocationRef {
            operation: Some(InvocationOperation::Constructor),
            ..pending(4, None)
        };
        assert_eq!(
            started(policy.next(
                &queued([constructor, manual_update(5)]),
                Occupancy::Idle,
                now
            )),
            Some(4)
        );
        assert_eq!(
            policy.next(&queued([pending(4, Some(NOW + 1))]), Occupancy::Idle, now),
            Admission::NothingDue
        );
    }

    #[test]
    fn a_due_snapshot_waits_for_idle_at_most_for_its_pause() {
        use std::time::Duration;

        let due_at = Instant::now();
        let at = |millis| due_at + Duration::from_millis(millis);
        let mut pause = SnapshotPause::default();
        assert_eq!(pause.step(true, due_at), DueSnapshot::NotDue);

        // Due and idle.
        pause.due(due_at, Duration::from_millis(100));
        assert_eq!(pause.step(false, due_at), DueSnapshot::Take);
        assert_eq!(pause.step(false, due_at), DueSnapshot::NotDue);

        // Due and busy, idle within the pause.
        pause.due(due_at, Duration::from_millis(100));
        assert_eq!(pause.step(true, at(99)), DueSnapshot::HoldAdmission);
        assert_eq!(pause.step(false, at(99)), DueSnapshot::Take);

        // Busy for the whole pause. Another due point during the pause does not extend it, and
        // the next one after it starts a pause of its own.
        pause.due(due_at, Duration::from_millis(100));
        pause.due(at(90), Duration::from_millis(100));
        assert_eq!(pause.step(true, at(99)), DueSnapshot::HoldAdmission);
        assert_eq!(pause.step(true, at(100)), DueSnapshot::GiveUp);
        assert_eq!(pause.step(true, at(101)), DueSnapshot::NotDue);
        pause.due(at(200), Duration::from_millis(100));
        assert_eq!(pause.step(true, at(299)), DueSnapshot::HoldAdmission);

        // A pause of zero never holds admission.
        let mut pause = SnapshotPause::default();
        pause.due(due_at, Duration::ZERO);
        assert_eq!(pause.step(true, due_at), DueSnapshot::GiveUp);
        let mut pause = SnapshotPause::default();
        pause.due(due_at, Duration::from_nanos(u64::MAX));
        assert_eq!(pause.step(true, due_at), DueSnapshot::HoldAdmission);
    }

    #[test]
    fn the_constructor_run_holds_the_gate_on_every_agent_until_its_result() {
        let now = Timestamp::from(NOW);
        let queue = queued([pending(5, None)]);
        let mut constructing = started_invocations(&[InvocationOperation::Constructor]);
        for overlap in [InvocationOverlap::Overlapping, InvocationOverlap::Serial] {
            let policy = AdmissionPolicy::new(NonZeroUsize::new(32).unwrap(), overlap);
            for background_work_active in [false, true] {
                assert_eq!(
                    policy.next(
                        &queue,
                        Occupancy::new(&constructing, background_work_active),
                        now
                    ),
                    Admission::Wait(AdmissionWait::ConstructorRuns),
                    "{overlap:?}"
                );
            }
            assert_eq!(
                policy.next(
                    &queued([manual_update(5)]),
                    Occupancy::new(&constructing, false),
                    now
                ),
                Admission::Wait(AdmissionWait::ConstructorRuns),
                "{overlap:?}"
            );
        }

        // After the constructor returns, its background work follows the ordinary rules.
        return_result(&mut constructing, 1);
        let background = Occupancy::new(&constructing, true);
        assert_eq!(background, Occupancy::BackgroundWork);
        let overlapping = AdmissionPolicy::new(
            NonZeroUsize::new(32).unwrap(),
            InvocationOverlap::Overlapping,
        );
        assert_eq!(started(overlapping.next(&queue, background, now)), Some(5));
        let serial =
            AdmissionPolicy::new(NonZeroUsize::new(32).unwrap(), InvocationOverlap::Serial);
        assert_eq!(
            serial.next(&queue, background, now),
            Admission::Wait(AdmissionWait::SerialAgentBusy)
        );
        assert_eq!(
            started(serial.next(&queue, Occupancy::new(&constructing, false), now)),
            Some(5)
        );
    }

    /// What admission does with a new request, by the call tree it
    /// carries, against what the agent runs and holds pending.
    mod append_checks {
        use super::*;
        use golem_common::model::{AgentStatusRecord, PendingUpdateKind, PendingUpdateRef};
        use test_r::test;

        const BOUND: usize = 2;

        fn bound() -> NonZeroUsize {
            NonZeroUsize::new(BOUND).unwrap()
        }

        fn overlapping(running_bound: usize) -> AdmissionPolicy {
            AdmissionPolicy::new(
                NonZeroUsize::new(running_bound).unwrap(),
                InvocationOverlap::Overlapping,
            )
        }

        fn serial() -> AdmissionPolicy {
            AdmissionPolicy::new(NonZeroUsize::new(32).unwrap(), InvocationOverlap::Serial)
        }

        /// The invocation that started at `index` in `started_invocations`.
        fn invocation(index: u64) -> AncestorInvocation {
            AncestorInvocation::Invocation(InvocationId(Uuid::from_u128(index as u128)))
        }

        fn listing(ancestors: &[AncestorInvocation]) -> LocalAncestors {
            ancestors.iter().cloned().collect()
        }

        /// An agent that runs one method (the invocation started at index 1) and holds `pending`.
        fn status(pending: Vec<PendingInvocationRef>) -> AgentStatusRecord {
            AgentStatusRecord {
                running: started_invocations(&[method()]),
                pending_invocations: pending.into(),
                ..Default::default()
            }
        }

        fn internal(index: u64) -> PendingInvocationRef {
            PendingInvocationRef {
                operation: Some(InvocationOperation::Internal),
                ..pending(index, None)
            }
        }

        fn tool(index: u64) -> PendingInvocationRef {
            PendingInvocationRef {
                operation: Some(InvocationOperation::Tool("tool:t/run".to_string())),
                ..pending(index, None)
            }
        }

        fn method_call(index: u64) -> PendingInvocationRef {
            PendingInvocationRef {
                operation: Some(method()),
                ..pending(index, None)
            }
        }

        fn check(
            policy: AdmissionPolicy,
            status: &AgentStatusRecord,
            ancestors: &[AncestorInvocation],
            agent_work_runs: bool,
        ) -> AppendCheck {
            check_request(policy, status, ancestors, agent_work_runs, true)
        }

        fn check_request(
            policy: AdmissionPolicy,
            status: &AgentStatusRecord,
            ancestors: &[AncestorInvocation],
            agent_work_runs: bool,
            caller_waits: bool,
        ) -> AppendCheck {
            let resident = ResidentWork::default();
            let _agent_work = agent_work_runs.then(|| resident.begin_agent_work());
            policy.check_append(
                status,
                AppendRequest {
                    ancestors_here: &listing(ancestors),
                    operation: &method(),
                    caller_waits,
                },
                &resident,
                bound(),
                Timestamp::from(NOW),
            )
        }

        #[test]
        fn a_call_from_an_invocation_held_in_a_synchronous_import_is_reentrant() {
            let idle = status(vec![]);
            let resident = ResidentWork::default();
            let check_held = |ancestors: &[AncestorInvocation]| {
                overlapping(2).check_append(
                    &idle,
                    AppendRequest {
                        ancestors_here: &listing(ancestors),
                        operation: &method(),
                        caller_waits: true,
                    },
                    &resident,
                    bound(),
                    Timestamp::from(NOW),
                )
            };
            // With room on an agent that is not serial, a call back from invocation 1 starts.
            assert_eq!(check_held(&[invocation(1)]), AppendCheck::Append);
            let hold = resident.hold(InvocationId(Uuid::from_u128(1)));
            // While invocation 1 waits in a synchronous import, the call back never starts.
            assert_eq!(check_held(&[invocation(1)]), AppendCheck::ReentrantCall);
            // A call tree that lists another invocation is not refused.
            assert_eq!(check_held(&[invocation(2)]), AppendCheck::Append);
            let second = resident.hold(InvocationId(Uuid::from_u128(1)));
            drop(hold);
            assert_eq!(check_held(&[invocation(1)]), AppendCheck::ReentrantCall);
            drop(second);
            assert_eq!(check_held(&[invocation(1)]), AppendCheck::Append);
        }

        #[test]
        fn a_serial_agent_refuses_any_call_its_call_tree_lists() {
            let idle = AgentStatusRecord::default();
            // Listed and running, listed but finished, and listed agent work outside its window:
            // every invocation of a serial agent waits for the one before it.
            for ancestors in [
                vec![invocation(1)],
                vec![invocation(9)],
                vec![AncestorInvocation::AgentWork],
            ] {
                assert_eq!(
                    check(serial(), &idle, &ancestors, false),
                    AppendCheck::ReentrantCall,
                    "{ancestors:?}"
                );
            }
            assert_eq!(check(serial(), &idle, &[], false), AppendCheck::Append);
        }

        #[test]
        fn a_trigger_its_call_tree_lists_waits_for_its_turn() {
            // On a serial agent, and on an agent whose running bound is full so the trigger would
            // wait: no caller waits for a trigger, so it waits for its turn behind its running
            // ancestor, or runs after a finished one.
            for policy in [serial(), overlapping(1)] {
                let trigger = |status: &AgentStatusRecord, ancestors: &[AncestorInvocation]| {
                    check_request(policy, status, ancestors, false, false)
                };
                assert_eq!(
                    trigger(&status(vec![]), &[invocation(1)]),
                    AppendCheck::Append,
                    "{policy:?}"
                );
                assert_eq!(
                    trigger(&status(vec![]), &[invocation(9)]),
                    AppendCheck::Append,
                    "{policy:?}"
                );
                // A full pending bound refuses it only when no listed invocation occupies the
                // agent: a trigger back into a running invocation's call tree never gets `429`.
                let full = status(vec![method_call(6), method_call(7)]);
                assert_eq!(
                    trigger(&full, &[invocation(1)]),
                    AppendCheck::Append,
                    "{policy:?}"
                );
                assert_eq!(
                    trigger(&full, &[invocation(9)]),
                    AppendCheck::PendingBoundFull,
                    "{policy:?}"
                );
            }
        }

        #[test]
        fn an_occupying_call_starts_when_it_has_room_and_is_refused_when_it_would_wait() {
            // The running bound has room for the call: it is appended, and a full pending bound
            // does not count against it.
            let full = status(vec![
                pending(5, Some(NOW + 1)),
                method_call(6),
                method_call(7),
            ]);
            assert_eq!(
                check(overlapping(4), &status(vec![]), &[invocation(1)], false),
                AppendCheck::Append
            );
            // One due call ahead with room for both: each takes a running slot.
            assert_eq!(
                check(
                    overlapping(3),
                    &status(vec![method_call(6)]),
                    &[invocation(1)],
                    false
                ),
                AppendCheck::Append
            );
            assert_eq!(
                check(
                    overlapping(2),
                    &status(vec![method_call(6)]),
                    &[invocation(1)],
                    false
                ),
                AppendCheck::ReentrantCall
            );
            // The running bound is full: the call would wait for its own caller. A full pending
            // bound makes it a reentrant call, never a `429`.
            assert_eq!(
                check(overlapping(1), &status(vec![]), &[invocation(1)], false),
                AppendCheck::ReentrantCall
            );
            assert_eq!(
                check(overlapping(1), &full, &[invocation(1)], false),
                AppendCheck::ReentrantCall
            );
            assert_eq!(
                check(overlapping(3), &full, &[invocation(1)], false),
                AppendCheck::ReentrantCall,
                "two due calls ahead fill the running bound before it"
            );
        }

        #[test]
        fn a_finished_ancestor_does_not_occupy_the_agent() {
            let full = status(vec![method_call(6), method_call(7)]);
            assert_eq!(
                check(overlapping(1), &full, &[invocation(9)], false),
                AppendCheck::PendingBoundFull
            );
            assert_eq!(
                check(
                    overlapping(1),
                    &status(vec![method_call(6)]),
                    &[invocation(9)],
                    false
                ),
                AppendCheck::Append
            );
        }

        #[test]
        fn agent_work_occupies_the_agent_only_while_it_runs() {
            let agent_work = [AncestorInvocation::AgentWork];
            assert_eq!(
                check(overlapping(4), &status(vec![]), &agent_work, true),
                AppendCheck::ReentrantCall
            );
            assert_eq!(
                check(overlapping(4), &status(vec![]), &agent_work, false),
                AppendCheck::Append
            );
            assert_eq!(
                check(
                    overlapping(4),
                    &status(vec![method_call(6), method_call(7)]),
                    &agent_work,
                    false
                ),
                AppendCheck::PendingBoundFull
            );
        }

        #[test]
        fn an_entry_that_runs_alone_or_a_pending_update_ahead_makes_an_occupying_call_wait() {
            assert_eq!(
                check(
                    overlapping(4),
                    &status(vec![internal(6)]),
                    &[invocation(1)],
                    false
                ),
                AppendCheck::ReentrantCall
            );
            assert_eq!(
                check(
                    overlapping(4),
                    &status(vec![tool(6)]),
                    &[invocation(1)],
                    false
                ),
                AppendCheck::Append,
                "an external tool ahead starts beside the running method"
            );
            assert_eq!(
                check(
                    overlapping(4),
                    &status(vec![manual_update(6)]),
                    &[invocation(1)],
                    false
                ),
                AppendCheck::ReentrantCall
            );
            let mut update_pending = status(vec![]);
            update_pending.pending_updates.push_back(PendingUpdateRef {
                timestamp: Timestamp::from(900),
                oplog_index: OplogIndex::from_u64(5),
                admission_index: OplogIndex::from_u64(5),
                target_revision: ComponentRevision::new(2).unwrap(),
                kind: PendingUpdateKind::Automatic,
            });
            assert_eq!(
                check(overlapping(4), &update_pending, &[invocation(1)], false),
                AppendCheck::ReentrantCall
            );
        }

        #[test]
        fn only_due_invocations_count_against_the_pending_bound() {
            let not_due = status(vec![pending(5, Some(NOW + 1)), pending(6, Some(NOW + 1))]);
            assert_eq!(
                check(overlapping(4), &not_due, &[], false),
                AppendCheck::Append
            );
            let updates = status(vec![manual_update(5), manual_update(6)]);
            assert_eq!(
                check(overlapping(4), &updates, &[], false),
                AppendCheck::Append
            );
            let due = status(vec![pending(5, Some(NOW)), method_call(6)]);
            assert_eq!(
                check(overlapping(4), &due, &[], false),
                AppendCheck::PendingBoundFull
            );
        }

        /// Invocation 9 settled while invocation 1 runs. Its call tree occupies the agent only
        /// while it is marked with a host call in progress.
        #[test]
        fn a_settled_ancestor_occupies_the_agent_only_while_its_background_work_is_live() {
            let resident = ResidentWork::default();
            let late = listing(&[invocation(9)]);
            let append = |running_bound, status: &AgentStatusRecord| {
                overlapping(running_bound).check_append(
                    status,
                    AppendRequest {
                        ancestors_here: &late,
                        operation: &method(),
                        caller_waits: true,
                    },
                    &resident,
                    bound(),
                    Timestamp::from(NOW),
                )
            };
            let reenters = |policy: AdmissionPolicy| {
                policy.await_reenters(
                    &status(vec![method_call(6)]),
                    &InvocationId(Uuid::from_u128(6)),
                    &late,
                    &resident,
                    Timestamp::from(NOW),
                )
            };
            let empty = status(vec![]);
            let full_queue = status(vec![method_call(6), method_call(7)]);

            assert_eq!(append(1, &empty), AppendCheck::Append);
            assert_eq!(append(1, &full_queue), AppendCheck::PendingBoundFull);
            assert!(!reenters(overlapping(1)));

            let live = resident.begin_host_call(InvocationId(Uuid::from_u128(9)));
            assert_eq!(append(1, &empty), AppendCheck::ReentrantCall);
            assert_eq!(append(1, &full_queue), AppendCheck::ReentrantCall);
            assert_eq!(append(2, &empty), AppendCheck::Append, "it has room");
            assert!(reenters(overlapping(1)));
            assert!(!reenters(overlapping(2)));
            assert!(reenters(serial()));

            drop(live);
            assert_eq!(append(1, &empty), AppendCheck::Append);
        }

        fn awaits(
            policy: AdmissionPolicy,
            status: &AgentStatusRecord,
            awaited: u64,
            ancestors: &[AncestorInvocation],
        ) -> bool {
            policy.await_reenters(
                status,
                &InvocationId(Uuid::from_u128(awaited as u128)),
                &listing(ancestors),
                &ResidentWork::default(),
                Timestamp::from(NOW),
            )
        }

        #[test]
        fn an_await_on_an_unstarted_invocation_reenters_when_it_would_wait_for_its_caller() {
            // The awaiter (invocation 1) runs; the awaited call has room to start.
            let room = status(vec![method_call(6)]);
            assert!(!awaits(overlapping(2), &room, 6, &[invocation(1)]));
            // The running bound is full, or the agent is serial: it waits for its awaiter.
            assert!(awaits(overlapping(1), &room, 6, &[invocation(1)]));
            assert!(awaits(serial(), &room, 6, &[invocation(1)]));
            // A due call ahead takes the last slot.
            let behind = status(vec![method_call(5), method_call(6)]);
            assert!(awaits(overlapping(2), &behind, 6, &[invocation(1)]));
            assert!(!awaits(overlapping(2), &behind, 5, &[invocation(1)]));
            // A manual update drains the agent, also when it arrived after the awaited call.
            let draining = status(vec![method_call(6), manual_update(7)]);
            assert!(awaits(overlapping(4), &draining, 6, &[invocation(1)]));
            // A schedule that is not due yet starts at its deadline if the rules let it then.
            let scheduled = status(vec![PendingInvocationRef {
                operation: Some(method()),
                ..pending(6, Some(NOW + 1))
            }]);
            assert!(!awaits(overlapping(4), &scheduled, 6, &[invocation(1)]));
            assert!(awaits(serial(), &scheduled, 6, &[invocation(1)]));
        }

        #[test]
        fn an_await_that_does_not_occupy_the_agent_is_not_refused() {
            let room = status(vec![method_call(6)]);
            // The awaiter's call tree lists no running invocation of this agent: a finished
            // ancestor, or none at all, does not hold the awaited call back.
            assert!(!awaits(serial(), &room, 6, &[invocation(9)]));
            assert!(!awaits(overlapping(1), &room, 6, &[]));
            // An invocation that is no longer pending is awaited as before.
            assert!(!awaits(overlapping(1), &room, 7, &[invocation(1)]));
        }

        /// `would_wait` with nothing ahead is the answer `next` gives for the same invocation.
        #[test]
        fn would_wait_agrees_with_next() {
            let now = Timestamp::from(NOW);
            let operations = [
                method(),
                InvocationOperation::Tool("tool:t/run".to_string()),
                InvocationOperation::Internal,
            ];
            let constructing_occupancy = Occupancy::new(
                &started_invocations(&[InvocationOperation::Constructor]),
                false,
            );
            for policy in [overlapping(1), overlapping(2), serial()] {
                for occupancy in [
                    Occupancy::Idle,
                    Occupancy::BackgroundWork,
                    running(1),
                    running(2),
                    constructing_occupancy,
                ] {
                    for operation in &operations {
                        let queue = queued([PendingInvocationRef {
                            operation: Some(operation.clone()),
                            ..pending(5, None)
                        }]);
                        assert_eq!(
                            policy.would_wait(&[], operation, false, false, occupancy, now),
                            matches!(policy.next(&queue, occupancy, now), Admission::Wait(_)),
                            "{policy:?} {occupancy:?} {operation:?}"
                        );
                    }
                }
            }
        }
    }
}

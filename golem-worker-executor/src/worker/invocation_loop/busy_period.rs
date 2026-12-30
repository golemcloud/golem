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

//! The busy period of an agent: the invocations in flight at the same time, from the start of the
//! first one until the last one settles. An agent that is not serial has one, and so has a serial
//! agent that takes images while its invocations run; its busy period holds one invocation. An
//! invocation that a start continues from such an image has a busy period of its own also when the
//! agent takes no more of them.
//!
//! The exports of the invocations run as tasks of the Store. The loop runs the Store's event
//! loop with a root that stops at the first thing that needs the loop: an export returned, a
//! draining invocation ended its own work (or the agent is idle), or a command arrived that may
//! admit new work ([`run_busy_period`]). Between runs, the loop takes that invocation's step with
//! the Store, then asks the admission policy again. A run that fails stops every invocation of
//! the busy period: the step of the invocation whose code trapped, or of the oldest one when
//! that is not known, takes the failure, live and in replay.
//!
//! While the busy period lasts, resident requests that only read the Store run between its runs.
//! A guest snapshot, a pending update and an invocation that runs alone (an oplog-processor
//! batch) wait for its end; admission stops behind a pending update and behind
//! an invocation that runs alone, so the busy period ends. An interrupt stops it at its next run.
//!
//! An agent whose snapshots are runtime images can also take them during the busy period: when one
//! is due, the loop runs the Store until the guest blocks, captures it with every invocation in
//! flight, writes the record and goes on with the same Store. An image that cannot be taken there
//! is postponed: the loop tries a few more times ([`IMAGE_RETRIES`]), and then waits until the oplog
//! has a new entry. An image is also due when the agent is ready to suspend and did any work since
//! its last one. A serial agent that takes such images runs each invocation in a busy period of its
//! own, with the waits and the settlement of a serial agent.

use super::invocation::{AgentStart, BusyInvocation, BusyStep, StartIn};
use super::snapshots::snapshot_action_at;
use super::*;
use crate::services::oplog::UnreadableOplog;
use crate::worker::invocation::{
    BusyStop, GuestCallSettlementError, Waited, run_busy_period, run_until_guest_blocks,
};
use crate::worker::suspension::{RuntimeStore, SuspensionHold, SuspensionTurn};
use wasmtime::AsContextMut;

/// The invocations of the busy period of an agent, in the order they started, and what waits for
/// the end of the busy period.
pub struct BusyPeriod<Ctx: WorkerCtx> {
    invocations: Vec<BusyInvocation<Ctx>>,
    /// Commands that wait for the end of the busy period.
    held: Vec<WorkerCommand>,
    /// The next pending invocation runs alone, so admission waits for the end of the busy
    /// period.
    alone_waits: bool,
    /// The command channel closed, so the busy period no longer waits for commands.
    commands_closed: bool,
    /// The last attempt to take an image in the busy period.
    image_attempt: Option<ImageAttempt>,
}

/// An attempt to take an image in the busy period.
#[derive(Clone, Copy)]
pub(super) struct ImageAttempt {
    /// The last entry that the attempt covers. The agent may suspend without another attempt until
    /// the oplog has a later entry.
    through: OplogIndex,
    /// What follows when the attempt was declined. After an image, or when the agent did no work
    /// since the last one, another attempt before a later entry would give the same image.
    postponed: Option<PostponedImage>,
}

/// The attempts after a postponed image, while the invocations run. An agent that is ready to
/// suspend does not wait for them: it would stay loaded only for the wait.
#[derive(Clone, Copy)]
struct PostponedImage {
    /// The time of the next attempt.
    retry_at: tokio::time::Instant,
    /// The wait before it.
    wait: Duration,
    /// The attempts left before a later entry. A capture is declined while a task of the host is
    /// still in the Store, and the task that wrote the `Start` or the `End` of a call ends only
    /// after the oplog has the entry. No later entry tells of that end.
    retries: u32,
}

impl ImageAttempt {
    /// The attempt gave an image, or the agent did no work since the last one.
    pub(super) fn settled(through: OplogIndex) -> Self {
        Self {
            through,
            postponed: None,
        }
    }

    /// The attempt after `previous` was declined. The wait goes on doubling also when the oplog has
    /// a later entry, and each end of the oplog gets all its retries.
    pub(super) fn declined(previous: Option<Self>, through: OplogIndex) -> Self {
        let postponed = previous.and_then(|previous| previous.postponed);
        let wait = postponed.map_or(MIN_IMAGE_RETRY, |postponed| {
            (postponed.wait * 2).min(MAX_IMAGE_RETRY)
        });
        let retries = postponed
            .filter(|_| previous.is_some_and(|previous| previous.through == through))
            .map_or(IMAGE_RETRIES, |postponed| {
                postponed.retries.saturating_sub(1)
            });
        Self {
            through,
            postponed: Some(PostponedImage {
                retry_at: tokio::time::Instant::now() + wait,
                wait,
                retries,
            }),
        }
    }

    /// Whether an attempt at `end`, the end of the oplog, only repeats this one, which was
    /// declined.
    pub(super) fn is_retried_at(&self, end: OplogIndex) -> bool {
        self.postponed.is_some() && self.through == end
    }
}

/// Completes when the next attempt after `last` is due: `due` passed, and the time of a retry. When
/// `last` has no retry left, the oplog must also have a later entry. `end` gives the end of the
/// oplog.
pub(super) async fn next_image_attempt<End: Future<Output = OplogIndex>>(
    last: Option<ImageAttempt>,
    due: Duration,
    end: &impl Fn() -> End,
) {
    tokio::time::sleep(due).await;
    let Some(last) = last else { return };
    if let Some(postponed) = last.postponed {
        tokio::time::sleep_until(postponed.retry_at).await;
        if postponed.retries > 0 {
            return;
        }
    }
    later_entry(last.through, end).await;
}

/// Completes when `end` is no longer `through`.
async fn later_entry<End: Future<Output = OplogIndex>>(
    through: OplogIndex,
    end: &impl Fn() -> End,
) {
    while end().await == through {
        tokio::time::sleep(NEW_ENTRY_CHECK_INTERVAL).await;
    }
}

/// As [`next_image_attempt`], but an attempt that only repeats `last` also waits until no attempt to
/// suspend the agent is in progress. It would end the run, and with it the registration of a waiter
/// or the scheduled wakeup that the suspension waits for, which the next run would start again. The
/// loop ends the run while it holds the result, so that no suspension starts just before.
pub(super) async fn next_image_turn<End: Future<Output = OplogIndex>>(
    last: Option<ImageAttempt>,
    due: Duration,
    end: impl Fn() -> End,
    suspension: Option<Arc<RuntimeStore>>,
) -> Option<SuspensionTurn> {
    next_image_attempt(last, due, &end).await;
    let (last, suspension) = (last?, suspension?);
    tokio::select! {
        biased;
        turn = suspension.suspension_turn() => Some(turn),
        () = later_entry(last.through, &end) => None,
    }
}

/// The wait before the next attempt after an image was postponed. It doubles with each postponed
/// image in a row up to the maximum, because an attempt costs time also when it is declined.
const MIN_IMAGE_RETRY: Duration = Duration::from_millis(20);
const MAX_IMAGE_RETRY: Duration = Duration::from_secs(1);

/// How many attempts follow a declined one while the oplog has no later entry. From the shortest
/// wait on they span 620 ms, much longer than a task of the host needs to end after it wrote its
/// entry, also on a loaded machine. A wait that no image can hold costs only these attempts.
const IMAGE_RETRIES: u32 = 5;

/// The time between two looks at the end of the oplog while an image is due and waits for a new
/// entry.
const NEW_ENTRY_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// What ended a run of the event loop of the busy period other than an invocation.
enum BusyWake {
    /// A command arrived, or the command channel closed.
    Command(Option<WorkerCommand>),
    /// An image is due, or the agent is ready to suspend and has work that no attempt covers.
    TakeImage,
}

impl<Ctx: WorkerCtx> BusyPeriod<Ctx> {
    /// The busy period of the invocations that replay left in flight, in the order they
    /// started; empty when there are none.
    pub fn recovered(invocations: Vec<BusyInvocation<Ctx>>) -> Self {
        Self {
            invocations,
            held: Vec::new(),
            alone_waits: false,
            commands_closed: false,
            image_attempt: None,
        }
    }

    /// Whether no invocation is in flight.
    pub fn is_empty(&self) -> bool {
        self.invocations.is_empty()
    }

    /// Whether admission waits for the end of the busy period.
    pub fn admission_waits(&self) -> bool {
        self.alone_waits && !self.is_empty()
    }

    /// Where the loop starts the next agent invocation of an agent with `policy`. An invocation
    /// of a serial agent that takes images while it runs (`images_in_flight`) is the only one of
    /// its busy period: admission starts the next one after its end. Without such images it starts
    /// on the serial path, also after the end of an invocation that replay handed over.
    pub fn start_in(&self, policy: &AdmissionPolicy, images_in_flight: bool) -> StartIn {
        if policy.overlapping() || images_in_flight {
            StartIn::BusyPeriod {
                others_in_flight: !self.is_empty(),
                overlap: policy.overlap(),
            }
        } else {
            StartIn::Serial
        }
    }
}

impl<Ctx: WorkerCtx> InnerInvocationLoop<'_, Ctx> {
    /// Takes what the start of an agent invocation led to: an invocation in flight joins the
    /// busy period, an invocation that runs alone makes admission wait for its end. Gives the
    /// outcome of an invocation that ended at its start.
    pub fn joined_busy_period(&mut self, start: AgentStart<Ctx>) -> Option<CommandOutcome> {
        match start {
            AgentStart::Ended(outcome) => Some(outcome),
            AgentStart::InFlight(invocation) => {
                self.busy.invocations.push(invocation);
                None
            }
            AgentStart::WaitsForIdle => {
                self.busy.alone_waits = true;
                None
            }
        }
    }

    /// Runs the event loop of the busy period until an invocation needs the loop or a command
    /// arrives, and takes the step it stopped at. A command for the loop is taken before the
    /// Store runs.
    pub async fn drive_busy_period(&mut self) -> CommandOutcome {
        let stop = match self.deferred_wakeups.pop_front() {
            Some(command) => Ok(BusyStop::Woken(BusyWake::Command(Some(command)))),
            None => {
                let takes_images = self
                    .store
                    .lock()
                    .await
                    .with_data(|ctx| ctx.durable_ctx().takes_images_in_flight());
                let image_due = if takes_images {
                    self.image_due_in().await
                } else {
                    None
                };
                let oplog = self.parent.oplog.clone();
                let last_attempt = self.busy.image_attempt;
                let attempted_through = last_attempt.map(|attempt| attempt.through);
                // The wait runs outside the Store's event loop: a host call that holds the Store
                // could otherwise block on the oplog behind it.
                let waited_oplog = oplog.clone();
                let mut store = self.store.lock().await;
                let suspension = store
                    .with_data(|ctx| ctx.durable_ctx().runtime_suspension.clone())
                    .filter(|_| takes_images);
                let waited_suspension = suspension.clone();
                let mut image_wait = image_due.map(|due| {
                    tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                        next_image_turn(
                            last_attempt,
                            due,
                            || waited_oplog.current_oplog_index(),
                            waited_suspension,
                        )
                        .await
                    }))
                });
                let hold: SuspensionHold = Arc::new(move || {
                    let oplog = oplog.clone();
                    Box::pin(
                        async move { attempted_through != Some(oplog.current_oplog_index().await) },
                    )
                });
                let mut in_flight = self
                    .busy
                    .invocations
                    .iter_mut()
                    .map(BusyInvocation::in_flight_mut)
                    .collect::<Vec<_>>();
                let receiver = &mut *self.receiver;
                let commands_closed = self.busy.commands_closed;
                let wake = async move {
                    let command = async {
                        if commands_closed {
                            std::future::pending().await
                        } else {
                            receiver.recv().await
                        }
                    };
                    let image_due = async {
                        match &mut image_wait {
                            Some(wait) => wait.await.ok().flatten(),
                            None => std::future::pending().await,
                        }
                    };
                    let before_suspension = async {
                        match &suspension {
                            Some(runtime) => runtime.before_suspension(hold).await,
                            None => std::future::pending().await,
                        }
                    };
                    tokio::select! {
                        biased;
                        command = command => BusyWake::Command(command),
                        _turn = image_due => BusyWake::TakeImage,
                        () = before_suspension => BusyWake::TakeImage,
                    }
                };
                match store.wasm_mut() {
                    Ok((_, store)) => {
                        run_busy_period(&mut store.as_context_mut(), &mut in_flight, wake).await
                    }
                    Err(error) => Err(GuestCallSettlementError::Infrastructure(error)),
                }
            }
        };
        match stop {
            Ok(BusyStop::Woken(BusyWake::Command(Some(
                WorkerCommand::WorkAvailable | WorkerCommand::InternalStatusChanged,
            )))) => CommandOutcome::Continue,
            Ok(BusyStop::Woken(BusyWake::Command(Some(command)))) => {
                self.busy.held.push(command);
                CommandOutcome::Continue
            }
            Ok(BusyStop::Woken(BusyWake::Command(None))) => {
                self.busy.commands_closed = true;
                CommandOutcome::Continue
            }
            Ok(BusyStop::Woken(BusyWake::TakeImage)) => self.take_image_of_busy_period().await,
            Ok(BusyStop::Waited(index, waited)) => self.busy_step(index, Ok(waited)).await,
            Ok(BusyStop::Drained(index)) => self.busy_step(index, Ok(Waited::Drained)).await,
            Err(error) => {
                let index = self.trapped_invocation().await;
                self.busy_step(index, Err(error)).await
            }
        }
    }

    /// The time until the next image of the busy period is due under the snapshot policy, or none
    /// when only the end of an invocation can make one due. [`next_image_attempt`] adds the waits
    /// after the last attempt.
    async fn image_due_in(&self) -> Option<Duration> {
        let status = self.parent.get_last_known_status().await;
        match self.parent.snapshot_policy() {
            SnapshotPolicy::Disabled => None,
            SnapshotPolicy::EveryNInvocation { count } => {
                (status.invocations_since_snapshot >= u64::from(*count)).then_some(Duration::ZERO)
            }
            SnapshotPolicy::Periodic { period } => {
                let baseline = self.snapshot_baseline(&status);
                Some(
                    match snapshot_action_at(baseline, *period, Timestamp::now_utc()) {
                        PeriodicSnapshotAction::Wait(wait) => wait,
                        PeriodicSnapshotAction::DueNow | PeriodicSnapshotAction::NotNeeded => {
                            Duration::ZERO
                        }
                    },
                )
            }
        }
    }

    /// Runs the Store until the guest blocks and takes an image there with every invocation in
    /// flight, which go on in the same Store.
    async fn take_image_of_busy_period(&mut self) -> CommandOutcome {
        let through = self.parent.oplog.current_oplog_index().await;
        match self.changed_since_image(through).await {
            Ok(true) => {}
            Ok(false) => {
                *self.last_periodic_attempt = Some(Timestamp::now_utc());
                self.busy.image_attempt = Some(ImageAttempt::settled(through));
                return CommandOutcome::Continue;
            }
            Err(error) => return self.unreadable_oplog_outcome(&error.into()).await,
        }
        // A retry must not put off the suspension: it ends a run of the Store that nothing else
        // would have ended. The next run in which the loop can hold a suspension makes the check.
        let suspension = if self
            .busy
            .image_attempt
            .is_some_and(|attempt| attempt.is_retried_at(through))
        {
            self.store
                .lock()
                .await
                .with_data(|ctx| ctx.durable_ctx().runtime_suspension.clone())
        } else {
            None
        };
        let check = suspension
            .as_ref()
            .and_then(|suspension| suspension.next_suspension_check());
        if let Some(outcome) = self.run_until_guest_blocks().await {
            return outcome;
        }
        let through = self.parent.oplog.current_oplog_index().await;
        let mut store = self.store.lock().await;
        let (outcome, record) = self.invocation(&mut store).take_image_in_flight().await;
        drop(store);
        if let Some(suspension) = &suspension {
            suspension.keep_suspension_check(check);
        }
        let attempt = if let Some(record) = record {
            *self.last_periodic_attempt = Some(Timestamp::now_utc());
            self.remove_injected_snapshot().await;
            ImageAttempt::settled(record)
        } else {
            ImageAttempt::declined(self.busy.image_attempt, through)
        };
        self.busy.image_attempt = Some(attempt);
        outcome
    }

    /// Whether the agent did any work since the periodic snapshot record that its next start
    /// would select. Invocations that only wait do none and need no new image, also when the
    /// agent suspended and started again meanwhile.
    /// `through` is the end of the oplog.
    async fn changed_since_image(&self, through: OplogIndex) -> Result<bool, UnreadableOplog> {
        /// How many entries one read gives. The first one finds the work of an agent that did any.
        const ENTRIES_PER_READ: u64 = 32;
        let status = self.parent.get_last_known_status().await;
        let Some(record) = self.holding_snapshot(&status) else {
            return Ok(true);
        };
        let mut read = record;
        while read < through {
            let count = (u64::from(through) - u64::from(read)).min(ENTRIES_PER_READ);
            let entries = self.parent.oplog.read_exact(read.next(), count).await?;
            if entries.values().any(is_work) {
                return Ok(true);
            }
            read = OplogIndex::from_u64(u64::from(read) + count);
        }
        Ok(false)
    }

    /// Runs the Store until the guest blocks, where a new invocation joins the busy period
    /// ([`run_until_guest_blocks`]). Gives the outcome when the run failed: the failure stops the
    /// invocations of the busy period as a failed busy-period run does, and nothing starts.
    pub async fn run_until_guest_blocks(&mut self) -> Option<CommandOutcome> {
        let result = {
            let mut runtime = self.store.lock().await;
            match runtime.wasm_mut() {
                Ok((_, store)) => run_until_guest_blocks(&mut store.as_context_mut()).await,
                Err(error) => Err(GuestCallSettlementError::Infrastructure(error)),
            }
        };
        match result {
            Ok(()) => None,
            Err(error) => {
                let index = self.trapped_invocation().await;
                Some(self.busy_step(index, Err(error)).await)
            }
        }
    }

    /// The index of the invocation that a failed run stops
    /// ([`crate::durable_host::InvocationAttribution::trapped_among`]).
    async fn trapped_invocation(&self) -> usize {
        self.store.lock().await.with_data(|ctx| {
            ctx.durable_ctx()
                .attribution
                .trapped_among(self.busy.invocations.iter().map(BusyInvocation::key))
        })
    }

    /// Takes the step of the invocation of the busy period at `index` with `waited`.
    async fn busy_step(
        &mut self,
        index: usize,
        waited: Result<Waited, GuestCallSettlementError>,
    ) -> CommandOutcome {
        let invocation = self.busy.invocations.remove(index);
        let mut store = self.store.lock().await;
        let step = self
            .invocation(&mut store)
            .busy_invocation_step(invocation, waited)
            .await;
        drop(store);
        match step {
            BusyStep::Waiting(invocation) => {
                self.busy.invocations.insert(index, invocation);
                CommandOutcome::Continue
            }
            BusyStep::Ended(outcome) => self.busy_invocation_ended(outcome).await,
        }
    }

    /// What the loop does after an invocation of the busy period ended with `outcome`: at the
    /// end of the busy period, the execution status is suspended, and the held commands and the
    /// invocation that runs alone get their turn.
    async fn busy_invocation_ended(&mut self, outcome: CommandOutcome) -> CommandOutcome {
        if self.busy.is_empty() {
            self.store.lock().await.with_data(|ctx| {
                ctx.set_suspended();
                // A kept check belongs to a wait of this busy period. The next invocation has the
                // whole grace period before its first check.
                if let Some(suspension) = &ctx.durable_ctx().runtime_suspension {
                    suspension.keep_suspension_check(None);
                }
            });
            self.busy.alone_waits = false;
            self.deferred_wakeups.extend(self.busy.held.drain(..));
        }
        self.after_external_invocation(outcome, true).await
    }

    pub async fn stop_busy_period_without_driving(&mut self) -> CommandOutcome {
        let invocation = self.busy.invocations.remove(0);
        let mut store = self.store.lock().await;
        self.invocation(&mut store)
            .stop_busy_invocation_without_driving(invocation)
            .await
    }

    fn invocation<'s>(&'s self, store: &'s mut PrimaryRuntime<Ctx>) -> Invocation<'s, Ctx> {
        Invocation {
            owned_agent_id: self.owned_agent_id.clone(),
            parent: self.parent.clone(),
            store,
            filesystem: self.filesystem,
            filesystem_snapshot_slot: self.filesystem_snapshot_slot,
            uses_streams: false,
        }
    }
}

/// Whether `entry` records work of the agent, and not only that it was started or stopped, or that
/// its state was saved.
fn is_work(entry: &OplogEntry) -> bool {
    !matches!(
        entry,
        OplogEntry::Snapshot { .. }
            | OplogEntry::SnapshotConfirmed { .. }
            | OplogEntry::Suspend { .. }
            | OplogEntry::Interrupted { .. }
            | OplogEntry::Restart { .. }
            | OplogEntry::Resumed { .. }
            | OplogEntry::ResumeRequested { .. }
            | OplogEntry::MemorySizeReconciled { .. }
    )
}

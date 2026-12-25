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

//! The busy period of an agent that is not serial: the invocations in flight at the same time,
//! from the start of the first one until the last one settles.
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
//! is postponed to a later guest block.

use super::invocation::{AgentStart, BusyInvocation, BusyStep, StartIn};
use super::snapshots::snapshot_action_at;
use super::*;
use crate::services::oplog::UnreadableOplog;
use crate::worker::invocation::{
    BusyStop, GuestCallSettlementError, Waited, run_busy_period, run_until_guest_blocks,
};
use wasmtime::AsContextMut;

/// The invocations of the busy period of an agent that is not serial, in the order they started,
/// and what waits for the end of the busy period.
pub struct BusyPeriod<Ctx: WorkerCtx> {
    invocations: Vec<BusyInvocation<Ctx>>,
    /// Commands that wait for the end of the busy period.
    held: Vec<WorkerCommand>,
    /// The next pending invocation runs alone, so admission waits for the end of the busy
    /// period.
    alone_waits: bool,
    /// The command channel closed, so the busy period no longer waits for commands.
    commands_closed: bool,
    /// The time of the next attempt after a postponed image, and the wait before it.
    postponed_image: Option<(tokio::time::Instant, Duration)>,
    /// The end of the oplog when the last image of the busy period was written.
    image_through: Option<OplogIndex>,
}

/// The wait before the next attempt after an image was postponed. It doubles with each postponed
/// image in a row up to the maximum, because an attempt costs time also when it is declined.
const MIN_IMAGE_RETRY: Duration = Duration::from_millis(20);
const MAX_IMAGE_RETRY: Duration = Duration::from_secs(1);

impl<Ctx: WorkerCtx> BusyPeriod<Ctx> {
    /// The busy period of the invocations that replay left in flight, in the order they
    /// started; empty when there are none.
    pub fn recovered(invocations: Vec<BusyInvocation<Ctx>>) -> Self {
        Self {
            invocations,
            held: Vec::new(),
            alone_waits: false,
            commands_closed: false,
            postponed_image: None,
            image_through: None,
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

    /// Where the loop starts the next agent invocation of an agent with `policy`.
    pub fn start_in(&self, policy: &AdmissionPolicy) -> StartIn {
        if policy.overlapping() {
            StartIn::BusyPeriod {
                others_in_flight: !self.is_empty(),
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
        let image_due = if self.deferred_wakeups.is_empty() {
            self.image_due_in().await
        } else {
            None
        };
        if image_due == Some(Duration::ZERO) {
            return self.take_image_of_busy_period().await;
        }
        let stop = match self.deferred_wakeups.pop_front() {
            Some(command) => Ok(BusyStop::Woken(Some(command))),
            None => {
                let mut store = self.store.lock().await;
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
                        match image_due {
                            Some(wait) => tokio::time::sleep(wait).await,
                            None => std::future::pending().await,
                        }
                    };
                    tokio::select! {
                        biased;
                        command = command => command,
                        // The loop selects its next work again and then takes the image.
                        () = image_due => Some(WorkerCommand::WorkAvailable),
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
            Ok(BusyStop::Woken(Some(
                WorkerCommand::WorkAvailable | WorkerCommand::InternalStatusChanged,
            ))) => CommandOutcome::Continue,
            Ok(BusyStop::Woken(Some(command))) => {
                self.busy.held.push(command);
                CommandOutcome::Continue
            }
            Ok(BusyStop::Woken(None)) => {
                self.busy.commands_closed = true;
                CommandOutcome::Continue
            }
            Ok(BusyStop::Waited(index, waited)) => self.busy_step(index, Ok(waited)).await,
            Ok(BusyStop::Drained(index)) => self.busy_step(index, Ok(Waited::Drained)).await,
            Err(error) => {
                let index = self.trapped_invocation().await;
                self.busy_step(index, Err(error)).await
            }
        }
    }

    /// The time until the next image of the busy period is due, or none for an agent that takes no
    /// images while its invocations run.
    async fn image_due_in(&self) -> Option<Duration> {
        if !self.parent.config().oplog.runtime_images_in_flight
            || !self
                .store
                .lock()
                .await
                .with_data(|ctx| ctx.durable_ctx().runtime_images.is_some())
        {
            return None;
        }
        let status = self.parent.get_last_known_status().await;
        let due = match self.parent.snapshot_policy() {
            SnapshotPolicy::Disabled => return None,
            SnapshotPolicy::EveryNInvocation { count } => {
                if status.invocations_since_snapshot < u64::from(*count) {
                    return None;
                }
                Duration::ZERO
            }
            SnapshotPolicy::Periodic { period } => {
                let baseline = self.snapshot_baseline(&status);
                match snapshot_action_at(baseline, *period, Timestamp::now_utc()) {
                    PeriodicSnapshotAction::Wait(wait) => wait,
                    PeriodicSnapshotAction::DueNow | PeriodicSnapshotAction::NotNeeded => {
                        Duration::ZERO
                    }
                }
            }
        };
        let retry = self.busy.postponed_image.map_or(Duration::ZERO, |(at, _)| {
            at.saturating_duration_since(tokio::time::Instant::now())
        });
        Some(due.max(retry))
    }

    /// Runs the Store until the guest blocks and takes an image there with every invocation in
    /// flight, which go on in the same Store.
    async fn take_image_of_busy_period(&mut self) -> CommandOutcome {
        match self.changed_since_image().await {
            Ok(true) => {}
            Ok(false) => {
                *self.last_periodic_attempt = Some(Timestamp::now_utc());
                // An image can still be due at once, for example with a period of zero.
                self.busy.postponed_image = Some((
                    tokio::time::Instant::now() + MAX_IMAGE_RETRY,
                    MIN_IMAGE_RETRY,
                ));
                return CommandOutcome::Continue;
            }
            Err(error) => return self.unreadable_oplog_outcome(&error.into()).await,
        }
        if let Some(outcome) = self.run_until_guest_blocks().await {
            return outcome;
        }
        let mut store = self.store.lock().await;
        let (outcome, record) = self.invocation(&mut store).take_image_in_flight().await;
        drop(store);
        if record.is_some() {
            self.busy.postponed_image = None;
            self.busy.image_through = Some(self.parent.oplog.current_oplog_index().await);
            *self.last_periodic_attempt = Some(Timestamp::now_utc());
        } else {
            let wait = self
                .busy
                .postponed_image
                .map_or(MIN_IMAGE_RETRY, |(_, wait)| (wait * 2).min(MAX_IMAGE_RETRY));
            self.busy.postponed_image = Some((tokio::time::Instant::now() + wait, wait));
        }
        outcome
    }

    /// Whether the oplog got an entry after the last image of the busy period, other than the
    /// entries of the snapshot itself. Invocations that only wait add none and need no new image.
    async fn changed_since_image(&self) -> Result<bool, UnreadableOplog> {
        const SNAPSHOT_ENTRIES: u64 = 8;
        let Some(through) = self.busy.image_through else {
            return Ok(true);
        };
        let last = self.parent.oplog.current_oplog_index().await;
        let count = u64::from(last).saturating_sub(u64::from(through));
        if count == 0 {
            return Ok(false);
        }
        let entries = self
            .parent
            .oplog
            .read_exact(through.next(), count.min(SNAPSHOT_ENTRIES))
            .await?;
        Ok(count > SNAPSHOT_ENTRIES
            || entries.values().any(|entry| {
                !matches!(
                    entry,
                    OplogEntry::Snapshot { .. } | OplogEntry::SnapshotConfirmed { .. }
                )
            }))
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
            self.store.lock().await.with_data(|ctx| ctx.set_suspended());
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

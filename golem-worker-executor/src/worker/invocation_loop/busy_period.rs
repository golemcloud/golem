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
//! an invocation that runs alone, so the busy period ends. A due automatic snapshot stops
//! admission too, at most for its pause ([`super::admission::SnapshotPause`]). An interrupt stops
//! the busy period at its next run.

use super::invocation::{AgentStart, BusyInvocation, BusyStep, StartIn};
use super::*;
use crate::worker::invocation::{
    BusyStop, GuestCallSettlementError, Waited, run_busy_period, run_until_guest_blocks,
};
use std::collections::BTreeSet;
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
}

/// What wakes the loop while the Store runs the busy period.
enum BusyWake {
    Command(WorkerCommand),
    /// The command channel closed.
    CommandsClosed,
    /// The admission pause of a due snapshot ended.
    SnapshotPauseEnded,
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
    /// arrives, and takes the step it stopped at. It also stops when a settled invocation that a
    /// pending invocation descends from starts a host call. A command for the loop is taken
    /// before the Store runs.
    pub async fn drive_busy_period(&mut self) -> CommandOutcome {
        let stop = match self.deferred_wakeups.pop_front() {
            Some(command) => Ok(BusyStop::Woken(BusyWake::Command(command))),
            None => {
                // The pending invocations whose callers wait, by the ancestors they list here: one
                // that settled can start a host call that waits for such a caller.
                let awaited_from = self
                    .parent
                    .get_last_known_status()
                    .await
                    .pending_invocations
                    .iter()
                    .filter(|pending| pending.caller_waits)
                    .flat_map(|pending| pending.ancestors_here.iter().copied())
                    .collect::<BTreeSet<_>>();
                let reoccupied = self.parent.resident_work().next_host_call(&awaited_from);
                let mut store = self.store.lock().await;
                let mut in_flight = self
                    .busy
                    .invocations
                    .iter_mut()
                    .map(BusyInvocation::in_flight_mut)
                    .collect::<Vec<_>>();
                let receiver = &mut *self.receiver;
                let commands_closed = self.busy.commands_closed;
                let pause_ends_at = self.snapshot_pause.ends_at();
                let wake = async move {
                    let command = async {
                        if commands_closed {
                            std::future::pending().await
                        } else {
                            receiver.recv().await
                        }
                    };
                    let pause_ended = async {
                        match pause_ends_at {
                            Some(end) => tokio::time::sleep_until(end).await,
                            None => std::future::pending().await,
                        }
                    };
                    tokio::select! {
                        biased;
                        command = command => {
                            command.map_or(BusyWake::CommandsClosed, BusyWake::Command)
                        }
                        // The selection ends the pending invocations that now wait for their
                        // own callers.
                        () = reoccupied => BusyWake::Command(WorkerCommand::WorkAvailable),
                        () = pause_ended => BusyWake::SnapshotPauseEnded,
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
            Ok(BusyStop::Woken(
                BusyWake::SnapshotPauseEnded
                | BusyWake::Command(
                    WorkerCommand::WorkAvailable | WorkerCommand::InternalStatusChanged,
                ),
            )) => CommandOutcome::Continue,
            Ok(BusyStop::Woken(BusyWake::Command(command))) => {
                self.busy.held.push(command);
                CommandOutcome::Continue
            }
            Ok(BusyStop::Woken(BusyWake::CommandsClosed)) => {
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
        let completed_before = self.completed_since_snapshot().await;
        let mut store = self.store.lock().await;
        let step = self
            .invocation(&mut store)
            .busy_invocation_step(invocation, waited)
            .await;
        drop(store);
        match step {
            BusyStep::Waiting(invocation) => {
                self.busy.invocations.insert(index, invocation);
                // The invocation completed with its result. Its background work can go on without
                // an end, so the due point of a snapshot does not wait for it.
                if self.completed_since_snapshot().await > completed_before {
                    self.on_external_invocation_completed().await;
                }
                CommandOutcome::Continue
            }
            BusyStep::Ended(outcome) => self.busy_invocation_ended(outcome).await,
        }
    }

    async fn completed_since_snapshot(&self) -> u64 {
        self.parent
            .get_last_known_status()
            .await
            .invocations_since_snapshot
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

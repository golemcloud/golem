use super::invocation::StartIn;
use super::*;
use crate::worker::persistence::starts_with_a_committed_start;

impl SelectedWork {
    /// The next work of the loop. While a busy period lasts (`busy`), resident requests that
    /// only read the Store run beside its invocations, a guest snapshot and a pending update
    /// wait for its end, and nothing new starts while an update waits, so the busy period ends.
    /// An automatic snapshot that is due decides before this ([`SnapshotPause`]).
    pub(super) fn next(
        queue: &mut ResidentQueue,
        status: Arc<AgentStatusRecord>,
        policy: &AdmissionPolicy,
        occupancy: Occupancy,
        busy: bool,
        now: Timestamp,
    ) -> Self {
        if busy {
            if let Some(invocation) = queue.pop_work_beside_invocations() {
                return Self::Resident(invocation);
            }
            if !status.pending_updates.is_empty() {
                return Self::Idle(status);
            }
            return match policy.next(&status.pending_invocations, occupancy, now) {
                Admission::Start(pending) => Self::Durable(pending.clone(), status),
                Admission::Wait(_) | Admission::NothingDue => Self::Idle(status),
            };
        }
        // The timeout of a manual update ends once the agent is idle, so an automatic snapshot
        // that is due at the same time runs after the update.
        let resident = if status.pending_invocations.first_manual_update().is_some() {
            queue.pop_work_beside_invocations()
        } else {
            queue.pop_work()
        };
        if let Some(invocation) = resident {
            return Self::Resident(invocation);
        }
        if !status.pending_updates.is_empty() {
            return Self::ApplyPendingUpdate;
        }
        match policy.next(&status.pending_invocations, occupancy, now) {
            Admission::Start(pending) => Self::Durable(pending.clone(), status),
            Admission::Wait(_) | Admission::NothingDue => Self::Idle(status),
        }
    }
}

impl<Ctx: WorkerCtx> InnerInvocationLoop<'_, Ctx> {
    /// The inner invocation loop started when the worker instance state is fully restored
    /// and the worker is ready to take invocations.
    ///
    /// This loop exits when the unbounded message queue owned by the RunningWorker is dropped,
    /// or when an error occurs in one of the command handlers.
    ///
    /// The inner loop only runs if the retry decision coming from `recover_instance_state` is `None`,
    /// meaning there were no errors during the instance preparation. The inner loop can override this
    /// decision in the following way:
    /// - If it returns `RetryDecision::None`, it means it is not possible to retry the outer loop and the whole invocation loop should be stopped.
    /// - Otherwise it returns either `None` if there were no errors, otherwise the retry decision coming from the
    ///   underlying retry logic.
    ///
    /// The outer loop should either break or use the returned retry decision after the inner loop quits.
    pub async fn run(&mut self) -> InnerInvocationLoopResult {
        let agent_id = self.owned_agent_id.agent_id;
        debug!(%agent_id, "Invocation queue loop started");
        let _residency = EndResidencyOnDrop(self.parent.external_reads.clone());

        let mut final_decision = None;
        let mut unloaded_interrupt = None;
        let mut cleanup_ephemeral_worker = false;
        let mut settled_before_stop = false;
        let mut recovery_failure = None;
        let mut cleanup_failure = None;
        let mut filesystem_limit_update = None;

        // Entering idle: release the concurrent-agent permit so other agents
        // from the same account can start without evicting this one. Invocations that replay
        // handed over keep the agent busy, so the loop drives them first instead.
        let recovered_in_flight = !self.busy.is_empty();
        if recovered_in_flight {
            self.parent.recovered_work_runs().await;
        } else {
            self.check_no_active_tail_work_on_idle().await;
            self.parent.mark_idle();
        }
        if !recovered_in_flight && let Err(error) = self.release_concurrent_agent_permit().await {
            error!(error = %error, "Failed to close worker resource billing window");
            return InnerInvocationLoopResult {
                retry_decision: Some(RetryDecision::None),
                final_interrupt: None,
                unload_request: None,
                unloaded_interrupt: None,
                cleanup_ephemeral_worker: false,
                settled_before_stop: false,
                recovery_failure: None,
                cleanup_failure: Some(error),
                filesystem_limit_update: None,
            };
        }
        if !self
            .parent
            .complete_startup_success(self.start_attempt)
            .await
        {
            return InnerInvocationLoopResult {
                retry_decision: Some(RetryDecision::None),
                final_interrupt: None,
                unload_request: None,
                unloaded_interrupt: None,
                cleanup_ephemeral_worker: false,
                settled_before_stop: false,
                recovery_failure: None,
                cleanup_failure: None,
                filesystem_limit_update: None,
            };
        }
        {
            let status = self.parent.get_last_known_status().await;
            let mut queue = self.active.write().await;
            self.publish_residency_once_initialized(&status, &mut queue);
        }
        if recovered_in_flight {
            self.deferred_wakeups
                .push_front(WorkerCommand::WorkAvailable);
        } else {
            mark_idle(&self.idle_since_millis);
            self.waiting_for_command.store(true, Ordering::Release);
        }
        loop {
            let cmd = match self.next_wakeup_or_initial().await {
                ResidentWakeup::Command(cmd) => cmd,
                ResidentWakeup::FilesystemTerminalFailure => {
                    debug!(
                        %agent_id,
                        "Resident filesystem generation reported a terminal failure"
                    );
                    final_decision = Some(RetryDecision::Immediate);
                    break;
                }
                ResidentWakeup::CommandChannelClosed => break,
            };
            let cmd = match cmd {
                WorkerCommand::UpdateFilesystemLimit {
                    allocated_bytes,
                    sender,
                } => {
                    filesystem_limit_update = Some(coalesce_filesystem_limit_update(
                        allocated_bytes,
                        sender,
                        self.receiver,
                        self.deferred_wakeups,
                    ));
                    break;
                }
                command => command,
            };
            // Wake notifications can outlive the work already drained by an earlier wake.
            if matches!(
                cmd,
                WorkerCommand::WorkAvailable | WorkerCommand::InternalStatusChanged
            ) && !self.pending_work_requires_permit().await
            {
                continue;
            }

            // Waking from idle: re-acquire the concurrent-agent permit before
            // processing any commands.
            self.waiting_for_command.store(false, Ordering::Release);
            match self.acquire_concurrent_agent_permit().await {
                Ok(PermitAcquisition::Acquired(())) => {}
                Ok(PermitAcquisition::Interrupted(interrupt)) => {
                    unloaded_interrupt = Some(interrupt);
                    self.deferred_wakeups.push_front(cmd);
                    break;
                }
                Ok(PermitAcquisition::CommandChannelClosed) => break,
                Err(error) => {
                    error!(error = %error, "Failed to open worker resource billing window");
                    cleanup_failure = Some(error);
                    final_decision = Some(RetryDecision::None);
                    break;
                }
            }
            let mut outcome = match cmd {
                WorkerCommand::WorkAvailable | WorkerCommand::InternalStatusChanged => {
                    loop {
                        // While a busy period lasts, an interrupt stops its invocations through
                        // the Store, which records their failures.
                        if self.busy.is_empty()
                            && let Some(interrupt) = take_pending_interrupt(&self.interrupts).await
                        {
                            unloaded_interrupt = Some(interrupt.clone());
                            break self.interrupt(interrupt).await;
                        }
                        // No work may start on this filesystem. In particular, an update that
                        // cannot take its snapshot fails for good.
                        if self.busy.is_empty()
                            && filesystem_activity(self.filesystem).has_terminal_failure()
                        {
                            break CommandOutcome::BreakInnerLoop(RetryDecision::Immediate);
                        }

                        let selected = self.select_next_work().await;
                        // Only the start of an agent invocation stores a deferred settlement
                        // with its own entry; any other work commits it first. A selected
                        // resident request gets the refusal of that commit as its answer.
                        if !matches!(
                            &selected,
                            Ok(SelectedWork::Durable(pending, _)) if starts_with_a_committed_start(pending)
                        ) && let Err(error) = self.parent.commit_deferred_settlement().await
                        {
                            let error = WorkerExecutorError::from(error);
                            if let Ok(SelectedWork::Resident(message)) = selected {
                                message.fail(&error);
                            }
                            break self.unreadable_oplog_outcome(&error).await;
                        }
                        let result = match selected {
                            Ok(SelectedWork::Resident(message)) => {
                                self.internal_invocation(message).await
                            }
                            Ok(SelectedWork::Durable(pending, status)) => {
                                self.execute_selected_durable(pending, status).await
                            }
                            Ok(SelectedWork::ApplyPendingUpdate) => {
                                CommandOutcome::BreakInnerLoop(RetryDecision::Immediate)
                            }
                            Ok(SelectedWork::Idle(_)) if !self.busy.is_empty() => {
                                self.drive_busy_period().await
                            }
                            Ok(SelectedWork::Idle(status)) => {
                                self.handle_idle_status(&status).await
                            }
                            Err(error) => self.unreadable_oplog_outcome(&error).await,
                        };

                        match result {
                            CommandOutcome::Continue => {
                                // Continue draining the queue
                                continue;
                            }
                            CommandOutcome::WaitForWakeup => {
                                break CommandOutcome::Continue;
                            }
                            other => {
                                // Break out of the drain loop and handle the outcome
                                break other;
                            }
                        }
                    }
                }
                WorkerCommand::UpdateFilesystemLimit { .. } => unreachable!(),
            };
            // Never return to selection or drive the stopped Store for unfinished siblings.
            if matches!(outcome, CommandOutcome::BreakAfterSettlement { .. })
                && !self.busy.is_empty()
            {
                outcome = self.stop_busy_period_without_driving().await;
            }
            match outcome {
                CommandOutcome::BreakAfterSettlement { cleanup_ephemeral } => {
                    unloaded_interrupt = take_pending_interrupt(&self.interrupts).await;
                    settled_before_stop = cleanup_ephemeral;
                    cleanup_ephemeral_worker = settled_before_stop;
                    break;
                }
                CommandOutcome::BreakOuterLoop(error) => {
                    recovery_failure = error;
                    final_decision = Some(RetryDecision::None);
                    break;
                }
                CommandOutcome::BreakInnerLoop(decision) => {
                    final_decision = Some(decision);
                    break;
                }
                CommandOutcome::BreakInnerLoopForRecovery { decision, error } => {
                    final_decision = Some(decision);
                    recovery_failure = Some(error);
                    break;
                }
                CommandOutcome::BreakInnerLoopAndArchiveEphemeralOplog(decision, failure) => {
                    final_decision = Some(decision);
                    cleanup_ephemeral_worker = true;
                    recovery_failure = failure;
                    break;
                }
                CommandOutcome::Continue | CommandOutcome::WaitForWakeup => {}
            }

            // Returning to idle: release the concurrent-agent permit.
            self.check_no_active_tail_work_on_idle().await;
            if let Err(error) = self.release_concurrent_agent_permit().await {
                error!(error = %error, "Failed to close worker resource billing window");
                cleanup_failure = Some(error);
                final_decision = Some(RetryDecision::None);
                break;
            }
            mark_idle(&self.idle_since_millis);
            self.waiting_for_command.store(true, Ordering::Release);
        }
        self.abort_idle_snapshot_task();
        self.waiting_for_command.store(false, Ordering::Release);
        // The invocations that an admission pause held must not wait for the wakeup of an agent
        // that suspends during the pause: the agent starts again for them.
        if self.snapshot_pause.ends_at().is_some()
            && self
                .parent
                .get_last_known_status()
                .await
                .has_pending_work(Timestamp::now_utc())
        {
            self.parent.publish_resume(Timestamp::now_utc()).await;
        }
        // The outer loop decides with the folded status, which must show the settlement.
        if let Err(error) = self.parent.commit_deferred_settlement().await {
            warn!(%agent_id, %error, "Failed to commit a deferred invocation settlement");
            cleanup_failure = Some(WorkerExecutorError::from(error));
        }

        let result = InnerInvocationLoopResult {
            retry_decision: final_decision,
            final_interrupt: None,
            unload_request: None,
            unloaded_interrupt: None,
            cleanup_ephemeral_worker,
            settled_before_stop,
            recovery_failure,
            cleanup_failure,
            filesystem_limit_update,
        }
        .with_unloaded_interrupt(unloaded_interrupt);
        debug!(final_decision = ?result.retry_decision, "Invocation queue loop finished");
        result
    }

    pub(super) async fn pending_work_requires_permit(&self) -> bool {
        // A deferred settlement is committed by the drain under the permit, never while waiting.
        if self.parent.settlement_commit_deferred()
            || !self.busy.is_empty()
            || !self.active.read().await.is_empty()
            || self.interrupts.has_interrupt().await
            || self.parent.last_known_status_detached()
        {
            return true;
        }

        let status = self.parent.get_last_known_status().await;
        status.has_pending_work(Timestamp::now_utc())
            || !matches!(
                self.periodic_snapshot_action(&status),
                PeriodicSnapshotAction::NotNeeded
            )
    }

    pub(super) async fn next_wakeup_or_initial(&mut self) -> ResidentWakeup {
        if filesystem_activity(self.filesystem).has_terminal_failure() {
            return ResidentWakeup::FilesystemTerminalFailure;
        }
        match self.deferred_wakeups.pop_front() {
            Some(command) => ResidentWakeup::Command(command),
            None => self.next_wakeup().await,
        }
    }

    /// Filesystem commands alternate with pending work at invocation boundaries after
    /// initialization. Selecting a durable reference does not consume it. Work is chosen only from
    /// a status that is a fold of the oplog: the error of a rebuild that fails is returned instead.
    pub(super) async fn select_next_work(&mut self) -> Result<SelectedWork, WorkerExecutorError> {
        let status = self.parent.get_repaired_status().await?;
        // The running set of the status names the invocations that started and have not
        // returned. An invocation of the busy period that returned still drains, which is
        // background work like the active tail work that the Store still runs.
        let background_work_active = !self.busy.is_empty()
            || self
                .store
                .lock()
                .await
                .exclusive_ref()?
                .durable_ctx()
                .tail_work_tracker()
                .active_count()
                != 0;
        let mut queue = self.active.write().await;
        queue.prune_abandoned();
        if let Err(error) = Worker::<Ctx>::ensure_not_failed(
            &self.parent.deps,
            &self.parent.owned_agent_id,
            self.parent.agent_mode(),
            &status,
        )
        .await
        {
            queue.fail_all(&error);
        }

        self.publish_residency_once_initialized(&status, &mut queue);
        // An interrupt stops the busy period at its next run, so nothing starts before it.
        let interrupting = !self.busy.is_empty()
            && self
                .store
                .lock()
                .await
                .exclusive_ref()?
                .durable_ctx()
                .is_interrupting();
        if interrupting {
            return Ok(SelectedWork::Idle(status));
        }
        let now = Timestamp::now_utc();
        let paused = match self
            .snapshot_pause
            .step(!self.busy.is_empty(), tokio::time::Instant::now())
        {
            DueSnapshot::NotDue => false,
            DueSnapshot::Take => {
                *self.snapshot_given_up_at = 0;
                queue.push_snapshot_front();
                false
            }
            DueSnapshot::HoldAdmission => true,
            DueSnapshot::GiveUp => {
                debug!(
                    agent_id = %self.owned_agent_id.agent_id,
                    "The agent stayed busy for the whole admission pause of its due snapshot; \
                     continuing without the snapshot"
                );
                *self.last_periodic_attempt = Some(now);
                *self.snapshot_given_up_at = status.invocations_since_snapshot;
                false
            }
        };
        if paused {
            return Ok(match queue.pop_work_beside_invocations() {
                Some(work) => SelectedWork::Resident(work),
                // The pending invocations start again when the pause ends, so none of them waits
                // for its own caller here.
                None => SelectedWork::Idle(status),
            });
        }
        let selected = if self.busy.admission_waits() {
            SelectedWork::Idle(status)
        } else {
            let occupancy = Occupancy::new(&status.running, background_work_active);
            SelectedWork::next(
                &mut queue,
                status,
                &self.admission_policy,
                occupancy,
                !self.busy.is_empty(),
                now,
            )
        };
        drop(queue);
        if let SelectedWork::Idle(status) = &selected {
            self.end_reentrant_waits(status, now).await?;
        }
        Ok(selected)
    }

    /// Every due pending invocation waits when the loop selects no work. One whose call tree
    /// lists an invocation that occupies the agent, and whose caller waits for it, waits for work
    /// that waits for it, so it is ended with `reentrant-call`. The append job refuses most of
    /// them; this catches the ones that became due after their caller began to wait, and the ones
    /// whose settled ancestor has live background work again ([`Self::drive_busy_period`]). One
    /// whose caller does not wait, such as a trigger, waits for its turn and is not ended. An
    /// `await()` on its handle is a cycle only through the awaiter's own call tree: such an awaiter
    /// is refused alone, and the invocation stays for its other awaiters.
    async fn end_reentrant_waits(
        &self,
        status: &AgentStatusRecord,
        now: Timestamp,
    ) -> Result<(), WorkerExecutorError> {
        // The loop ends no wait on every pass that starts nothing. Only an entry that lists an
        // invocation of this agent can be occupied, and only a marked await can be refused, so
        // an agent with neither reads no entry.
        let lists_own_agent = status.pending_invocations.any_lists_own_agent();
        let awaits_marked = self.parent.awaits_pending_invocations();
        if !lists_own_agent && !awaits_marked {
            return Ok(());
        }
        let resident = self.parent.resident_work();
        let reenters = |ancestors_here: &golem_common::base_model::LocalAncestors| {
            resident.occupied_by(ancestors_here, &status.running)
        };
        let mut reentrant = Vec::new();
        for pending in status
            .pending_invocations
            .iter()
            .filter(|pending| pending.is_due(now))
        {
            let Some(key) = pending.idempotency_key() else {
                continue;
            };
            if pending.caller_waits && reenters(&pending.ancestors_here) {
                reentrant.push(*key);
            } else if awaits_marked {
                self.parent.refuse_reentrant_awaits(key, reenters);
            }
        }
        if reentrant.is_empty() {
            return Ok(());
        }
        self.parent
            .end_reentrant_pending_invocations(&reentrant)
            .await
    }

    /// Publishes the resident filesystem generation for external reads and listings once the agent
    /// is initialized: no constructor is pending and no constructor run is without a result. The
    /// residency waits in `queue` get the publication as their answer; the caller holds the queue
    /// lock, so no request queues a wait after it.
    pub(super) fn publish_residency_once_initialized(
        &self,
        status: &AgentStatusRecord,
        queue: &mut ResidentQueue,
    ) {
        let external_reads = &self.parent.external_reads;
        if external_reads.resident().is_some() {
            return;
        }
        let constructor_pending = self.parent.parsed_agent_id.is_some() && {
            let key = golem_common::model::InvocationId::constructor(
                self.parent.initial_worker_metadata.fingerprint,
            );
            status
                .pending_invocations
                .iter()
                .any(|pending| pending.has_idempotency_key(&key))
        };
        if constructor_pending || Occupancy::new(&status.running, false) == Occupancy::Constructing
        {
            return;
        }
        if external_reads.publish(resident_generation_handle(self.filesystem)) {
            queue.answer_residency_waits();
        }
    }

    /// What the loop does when the oplog does not give what the next work needs: the status
    /// could not be rebuilt, for example after a commit whose receipt its caller already took, or
    /// the selected pending invocation could not be hydrated. The failure is recorded like a
    /// failed recovery: an oplog whose storage did not answer recovers after a delay and keeps its
    /// pending work, and one that does not read for good stops the agent with the cause.
    pub(super) async fn unreadable_oplog_outcome(
        &self,
        error: &WorkerExecutorError,
    ) -> CommandOutcome {
        self.parent.record_recovery_failure(error).await;
        infrastructure_failure_outcome(self.parent.retired_for_lost_shard(), error, || {
            self.parent.next_infrastructure_recovery_delay()
        })
    }

    /// Checks — before publishing `waiting_for_command = true`, which makes the
    /// worker eligible for idle eviction — that no Golem-spawned store task is
    /// still active. Every guest call drains its tail work before returning
    /// (either the tasks finished or they are parked at a safe park point
    /// awaiting future guest action), so an active task here means the activity
    /// accounting regressed and eviction could race live durable work. Flags
    /// the violation instead of silently entering idle.
    pub(super) async fn check_no_active_tail_work_on_idle(&self) {
        let active = self
            .store
            .lock()
            .await
            .with_data(|ctx| ctx.durable_ctx().tail_work_tracker().active_count());
        if active != 0 {
            error!(
                "Worker entering idle with {active} active store-spawned task(s); \
                 tail work must settle before an invocation completes"
            );
            debug_assert!(
                active == 0,
                "worker entered idle with {active} active store-spawned task(s)"
            );
        }
    }
}

impl<Ctx: WorkerCtx> InnerInvocationLoop<'_, Ctx> {
    pub(super) async fn next_wakeup(&mut self) -> ResidentWakeup {
        let mut idle_snapshot_task = self.idle_snapshot_task.take();
        let activity = filesystem_activity(self.filesystem);

        let wakeup = if let Some(task) = idle_snapshot_task.as_mut() {
            tokio::select! {
                wakeup = wait_for_resident_wakeup(self.receiver, &activity) => {
                    task.abort();
                    wakeup
                }
                result = &mut *task => {
                    if let Err(err) = result {
                        if !err.is_cancelled() {
                            warn!(agent_id = %self.owned_agent_id.agent_id, "Idle snapshot timer failed: {err}");
                        }
                        return wait_for_resident_wakeup(self.receiver, &activity).await;
                    }

                    if activity.has_terminal_failure() {
                        ResidentWakeup::FilesystemTerminalFailure
                    } else {
                        match self.receiver.try_recv() {
                            Ok(cmd) => ResidentWakeup::Command(cmd),
                            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                                ResidentWakeup::Command(WorkerCommand::WorkAvailable)
                            }
                            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                                ResidentWakeup::CommandChannelClosed
                            }
                        }
                    }
                }
            }
        } else {
            wait_for_resident_wakeup(self.receiver, &activity).await
        };

        self.idle_snapshot_task = None;
        wakeup
    }
}

impl<Ctx: WorkerCtx> InnerInvocationLoop<'_, Ctx> {
    /// Hydrates and executes the durable reference chosen by `select_next_work`. The pending entry
    /// remains authoritative until the existing invocation-start transition consumes it.
    pub(super) async fn execute_selected_durable(
        &mut self,
        pending_invocation: PendingInvocationRef,
        status: Arc<AgentStatusRecord>,
    ) -> CommandOutcome {
        let idempotency_key = pending_invocation.idempotency_key();
        let origin = match idempotency_key {
            Some(idempotency_key) => self
                .parent
                .external_invocation_origins
                .read()
                .await
                .get(idempotency_key)
                .cloned(),
            None => None,
        };

        // An invocation with no recorded origin was enqueued in an earlier
        // process, so there is nothing in-process to relate it to.
        let origin = origin.unwrap_or_else(TraceOrigin::none);

        // Use the selected projection even if cancellation wins during hydration.
        let timestamped_invocation = match self
            .parent
            .hydrate_pending_invocation(&pending_invocation, &status)
            .await
        {
            Ok(invocation) => invocation,
            Err(error) => {
                warn!(
                    agent_id = %self.owned_agent_id.agent_id,
                    "Failed to hydrate pending invocation from oplog: {error}"
                );
                return self.unreadable_oplog_outcome(&error).await;
            }
        };

        // The span for picking work off the queue and running it: the root
        // of its own trace, linked back to whatever enqueued the work.
        // `otel.kind = consumer` is what the OpenTelemetry messaging
        // conventions prescribe for processing work a producer handed off.
        let pickup_span = related_span!(
            origin,
            Level::INFO,
            "invocation_queue_pickup",
            agent_id = %self.owned_agent_id.agent_id,
            agent_type = %self.worker_trace.agent_type,
            // The root of the execution's own trace, so it has to say which
            // invocation it is: the link points back at the producer, but
            // this key is what a search can join the two traces on. Left
            // unset rather than empty when there is none, so a search for
            // one key cannot collide with every keyless pickup.
            idempotency_key = tracing::field::Empty,
            otel.kind = "consumer",
        );

        if let Some(idempotency_key) = idempotency_key {
            pickup_span.record("idempotency_key", tracing::field::display(idempotency_key));
        }

        let start_in = self.busy.start_in(&self.admission_policy);
        // With other invocations in flight, the start waits until the guest blocks, before its
        // `AgentInvocationStarted` is recorded; replay starts it at the same point.
        if start_in
            == (StartIn::BusyPeriod {
                others_in_flight: true,
            })
            && let Some(outcome) = self.run_until_guest_blocks().await
        {
            return outcome;
        }
        let completed_before = self
            .parent
            .get_last_known_status()
            .await
            .invocations_since_snapshot;
        let start = async {
            let mut runtime = self.store.lock().await;
            let mut invocation = Invocation {
                owned_agent_id: self.owned_agent_id.clone(),
                parent: self.parent.clone(),
                store: &mut runtime,
                filesystem: self.filesystem,
                filesystem_snapshot_slot: self.filesystem_snapshot_slot,
                uses_streams: false,
            };
            invocation
                .external_invocation(
                    timestamped_invocation,
                    pending_invocation.oplog_index,
                    start_in,
                )
                .await
        }
        .instrument(pickup_span)
        .await;
        let start = match start {
            Ok(start) => start,
            Err(error) => return self.unreadable_oplog_outcome(&error).await,
        };
        let Some(outcome) = self.joined_busy_period(start) else {
            return CommandOutcome::Continue;
        };
        if start_in != StartIn::Serial && self.busy.is_empty() {
            self.store.lock().await.with_data(|ctx| ctx.set_suspended());
        }
        let completed = self
            .parent
            .get_last_known_status()
            .await
            .invocations_since_snapshot
            > completed_before;
        self.after_external_invocation(outcome, completed).await
    }

    /// What the loop does after an external durable invocation ended with `outcome`: counts it
    /// for snapshots, and yields to other agents of the account when more durable work is due
    /// and no other invocation is in flight.
    pub(super) async fn after_external_invocation(
        &mut self,
        outcome: CommandOutcome,
        completed: bool,
    ) -> CommandOutcome {
        if self.busy.is_empty() {
            self.parent.mark_idle();
        }
        match outcome {
            CommandOutcome::Continue => {
                if completed
                    || !matches!(
                        self.parent.snapshot_policy(),
                        SnapshotPolicy::EveryNInvocation { .. }
                    )
                {
                    self.on_external_invocation_completed().await;
                }
                // The next selection takes the due snapshot, or pauses admission for it.
                if self.snapshot_pause.ends_at().is_some() {
                    return CommandOutcome::Continue;
                }
                // Fairness: after completing one external durable
                // invocation, yield to the scheduler so other same-account
                // agents get a chance to run. The worker will self-wake
                // and re-acquire its permit through the FIFO queue if
                // more durable work remains.
                if !self.busy.is_empty() {
                    return CommandOutcome::Continue;
                }
                let status = self.parent.get_last_known_status().await;
                let now = Timestamp::now_utc();
                if status
                    .pending_invocations
                    .iter()
                    .any(|pending| pending.is_due(now))
                {
                    // More durable work remains — self-wake so we return
                    // to the outer loop, release the permit (entering
                    // idle), and re-enter through the scheduler queue. A busy
                    // period took the commands that announced this work, and a
                    // deferred settlement must not wait for another command.
                    InvocationLoop::<Ctx>::defer_wakeup(
                        self.deferred_wakeups,
                        WorkerCommand::WorkAvailable,
                    );
                    return CommandOutcome::WaitForWakeup;
                }
                // Revisit commands that arrived during execution before entering idle.
                CommandOutcome::Continue
            }
            other => other,
        }
    }
}

impl<Ctx: WorkerCtx> InnerInvocationLoop<'_, Ctx> {
    /// Performs a queued invocation on the worker
    ///
    /// The queued invocations internal invocations that we use for
    /// concurrency control.
    pub(super) async fn internal_invocation(
        &mut self,
        message: QueuedWorkerInvocation,
    ) -> CommandOutcome {
        let mut runtime = self.store.lock().await;
        match message {
            QueuedWorkerInvocation::GetWalletCards { sender } => {
                let wallet =
                    or_return!(runtime.exclusive(), |error| infrastructure_failure_outcome(
                        self.parent.retired_for_lost_shard(),
                        &error,
                        || self.parent.next_infrastructure_recovery_delay(),
                    ))
                    .durable_ctx_mut()
                    .active_agent_wallet_cards_snapshot()
                    .await;
                let _ = sender.send(wallet);
            }
            QueuedWorkerInvocation::AwaitReadyToProcessCommands { sender } => {
                let _ = sender.send(Ok(()));
            }
            QueuedWorkerInvocation::SaveSnapshot => {
                let mut invocation = Invocation {
                    owned_agent_id: self.owned_agent_id.clone(),
                    parent: self.parent.clone(),
                    store: &mut runtime,
                    filesystem: self.filesystem,
                    filesystem_snapshot_slot: self.filesystem_snapshot_slot,
                    uses_streams: false,
                };
                self.parent.mark_busy();
                let (outcome, ended) =
                    with_end(invocation.take_guest_snapshot(), Timestamp::now_utc).await;
                self.parent.mark_idle();
                *self.last_periodic_attempt = Some(ended);
                return outcome;
            }
        }
        CommandOutcome::Continue
    }

    /// Performs an interrupt request
    pub(super) async fn interrupt(&self, interrupt: PendingWorkerInterrupt) -> CommandOutcome {
        CommandOutcome::BreakInnerLoop(interrupt.retry_decision())
    }
}

pub(super) async fn wait_for_resident_wakeup(
    receiver: &mut UnboundedReceiver<WorkerCommand>,
    activity: &ResidentFilesystemActivity,
) -> ResidentWakeup {
    tokio::select! {
        command = receiver.recv() => command.map_or(
            ResidentWakeup::CommandChannelClosed,
            ResidentWakeup::Command,
        ),
        () = activity.wait_for_terminal_failure() => ResidentWakeup::FilesystemTerminalFailure,
    }
}

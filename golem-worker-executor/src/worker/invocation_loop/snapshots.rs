use super::*;
use crate::durable_host::snapshots::snapshot_hook_error_text;
use crate::golem_started::GolemStartedWork;
use crate::model::event::InternalWorkerEvent;
use golem_common::model::agent::SnapshotKind;
use golem_common::model::caller::Caller;
use golem_common::model::oplog::{SnapshotState, UpdateFailureClass};
use golem_common::model::{InvocationId, LogLevel};
use wasmtime::AsContextMut;

impl<Ctx: WorkerCtx> InvocationLoop<Ctx> {
    /// Waits, before this generation, with `mark`, ends for the automatic update at the head of
    /// the queue, for the upload of the record `name` that the update selects once confirmed, as
    /// [`Worker::confirm_filesystem_snapshot_before_an_update`] says. A requested retirement of
    /// the owner and a stop of the running worker, which closes its command channel, end the
    /// wait, or skip it when they came first. Commands that arrive during the wait are kept in
    /// `deferred_wakeups` for the next generation.
    pub(super) async fn confirm_filesystem_snapshot_before_an_update(
        &mut self,
        name: FilesystemSnapshotName,
        mark: TreeMark,
        deferred_wakeups: &mut VecDeque<WorkerCommand>,
    ) {
        let retiring = self.parent.owner_retirement_requested.clone();
        let parent = self.parent.clone();
        let confirmation = parent.confirm_filesystem_snapshot_before_an_update(name, mark);
        tokio::pin!(confirmation);
        loop {
            tokio::select! {
                biased;
                () = retiring.cancelled() => return,
                command = self.receiver.recv() => match command {
                    Some(WorkerCommand::InternalStatusChanged) => {
                        if !deferred_wakeups
                            .iter()
                            .any(|command| matches!(command, WorkerCommand::InternalStatusChanged))
                        {
                            deferred_wakeups.push_back(WorkerCommand::InternalStatusChanged);
                        }
                    }
                    Some(command) => Self::defer_wakeup(deferred_wakeups, command),
                    None => return,
                },
                () = &mut confirmation => return,
            }
        }
    }
}

impl<Ctx: WorkerCtx> InnerInvocationLoop<'_, Ctx> {
    pub(super) fn abort_idle_snapshot_task(&mut self) {
        if let Some(task) = self.idle_snapshot_task.take() {
            task.abort();
        }
    }
}

impl<Ctx: WorkerCtx> InnerInvocationLoop<'_, Ctx> {
    pub(super) async fn handle_idle_status(
        &mut self,
        status: &AgentStatusRecord,
    ) -> CommandOutcome {
        match self.periodic_snapshot_action(status) {
            PeriodicSnapshotAction::DueNow => {
                self.inject_snapshot_as_next_action().await;
                return CommandOutcome::Continue;
            }
            PeriodicSnapshotAction::Wait(delay) => {
                self.schedule_idle_snapshot(delay);
                return CommandOutcome::WaitForWakeup;
            }
            PeriodicSnapshotAction::NotNeeded => {}
        }

        CommandOutcome::WaitForWakeup
    }

    /// Counts a completed external invocation and gives whether a snapshot is the next action.
    pub(super) async fn on_external_invocation_completed(&mut self) -> bool {
        match self.parent.snapshot_policy() {
            SnapshotPolicy::EveryNInvocation { count } => {
                let status = self.parent.get_last_known_status().await;
                if status.invocations_since_snapshot >= u64::from(*count) {
                    self.inject_snapshot_as_next_action().await;
                    true
                } else {
                    false
                }
            }
            SnapshotPolicy::Periodic { .. } => {
                self.last_state_change = self
                    .store
                    .lock()
                    .await
                    .with_data(|ctx| ctx.durable_ctx().last_state_change());
                let status = self.parent.get_last_known_status().await;
                if matches!(
                    self.periodic_snapshot_action(&status),
                    PeriodicSnapshotAction::DueNow
                ) {
                    self.inject_snapshot_as_next_action().await;
                    true
                } else {
                    false
                }
            }
            SnapshotPolicy::Disabled => false,
        }
    }

    pub(super) fn periodic_snapshot_action(
        &self,
        status: &AgentStatusRecord,
    ) -> PeriodicSnapshotAction {
        let SnapshotPolicy::Periodic { period } = self.parent.snapshot_policy() else {
            return PeriodicSnapshotAction::NotNeeded;
        };
        if !state_changed_since_snapshot(self.last_state_change, self.holding_snapshot(status)) {
            return PeriodicSnapshotAction::NotNeeded;
        }

        snapshot_action_at(
            self.snapshot_baseline(status),
            *period,
            Timestamp::now_utc(),
        )
    }

    /// The index of the periodic snapshot record that the next start of the agent would select.
    pub(super) fn holding_snapshot(&self, status: &AgentStatusRecord) -> Option<OplogIndex> {
        let enabled = self.parent.filesystem_snapshots_enabled();
        self.parent.read_exclusions(|exclusions| {
            crate::worker::snapshot_selection::periodic_snapshot_holding_state(
                status, exclusions, enabled,
            )
        })
    }

    /// The time that the period of the next periodic snapshot starts at.
    pub(super) fn snapshot_baseline(&self, status: &AgentStatusRecord) -> Timestamp {
        snapshot_baseline_timestamp(
            status
                .last_automatic_snapshot
                .as_ref()
                .map(|last| last.timestamp),
            *self.last_periodic_attempt,
            self.parent.get_initial_worker_metadata().created_at,
        )
    }

    pub(super) fn schedule_idle_snapshot(&mut self, delay: Duration) {
        self.abort_idle_snapshot_task();
        self.idle_snapshot_task = Some(tokio::spawn(async move {
            tokio::time::sleep(delay).await;
        }));
    }

    pub(super) async fn inject_snapshot_as_next_action(&self) {
        self.active.write().await.push_snapshot_front();
    }

    pub(super) async fn remove_injected_snapshot(&self) {
        self.active.write().await.remove_snapshot();
    }
}

impl<Ctx: WorkerCtx> Invocation<'_, Ctx> {
    /// Try to perform the save-snapshot step of a manual update on the worker. `requester` asked
    /// for the update; the `PendingUpdate` written after the save records it.
    pub(super) async fn manual_update(
        &mut self,
        target_revision: ComponentRevision,
        requester: Caller,
        update_attempt_index: OplogIndex,
    ) -> CommandOutcome {
        let span = span!(
            Level::INFO,
            "manual_update",
            agent_id = %self.owned_agent_id.agent_id,
            target_revision = %target_revision,
            agent_type = self.parent
                .parsed_agent_id
                .as_ref()
                .map(|id| id.agent_type.to_string())
                .unwrap_or_else(|| "-".to_string()),
        );

        self.manual_update_inner(target_revision, requester, update_attempt_index)
            .instrument(span)
            .await
    }

    /// The inner implementation of the manual update command
    pub(super) async fn manual_update_inner(
        &mut self,
        target_revision: ComponentRevision,
        requester: Caller,
        update_attempt_index: OplogIndex,
    ) -> CommandOutcome {
        // The saved snapshot becomes the replay cut point of the snapshot-based update: after the
        // update, replay starts from the snapshot and skips everything before it. No durable call
        // or scope may span that cut, so refuse the update while any is still open.
        if let Some(blocker) = or_return!(self.store.exclusive_ref(), |error| self
            .invocation_failure_recovery(&error))
        .snapshot_boundary_blocker()
        {
            return self
                .fail_update(
                    target_revision,
                    update_attempt_index,
                    format!("cannot take a snapshot for the update: {blocker}"),
                    UpdateFailureClass::Other,
                )
                .await;
        }
        let snapshots = self.parent.agent_filesystem_snapshots();
        let agent_snapshots = AgentSnapshots::agent(
            &self.owned_agent_id,
            self.parent.initial_worker_metadata.fingerprint,
        );
        let (snapshot, filesystem_snapshot, retention) = match update_snapshot(
            &mut UpdateHost {
                invocation: self,
                target_revision,
                update_attempt_index,
            },
            &snapshots,
            &agent_snapshots,
        )
        .await
        {
            UpdateSnapshot::Saved {
                snapshot,
                name,
                retention,
            } => (snapshot, name, retention),
            UpdateSnapshot::Fail(details) => {
                return self
                    .fail_update(
                        target_revision,
                        update_attempt_index,
                        details,
                        UpdateFailureClass::Other,
                    )
                    .await;
            }
            UpdateSnapshot::WriteNothing => {
                return CommandOutcome::BreakInnerLoop(RetryDecision::None);
            }
            UpdateSnapshot::Guest(outcome) => return outcome,
        };
        match or_return!(self.store.exclusive_ref(), |error| self
            .invocation_failure_recovery(&error))
        .get_public_state()
        .oplog()
        .create_snapshot_based_update_description(
            target_revision,
            snapshot.data,
            snapshot.mime_type,
            filesystem_snapshot,
        )
        .await
        {
            Ok(update_description) => {
                // Enqueue the update, then reactivate the worker; stop processing the
                // queue to avoid race conditions. Retention runs once the update record
                // committed. Refused by the fence, nothing restarts here: the update
                // stays pending for the shard's new owner.
                match self
                    .parent
                    .owner_retirement_requested
                    .run_until_cancelled(self.parent.enqueue_update_for_attempt(
                        update_description,
                        Some(update_attempt_index),
                        requester,
                    ))
                    .await
                {
                    None => CommandOutcome::BreakInnerLoop(RetryDecision::None),
                    Some(Err(error)) if self.parent.retire_if_shard_lost(&error) => {
                        CommandOutcome::BreakInnerLoop(RetryDecision::None)
                    }
                    Some(Err(_)) => CommandOutcome::BreakInnerLoop(RetryDecision::Immediate),
                    Some(Ok(_)) => {
                        // The status holds the new pending update by now, so its name is kept.
                        if let Some(retention) = retention {
                            retention.delete_older_snapshots(
                                &crate::worker::snapshot_selection::names_in_use(
                                    &self.parent.last_known_status.load(),
                                ),
                            );
                        }
                        CommandOutcome::BreakInnerLoop(RetryDecision::Immediate)
                    }
                }
            }
            Err(error) => {
                self.fail_update(
                    target_revision,
                    update_attempt_index,
                    format!("failed to store the snapshot for manual update: {error}"),
                    UpdateFailureClass::Other,
                )
                .await
            }
        }
    }

    /// Runs the save hook of the guest for a manual update to `target_revision`. A hook that
    /// gives no snapshot records the failed update, or writes nothing on a lost shard, and gives
    /// the outcome of the loop.
    pub(super) async fn snapshot_guest_for_update(
        &mut self,
        target_revision: ComponentRevision,
        update_attempt_index: OplogIndex,
    ) -> Result<golem_common::model::oplog::RawSnapshotData, CommandOutcome> {
        let idempotency_key = {
            let mut ctx = or_return!(self.store.exclusive(), |error| Err(
                self.invocation_failure_recovery(&error)
            ));
            let idempotency_key = InvocationId(Uuid::new_v4());
            ctx.set_current_idempotency_key(idempotency_key).await;
            idempotency_key
        };
        let component_metadata = or_return!(
            or_return!(self.store.exclusive_ref(), |error| Err(
                self.invocation_failure_recovery(&error)
            ))
            .require_component_metadata(),
            |error| Err(self.invocation_failure_recovery(&error))
        )
        .metadata
        .clone();

        let save_snapshot_invocation = AgentInvocation::SaveSnapshot {
            idempotency_key,
            // The requester of the update is recorded in its `PendingUpdate`, never as this caller.
            caller: GolemStartedWork::SelfInvocation {
                agent: or_return!(self.store.exclusive_ref(), |error| Err(
                    self.invocation_failure_recovery(&error)
                ))
                .durable_ctx()
                .self_principal(),
            }
            .caller(),
        };
        let lowered = match lower_invocation(
            save_snapshot_invocation,
            &component_metadata,
            &self.parent.owner_context,
            None,
        ) {
            Ok(lowered) => lowered,
            Err(err) => {
                warn!("Failed to lower save-snapshot invocation: {err}");
                return Err(self
                    .fail_update(
                        target_revision,
                        update_attempt_index,
                        format!("failed to lower save-snapshot invocation: {err}"),
                        UpdateFailureClass::Other,
                    )
                    .await);
            }
        };

        let invocation_context = InvocationContextStack::fresh();
        let (local_span_ids, inherited_span_ids) = invocation_context.span_ids();
        if let Err(err) = or_return!(self.store.exclusive(), |error| Err(
            self.invocation_failure_recovery(&error)
        ))
        .set_current_invocation_context(invocation_context)
        .await
        {
            warn!("Failed to install invocation context for manual update save-snapshot: {err}");
            return Err(self
                .fail_update(
                    target_revision,
                    update_attempt_index,
                    format!("failed to install invocation context for save-snapshot: {err}"),
                    UpdateFailureClass::Other,
                )
                .await);
        }

        let result = self
            .invoke_in_snapshotting_mode(lowered, local_span_ids, inherited_span_ids)
            .await;

        match result {
            Ok(InvokeResult::Succeeded { result, .. }) => {
                let AgentInvocationResult::SaveSnapshot { snapshot } = *result else {
                    return Err(self
                        .fail_update(
                            target_revision,
                            update_attempt_index,
                            "failed to get a snapshot for manual update: invalid snapshot result"
                                .to_string(),
                            UpdateFailureClass::Other,
                        )
                        .await);
                };
                match snapshot {
                    Ok(snapshot) => Ok(snapshot),
                    Err(message) => {
                        crate::metrics::workers::record_agent_snapshot_declined();
                        warn!(
                            agent_id = %self.owned_agent_id.agent_id,
                            %message,
                            "Snapshot save declined; failing the manual update"
                        );
                        Err(self
                            .fail_update(
                                target_revision,
                                update_attempt_index,
                                format!("snapshot save declined: {message}"),
                                UpdateFailureClass::Other,
                            )
                            .await)
                    }
                }
            }

            Ok(InvokeResult::Failed { error, .. } | InvokeResult::MethodFailed { error, .. }) => {
                let stderr = or_return!(self.store.exclusive_ref(), |error| Err(
                    self.invocation_failure_recovery(&error)
                ))
                .get_public_state()
                .event_service()
                .get_last_invocation_errors();
                // A refused memory growth can heal on a new instance with new memory permits, as
                // after an out-of-memory invocation; on this instance the next save traps at once.
                // Other failures of the save hook would repeat, so the instance stays.
                let out_of_memory = error == AgentError::OutOfMemory;
                let error = snapshot_hook_error_text(&error, &stderr);
                Err(
                    match self
                        .fail_update(
                            target_revision,
                            update_attempt_index,
                            format!("failed to get a snapshot for manual update: {error}"),
                            UpdateFailureClass::Other,
                        )
                        .await
                    {
                        CommandOutcome::Continue if out_of_memory => {
                            CommandOutcome::BreakInnerLoop(RetryDecision::ReacquirePermits)
                        }
                        outcome => outcome,
                    },
                )
            }
            Ok(InvokeResult::Exited { .. }) => Err(self
                .fail_update(
                    target_revision,
                    update_attempt_index,
                    "failed to get a snapshot for manual update: it called exit".to_string(),
                    UpdateFailureClass::Interrupted,
                )
                .await),
            Ok(InvokeResult::Interrupted { interrupt_kind, .. }) => {
                // A `FailedUpdate` drops the pending update from the status: for a lost shard
                // nothing is written, and the update stays pending for the new owner.
                if self
                    .parent
                    .retire_if_shard_lost(&WorkerExecutorError::Interrupted {
                        kind: interrupt_kind,
                    })
                {
                    return Err(CommandOutcome::BreakInnerLoop(RetryDecision::None));
                }
                Err(self
                    .fail_update(
                        target_revision,
                        update_attempt_index,
                        format!("failed to get a snapshot for manual update: {interrupt_kind:?}"),
                        UpdateFailureClass::Interrupted,
                    )
                    .await)
            }
            Err(error) => Err(self
                .fail_update(
                    target_revision,
                    update_attempt_index,
                    format!("failed to get a snapshot for manual update: {error:?}"),
                    UpdateFailureClass::Other,
                )
                .await),
        }
    }
}

impl<Ctx: WorkerCtx> Invocation<'_, Ctx> {
    /// Records an attempted worker update as failed
    pub(super) async fn fail_update(
        &mut self,
        target_revision: ComponentRevision,
        update_attempt_index: OplogIndex,
        error: String,
        failure_class: UpdateFailureClass,
    ) -> CommandOutcome {
        // Refused, the shard is lost: it stops rather than carrying on at a revision
        // whose failed update was never recorded.
        match or_return!(self.store.exclusive_ref(), |error| self
            .invocation_failure_recovery(&error))
        .on_worker_update_failed(crate::worker::start_outcome::failed_admission_of(
            target_revision,
            update_attempt_index,
            error,
            failure_class,
        ))
        .await
        {
            Ok(()) => CommandOutcome::Continue,
            Err(_) => CommandOutcome::BreakInnerLoop(RetryDecision::None),
        }
    }
}

impl<Ctx: WorkerCtx> Invocation<'_, Ctx> {
    pub(super) async fn take_guest_snapshot(&mut self) -> CommandOutcome {
        // A committed snapshot is a replay cut point (snapshot-based recovery skips everything
        // before it), so no durable call or scope may span it. Skip this periodic snapshot when
        // the worker is not at a safe boundary; the next scheduled snapshot will retry.
        if let Some(blocker) = or_return!(self.store.exclusive_ref(), |error| self
            .invocation_failure_recovery(&error))
        .snapshot_boundary_blocker()
        {
            warn!("Skipping periodic snapshot: {blocker}");
            return CommandOutcome::Continue;
        }
        let kind = crate::worker::acquisition::resolve_snapshot_kind(
            self.parent.config().oplog.default_snapshot_kind,
            &self.parent.owner_context,
            &or_return!(
                or_return!(self.store.exclusive_ref(), |error| self
                    .invocation_failure_recovery(&error))
                .require_component_metadata(),
                |error| self.invocation_failure_recovery(&error)
            )
            .metadata,
        );
        self.take_periodic_snapshot(kind == SnapshotKind::RuntimeImage)
            .await
            .0
    }

    /// Takes a runtime image while invocations of the agent run; the guest must be blocked. Gives
    /// the index of the record, or none when the image is postponed.
    pub(super) async fn take_image_in_flight(&mut self) -> (CommandOutcome, Option<OplogIndex>) {
        let blocker = match self.store.wasm_data() {
            Ok(ctx) => ctx.durable_ctx().image_boundary_blocker(),
            Err(error) => return (self.invocation_failure_recovery(&error), None),
        };
        if let Some(blocker) = blocker {
            let decline = crate::durable_host::runtime_image::codec::Decline(blocker.to_string());
            return (self.declined_runtime_image(&decline), None);
        }
        let started = std::time::Instant::now();
        let taken = self.take_periodic_snapshot(true).await;
        crate::metrics::workers::record_runtime_image_pause(started.elapsed());
        taken
    }

    /// Takes the periodic snapshot and gives the index of its record, if it was written.
    async fn take_periodic_snapshot(
        &mut self,
        runtime_image: bool,
    ) -> (CommandOutcome, Option<OplogIndex>) {
        let snapshots = self.parent.agent_filesystem_snapshots();
        let agent_snapshots = AgentSnapshots::agent(
            &self.owned_agent_id,
            self.parent.initial_worker_metadata.fingerprint,
        );
        let mut host = PeriodicHost {
            invocation: self,
            runtime_image,
            written_image: std::sync::Mutex::new(WrittenImage::default()),
        };
        let result = periodic_snapshot(&mut host, &snapshots, &agent_snapshots).await;
        let written = host
            .written_image
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let (Some(pending), Some(index)) = (written.pending, written.index) {
            self.adopt_runtime_image(pending, index);
        }
        let outcome = match result {
            PeriodicResult::Continue => CommandOutcome::Continue,
            PeriodicResult::Guest(outcome) => outcome,
            PeriodicResult::NotWritten(failure) => periodic_failure_outcome(&failure),
        };
        (outcome, written.index)
    }

    /// Captures a runtime image of the agent, which is idle or blocked in its waits. A capture that
    /// is declined takes no snapshot this interval: the agent tries again at the next one, and its
    /// recovery uses its previous record or replay.
    async fn capture_runtime_image(
        &mut self,
    ) -> Result<crate::durable_host::runtime_image::agent::PendingImage, CommandOutcome> {
        use crate::durable_host::runtime_image::{
            codec::Decline, open_entries, recipes, recovery, suspended,
        };
        let links_per_full = self.parent.config().oplog.runtime_image_links_per_full;
        let PrimaryRuntime::Wasm { store, instance } = &mut *self.store else {
            return Err(CommandOutcome::Continue);
        };
        let admission = recovery::admission(store.data().durable_ctx());
        // The memory for the copies of the work in flight, which the grant of the image takes over
        // with them.
        let mut copies = match suspended::copy_bound(store.data_mut().durable_ctx_mut()) {
            Ok(bytes) => match admission.try_acquire(bytes as u64).await {
                Some(grant) => grant,
                None => {
                    return Err(self.declined_runtime_image(&Decline(format!(
                        "the executor has no memory for the {bytes} bytes that copying the \
                         invocations may take"
                    ))));
                }
            },
            Err(decline) => return Err(self.declined_runtime_image(&decline)),
        };
        let in_flight = match suspended::InFlight::of(store.data_mut().durable_ctx_mut()) {
            Ok(in_flight) => in_flight,
            Err(decline) => return Err(self.declined_runtime_image(&decline)),
        };
        let attribution = store.data().durable_ctx().attribution.clone();
        let started = std::time::Instant::now();
        let images = store.data_mut().durable_ctx_mut().runtime_images.take();
        let result = match (
            images.as_ref(),
            recovery::binding(store.data().durable_ctx()),
        ) {
            (Some(images), Some(binding)) => {
                let gc_heap_capacity = store.gc_heap_capacity();
                images
                    .capture(
                        &mut store.as_context_mut(),
                        instance,
                        binding,
                        links_per_full,
                        in_flight.host_futures(),
                        |group| in_flight.start(attribution.key_of_group(group)),
                        in_flight.unread_bytes(),
                        gc_heap_capacity,
                        |bytes| {
                            let admission = admission.clone();
                            async move { admission.try_acquire(bytes).await }
                        },
                    )
                    .await
            }
            (None, _) => Err(Decline(
                "the agent keeps no bases of runtime images in this start".to_string(),
            )),
            (_, None) => Err(Decline("the agent has no component".to_string())),
        };
        store.data_mut().durable_ctx_mut().runtime_images = images;
        let result = match result {
            Ok(mut pending) => async {
                let recipes = recipes::recipes::<Ctx>();
                let bound = recipes::record_bound(
                    store.data().durable_ctx(),
                    &recipes,
                    &pending.host_handles,
                )?;
                pending
                    .reserve_more(bound, async |bytes| admission.try_acquire(bytes).await)
                    .await?;
                pending.image.store_mut().host_resources = recipes::record(
                    store.data_mut().durable_ctx_mut(),
                    &recipes,
                    &pending.host_handles,
                    &pending.guest_tasks,
                )
                .await?;
                pending.recorded_host_handles();
                Ok(())
            }
            .await
            .map(|()| pending),
            Err(decline) => Err(decline),
        };
        let result = match result {
            Ok(mut pending) => {
                let entries = match in_flight.first_start() {
                    Some(first) => open_entries::since(
                        self.parent.oplog.as_ref(),
                        first,
                        &self.parent.get_last_known_status().await.skipped_regions,
                    )
                    .await
                    .map_err(|error| Decline(format!("the entries cannot be read: {error}"))),
                    None => Ok(Default::default()),
                };
                let reserved = match &entries {
                    Ok(entries) => match suspended::task_image_bound(
                        &pending.guest_tasks,
                        &pending.guest_locals,
                        entries.len(),
                    ) {
                        Ok(bytes) => match admission.try_acquire(bytes as u64).await {
                            Some(grant) => {
                                copies.merge(grant);
                                Ok(())
                            }
                            None => Err(Decline(format!(
                                "the executor has no memory for the {bytes} bytes that the guest \
                                 tasks take"
                            ))),
                        },
                        Err(decline) => Err(decline),
                    },
                    Err(_) => Ok(()),
                };
                let outputs = in_flight.stream_outputs().await;
                let ctx = store.data().durable_ctx();
                entries
                    .and_then(|entries| {
                        reserved?;
                        suspended::add_to_image(ctx, &mut pending, in_flight, outputs?, &entries)
                    })
                    .map(|()| {
                        pending.grant.merge(copies);
                        pending
                    })
            }
            Err(decline) => Err(decline),
        };
        let result = match result {
            Ok(mut pending) => async {
                let bytes = recovery::host_state_bytes(store.data().durable_ctx())?;
                pending
                    .reserve_more(bytes, async |bytes| admission.try_acquire(bytes).await)
                    .await?;
                pending.image.host_state = recovery::host_state(store.data().durable_ctx());
                pending
                    .reserve_write(async |bytes| admission.try_acquire(bytes).await)
                    .await
            }
            .await
            .map(|()| pending),
            Err(decline) => Err(decline),
        };
        match result {
            Ok(pending) => {
                crate::metrics::workers::record_runtime_image_capture(match pending.image.base {
                    crate::durable_host::runtime_image::codec::ImageBase::Full => "full",
                    crate::durable_host::runtime_image::codec::ImageBase::Link { .. } => "link",
                });
                debug!(
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    base = ?pending.image.base,
                    pages = pending.image.store().memories.iter().map(|memory| memory.pages.len()).sum::<usize>(),
                    "Captured a runtime image"
                );
                Ok(pending)
            }
            Err(decline) => Err(self.declined_runtime_image(&decline)),
        }
    }

    /// Counts and logs a declined capture. The agent takes no snapshot this interval.
    fn declined_runtime_image(
        &self,
        decline: &crate::durable_host::runtime_image::codec::Decline,
    ) -> CommandOutcome {
        crate::metrics::workers::record_runtime_image_capture("declined");
        tracing::info!(
            agent_id = %self.owned_agent_id.agent_id,
            reason = %decline,
            "Declined the runtime image capture; no snapshot this interval"
        );
        CommandOutcome::Continue
    }

    /// Makes the image whose record was written at `index` the base of the next link.
    fn adopt_runtime_image(
        &mut self,
        pending: crate::durable_host::runtime_image::agent::PendingImage,
        index: OplogIndex,
    ) {
        let PrimaryRuntime::Wasm { store, instance } = &mut *self.store else {
            return;
        };
        let Some(mut images) = store.data_mut().durable_ctx_mut().runtime_images.take() else {
            return;
        };
        images.adopt(&mut store.as_context_mut(), instance, pending, index);
        store.data_mut().durable_ctx_mut().runtime_images = Some(images);
    }

    /// Runs the lowered save hook of the guest in snapshotting mode, marks the store suspended
    /// after it, and removes the spans of its invocation context.
    pub(super) async fn invoke_in_snapshotting_mode(
        &mut self,
        lowered: LoweredInvocation,
        local_span_ids: HashSet<SpanId>,
        inherited_span_ids: HashSet<SpanId>,
    ) -> Result<InvokeResult, WorkerExecutorError> {
        let PrimaryRuntime::Wasm { store, instance } = &mut *self.store else {
            return Err(WorkerExecutorError::runtime(
                "host primary has no guest snapshot hook",
            ));
        };
        store
            .data_mut()
            .durable_ctx_mut()
            .begin_call_snapshotting_function();
        let result = crate::worker::invocation::invoke_observed_and_traced(
            lowered, store, instance, None, None,
        )
        .await;
        store.data().set_suspended();
        store
            .data_mut()
            .durable_ctx_mut()
            .end_call_snapshotting_function_if_active();
        local_span_ids
            .iter()
            .chain(&inherited_span_ids)
            .for_each(|span_id| {
                let _ = store.data_mut().remove_span(span_id);
            });
        result
    }

    /// Runs the save hook of the guest for a periodic snapshot. A hook that gives no snapshot
    /// gives the outcome of the loop.
    pub(super) async fn snapshot_guest_for_periodic(
        &mut self,
    ) -> Result<golem_common::model::oplog::RawSnapshotData, CommandOutcome> {
        let idempotency_key = InvocationId(Uuid::new_v4());
        or_return!(self.store.exclusive(), |error| Err(
            self.invocation_failure_recovery(&error)
        ))
        .set_current_idempotency_key(idempotency_key)
        .await;
        let component_metadata = or_return!(
            or_return!(self.store.exclusive_ref(), |error| Err(
                self.invocation_failure_recovery(&error)
            ))
            .require_component_metadata(),
            |error| Err(self.invocation_failure_recovery(&error))
        )
        .metadata
        .clone();

        let save_snapshot_invocation = AgentInvocation::SaveSnapshot {
            idempotency_key,
            caller: GolemStartedWork::SelfInvocation {
                agent: or_return!(self.store.exclusive_ref(), |error| Err(
                    self.invocation_failure_recovery(&error)
                ))
                .durable_ctx()
                .self_principal(),
            }
            .caller(),
        };
        let lowered = match lower_invocation(
            save_snapshot_invocation,
            &component_metadata,
            &self.parent.owner_context,
            None,
        ) {
            Ok(lowered) => lowered,
            Err(err) => {
                warn!("Failed to lower save-snapshot invocation: {err}");
                return Err(CommandOutcome::Continue);
            }
        };

        let invocation_context = InvocationContextStack::fresh();
        let (local_span_ids, inherited_span_ids) = invocation_context.span_ids();
        if let Err(err) = or_return!(self.store.exclusive(), |error| Err(
            self.invocation_failure_recovery(&error)
        ))
        .set_current_invocation_context(invocation_context)
        .await
        {
            warn!("Failed to install invocation context for periodic save-snapshot: {err}");
            return Err(CommandOutcome::Continue);
        }

        let result = self
            .invoke_in_snapshotting_mode(lowered, local_span_ids, inherited_span_ids)
            .await;

        if let Some(outcome) = periodic_snapshot_failure_outcome(&result) {
            let (message, error_kind) = match &result {
                Ok(
                    InvokeResult::Failed { error, .. } | InvokeResult::MethodFailed { error, .. },
                ) => {
                    let stderr = or_return!(self.store.exclusive_ref(), |error| Err(
                        self.invocation_failure_recovery(&error)
                    ))
                    .get_public_state()
                    .event_service()
                    .get_periodic_save_errors();
                    let text = snapshot_hook_error_text(error, &stderr);
                    // The text of a read-only violation leaves out stderr; the agent event keeps it.
                    let text = match error {
                        AgentError::ReadOnlyViolation(_) if !stderr.is_empty() => {
                            format!("{text}\n\n{stderr}")
                        }
                        _ => text,
                    };
                    (
                        format!("Periodic snapshot save function failed: {text}"),
                        "guest_error",
                    )
                }
                Err(err) => (
                    format!("Periodic snapshot save invocation error: {err}"),
                    "invocation_error",
                ),
                _ => unreachable!(),
            };
            warn!(
                agent_id = %self.owned_agent_id.agent_id,
                error_kind,
                "Periodic snapshot save function failed; restarting worker to recover the store"
            );
            // The agent's event stream says why the period wrote no snapshot.
            or_return!(self.store.exclusive_ref(), |error| Err(
                self.invocation_failure_recovery(&error)
            ))
            .get_public_state()
            .event_service()
            .emit_event(
                InternalWorkerEvent::log(LogLevel::Warn, "save-snapshot", &message, None),
                true,
            );

            return Err(outcome);
        }

        match result {
            Ok(InvokeResult::Succeeded { result, .. }) => {
                let AgentInvocationResult::SaveSnapshot { snapshot } = *result else {
                    warn!("Periodic snapshot returned unexpected result format");
                    return Err(CommandOutcome::Continue);
                };
                periodic_snapshot_data(snapshot, &self.owned_agent_id.agent_id)
            }
            Ok(InvokeResult::Exited { .. }) => {
                warn!("Worker exited during periodic snapshot save");
                Err(CommandOutcome::BreakInnerLoop(RetryDecision::None))
            }
            Ok(InvokeResult::Interrupted { .. }) => {
                warn!("Worker interrupted during periodic snapshot save");
                Err(CommandOutcome::BreakInnerLoop(RetryDecision::None))
            }
            Ok(InvokeResult::Failed { .. } | InvokeResult::MethodFailed { .. }) | Err(_) => {
                unreachable!()
            }
        }
    }
}

pub(super) fn periodic_snapshot_data(
    snapshot: Result<golem_common::model::oplog::RawSnapshotData, String>,
    agent_id: &AgentId,
) -> Result<golem_common::model::oplog::RawSnapshotData, CommandOutcome> {
    snapshot.map_err(|message| {
        crate::metrics::workers::record_agent_snapshot_declined();
        warn!(
            %agent_id,
            %message,
            "Snapshot save declined; skipping the automatic snapshot"
        );
        CommandOutcome::Continue
    })
}

pub(super) fn periodic_snapshot_failure_outcome(
    result: &Result<InvokeResult, WorkerExecutorError>,
) -> Option<CommandOutcome> {
    match result {
        Ok(InvokeResult::Failed { .. } | InvokeResult::MethodFailed { .. }) | Err(_) => {
            Some(CommandOutcome::BreakInnerLoop(RetryDecision::Immediate))
        }
        _ => None,
    }
}

/// Waits for `attempt` and gives its outcome with the time that `now` gives when it ended. A
/// periodic snapshot waits a period from the end of the last attempt, so an attempt that takes
/// longer than the period does not make the next one due at once.
pub(super) async fn with_end<T>(
    attempt: impl Future<Output = T>,
    now: impl FnOnce() -> Timestamp,
) -> (T, Timestamp) {
    let outcome = attempt.await;
    (outcome, now())
}

/// The time that the period of the next periodic snapshot starts at: the later of the last
/// automatic snapshot record and the end of the last periodic snapshot, which can end without a
/// record, or the creation of the agent before both. So a snapshot that writes no record, or that
/// takes longer than the period, does not make the next one due at once.
pub(super) fn snapshot_baseline_timestamp(
    last_snapshot_timestamp: Option<Timestamp>,
    last_attempt: Option<Timestamp>,
    created_at: Timestamp,
) -> Timestamp {
    last_snapshot_timestamp
        .into_iter()
        .chain(last_attempt)
        .max()
        .unwrap_or(created_at)
}

/// Whether the state changed at `last_state_change` after `last_snapshot`, the automatic snapshot
/// record that holds the state, which a start would select. An agent whose state did not change
/// since that record needs no periodic snapshot, so an idle agent writes none. A snapshot that
/// wrote no record, such as a skipped one, or a record that no start can use, such as one whose
/// upload failed, leaves the change in place, and the next period tries again.
pub(super) fn state_changed_since_snapshot(
    last_state_change: Option<OplogIndex>,
    last_snapshot: Option<OplogIndex>,
) -> bool {
    last_state_change.is_some_and(|change| last_snapshot.is_none_or(|snapshot| change > snapshot))
}

pub(super) fn snapshot_action_at(
    last_snapshot_timestamp: Timestamp,
    period: Duration,
    now: Timestamp,
) -> PeriodicSnapshotAction {
    let period_millis = period.as_millis();
    if period_millis == 0 {
        return PeriodicSnapshotAction::DueNow;
    }

    let now = now.to_millis() as u128;
    let due_at = last_snapshot_timestamp.to_millis() as u128 + period_millis;

    if now >= due_at {
        PeriodicSnapshotAction::DueNow
    } else {
        PeriodicSnapshotAction::Wait(Duration::from_millis((due_at - now) as u64))
    }
}

/// Waits for a capture or a check of the agent filesystem and gives `record` its outcome with the
/// label `label` gives, or with the label of its error, and the time it took.
pub(super) async fn measured_capture<Outcome, Capturing>(
    capture: impl FnOnce() -> Capturing,
    label: fn(&Outcome) -> &'static str,
    record: impl FnOnce(&'static str, std::time::Duration),
) -> Result<Outcome, CaptureError>
where
    Capturing: Future<Output = Result<Outcome, CaptureError>>,
{
    let started = std::time::Instant::now();
    let result = capture().await;
    record(
        result.as_ref().map_or_else(CaptureError::label, label),
        started.elapsed(),
    );
    result
}

/// Logs a capture that failed, and gives the outcome of a capture that did not.
pub(super) fn logged_capture<Outcome>(result: Result<Outcome, CaptureError>) -> Option<Outcome> {
    result
        .inspect_err(|error| {
            warn!(error = %error, "Skipping the snapshot: the agent filesystem was not captured")
        })
        .ok()
}

/// Checks whether `filesystem` of `parent` holds only initial files, records the check in the
/// capture metric, and logs a check that failed.
pub(super) async fn measured_check<Ctx: WorkerCtx>(
    parent: &Worker<Ctx>,
    filesystem: &ResidentFilesystem,
    wait: std::time::Duration,
) -> Result<InitialFilesCheck, CaptureError> {
    let snapshots = parent.agent_filesystem_snapshots();
    measured_capture(
        || check_initial_files(filesystem, wait),
        InitialFilesCheck::label,
        |outcome, elapsed| snapshots.record_capture(outcome, elapsed),
    )
    .await
    .inspect_err(|error| {
        warn!(
            error = %error,
            "The check of the agent filesystem failed: the snapshot writes no record, and an \
             update fails"
        )
    })
}

/// What the loop does after a periodic snapshot record did not reach the oplog. A payload that
/// was not made skips the snapshot. A refused write means the shard has a new owner: the loop
/// stops without an error. A failed archive write is latched, so every later write fails the same
/// way, and an oplog that does not read for good cannot go on either: the loop stops and carries
/// the error to the stop, which gives it to the waiting callers. Any other failed write, and an
/// oplog whose storage did not answer, retries.
pub(super) fn periodic_failure_outcome(failure: &PeriodicFailure) -> CommandOutcome {
    match failure {
        PeriodicFailure::Entry(_) => CommandOutcome::Continue,
        PeriodicFailure::Write(OplogError::Fenced(_)) => {
            CommandOutcome::BreakInnerLoop(RetryDecision::None)
        }
        PeriodicFailure::Write(error) => match error.agent_failure() {
            Some(failure @ WorkerExecutorError::OplogFailed { .. }) => {
                CommandOutcome::BreakOuterLoop(Some(failure))
            }
            Some(_) | None => CommandOutcome::BreakInnerLoop(RetryDecision::Immediate),
        },
    }
}

/// The invocation loop as the host of a periodic snapshot.
impl<Ctx: WorkerCtx> PeriodicSnapshotHost for PeriodicHost<'_, '_, Ctx> {
    type Stop = CommandOutcome;
    type Snapshot = PeriodicSnapshot;

    async fn snapshot_guest(&mut self) -> Result<PeriodicSnapshot, CommandOutcome> {
        if self.runtime_image {
            self.invocation
                .capture_runtime_image()
                .await
                .map(|pending| PeriodicSnapshot::RuntimeImage(Box::new(pending)))
        } else {
            self.invocation
                .snapshot_guest_for_periodic()
                .await
                .map(PeriodicSnapshot::Application)
        }
    }

    fn since(&self) -> Option<ConfirmedFilesystemSnapshot> {
        let baselines = self.invocation.parent.start_baselines_now();
        self.invocation
            .filesystem_snapshot_slot
            .since(baselines.periodic.as_ref(), baselines.authoritative)
    }

    async fn capture(
        &self,
        wait: std::time::Duration,
        since: Option<TreeMark>,
    ) -> Option<CaptureOutcome> {
        let snapshots = self.invocation.parent.agent_filesystem_snapshots();
        logged_capture(
            measured_capture(
                || capture(self.invocation.filesystem, wait, since),
                CaptureOutcome::label,
                |outcome, elapsed| snapshots.record_capture(outcome, elapsed),
            )
            .await,
        )
    }

    async fn check_initial_files(
        &self,
        wait: std::time::Duration,
    ) -> Result<InitialFilesCheck, CaptureError> {
        measured_check(&self.invocation.parent, self.invocation.filesystem, wait).await
    }

    async fn entry(
        &self,
        snapshot: PeriodicSnapshot,
        name: Option<FilesystemSnapshotName>,
    ) -> Result<OplogEntry, String> {
        use crate::durable_host::runtime_image::{codec::RuntimeImage, open_entries, recovery};
        let (bytes, image) = match snapshot {
            PeriodicSnapshot::Application(snapshot) => (snapshot.data, Err(snapshot.mime_type)),
            PeriodicSnapshot::RuntimeImage(pending) => (
                pending
                    .image
                    .to_bytes()
                    .map_err(|error| error.to_string())?,
                Ok(pending),
            ),
        };
        let size = bytes.len() as u64;
        let digest = RuntimeImage::digest(&bytes);
        let serialized = golem_common::serialization::serialize_exact(&bytes)
            .map_err(|err| format!("Failed to serialize snapshot data: {err}"))?;
        // The payload store copies the payload, so the bytes are dropped before the upload, as
        // `PendingImage::reserve_write` counts.
        drop(bytes);
        let payload = self
            .invocation
            .parent
            .oplog
            .upload_raw_payload(serialized)
            .await
            .map_err(|err| format!("Failed to upload periodic snapshot payload: {err}"))?
            .into_payload::<Vec<u8>>()
            .map_err(|err| format!("Failed to convert snapshot payload: {err}"))?;
        // Work outside the Store can end a call while the image is encoded and uploaded. A start
        // would refuse a record after such an entry.
        if let Ok(pending) = &image
            && !pending.image.open_entries.invocations.is_empty()
        {
            let oplog = &self.invocation.parent.oplog;
            let next = oplog.current_oplog_index().await.next();
            let late =
                open_entries::late_call(oplog.as_ref(), pending.image.open_entries_through, next)
                    .await
                    .map_err(|error| {
                        format!("the entries after the capture cannot be read: {error}")
                    })?;
            if let Some(late) = late {
                return Err(format!(
                    "the call entry at {late} came while the image was written"
                ));
            }
        }
        // Only a Wasm primary takes periodic snapshots.
        let ctx = self
            .invocation
            .store
            .wasm_data()
            .map_err(|error| error.to_string())?
            .durable_ctx();
        let state = match image {
            Err(mime_type) => SnapshotState::Application {
                data: payload,
                mime_type,
            },
            Ok(pending) => {
                let binding = recovery::recorded_binding(ctx)
                    .ok_or_else(|| "the agent has no component".to_string())?;
                let base = recovery::recorded_base(pending.image.base);
                let open_entries = Box::new(pending.image.open_entries.clone());
                self.written_image
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .pending = Some(*pending);
                crate::metrics::workers::record_runtime_image_written_bytes(size);
                SnapshotState::RuntimeImage {
                    payload,
                    size,
                    base,
                    binding: Box::new(binding),
                    digest: Box::new(digest),
                    open_entries,
                }
            }
        };
        Ok(OplogEntry::snapshot(
            state,
            ctx.agent_wallet_cards_snapshot(),
            ctx.wallet_generation(),
            name,
            ctx.bootstrap_range(),
        ))
    }

    async fn write(
        &self,
        confirmed_at_once: Option<FilesystemSnapshotName>,
        entry: OplogEntry,
    ) -> Result<(), OplogError> {
        let index = match confirmed_at_once {
            Some(name) => match self
                .invocation
                .parent
                .oplog
                .add_pair(
                    entry,
                    Box::new(move |_| OplogEntry::snapshot_confirmed(name)),
                )
                .await
            {
                Ok((index, _)) => Ok(index),
                Err(OplogError::Fenced(fence)) => Err(self.invocation.parent.retired_by(fence)),
                Err(error) => Err(error),
            },
            None => self.invocation.parent.add_to_oplog(entry).await,
        }?;
        self.invocation
            .parent
            .commit_oplog_and_update_state(CommitLevel::Always)
            .await?;
        debug!("Periodic snapshot saved successfully");
        self.written_image
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .index = Some(index);
        // Aligns the status checkpoint with the snapshot index. No jumpable region is open here.
        self.invocation
            .parent
            .checkpoint_status(status_checkpointer::CheckpointReason::Snapshot)
            .await;
        Ok(())
    }

    fn confirm(&self, mark: TreeMark) -> Confirm {
        confirm_by(Arc::downgrade(&self.invocation.parent), mark)
    }

    fn initial_files_written(&self, mark: TreeMark) {
        self.invocation.filesystem_snapshot_slot.record(None, mark);
    }
}

/// The invocation loop as the host of the snapshots of a manual update to `target_revision`.
impl<Ctx: WorkerCtx> UpdateSnapshotHost for UpdateHost<'_, '_, Ctx> {
    type Stop = CommandOutcome;

    async fn snapshot_guest(
        &mut self,
    ) -> Result<golem_common::model::oplog::RawSnapshotData, CommandOutcome> {
        self.invocation
            .snapshot_guest_for_update(self.target_revision, self.update_attempt_index)
            .await
    }

    async fn capture_whole(&self, wait: std::time::Duration) -> Option<WholeCapture> {
        let snapshots = self.invocation.parent.agent_filesystem_snapshots();
        logged_capture(
            measured_capture(
                || capture_whole(self.invocation.filesystem, wait),
                WholeCapture::label,
                |outcome, elapsed| snapshots.record_capture(outcome, elapsed),
            )
            .await,
        )
    }

    async fn check_initial_files(
        &self,
        wait: std::time::Duration,
    ) -> Result<InitialFilesCheck, CaptureError> {
        measured_check(&self.invocation.parent, self.invocation.filesystem, wait).await
    }

    fn terminal(&self) -> tokio::sync::watch::Receiver<bool> {
        self.invocation.parent.terminal_interrupt()
    }

    fn lost_shard(&self) -> crate::worker::LostShard {
        self.invocation.parent.lost_shard()
    }
}

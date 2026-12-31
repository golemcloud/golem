use super::*;
use crate::durable_host::concurrent::HistoricalReconstruction;
use crate::durable_host::tail_work::TailActivity;

impl ReplayState {
    /// Drives ordinary replay until the post-call audit of the persist `Start` at `start` is
    /// reached. Sibling event consumption does not own the audit receipt; a later call from this
    /// Store cannot replace a missing audit. An invocation record, or a record that another open
    /// invocation can still consume, between the persist `End` and the audit is left for its
    /// consumer.
    pub(crate) async fn await_card_derivation(
        &self,
        card: CardId,
        start: OplogIndex,
        parent: Option<OplogIndex>,
    ) -> Result<(), WorkerExecutorError> {
        loop {
            let progress = self.cursor.progress.notified();
            tokio::pin!(progress);
            progress.as_mut().enable();
            let done = self
                .run_owned_cursor_op(move |state| async move {
                    state
                        .with_tx(async |tx| {
                            let wallet = tx.cursor.wallet.clone().ok_or_else(|| {
                                WorkerExecutorError::runtime(
                                    "card audit replay requires its owner wallet",
                                )
                            })?;
                            if wallet.has_recorded_derivation(card) {
                                return Ok(true);
                            }
                            tx.try_get_oplog_entry(|_| false).await?;
                            if wallet.has_recorded_derivation(card) || tx.cursor.at_replay_tail() {
                                return Ok(true);
                            }
                            tx.check_parked_positional_read(cursor::PositionalReader::Ordinary)
                                .await?;
                            if tx.blocked_on_completion_delivery || tx.audit_wait_leaves_head(start)
                            {
                                return Ok(false);
                            }
                            let same_store = match (parent, tx.buffered_head_owner()) {
                                (
                                    None,
                                    Some(
                                        cursor::HeadOwner::Agent | cursor::HeadOwner::Unattributed,
                                    ),
                                ) => true,
                                (
                                    Some(parent),
                                    Some(
                                        cursor::HeadOwner::EntityBody(owner)
                                        | cursor::HeadOwner::ParentStart(owner),
                                    ),
                                ) => parent == owner,
                                _ => false,
                            };
                            if same_store {
                                return Err(WorkerExecutorError::unexpected_oplog_entry(
                                    tx.cursor.last_replayed_index().next(),
                                    "runtime-card audit before the next operation from its Store",
                                    format!("missing audit for {card}"),
                                ));
                            }
                            Ok(false)
                        })
                        .await
                })
                .await?;
            if done {
                return Ok(());
            }
            progress.await;
        }
    }

    pub(crate) fn fail_stream_observation(&self, index: OplogIndex) -> WorkerExecutorError {
        let reason = format!(
            "cancelled native stream read cannot retain its recorded guest delivery at {index}"
        );
        let error = WorkerExecutorError::unexpected_oplog_entry(
            index,
            "recorded consumer stream observation",
            reason,
        );
        self.record_delivery_failure(error.clone());
        self.cursor.progress.notify_waiters();
        error
    }

    /// Drops a resolver awaiter from outside a cursor transaction. Acquires the cursor lock briefly
    /// (on an owned task; callers are accessor futures); callers must not hold it (the await loop
    /// releases it before parking).
    async fn unregister_awaiter(
        &self,
        start_idx: OplogIndex,
        historical_reconstruction: Option<HistoricalReconstruction>,
    ) {
        let result = self
            .run_owned_cursor_op(move |state| async move {
                let _historical_reconstruction = historical_reconstruction;
                let mut st = state.cursor.state.lock().await;
                st.starts.unregister(start_idx);
                Ok(())
            })
            .await;
        if let Err(err) = result {
            warn!("unregister_awaiter cursor operation did not complete: {err}");
        }
    }

    /// Drains every *awaited terminal* (`End`/`Cancelled` whose `start_index` has a registered
    /// awaiter) currently at the cursor head, routing each to its awaiter, then stops at the first
    /// non-terminal entry without consuming it. This test-only helper uses the same head drain as
    /// [`Self::await_resolution_outcome`], but has no gate-versus-receiver arbitration. It waits
    /// for the advance gate and returns at the first positional blocker.
    #[cfg(test)]
    pub(super) async fn drain_awaited_terminals(&self) -> Result<(), WorkerExecutorError> {
        self.run_owned_cursor_op(|state| async move {
            // `|_| false` never matches a non-terminal, so the transaction only auto-drains the
            // awaited terminals at the head and then returns `None` on the first non-terminal
            // entry (or at end-of-replay) without consuming it.
            state
                .with_tx(async |tx| tx.try_get_oplog_entry(|_| false).await)
                .await
                .map(|_| ())
        })
        .await
    }

    /// Drives only terminal entries, without waiting for another positional consumer. A direct
    /// composite call can resolve a terminal-only result or a retained Start before reconstructing
    /// its own positional entries. Readiness does not authorize live execution.
    #[cfg(test)]
    pub(crate) async fn resolution_ready(
        &self,
        handle: &ReplayCallHandle,
    ) -> Result<bool, WorkerExecutorError> {
        self.drain_awaited_terminals().await?;
        Ok(handle.resolution_ready() || self.at_replay_tail())
    }

    /// Rejects a resolved delivery marker beyond the effective replay target. Debug target
    /// validation rejects such targets up front; this is defense in depth if the target changes
    /// after resolution. Fork/revert instead remove the future marker from visible history and
    /// recover the retained `End` at the replay tail. Future knowledge is never used to decide
    /// a call's outcome within the retained prefix.
    fn validate_resolved_outcome(
        &self,
        outcome: ResolutionOutcome,
    ) -> Result<ResolutionOutcome, WorkerExecutorError> {
        if let Some(failure) = self.cursor.delivery_failure.lock().unwrap().clone() {
            return Err(failure);
        }
        let marker = match &outcome {
            ResolutionOutcome::Resolved(Resolution::Completed {
                end_idx,
                delivery_marker: Some(marker_idx),
                ..
            }) => Some((*end_idx, *marker_idx, "CompletionDelivered")),
            ResolutionOutcome::Resolved(Resolution::CompletedButDiscarded {
                end_idx,
                marker_idx,
                ..
            }) => Some((*end_idx, *marker_idx, "CompletionDiscarded")),
            _ => None,
        };
        if let Some((end_idx, marker_idx, marker_name)) = marker {
            let target = self.replay_target();
            if marker_idx > target {
                return Err(WorkerExecutorError::invalid_request(format!(
                    "invalid replay target {target}: it lies between a durable call's successful End at {end_idx} and its {marker_name} marker at {marker_idx}, so the delivery status of the completion is undecidable at this target"
                )));
            }
        }
        Ok(outcome)
    }

    /// Waits until the exact recorded successful-delivery marker reaches the cursor head, commits
    /// it, and transfers the global cursor-advance gate to the caller. Host-side continuation may
    /// consume entries between `End` and this marker before calling this method; after it returns,
    /// no later entry can replay until the actual guest-delivery boundary acknowledges the guard.
    pub(in crate::durable_host) async fn await_completion_delivery(
        &self,
        start_index: OplogIndex,
        marker_index: OplogIndex,
        activity: Option<&TailActivity>,
    ) -> Result<ReplayDeliveryBarrier, WorkerExecutorError> {
        self.await_delivery_boundary(
            ReplayBoundary::Completion { start_index },
            marker_index,
            None,
            activity,
        )
        .await
    }

    pub(in crate::durable_host) async fn await_stream_observation(
        &self,
        index: OplogIndex,
    ) -> Result<ReplayDeliveryBarrier, WorkerExecutorError> {
        self.await_delivery_boundary(ReplayBoundary::StreamObservation, index, None, None)
            .await
    }

    pub(in crate::durable_host) async fn await_guest_stream_observation(
        &self,
        index: OplogIndex,
        order: Option<GuestReadOrder>,
    ) -> Result<ReplayDeliveryBarrier, WorkerExecutorError> {
        self.await_delivery_boundary(ReplayBoundary::StreamObservation, index, order, None)
            .await
    }

    /// Waits for the place where the ordering point `point` of the filesystem operation
    /// anchored at `anchor` replays. A recorded ordering point replays when its marker reaches
    /// the cursor head: the marker is consumed, and the returned barrier keeps every later entry
    /// from replaying until the caller acknowledges it at the end of the ordering point. An
    /// ordering point without a marker took place after the recorded history, so it waits until
    /// replay is naturally exhausted and then takes place live.
    pub async fn await_filesystem_ordering_point(
        &self,
        anchor: OplogIndex,
        point: u64,
    ) -> Result<OrderingPointReplay, WorkerExecutorError> {
        let marker = self
            .cursor
            .ordering_points
            .lock()
            .unwrap()
            .get(&(anchor, point))
            .copied();
        match marker {
            Some(marker_index) => self
                .await_delivery_boundary(
                    ReplayBoundary::OrderingPoint { anchor, point },
                    marker_index,
                    None,
                    None,
                )
                .await
                .map(OrderingPointReplay::Recorded),
            None => {
                self.await_natural_tail_exhaustion(None).await?;
                Ok(OrderingPointReplay::Live)
            }
        }
    }

    /// Whether the visible oplog holds the ordering point `point` of the operation anchored at
    /// `anchor`.
    pub fn has_filesystem_ordering_point(&self, anchor: OplogIndex, point: u64) -> bool {
        self.cursor
            .ordering_points
            .lock()
            .unwrap()
            .contains_key(&(anchor, point))
    }

    /// The recorded `InvocationCancelDelivered` marker of `invocation_id` in the Store that `body`
    /// names (`None` for the primary Store), when the visible oplog holds one.
    pub fn cancel_delivery_marker(
        &self,
        invocation_id: golem_common::model::InvocationId,
        body: Option<OplogIndex>,
    ) -> Option<OplogIndex> {
        self.cursor
            .cancel_deliveries
            .lock()
            .unwrap()
            .get(&(invocation_id, body))
            .copied()
    }

    /// Waits until the recorded cancel delivery marker at `marker_index` reaches the cursor head,
    /// consumes it, and holds every later entry until the returned barrier is acknowledged at the
    /// guest block that delivers the request.
    pub async fn await_cancel_delivery(
        &self,
        invocation_id: golem_common::model::InvocationId,
        body: Option<OplogIndex>,
        marker_index: OplogIndex,
    ) -> Result<ReplayDeliveryBarrier, WorkerExecutorError> {
        self.await_delivery_boundary(
            ReplayBoundary::CancelDelivery {
                invocation_id,
                body,
            },
            marker_index,
            None,
            None,
        )
        .await
    }

    /// Records a cancel delivery marker that this Store appended live, in the map the recovery
    /// scan fills, so a later growth of the replay target finds it at the same index.
    pub fn record_cancel_delivery(
        &self,
        invocation_id: golem_common::model::InvocationId,
        body: Option<OplogIndex>,
        marker_index: OplogIndex,
    ) {
        self.cursor
            .cancel_deliveries
            .lock()
            .unwrap()
            .insert((invocation_id, body), marker_index);
    }

    /// Waits until the replay passes the first recorded attachment to the stream registered at
    /// `registration`, or `ended_unread`, the position of a recorded terminal that no item
    /// precedes, if that comes first. Returns at once when the visible history holds neither, and
    /// when the primary Store is live.
    pub async fn await_stream_opened(
        &self,
        registration: OplogIndex,
        ended_unread: Option<OplogIndex>,
    ) {
        let activation = self
            .cursor
            .stream_activations
            .lock()
            .unwrap()
            .first_of_stream_registered_at(registration);
        let Some(opened) = activation.into_iter().chain(ended_unread).min() else {
            return;
        };
        loop {
            let progress = self.cursor.progress.notified();
            tokio::pin!(progress);
            progress.as_mut().enable();
            if self.is_live_published() || self.cursor.last_replayed_index() >= opened {
                return;
            }
            progress.await;
        }
    }

    /// Waits until the primary Store published live admission.
    pub async fn await_live_published(&self) {
        loop {
            let progress = self.cursor.progress.notified();
            tokio::pin!(progress);
            progress.as_mut().enable();
            if self.is_live_published() {
                return;
            }
            progress.await;
        }
    }

    /// With `activity`, the passive progress wait parks while an `AgentInvocationFinished` lies
    /// between the cursor and the boundary: only a later invocation can replay the guest
    /// progress that reaches it, and that invocation cannot start until this one settles.
    /// Cursor operations, and waits for a boundary inside the current invocation, stay active.
    /// The boundary lookup reads the invocation finishes that the recovery metadata scan
    /// collected, so a wait adds no oplog reads.
    async fn await_delivery_boundary(
        &self,
        boundary: ReplayBoundary,
        marker_index: OplogIndex,
        guest_order: Option<GuestReadOrder>,
        activity: Option<&TailActivity>,
    ) -> Result<ReplayDeliveryBarrier, WorkerExecutorError> {
        loop {
            let progress = self.cursor.progress.notified();
            tokio::pin!(progress);
            progress.as_mut().enable();

            let guest_order = guest_order.clone();
            let barrier = self
                .run_owned_cursor_op(move |state| async move {
                    state
                        .with_tx(async |tx| {
                            Ok(tx
                                .consume_delivery_boundary(
                                    boundary.start_index(),
                                    marker_index,
                                    guest_order.as_ref(),
                                )
                                .await?
                                .map(|gate| {
                                    ReplayDeliveryBarrier::new(
                                        state.clone(),
                                        boundary.describe(marker_index),
                                        gate,
                                    )
                                }))
                        })
                        .await
                })
                .await?;
            if let Some(barrier) = barrier {
                return Ok(barrier);
            }

            if self.at_replay_tail() {
                return Err(WorkerExecutorError::unexpected_oplog_entry(
                    marker_index,
                    boundary.describe(marker_index),
                    format!(
                        "end of replay at {}; the recorded delivery marker was not consumed",
                        self.last_replayed_index()
                    ),
                ));
            }

            let wait = self.wait_while_blocked(BlockedOn::CursorProgress, progress);
            match activity {
                Some(activity) if self.invocation_finish_before(marker_index).is_some() => {
                    activity.park(wait).await?
                }
                _ => wait.await?,
            }
        }
    }

    /// Waits until the recorded replay tail is naturally exhausted.
    ///
    /// Used to withhold the completion of a markerless successful durable call (its recorded run
    /// crashed after the `End` became durable but before the completion crossed to the guest): no
    /// recorded tail entry can depend on that delivery (a `CompletionDelivered` marker would
    /// precede any dependent entry), so parking the delivery until the tail exhausts cannot
    /// deadlock, while delivering earlier could make the replayed guest skip recorded entries.
    ///
    /// Each round drains whatever the cursor can consume without a positional owner (awaited and
    /// orphan terminals, scan-ahead-claimed `Start`s, trailing hints) so a tail whose remaining
    /// entries have no active reader still exhausts, then parks on cursor progress while a real
    /// entry (or a reserved delivery marker owned by another token) sits at the head.
    pub(in crate::durable_host) async fn await_natural_tail_exhaustion(
        &self,
        activity: Option<&TailActivity>,
    ) -> Result<(), WorkerExecutorError> {
        loop {
            let progress = self.cursor.progress.notified();
            tokio::pin!(progress);
            progress.as_mut().enable();

            self.run_owned_cursor_op(move |state| async move {
                state
                    .with_tx(async |tx| {
                        tx.try_get_oplog_entry(|_| false).await?;
                        Ok(())
                    })
                    .await
            })
            .await?;
            if self.at_replay_tail() {
                return Ok(());
            }

            // Only the passive tail wait can span invocation settlement. Keep the owned
            // cursor operation above active, including while it is queued or awaiting its result.
            if let Some(activity) = activity {
                activity.park(progress.as_mut()).await;
            } else {
                progress.await;
            }
        }
    }

    pub(in crate::durable_host) async fn await_natural_tail_end(
        &self,
        activity: Option<&TailActivity>,
    ) -> Result<(), WorkerExecutorError> {
        self.await_natural_tail_exhaustion(activity).await
    }

    /// Parks `activity`, a task of the primary Store, until the loop runs an invocation that the
    /// recorded history did not close. A task that its invocation left parked at that
    /// invocation's recorded close performs its live work only in a later invocation, so the
    /// work follows that invocation's `AgentInvocationStarted`. The work stays its own
    /// invocation's, so it holds only idle, never that later invocation's settlement.
    pub(in crate::durable_host) async fn await_unclosed_invocation(&self, activity: &TailActivity) {
        activity
            .park_until_invocation(|started| !self.invocation_closed_in_history(started))
            .await;
    }

    /// Awaits the resolution of the call identified by `handle`, treating end-of-replay as a hard
    /// error (the caller requires the call to have completed in the oplog).
    pub async fn await_resolution(
        &self,
        handle: ReplayCallHandle,
    ) -> Result<Resolution, WorkerExecutorError> {
        let start_idx = handle.start_idx();
        match self.await_resolution_outcome(handle).await? {
            ResolutionOutcome::Resolved(resolution) => Ok(resolution),
            ResolutionOutcome::Incomplete => Err(WorkerExecutorError::unexpected_oplog_entry(
                start_idx,
                "End or Cancelled",
                format!(
                    "end of replay: durable call Start at {start_idx} has no matching End/Cancelled"
                ),
            )),
        }
    }

    /// Awaits the resolution of the call identified by `handle`, reporting a lone committed `Start`
    /// (replay reached the end of the oplog without the matching `End`/`Cancelled`) as
    /// [`ResolutionOutcome::Incomplete`] rather than a hard error, so the caller can decide whether
    /// to re-execute the call.
    ///
    /// This is the genuine concurrent-replay suspend/resume path. The awaiter does not drive the
    /// cursor toward its own `End` directly; instead it repeatedly:
    /// 1. races the advance gate against its receiver, preferring the gate when both are ready;
    /// 2. if the gate wins, drains all awaited terminals at the cursor head before checking its
    ///    receiver —
    ///    resolving this call (when its `End` is at the head) and, in the interleaved case, routing
    ///    earlier-completing siblings' terminals to their own awaiters;
    /// 3. if still unresolved and replay is not over, **suspends** until either its resolution
    ///    arrives (a concurrently-replaying sibling drove the cursor to this call's `End`) or the
    ///    cursor advances (a positional consumer or a sibling claim made progress past the blocker),
    ///    then loops.
    ///
    /// A ready receiver can bypass an unavailable gate without advancing the cursor. Resolution
    /// readiness never substitutes for the recorded guest-delivery boundary.
    ///
    /// Cursor progress is registered (`Notified::enable`) *before* the cursor is inspected, so a
    /// progress signal racing the inspection is never lost. The cursor lock is released before the
    /// suspension (the drain takes and drops it), so other in-flight calls can drive the cursor
    /// while this one sleeps — which is what lets overlapping calls' `End`s, recorded in a
    /// non-deterministic completion order, replay out of claim order.
    pub async fn await_resolution_outcome(
        &self,
        handle: ReplayCallHandle,
    ) -> Result<ResolutionOutcome, WorkerExecutorError> {
        self.await_resolution_outcome_for_drop(handle, None).await
    }

    /// Destructor waits may span invocations only while passively waiting for sibling history.
    /// Queued and running cursor operations, including cleanup, remain active.
    pub(in crate::durable_host) async fn await_resolution_outcome_for_drop(
        &self,
        handle: ReplayCallHandle,
        activity: Option<&TailActivity>,
    ) -> Result<ResolutionOutcome, WorkerExecutorError> {
        let (start_idx, resolution) = handle.into_parts();
        let (mut receiver, mut historical_reconstruction, _buffered_bytes) = match resolution {
            crate::durable_host::concurrent::ReplayCallResolution::Cursor {
                receiver,
                historical_reconstruction,
                buffered_bytes,
            } => (receiver, historical_reconstruction, buffered_bytes),
            crate::durable_host::concurrent::ReplayCallResolution::Retained(resolution) => {
                return resolution.await;
            }
        };
        let validate = |outcome: ResolutionOutcome| self.validate_resolved_outcome(outcome);

        loop {
            // Register interest in cursor progress before inspecting the cursor, so a signal that
            // races the inspection below is delivered to the suspension at the end of the loop.
            let progress = self.cursor.progress.notified();
            tokio::pin!(progress);
            progress.as_mut().enable();

            // Drain the terminals at the head: resolves this call in the serial case, and any
            // already-claimed, earlier-completing sibling in the interleaved case.
            let (returned_receiver, reconstruction, routed) = self
                .run_owned_cursor_op(move |state| async move {
                    // Cancellation drops the caller, not this operation. Keep reconstruction
                    // fenced until the surviving drain and its abandoned result have settled.
                    let historical_reconstruction = historical_reconstruction;
                    let gate = state.cursor.advance_gate.clone().lock_owned();
                    tokio::pin!(gate);
                    let routed = tokio::select! {
                        biased;
                        failure = state.cursor.owner_tool_operations.wait_for_owner_failure() => {
                            state.cursor.state.lock().await.starts.unregister(start_idx);
                            return Err(super::cursor::historical_reconstruction_owner_failure(failure));
                        }
                        gate = gate.as_mut() => {
                            let mut tx = state.cursor.tx_with_gate(gate).await?;
                            let drained = tx.try_get_oplog_entry(|_| false).await;
                            state.cursor.finish_tx(tx);
                            drained?;
                            None
                        }
                        routed = &mut receiver => Some(routed),
                    };
                    if let Some(failure) = state.cursor.delivery_failure.lock().unwrap().clone() {
                        return Err(failure);
                    }
                    match routed {
                        Some(Ok(outcome)) => {
                            Ok((receiver, historical_reconstruction, Some(outcome)))
                        }
                        Some(Err(_)) => {
                            state
                                .cursor
                                .state
                                .lock()
                                .await
                                .starts
                                .unregister(start_idx);
                            Err(WorkerExecutorError::runtime(format!(
                                "concurrent replay resolver channel closed for Start at {start_idx}"
                            )))
                        }
                        None => Ok((receiver, historical_reconstruction, None)),
                    }
                })
                .await?;
            receiver = returned_receiver;
            historical_reconstruction = reconstruction;
            if let Some(outcome) = routed {
                return validate(outcome);
            }

            match receiver.try_recv() {
                Ok(outcome) => return validate(outcome),
                Err(oneshot::error::TryRecvError::Empty) => {}
                Err(oneshot::error::TryRecvError::Closed) => {
                    // Sender dropped without resolving (anomalous). Drop any lingering registration.
                    self.unregister_awaiter(start_idx, historical_reconstruction)
                        .await;
                    return Err(WorkerExecutorError::runtime(format!(
                        "concurrent replay resolver channel closed for Start at {start_idx}"
                    )));
                }
            }

            if self.at_replay_tail() {
                // The lock-free `at_replay_tail()` snapshot may have observed a sibling transaction that
                // already published `last_replayed_index == replay_target` while committing *this*
                // call's terminal but had not yet routed it to the resolver (delivery in
                // `on_committed_replay_entry` happens after the position is published, see
                // `commit_consumed_entry`). Acquire the cursor lock — serializing with any such
                // in-flight transaction — and re-check the receiver before concluding the call is
                // incomplete, so a just-resolved final terminal is never misreported. The lock is
                // taken on an owned task (this is an accessor future; see `run_owned_cursor_op`),
                // which owns the receiver for the duration of the check. Only the wait for the
                // abort of a cancelled body hands the receiver back.
                enum AtTail<R, H> {
                    Outcome(ResolutionOutcome),
                    AwaitAbort(R, H, tokio::sync::watch::Receiver<HashSet<OplogIndex>>),
                }
                let outcome = self
                    .run_owned_cursor_op(move |state| async move {
                        let mut st = state
                            .cursor
                            .state.lock()
                            .await;
                        match receiver.try_recv() {
                            Ok(outcome) => Ok(AtTail::Outcome(outcome)),
                            Err(oneshot::error::TryRecvError::Empty) => {
                                // A call of a replaying body with a recorded `Cancelled` was in
                                // flight when the live run cancelled the body. It stays
                                // incomplete and is never repaired: the resolution waits until the
                                // body is aborted, which drops a call of the body itself.
                                if let Some(body) = st
                                    .claim_nearest_body(st.starts.claimed_parent(start_idx), None)
                                    .filter(|body| st.owners.is_cancelled_entity(*body))
                                {
                                    let mut bodies =
                                        state.cursor.reconstruction_claims.subscribe_bodies();
                                    if bodies.borrow_and_update().contains(&body) {
                                        return Ok(AtTail::AwaitAbort(
                                            receiver,
                                            historical_reconstruction,
                                            bodies,
                                        ));
                                    }
                                }
                                // Genuinely reached the end of the oplog without the matching
                                // `End`/`Cancelled`: a committed lone `Start` (a forced commit
                                // flushed it before its `End`, or a crash happened in between).
                                // Drop the stale registration and report Incomplete so the caller
                                // can re-execute the side effect and complete the existing `Start`.
                                st.starts.unregister_incomplete(start_idx);
                                Ok(AtTail::Outcome(ResolutionOutcome::Incomplete))
                            }
                            Err(oneshot::error::TryRecvError::Closed) => {
                                st.starts.unregister(start_idx);
                                Err(WorkerExecutorError::runtime(format!(
                                    "concurrent replay resolver channel closed for Start at {start_idx}"
                                )))
                            }
                        }
                    })
                    .await?;
                match outcome {
                    AtTail::Outcome(ResolutionOutcome::Incomplete) => {
                        return Ok(ResolutionOutcome::Incomplete);
                    }
                    AtTail::Outcome(resolved) => return validate(resolved),
                    AtTail::AwaitAbort(returned_receiver, reconstruction, mut bodies) => {
                        receiver = returned_receiver;
                        historical_reconstruction = reconstruction;
                        let _ = bodies.changed().await;
                        continue;
                    }
                }
            }

            // This call's terminal is not at the cursor head and replay is not over: a
            // concurrently-replaying sibling owns the cursor head. Suspend until our resolution
            // arrives or the cursor advances, then re-drive.
            let wait = async {
                tokio::select! {
                    biased;
                    failure = self.cursor.owner_tool_operations.wait_for_owner_failure() => {
                        Err(super::cursor::historical_reconstruction_owner_failure(failure))
                    }
                    resolved = &mut receiver => {
                        resolved.map(Some).map_err(|_| WorkerExecutorError::runtime(format!(
                            "concurrent replay resolver channel closed for Start at {start_idx}"
                        )))
                    }
                    _ = progress.as_mut() => Ok(None),
                }
            };
            let result = match activity {
                Some(activity) => activity.park(wait).await,
                None => wait.await,
            };
            match result {
                Ok(Some(outcome)) => return validate(outcome),
                Ok(None) => {}
                Err(err) => {
                    self.unregister_awaiter(start_idx, historical_reconstruction)
                        .await;
                    return Err(err);
                }
            }
        }
    }
}

/// Where the ordering point of a filesystem operation replays
/// ([`ReplayState::await_filesystem_ordering_point`]).
pub enum OrderingPointReplay {
    /// At its recorded marker, which the cursor consumed. The barrier keeps every later entry
    /// from replaying until the ordering point ends and acknowledges it.
    Recorded(ReplayDeliveryBarrier),
    /// After the recorded history: the recorded run stopped before the ordering point, and
    /// replay is naturally exhausted, so the ordering point takes place live.
    Live,
}

/// The recorded boundary that a replay barrier holds the cursor at.
#[derive(Clone, Copy)]
enum ReplayBoundary {
    /// The `CompletionDelivered` marker of the durable call started at `start_index`.
    Completion { start_index: OplogIndex },
    /// A guest-consumed stream observation, which has no durable-call `Start`.
    StreamObservation,
    /// The `FilesystemOrderingPoint` `point` of the filesystem operation at `anchor`.
    OrderingPoint { anchor: OplogIndex, point: u64 },
    /// The `InvocationCancelDelivered` marker of `invocation_id` in the Store that `body` names.
    CancelDelivery {
        invocation_id: golem_common::model::InvocationId,
        body: Option<OplogIndex>,
    },
}

impl ReplayBoundary {
    /// The `Start` the boundary's entry names, if any.
    fn start_index(self) -> Option<OplogIndex> {
        match self {
            Self::Completion { start_index } => Some(start_index),
            Self::StreamObservation => None,
            Self::OrderingPoint { anchor, .. } => Some(anchor),
            Self::CancelDelivery { body, .. } => body,
        }
    }

    fn describe(self, marker_index: OplogIndex) -> String {
        match self {
            Self::Completion { start_index } => format!(
                "CompletionDelivered at {marker_index} for durable call Start at {start_index}"
            ),
            Self::StreamObservation => format!("consumer stream observation at {marker_index}"),
            Self::OrderingPoint { anchor, point } => format!(
                "FilesystemOrderingPoint {point} at {marker_index} for the filesystem operation at {anchor}"
            ),
            Self::CancelDelivery { invocation_id, .. } => format!(
                "InvocationCancelDelivered at {marker_index} for invocation {invocation_id}"
            ),
        }
    }
}

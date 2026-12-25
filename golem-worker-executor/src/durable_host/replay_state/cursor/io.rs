use super::*;

/// Only a suspended read can take the guard. It restores the guard before returning
/// control to the transaction, including on a read error.
pub struct TransactionState<'a, T>(Option<MutexGuard<'a, T>>);

impl<T> std::ops::Deref for TransactionState<'_, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        self.0.as_deref().expect("active cursor transaction")
    }
}

impl<T> std::ops::DerefMut for TransactionState<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_deref_mut().expect("active cursor transaction")
    }
}

struct ReadFence<'a> {
    cursor: &'a ReplayCursor,
    complete: bool,
}

impl<'a> ReadFence<'a> {
    fn new(cursor: &'a ReplayCursor) -> Self {
        cursor.buffered_reads.fetch_add(1, Ordering::AcqRel);
        Self {
            cursor,
            complete: false,
        }
    }

    fn finish<T>(
        mut self,
        result: Result<T, WorkerExecutorError>,
    ) -> Result<T, WorkerExecutorError> {
        if let Err(error) = &result {
            self.cursor
                .delivery_failure
                .lock()
                .unwrap()
                .get_or_insert_with(|| error.clone());
        }
        self.complete = true;
        result
    }
}

impl Drop for ReadFence<'_> {
    fn drop(&mut self) {
        if !self.complete {
            self.cursor
                .delivery_failure
                .lock()
                .unwrap()
                .get_or_insert_with(|| {
                    WorkerExecutorError::recovery_required("cancelled replay history load")
                });
        }
        self.cursor.buffered_reads.fetch_sub(1, Ordering::AcqRel);
        self.cursor.progress.notify_waiters();
    }
}

impl ReplayCursor {
    async fn ready_gate(&self) -> tokio::sync::OwnedMutexGuard<()> {
        loop {
            let ready = self.progress.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            let gate = self.advance_gate.clone().lock_owned().await;
            if self.buffered_reads.load(Ordering::Acquire) == 0 {
                return gate;
            }
            drop(gate);
            ready.await;
        }
    }

    /// Replaces the seen-log multiset and updates the `has_seen_logs` fast-path flag.
    pub(in crate::durable_host::replay_state) fn set_log_hashes(
        &self,
        logs: HashMap<(u64, u64), usize>,
    ) {
        let has_logs = !logs.is_empty();
        *self.log_hashes.lock().unwrap() = logs;
        self.position
            .has_seen_logs
            .store(has_logs, Ordering::Relaxed);
    }

    /// Begins a cursor-advance transaction by acquiring the advance gate and [`Self::state`].
    /// The returned [`CursorTx`] is the sole gateway to advance the physical cursor.
    pub(in crate::durable_host::replay_state) async fn tx(
        &self,
    ) -> Result<CursorTx<'_>, WorkerExecutorError> {
        let advance_gate = self.advance_gate.clone().lock_owned().await;
        self.tx_with_gate(advance_gate).await
    }

    pub(in crate::durable_host::replay_state) async fn tx_with_gate(
        &self,
        mut advance_gate: tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<CursorTx<'_>, WorkerExecutorError> {
        let st = loop {
            let st = self.state.lock().await;
            if self.buffered_reads.load(Ordering::Acquire) == 0 {
                break st;
            }
            drop(st);
            drop(advance_gate);
            advance_gate = self.ready_gate().await;
        };
        if let Some(failure) = self.delivery_failure.lock().unwrap().clone() {
            return Err(failure);
        }
        Ok(CursorTx {
            cursor: self,
            st: TransactionState(Some(st)),
            advance_gate: Some(advance_gate),
            blocked_on_completion_delivery: false,
            resolved_retained_claim: None,
            prefetch: None,
            retaining_for: None,
            notify_progress: false,
        })
    }

    /// Releases a finished transaction and, if it made progress (advanced the cursor, registered an
    /// awaiter, or switched to live), wakes awaiters parked on cursor progress. The wakeup happens
    /// *after* the lock is released, so a woken awaiter does not immediately contend on the lock it
    /// is about to take.
    pub(in crate::durable_host::replay_state) fn finish_tx(&self, tx: CursorTx<'_>) {
        let notify = tx.notify_progress;
        self.history.retire_through(self.last_replayed_index());
        drop(tx);
        if notify {
            self.progress.notify_waiters();
        }
    }

    pub(in crate::durable_host::replay_state) fn last_replayed_index(&self) -> OplogIndex {
        self.position.last_replayed_index.get()
    }

    pub(in crate::durable_host::replay_state) fn last_replayed_non_hint_index(&self) -> OplogIndex {
        self.position.last_replayed_non_hint_index.get()
    }

    pub(in crate::durable_host::replay_state) fn replay_target(&self) -> OplogIndex {
        self.replay_target.get()
    }

    pub(in crate::durable_host::replay_state) fn at_replay_tail(&self) -> bool {
        self.last_replayed_index() == self.replay_target()
    }

    pub(in crate::durable_host::replay_state) fn has_replay_remaining(&self) -> bool {
        !self.at_replay_tail()
    }

    pub(in crate::durable_host::replay_state) fn hash_log_entry(
        level: LogLevel,
        context: &str,
        message: &str,
    ) -> (u64, u64) {
        let mut hasher = MetroHash128::new();
        hasher.write_u8(level as u8);
        hasher.write(context.as_bytes());
        hasher.write(message.as_bytes());
        hasher.finish128()
    }
}

impl CursorTx<'_> {
    /// Reads the next oplog entry (the one right after the committed cursor) **without** advancing
    /// the published cursor and **without** applying any replay side effects. This is the
    /// *speculative* read: the caller either commits it (via [`Self::commit_consumed_entry`] / the
    /// skip path, which publish the advance and apply side effects) or discards it. Because nothing
    /// is published, a discarded read leaves no globally observable state behind — other tasks never
    /// see a transient cursor position or a half-applied side effect. This is what the concurrent
    /// cursor relies on, since a speculative read whose predicate fails (parking) is a normal path.
    ///
    /// Returns the index it read and the entry. Returns an error (rather than panicking) if the
    /// expected entry is missing, so the caller propagates a non-retriable trap instead of crashing
    /// the executor process.
    pub(in crate::durable_host::replay_state) async fn raw_read_next_oplog_entry(
        &mut self,
    ) -> Result<(OplogIndex, OplogEntry, tokio::sync::OwnedSemaphorePermit), WorkerExecutorError>
    {
        let read_idx = self.cursor.last_replayed_index().next();

        let (oplog_entry, bytes) = if let Some(((index, entry), bytes)) =
            self.st.replay_buffer.head.take().map(|head| *head)
            && index == read_idx
        {
            (entry, bytes)
        } else if read_idx <= self.cursor.replay_target() {
            let cursor = self.cursor;
            let head = cursor.head()?;
            if head.spilled() {
                let target = cursor.replay_target();
                let fence = ReadFence::new(cursor);
                self.st.suspended_retention = self.retaining_for.map(|(start, _)| start);
                drop(self.st.0.take());
                drop(
                    self.advance_gate
                        .take()
                        .expect("positional read requires the gate"),
                );
                let loaded = head.load().await;
                // A retained claim may have begun prefetch while our head was loading.
                // Wait outside both locks until its exact terminal has an owner.
                loop {
                    let ready = cursor.progress.notified();
                    tokio::pin!(ready);
                    ready.as_mut().enable();
                    let gate = cursor.advance_gate.clone().lock_owned().await;
                    let state = cursor.state.lock().await;
                    if cursor.buffered_reads.load(Ordering::Acquire) == 1 {
                        self.advance_gate = Some(gate);
                        self.st.0 = Some(state);
                        self.st.suspended_retention = None;
                        break;
                    }
                    drop(state);
                    drop(gate);
                    ready.await;
                }
                let failure = cursor.delivery_failure.lock().unwrap().clone();
                if let Some(error) = failure {
                    return fence.finish(Err(error));
                }
                if cursor.replay_target() != target || !head.current(cursor, read_idx) {
                    return fence.finish(Err(WorkerExecutorError::recovery_required(
                        "replay head changed during load",
                    )));
                }
                fence.finish(loaded)?
            } else {
                head.load().await?
            }
        } else {
            // Use `unexpected_oplog_entry` so the typing survives the wasmtime
            // round-trip and `TrapType::from_error` classifies it as a
            // non-retriable internal error rather than a policy-retriable
            // `Runtime`/`Unknown` failure (retrying replay against the same
            // truncated oplog would just fail again).
            return Err(WorkerExecutorError::unexpected_oplog_entry(
                read_idx,
                format!(
                    "missing oplog entry for {} at index {}; replay target = {}, last replayed non-hint index = {}",
                    self.cursor.owned_agent_id,
                    read_idx,
                    self.cursor.replay_target(),
                    self.cursor.last_replayed_non_hint_index()
                ),
                "next oplog entry to replay",
            ));
        };

        Ok((read_idx, oplog_entry, bytes))
    }
}

impl ReplayState {
    /// Runs `op` inside a cursor transaction: acquires the cursor lock via [`ReplayCursor::tx`],
    /// awaits the operation, and always finishes the transaction via [`ReplayCursor::finish_tx`]
    /// (publishing the cursor position and waking parked awaiters) before returning the
    /// operation's result — including when the operation returns an error, since a failed
    /// operation may still have made cursor progress (e.g. auto-drained awaited terminals) that
    /// parked awaiters must observe.
    ///
    /// This wraps only the transaction lifecycle. It is *not* accessor-safe by itself: callers
    /// running inside Wasmtime accessor futures must reach it through
    /// [`Self::run_owned_cursor_op`] so they never queue on the fair cursor mutex directly.
    pub(in crate::durable_host::replay_state) async fn with_tx<R>(
        &self,
        op: impl AsyncFnOnce(&mut CursorTx<'_>) -> Result<R, WorkerExecutorError>,
    ) -> Result<R, WorkerExecutorError> {
        let cursor = &*self.cursor;
        let mut tx = cursor.tx().await?;
        let result = op(&mut tx).await;
        cursor.finish_tx(tx);
        result
    }

    /// Enqueue exactly one advance-gate waiter before inspecting retained history. A retained
    /// miss keeps that queue position while progress wakes the state-only recheck; it is never
    /// evidence of divergence or permission to execute live.
    pub(in crate::durable_host::replay_state) async fn with_claim_tx_admission<R>(
        &self,
        claim: &StartClaim,
        admission: Option<&AdmissionRefusal>,
        on_retained: impl FnOnce(ReplayCallHandle, Box<OplogEntry>) -> R,
        gated: impl AsyncFnOnce(&mut CursorTx<'_>) -> Result<R, WorkerExecutorError>,
    ) -> Result<R, WorkerExecutorError> {
        let mut on_retained = Some(on_retained);
        let mut gate = Box::pin(self.cursor.ready_gate());
        let gate = loop {
            let progress = self.cursor.progress.notified();
            tokio::pin!(progress);
            progress.as_mut().enable();
            if let std::task::Poll::Ready(gate) = futures::poll!(gate.as_mut()) {
                break gate;
            }
            let mut st = self.cursor.state.lock().await;
            if let Some(failure) = self.cursor.delivery_failure.lock().unwrap().clone() {
                return Err(failure);
            }
            if let Some((operation, _)) = admission
                && let Some(refusal) = st
                    .disposal_admission_refusal(&self.cursor, operation)
                    .await?
            {
                drop(st);
                let error = operation.reproduce_admission_refusal(refusal).await;
                self.cursor.progress.notify_waiters();
                return Err(error);
            }
            if let Some((refusal, terminal_index)) =
                matching_admission_refusal(&self.cursor.owned_agent_id.agent_id, admission, claim)?
                && !st
                    .has_unclaimed_start_before(&self.cursor, claim, terminal_index)
                    .await?
            {
                drop(st);
                let error = admission
                    .unwrap()
                    .0
                    .reproduce_admission_refusal(refusal)
                    .await;
                self.cursor.progress.notify_waiters();
                return Err(error);
            }
            let mut notify_progress = false;
            let mut resolved_retained_claim = None;
            let mut prefetch = None;
            let mut retained = RetainedClaims {
                cursor: &self.cursor,
                st: &mut st,
                prefetch: &mut prefetch,
                resolved_retained_claim: &mut resolved_retained_claim,
                notify_progress: &mut notify_progress,
            };
            let result = retained.claim_start(claim).await;
            let result = result.map(|result| {
                result.map(|(handle, entry)| on_retained.take().unwrap()(handle, entry))
            });
            let pending = prefetch.map(|load| (ReadFence::new(&self.cursor), load));
            drop(st);
            if notify_progress {
                self.cursor.progress.notify_waiters();
            }
            if let Some(result) = result? {
                drop(gate);
                if let Some((fence, prefetch)) = pending {
                    fence.finish(prefetch.resolve(&self.cursor).await)?;
                }
                return Ok(result);
            }
            #[cfg(test)]
            if let Some(missed) = self.cursor.retained_claim_miss.lock().unwrap().take() {
                let _ = missed.send(());
            }
            tokio::select! {
                biased;
                gate = gate.as_mut() => break gate,
                _ = progress.as_mut() => {}
            }
        };
        let mut tx = self.cursor.tx_with_gate(gate).await?;
        if let Some((operation, _)) = admission
            && let Some(refusal) = tx
                .st
                .disposal_admission_refusal(&self.cursor, operation)
                .await?
        {
            self.cursor.finish_tx(tx);
            let error = operation.reproduce_admission_refusal(refusal).await;
            self.cursor.progress.notify_waiters();
            return Err(error);
        }
        if let Some((refusal, terminal_index)) =
            matching_admission_refusal(&self.cursor.owned_agent_id.agent_id, admission, claim)?
            && !tx
                .st
                .has_unclaimed_start_before(&self.cursor, claim, terminal_index)
                .await?
        {
            self.cursor.finish_tx(tx);
            let error = admission
                .unwrap()
                .0
                .reproduce_admission_refusal(refusal)
                .await;
            self.cursor.progress.notify_waiters();
            return Err(error);
        }
        let result = gated(&mut tx).await;
        let pending = tx
            .prefetch
            .take()
            .map(|load| (ReadFence::new(&self.cursor), load));
        self.cursor.finish_tx(tx);
        if let Some((fence, prefetch)) = pending {
            fence.finish(prefetch.resolve(&self.cursor).await)?;
        }
        result
    }

    /// Runs a finite cursor operation on an independently-scheduled owned task and awaits its
    /// completion.
    ///
    /// Wasmtime accessor futures are polled by the component event loop, which a concurrent p2
    /// `&mut self` host call blocks for its whole duration (it holds exclusive store access). The
    /// cursor mutex is fair: releasing it hands ownership to the *queued* waiter at the front, so
    /// if a store-polled accessor future is queued on it — not just holding it — the lock can be
    /// granted to a future that will not be polled again until the event loop resumes, while the
    /// p2 host call blocking the event loop waits behind it on the same mutex: mutual starvation.
    /// Every cursor-lock interaction reachable from an accessor future therefore runs through this
    /// helper: the spawned task owns a `ReplayState` clone and all operation inputs, acquires and
    /// releases the cursor lock internally on the runtime's own scheduler, and always runs to
    /// completion — the `JoinHandle` is awaited but never aborted, so cancelling the awaiting
    /// accessor future cannot abandon a lock-owning transaction mid-flight.
    ///
    /// Task panics are resumed on the awaiting task (same observable behavior as running the
    /// operation inline); a join error without a panic payload (runtime shutdown) is reported as
    /// a runtime error.
    pub(in crate::durable_host::replay_state) async fn run_owned_cursor_op<R, Fut>(
        &self,
        op: impl FnOnce(ReplayState) -> Fut,
    ) -> Result<R, WorkerExecutorError>
    where
        Fut: Future<Output = Result<R, WorkerExecutorError>> + Send + 'static,
        R: Send + 'static,
    {
        match tokio::spawn(op(self.clone())).await {
            Ok(result) => result,
            Err(join_error) => match join_error.try_into_panic() {
                Ok(panic_payload) => std::panic::resume_unwind(panic_payload),
                Err(join_error) => Err(WorkerExecutorError::runtime(format!(
                    "owned cursor operation task for {} was cancelled: {join_error}",
                    self.cursor.owned_agent_id
                ))),
            },
        }
    }

    /// Waits for every owned cursor operation queued before this call to release the cursor.
    ///
    /// An accessor future may be cancelled after spawning an owned operation but before awaiting
    /// its result. A store-owned cleanup task can use this fence to remain pending until that
    /// operation finishes, so Wasmtime does not observe an externally-held cursor with no host
    /// future left to drive.
    pub(in crate::durable_host) async fn fence_owned_cursor_ops(
        &self,
    ) -> Result<(), WorkerExecutorError> {
        self.run_owned_cursor_op(|state| async move { state.with_tx(async |_| Ok(())).await })
            .await
    }

    pub fn last_replayed_index(&self) -> OplogIndex {
        self.cursor.last_replayed_index()
    }

    pub fn last_replayed_non_hint_index(&self) -> OplogIndex {
        self.cursor.last_replayed_non_hint_index()
    }

    pub fn replay_target(&self) -> OplogIndex {
        self.cursor.replay_target()
    }
}

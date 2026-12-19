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

use super::*;
use crate::durable_host::tail_work::TailActivity;

/// Prepared before initiation; construction installs the original replay claim before handoff.
pub(crate) struct ReplayDropRegistration {
    claim: oneshot::Sender<(oneshot::Receiver<DroppedCall>, RetainedReplayResolution)>,
}

impl ReplayDropRegistration {
    pub(super) async fn wait_for_incomplete_drop(
        claimed: oneshot::Receiver<(oneshot::Receiver<DroppedCall>, RetainedReplayResolution)>,
        activity: &TailActivity,
        teardown: &TeardownProbe,
    ) -> Result<Option<DroppedCall>, TerminalCallError> {
        let Ok((dropped, resolution)) = activity.park(claimed).await else {
            return Ok(None);
        };
        let Ok(call) = activity.park(dropped).await else {
            return Ok(None);
        };
        if teardown.is_tearing_down() {
            return Ok(None);
        }
        let outcome = activity
            .park(resolution)
            .await
            .map_err(|source| TerminalCallError::new(source, call.trap_context()))?;
        Ok(
            (matches!(outcome, ResolutionOutcome::Incomplete) && !teardown.is_tearing_down())
                .then_some(call),
        )
    }

    pub(super) fn attach<Pair: HostPayloadPair, P: DropPolicy, Ctx: WorkerCtx>(
        self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        session: &mut DurableCallSession<Pair, P>,
    ) {
        if session.is_live() {
            return;
        }
        session
            .set_cancellation_recorder(ctx.public_state.worker().rpc_cancellation_recorder(None));
        let (send, dropped) = oneshot::channel();
        let resolution = session
            .state
            .retain_replay_resolution(
                ctx.state.replay_state.clone(),
                ctx.tail_work_tracker().activity(),
                send,
            )
            .expect("a constructed replay session owns its unresolved claim");
        let _ = self.claim.send((dropped, resolution));
    }
}

impl DropPolicy for Cancellable {
    const CANCEL_ON_TOOL_TRAP: bool = true;

    fn production_drop_sink(
        sink: Option<UnboundedSender<DropEvent>>,
    ) -> Option<UnboundedSender<DropEvent>> {
        sink
    }

    fn unfinished_drop(call: DroppedCall, sink: Option<&UnboundedSender<DropEvent>>) {
        if let Some(sink) = sink {
            call.notify_span_closed();
            let _ = sink.send(DropEvent::UnfinishedCancellable { call });
        } else {
            // Production always attaches the worker's dropped-call event sink; a missing sink
            // means a test fixture without one, and the drop is only logged.
            let start_idx = call.start_idx;
            tracing::warn!(
                "durable call {start_idx} dropped unfinished with no drop-event sink attached; no Cancelled entry will be recorded"
            );
        }
    }
}

impl DropPolicy for LeaveIncompleteOnDrop {
    fn production_drop_sink(
        sink: Option<UnboundedSender<DropEvent>>,
    ) -> Option<UnboundedSender<DropEvent>> {
        sink
    }

    fn unfinished_drop(call: DroppedCall, _sink: Option<&UnboundedSender<DropEvent>>) {
        tracing::debug!(
            start_idx = %call.start_idx(),
            "durable call dropped unfinished; leaving committed Start incomplete for replay"
        );
    }
}

impl DropPolicy for NotCancellable {
    const CANCEL_ON_TOOL_TRAP: bool = true;

    fn unfinished_drop(call: DroppedCall, sink: Option<&UnboundedSender<DropEvent>>) {
        if let Some(sink) = sink {
            let _ = sink.send(DropEvent::UnfinishedNotCancellable { call });
        } else if cfg!(debug_assertions) && !std::thread::panicking() {
            let start_idx = call.start_idx;
            panic!("non-cancellable durable call {start_idx} dropped without finish/cancel");
        } else {
            let start_idx = call.start_idx;
            tracing::error!(
                "non-cancellable durable call {start_idx} dropped without finish/cancel"
            );
        }
    }
}

impl<Pair: HostPayloadPair, P: DropPolicy> DurableCallSession<Pair, P> {
    pub(crate) fn set_cancellation_recorder(&mut self, recorder: Arc<CancellationRecorder>) {
        self.cancellation_recorder = Some(recorder);
        if self.is_live() {
            self.state.release_replay_drop();
        }
    }

    /// Prepares Store-owned cleanup before an owned Start can outlive its opening future.
    pub(crate) fn prepare_replay_drop<T, D, Ctx>(
        store: &Accessor<T, D>,
        get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
    ) -> Result<ReplayDropRegistration, WorkerExecutorError>
    where
        T: 'static,
        D: HasData + ?Sized,
        Ctx: WorkerCtx,
    {
        let (replay, activity, captured, teardown) = store.with(|mut access| {
            let ctx = get_ctx(access.data_mut());
            (
                ctx.state.replay_state.clone(),
                ctx.tail_work_tracker().activity(),
                ctx.attribution.capture(),
                TeardownProbe::new(
                    ctx.public_state.worker().shutdown_token(),
                    ctx.stream_runtime_teardown_probe(),
                ),
            )
        });
        let (claim, claimed) =
            oneshot::channel::<(oneshot::Receiver<DroppedCall>, RetainedReplayResolution)>();
        let spawn = store.spawn(async move |store| {
            captured
                .run(async move {
                    let Some(mut call) = ReplayDropRegistration::wait_for_incomplete_drop(
                        claimed, &activity, &teardown,
                    )
                    .await?
                    else {
                        return Ok(());
                    };
                    let context = call.trap_context();
                    let result = async {
                        finish_incomplete_cancellation(
                            store, get_ctx, &replay, &activity, &mut call,
                        )
                        .await?;
                        end_durable_function_access(
                            store,
                            get_ctx,
                            call.function_type.clone(),
                            false,
                        )
                        .await?;
                        Ok::<_, WorkerExecutorError>(())
                    }
                    .await;
                    result.map_err(|source| TerminalCallError::new(source, context).into())
                })
                .await
        });
        if let Err(error) = spawn {
            return Err(WorkerExecutorError::runtime(error.to_string()));
        }
        Ok(ReplayDropRegistration { claim })
    }

    /// Drops a session whose owned start finished after the guest dropped the call. A live
    /// session runs its drop policy. A replayed session is dropped at the point the guest
    /// dropped the call in the recorded run, which is expected.
    pub(super) fn discard_after_guest_drop(mut self) {
        if self.take_executing_call().is_err() {
            self.state.discard_after_guest_drop();
        }
    }

    /// Snapshots everything a cancellation recorder / terminal guard needs from this live
    /// persisted call into a self-contained [`DroppedCall`]. `Drop` cannot await, use an
    /// `Accessor`, or borrow worker state, so the snapshot must carry every call-owned fact
    /// needed for the deferred oplog/state work. `live_call_permit` is passed explicitly
    /// because ownership differs by site: terminal paths clone it (the handle stays alive with
    /// its own permit until the terminal completes), while `Drop` moves it into the drop event
    /// so the call stays counted as in-flight until the event is drained.
    /// Snapshot of the two teardown signals (process-equivalent executor shutdown and the
    /// owning runtime's store teardown) for guards and delivery tokens that may outlive the
    /// session.
    pub fn teardown_probe(&self) -> TeardownProbe {
        TeardownProbe::new(
            self.executor_shutdown.clone(),
            self.runtime_teardown.clone(),
        )
    }

    pub(super) fn dropped_call_snapshot(
        &self,
        live_call_permit: Option<LiveCallPermit>,
    ) -> DroppedCall {
        DroppedCall {
            start_idx: self.start_idx,
            function_type: self.retry.function_type().clone(),
            request_upload: self.state.request_upload(),
            cancellation_recorder: self.cancellation_recorder.clone(),
            entity_admission: self.entity_admission,
            close_start_span: false,
            trap_context: self.trap_context(),
            live_call_permit,
            span_observer: self.span_observer.clone(),
            span_finished: self.cancellation_span_id.as_ref().map(|span_id| {
                golem_common::model::oplog::SpanFinished {
                    span_id: span_id.clone(),
                    finished_at: Timestamp::now_utc(),
                    outcome: golem_common::model::oplog::SpanOutcome::Cancelled,
                }
            }),
        }
    }

    /// Cancels a call.
    ///
    /// Live: append a `Cancelled` entry. Replay: expect the call to resolve as `Cancelled`. This
    /// call's own retry grouping stays with its call-owned `execution_scope` (and the semantic-trap
    /// error marker); the cancel path no longer touches the ambient/global retry-point fallback.
    pub async fn cancel<Ctx: WorkerCtx>(
        mut self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        partial: Option<Pair::Resp>,
    ) -> Result<(), TerminalCallError> {
        let context = self.trap_context();
        if let Err(err) = drain_queued_dropped_call_events(ctx).await {
            self.abandon_for_trap();
            return Err(err);
        }
        self.cancel_impl(ctx, partial)
            .await
            .map_err(|source| TerminalCallError::new(source, context))
    }

    async fn cancel_impl<Ctx: WorkerCtx>(
        mut self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        partial: Option<Pair::Resp>,
    ) -> Result<(), WorkerExecutorError> {
        if self.is_live() {
            if self.cancellation_recorder.is_some() && self.state.is_recorded_execution() {
                let mut guard = self.terminal_guard()?;
                Self::persist_cancellation(ctx.state.oplog.clone(), &mut guard, partial).await?;
                DurableCallCoordinator::new(ctx)
                    .finish(self.retry.function_type(), false)
                    .await?;
                guard.disarm();
                return Ok(());
            }
            self.state = self
                .take_executing_call()?
                .enter_direct_terminal()
                .into_session();
            if self.state.is_recorded_execution() {
                let oplog = ctx.state.oplog.clone();
                let dropped_call = self.dropped_call_snapshot(self.state.clone_permit());
                // As in `complete`: surface a deferred request-upload failure at the call site before
                // recording the `Cancelled` that references the request. A no-op when the request was
                // inline or eagerly uploaded.
                dropped_call.wait_request_upload().await?;
                let partial_payload = upload_partial_response(&oplog, partial).await?;
                dropped_call
                    .append_cancelled_with_oplog(oplog, partial_payload)
                    .await?;
                DurableCallCoordinator::new(ctx)
                    .finish(self.retry.function_type(), false)
                    .await?;
            }
        } else {
            let (replay, released) = self.take_replay_call()?.begin_cancellation();
            self.state = released.into_session();
            let resolution = ctx.state.replay_state.await_resolution(replay).await?;
            expect_cancelled_resolution(&resolution)?;
            DurableCallCoordinator::new(ctx)
                .finish(self.retry.function_type(), false)
                .await?;
        }
        Ok(())
    }

    /// Accessor-window cancellation for p3 durable calls.
    pub async fn cancel_access<T, D, Ctx>(
        mut self,
        store: &Accessor<T, D>,
        get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
        partial: Option<Pair::Resp>,
    ) -> Result<(), TerminalCallError>
    where
        T: 'static,
        D: HasData + ?Sized,
        Ctx: WorkerCtx,
    {
        let context = self.trap_context();
        if let Err(err) = drain_dropped_call_events_access(store, get_ctx).await {
            self.abandon_for_trap();
            return Err(err);
        }
        self.cancel_access_impl(store, get_ctx, partial)
            .await
            .map_err(|source| TerminalCallError::new(source, context))
    }

    async fn cancel_access_impl<T, D, Ctx>(
        mut self,
        store: &Accessor<T, D>,
        get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
        partial: Option<Pair::Resp>,
    ) -> Result<(), WorkerExecutorError>
    where
        T: 'static,
        D: HasData + ?Sized,
        Ctx: WorkerCtx,
    {
        self.ensure_accessor_terminal_supported("cancel_access")?;
        let function_type = self.retry.function_type().clone();
        if self.is_live() {
            if self.state.is_recorded_execution() {
                let oplog = store.with(|mut access| get_ctx(access.data_mut()).state.oplog.clone());
                let mut guard = self.terminal_guard()?;
                let result = Self::persist_cancellation(oplog, &mut guard, partial).await;
                if let Err(err) = result {
                    guard.disarm();
                    return Err(err);
                }
                end_durable_function_access(store, get_ctx, function_type, false).await?;
                guard.disarm();
            } else {
                self.state = self
                    .take_executing_call()?
                    .enter_direct_terminal()
                    .into_session();
            }
        } else {
            let replay_state =
                store.with(|mut access| get_ctx(access.data_mut()).state.replay_state.clone());
            let (replay, released) = self.take_replay_call()?.begin_cancellation();
            self.state = released.into_session();
            let resolution = replay_state.await_resolution(replay).await?;
            expect_cancelled_resolution(&resolution)?;
            end_durable_function_access(store, get_ctx, function_type, false).await?;
        }
        Ok(())
    }

    /// Replay counterpart of [`Self::cancel_access`] for a guest drop whose position is not part
    /// of the recorded history: a garbage-collected guest, or a heap restored from a snapshot, may
    /// drop the handle before or after the point where the recorded run dropped it. Awaiting the
    /// recorded `Cancelled` on the guest thread would park the guest when the drop runs earlier
    /// than recorded and an entry only the guest can consume lies between them, or when the
    /// recorded `Cancelled` belongs to a later invocation. A spawned task awaits the resolution
    /// instead and fails the Store if the call did not end as `Cancelled`. When the recorded run
    /// never cancelled the call, the task waits for the end of replay and records the
    /// cancellation live, as a live drop does.
    pub async fn cancel_access_deferred<T, D, Ctx>(
        mut self,
        store: &Accessor<T, D>,
        get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
    ) -> Result<(), TerminalCallError>
    where
        T: 'static,
        D: HasData + ?Sized,
        Ctx: WorkerCtx,
    {
        let context = self.trap_context();
        if let Err(err) = drain_dropped_call_events_access(store, get_ctx).await {
            self.abandon_for_trap();
            return Err(err);
        }
        self.ensure_accessor_terminal_supported("cancel_access_deferred")
            .map_err(|source| TerminalCallError::new(source, context))?;
        let (replay, released) = self
            .take_replay_call()
            .map_err(|source| TerminalCallError::new(source, context))?
            .begin_cancellation();
        self.state = released.into_session();
        let (replay_state, activity) = store.with(|mut access| {
            let ctx = get_ctx(access.data_mut());
            (
                ctx.state.replay_state.clone(),
                ctx.tail_work_tracker().activity(),
            )
        });
        let task = ReplayCancelWaiter {
            replay_state,
            replay,
            call: self.dropped_call_snapshot(None),
            get_ctx,
            activity,
        };
        let captured = crate::durable_host::attribution::with_import_access(store, |mut access| {
            get_ctx(access.data_mut()).attribution.capture()
        });
        store
            .spawn(async move |store| captured.run(task.run(store)).await)
            .map_err(|error| {
                TerminalCallError::new(WorkerExecutorError::runtime(error.to_string()), context)
            })?;
        Ok(())
    }

    pub(super) async fn persist_cancellation(
        oplog: Arc<dyn Oplog>,
        guard: &mut AccessTerminalGuard<P>,
        partial: Option<Pair::Resp>,
    ) -> Result<(), WorkerExecutorError> {
        guard
            .call()
            .expect("terminal guard is armed")
            .wait_request_upload()
            .await?;
        let partial = upload_partial_response(&oplog, partial).await?;
        let call = guard.call().expect("terminal guard is armed");
        let cancelled = OplogEntry::Cancelled {
            timestamp: Timestamp::now_utc(),
            start_index: call.start_idx,
            partial,
            span_finished: call.span_finished.clone(),
            awaited_rpc_binding: None,
        };
        call.notify_span_closed();
        if let Some(recorder) = &call.cancellation_recorder {
            // Submission and receipt publication are synchronous, before the first wait.
            let receipt = recorder.record(cancelled);
            guard.cleanup_after_terminal(tokio::spawn(receipt), None);
            return guard.wait_terminal().await;
        }
        // Reserve in oplog order before spawning the waiter; the guard retains the permit.
        let append = oplog.enqueue_add(cancelled);
        guard.cleanup_after_terminal(
            tokio::spawn(async move {
                append.await?;
                Ok(())
            }),
            None,
        );
        guard.wait_terminal().await
    }
}

/// Awaits the recorded `Cancelled` of a replayed call that the guest dropped, off the guest
/// thread. See [`DurableCallSession::cancel_access_deferred`].
struct ReplayCancelWaiter<T: 'static, Ctx: WorkerCtx> {
    replay_state: ReplayState,
    replay: ReplayCallHandle,
    /// Records the cancellation live when the recorded run never cancelled the call.
    call: DroppedCall,
    get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
    activity: TailActivity,
}

impl<T: 'static, Ctx: WorkerCtx> ReplayCancelWaiter<T, Ctx> {
    async fn run<D: HasData + ?Sized>(self, store: &Accessor<T, D>) -> wasmtime::Result<()> {
        let context = self.call.trap_context;
        self.finish(store)
            .await
            .map_err(|source| TerminalCallError::new(source, context).into())
    }
}

impl<T: 'static, Ctx: WorkerCtx> ReplayCancelWaiter<T, Ctx> {
    async fn finish<D: HasData + ?Sized>(
        self,
        store: &Accessor<T, D>,
    ) -> Result<(), WorkerExecutorError> {
        let Self {
            replay_state,
            replay,
            mut call,
            get_ctx,
            activity,
        } = self;
        let outcome = replay_state
            .await_resolution_outcome_for_drop(replay, Some(&activity))
            .await?;
        match outcome {
            ResolutionOutcome::Resolved(resolution) => {
                expect_cancelled_resolution(&resolution)?;
            }
            ResolutionOutcome::Incomplete => {
                finish_incomplete_cancellation(store, get_ctx, &replay_state, &activity, &mut call)
                    .await?;
            }
        }
        end_durable_function_access(store, get_ctx, call.function_type.clone(), false).await?;
        drop(activity);
        Ok(())
    }
}

async fn finish_incomplete_cancellation<T: 'static, D: HasData + ?Sized, Ctx: WorkerCtx>(
    store: &Accessor<T, D>,
    get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
    replay: &ReplayState,
    activity: &TailActivity,
    call: &mut DroppedCall,
) -> Result<(), WorkerExecutorError> {
    let (live, rejected, oplog) = store.with(|mut access| {
        let ctx = get_ctx(access.data_mut());
        (
            ctx.is_live(),
            ctx.rejects_live_continuation_at_replay_tail(),
            ctx.state.oplog.clone(),
        )
    });
    if !live {
        // A readiness permit cannot prevent the replay-to-live boundary that authorizes cleanup.
        call.live_call_permit.take();
        if rejected {
            return Err(WorkerExecutorError::unexpected_oplog_entry(
                call.start_idx(),
                format!(
                    "no recorded cancellation for Start {} during completed entity replay",
                    call.start_idx()
                ),
                "Cancelled for a dropped future",
            ));
        }
        continue_live_at_natural_tail_end_access(
            store,
            get_ctx,
            replay,
            activity,
            "dropped future cancellation",
            None,
        )
        .await?;
    }
    if call.live_call_permit.is_none() {
        call.live_call_permit = Some(store.with(|mut access| {
            LiveCallPermit::new(get_ctx(access.data_mut()).state.live_host_call_counter())
        }));
    }
    call.wait_request_upload().await?;
    call.append_cancelled_with_oplog(oplog, None).await
}

/// Serializes and uploads a cancellation's optional partial response payload, shared by the
/// direct and accessor cancellation paths. The caller is responsible for site-specific failure
/// cleanup through its terminal guard.
async fn upload_partial_response<Resp: Into<HostResponse> + Send + 'static>(
    oplog: &Arc<dyn Oplog>,
    partial: Option<Resp>,
) -> Result<Option<OplogPayload<HostResponse>>, WorkerExecutorError> {
    match partial {
        Some(partial) => {
            let partial = Box::new(partial);
            let prepared =
                join_or_park_at_runtime_shutdown(tokio::task::spawn_blocking(move || {
                    let host_response: HostResponse = (*partial).into();
                    let bytes = golem_common::serialization::serialize(&host_response)?;
                    Ok::<_, String>(Box::new((bytes, Arc::new(host_response))))
                }))
                .await
                .map_err(|err| {
                    WorkerExecutorError::runtime(format!(
                        "partial durable call response encoding task failed: {err}"
                    ))
                })?
                .map_err(|err| {
                    WorkerExecutorError::runtime(format!(
                        "failed to serialize partial durable call response: {err}"
                    ))
                })?;
            let (bytes, cached) = *prepared;
            let raw_payload = oplog.upload_raw_payload(bytes).await.map_err(|err| {
                WorkerExecutorError::runtime(format!(
                    "failed to store partial durable call response: {err}"
                ))
            })?;
            Ok(Some(raw_payload.into_payload_with_cache(cached).map_err(
                |err| {
                    WorkerExecutorError::runtime(format!(
                        "failed to prepare partial durable call response payload: {err}"
                    ))
                },
            )?))
        }
        None => Ok(None),
    }
}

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
use crate::durable_host::call_coordinator::process_pending_replay_events_initiation;
use crate::durable_host::concurrent::initiation::{InitiationAccess, InlineInitiationAccess};
use crate::durable_host::tail_work::TailActivity;
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use golem_common::model::entity::OwnerRuntime;
use std::collections::BTreeSet;

pub type CancellationReceipt = Shared<BoxFuture<'static, Result<(), WorkerExecutorError>>>;

/// One terminal operation and receipt, retained even when its drain is dropped.
pub struct CancellationRecorder {
    submit: Box<dyn Fn(OplogEntry) -> CancellationReceipt + Send + Sync>,
    receipt: std::sync::OnceLock<CancellationReceipt>,
}

impl std::fmt::Debug for CancellationRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancellationRecorder")
            .field("submitted", &self.receipt.get().is_some())
            .finish()
    }
}

impl CancellationRecorder {
    pub fn new(
        submit: impl Fn(OplogEntry) -> CancellationReceipt + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            submit: Box::new(submit),
            receipt: std::sync::OnceLock::new(),
        })
    }

    pub fn record(&self, entry: OplogEntry) -> CancellationReceipt {
        self.receipt.get_or_init(|| (self.submit)(entry)).clone()
    }
}

/// Store-independent inputs captured before a synchronous HTTP resource/terminal drop.
#[derive(Clone, Debug)]
pub(crate) struct HttpSpanCleanupRecorder {
    oplog: Arc<dyn Oplog>,
    replay: ReplayState,
    store_replay_state: StoreReplayState,
    persisted: bool,
    parent: Option<OplogIndex>,
    send_start_index: OplogIndex,
    sink: UnboundedSender<DropEvent>,
}

impl HttpSpanCleanupRecorder {
    pub(crate) fn new<Ctx: WorkerCtx>(
        ctx: &DurableWorkerCtx<Ctx>,
        send_start_index: OplogIndex,
        persisted: bool,
    ) -> Self {
        Self {
            oplog: ctx.state.oplog.clone(),
            replay: ctx.state.replay_state.clone(),
            store_replay_state: ctx.state.store_replay_state.clone(),
            persisted: persisted && !ctx.state.snapshotting_mode,
            parent: ctx.entity_parent_start_index(),
            send_start_index,
            sink: ctx
                .state
                .dropped_call_event_sender()
                .expect("worker cleanup queue"),
        }
    }

    pub(crate) fn for_start(mut self, send_start_index: OplogIndex) -> Self {
        self.send_start_index = send_start_index;
        self
    }

    pub(crate) fn record(self, finished: golem_common::model::oplog::SpanFinished) {
        // Sample this Store at abandonment, then retain that decision across delayed drains.
        let live = self
            .store_replay_state
            .is_live(self.replay.is_live_published());
        let recorder = self.clone();
        let closed = finished.clone();
        let progress = async move {
            if live && recorder.persisted {
                if let Some(
                    OplogEntry::End {
                        span_finished: Some(terminal),
                        ..
                    }
                    | OplogEntry::Cancelled {
                        span_finished: Some(terminal),
                        ..
                    },
                ) = recorder
                    .replay
                    .visible_terminal_entry(recorder.send_start_index)
                    .await?
                    && terminal.span_id == closed.span_id
                {
                    return Ok(());
                }
                recorder
                    .oplog
                    .enqueue_add(OplogEntry::SpanClosed {
                        timestamp: closed.finished_at,
                        entity_parent_start_index: recorder.parent,
                        resource_start_index: Some(recorder.send_start_index),
                        span_finished: closed,
                    })
                    .await?;
            }
            Ok(())
        }
        .boxed()
        .shared();
        let sink = self.sink.clone();
        let _ = sink.send(DropEvent::FinishP3HttpSpan {
            cleanup: Box::new(HttpSpanCleanup { finished, progress }),
        });
    }
}

#[derive(Debug)]
pub struct HttpSpanCleanup {
    finished: golem_common::model::oplog::SpanFinished,
    // A cancelled drain drops only its clone; the queue retains the metadata read and receipt.
    pub(crate) progress: Shared<BoxFuture<'static, Result<(), WorkerExecutorError>>>,
}

/// Call-owned facts available to a cancellation recorder when a live persisted handle is dropped.
///
/// `Drop` cannot use wasmtime's `Accessor`, cannot borrow worker state, and cannot `.await`; any
/// production recorder must receive everything it needs from the handle itself and do the async
/// oplog/state work later.
#[derive(Debug, Clone)]
pub struct DroppedCall {
    pub(super) start_idx: OplogIndex,
    pub(super) function_type: DurableFunctionType,
    pub(super) request_upload: PendingUpload,
    pub cancellation_recorder: Option<Arc<CancellationRecorder>>,
    pub(super) entity_admission: bool,
    /// The guest dropped the call before its host function registered the span it closes on
    /// cancellation, and no span observer owns the span that its `Start` opened. The
    /// `Cancelled` closes that span.
    pub(super) close_start_span: bool,
    pub(super) span_finished: Option<golem_common::model::oplog::SpanFinished>,
    pub(super) span_observer: Option<Arc<dyn CallSpanObserver>>,
    /// The dropped call's own trap classification, captured from its execution scope at drop time.
    /// A cancellation-drain failure (deferred request upload / terminal recorder join) traps with
    /// this context so the retry grouping belongs to the dropped call, not to whichever later host
    /// call happens to drive the drain.
    pub(super) trap_context: DurableCallTrapContext,
    /// Keeps the dropped call counted as an in-flight live host call until the drop event is
    /// actually processed (its `Cancelled`/terminal recorded at a drain point). Without this, a
    /// handle dropped between a drain and a subsequent boundary check would release its permit
    /// before its terminal
    /// entry is recorded, letting the terminal land on the far side of a positional replay
    /// boundary. `None` for call sites that only use the snapshot locally while the handle (and
    /// its own permit) is still alive.
    pub(super) live_call_permit: Option<LiveCallPermit>,
}

impl DroppedCall {
    pub(super) fn notify_span_closed(&self) {
        if let (Some(observer), Some(finished)) = (&self.span_observer, &self.span_finished) {
            observer.closed(finished);
        }
    }

    pub fn start_idx(&self) -> OplogIndex {
        self.start_idx
    }

    pub fn function_type(&self) -> &DurableFunctionType {
        &self.function_type
    }

    pub fn trap_context(&self) -> DurableCallTrapContext {
        self.trap_context
    }

    pub(super) async fn wait_request_upload(&self) -> Result<(), WorkerExecutorError> {
        self.request_upload.wait().await.map_err(|err| {
            WorkerExecutorError::runtime(format!(
                "failed to serialize and store durable call request: {err}"
            ))
        })
    }

    async fn append_cancelled<Ctx: WorkerCtx>(
        self,
        ctx: &mut DurableWorkerCtx<Ctx>,
        partial: Option<OplogPayload<HostResponse>>,
    ) -> Result<(), WorkerExecutorError> {
        self.append_cancelled_with_oplog(ctx.state.oplog.clone(), partial)
            .await?;
        ctx.end_durable_function(&self.function_type, false).await?;
        Ok(())
    }

    pub(super) async fn append_cancelled_with_oplog(
        &self,
        oplog: std::sync::Arc<dyn crate::services::oplog::Oplog>,
        partial: Option<OplogPayload<HostResponse>>,
    ) -> Result<(), WorkerExecutorError> {
        let partial = if self.entity_admission && partial.is_none() {
            Some(OplogPayload::Inline(Box::new(
                crate::durable_host::entity::cancelled_tool_terminal(
                    golem_common::model::oplog::payload::types::SerializableEntityBodyExecution::Skipped,
                )
                .await?
                .into(),
            )))
        } else {
            partial
        };
        let span_finished =
            if (self.entity_admission || self.close_start_span) && self.span_finished.is_none() {
                let span = match oplog.read(self.start_idx).await? {
                    OplogEntry::Start { span_started, .. } => span_started,
                    _ => None,
                };
                match span {
                    Some(span) => Some(golem_common::model::oplog::SpanFinished {
                        span_id: span.span_id,
                        finished_at: Timestamp::now_utc(),
                        outcome: golem_common::model::oplog::SpanOutcome::Cancelled,
                    }),
                    None if self.entity_admission => {
                        return Err(WorkerExecutorError::runtime(
                            "accepted entity admission has no opening span",
                        ));
                    }
                    None => None,
                }
            } else {
                self.span_finished.clone()
            };
        let cancelled = OplogEntry::Cancelled {
            timestamp: Timestamp::now_utc(),
            start_index: self.start_idx,
            partial,
            span_finished,
            awaited_rpc_binding: None,
        };
        self.notify_span_closed();
        if let Some(recorder) = &self.cancellation_recorder {
            recorder.record(cancelled).await?;
        } else {
            oplog.add(cancelled).await?;
        }
        Ok(())
    }
}

/// Deferred work emitted from `Drop` impls that cannot touch the worker store themselves.
///
/// Each worker owns a [`DropEventQueue`] (see `PrivateDurableWorkerState`); `Drop`
/// impls ([`DurableCallSession`], [`AccessTerminalGuard`], resource wrappers) enqueue these events, and
/// they are drained from the next safe worker-access window: [`drain_queued_dropped_call_events`]
/// at the start of every `&mut ctx` durable call and [`drain_dropped_call_events_access`] on the
/// accessor path (call start and terminals). The drain records durable effects (`Cancelled`
/// entries, scope closes, span finishes) via [`record_dropped_call_event`] or the accessor-window
/// equivalent. Unit tests attach their own sink to observe the enqueued events directly.
#[derive(Debug)]
pub enum DropEvent {
    /// A `Cancellable` handle was dropped unfinished; the next drain records `Cancelled` from this
    /// call-owned snapshot and closes the matching durable-function scope.
    UnfinishedCancellable { call: DroppedCall },
    /// The guest dropped a `LeaveIncompleteOnDrop` call, live or in replay, whose `Start` stays
    /// without a terminal. No drain sees this event: [`DropEventQueue`] keeps the `Start`.
    LeftIncomplete { start: OplogIndex },
    /// A `NotCancellable` handle was dropped unfinished; this is a programming error.
    UnfinishedNotCancellable { call: DroppedCall },
    /// A terminal append was handed to an owned task; wait for it before closing the call's
    /// durable scope. A join failure traps with the dropped call's own `trap_context`
    /// rather than ambient state.
    CleanupAfterTerminal {
        function_type: DurableFunctionType,
        terminal: Option<OrderedAppend>,
        trap_context: DurableCallTrapContext,
        /// Keeps the call counted as in flight until this event is fully consumed (the owned
        /// terminal task joined and the durable-function scope closed), so a positional boundary
        /// cannot be placed before the delayed terminal append.
        /// Never read — held purely for its `Drop` effect on the shared counter.
        live_call_permit: Option<LiveCallPermit>,
    },
    /// A deferred guest-delivery token ([`CompletionDelivery`]) was dropped while still armed:
    /// its call's terminal `End` is already recorded and the durable scope already closed, so the
    /// only remaining work is joining the owned marker (or trailing ordered-append) task while
    /// keeping the call counted as in flight — no scope close.
    /// Also joins accessor initiation abandoned by a disposed Store. The accepted metadata task
    /// retains ownership of its Start through the result handoff and queues cancellation separately.
    AwaitCompletionMarker {
        receipt: Option<MarkerReceipt>,
        trap_context: DurableCallTrapContext,
        /// Held so invocation settlement waits until the marker append is joined; released when
        /// the event is finished or dropped. Never read.
        live_call_permit: Option<LiveCallPermit>,
    },
    /// Settles an owned custom-invocation `begin` task before invocation progress can overtake it.
    /// Guest cancellation appends a matching `Cancelled`; whole-invocation failure only waits for
    /// a possible Start and leaves it incomplete for retry. Both release the parent's initiation
    /// guard after the owned task finishes.
    SettleCustomInvocationBegin {
        lifecycle: Arc<CustomBeginLifecycle>,
        terminal: Option<tokio::task::JoinHandle<Result<Option<OplogIndex>, WorkerExecutorError>>>,
        /// Retained after the join so a torn removal window can requeue the cleanup.
        cancelled_start: Option<OplogIndex>,
    },
    /// Releases a binding whose host result the guest did not consume. Cleanup names its
    /// original invocation and span, so a later invocation or a reused rep cannot inherit it.
    DiscardRpcBinding {
        cleanup: Box<crate::durable_host::rpc::RpcBindingCleanup>,
    },
    /// Guest abandonment of a p3 HTTP send/response. Live cleanup records a span hint at the
    /// captured abandonment time; replay only releases resident state. Neither changes the
    /// remote send's terminal.
    FinishP3HttpSpan { cleanup: Box<HttpSpanCleanup> },
    /// A guest dropped a durable readable stream endpoint synchronously. Wasmtime cannot await
    /// the durable consumer intent or source cancellation from the resource destructor. Live
    /// drains forward cancellation; replay drains transfer passive waits to the runtime owner.
    CancelDroppedDurableInput {
        cancellation: Box<DroppedDurableInput>,
    },
    /// A deferred input disposal failed admission or replay validation. Surface the failure
    /// through the Store without aborting unrelated native reconstruction tasks.
    DurableInputDisposalFailed {
        error: WorkerExecutorError,
        trap_context: DurableCallTrapContext,
    },
    /// A semantic producer disposal retains its commit receipt or resumes admission at the
    /// replay tail from a safe context window. Rust resource destruction never records it.
    DisposeToolProducer {
        disposal: Box<crate::durable_host::tool::durability::ProducerDisposal>,
        trap_context: DurableCallTrapContext,
    },
}

/// The calls that the guest dropped, and that stay without a terminal because their session, which
/// alone could end them, is gone.
#[derive(Clone, Default)]
pub(in crate::durable_host) struct LeftIncomplete {
    /// The `Start` of each call that the guest dropped in this Store.
    dropped: BTreeSet<OplogIndex>,
    /// The record of the image that this Store started from, and the open calls that it names.
    image: Option<(OplogIndex, Vec<OplogIndex>)>,
}

impl LeftIncomplete {
    /// The number of calls that a copy has.
    pub fn len(&self) -> usize {
        self.dropped.len() + self.image.as_ref().map_or(0, |(_, held)| held.len())
    }

    /// Whether the guest dropped the call at `start`, which has no terminal. An image is taken only
    /// when it names each open call that the guest did not drop, so a call before the image that it
    /// does not name was dropped.
    pub fn contains(&self, start: OplogIndex) -> bool {
        self.dropped.contains(&start)
            || self
                .image
                .as_ref()
                .is_some_and(|(record, held)| start < *record && !held.contains(&start))
    }
}

/// The deferred work of an agent, in the order in which it was enqueued.
pub(in crate::durable_host) struct DropEventQueue {
    sender: UnboundedSender<DropEvent>,
    receiver: tokio::sync::mpsc::UnboundedReceiver<DropEvent>,
    /// The events that a look at the queue took from the receiver. They come first.
    backlog: VecDeque<DropEvent>,
    left_incomplete: LeftIncomplete,
}

impl DropEventQueue {
    pub fn new() -> Self {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        Self {
            sender,
            receiver,
            backlog: VecDeque::new(),
            left_incomplete: LeftIncomplete::default(),
        }
    }

    pub fn sender(&self) -> UnboundedSender<DropEvent> {
        self.sender.clone()
    }

    /// Moves the sent events to the backlog, and keeps the calls that need no work.
    fn receive(&mut self) {
        while let Ok(event) = self.receiver.try_recv() {
            match event {
                DropEvent::LeftIncomplete { start } => {
                    self.left_incomplete.dropped.insert(start);
                }
                event => self.backlog.push_back(event),
            }
        }
    }

    /// Whether no work is deferred.
    pub fn is_empty(&mut self) -> bool {
        self.receive();
        self.backlog.is_empty()
    }

    pub fn take_all(&mut self) -> Vec<DropEvent> {
        self.receive();
        self.backlog.drain(..).collect()
    }

    pub fn take_next(&mut self) -> Option<DropEvent> {
        self.receive();
        self.backlog.pop_front()
    }

    /// A bound of the number of entries in copies of [`Self::dropped_calls`] and
    /// [`Self::left_incomplete`].
    pub fn copied_calls(&mut self) -> usize {
        self.receive();
        self.backlog.len() + self.left_incomplete.len()
    }

    /// The queued events, which stay in the queue.
    pub fn queued(&mut self) -> impl Iterator<Item = &DropEvent> {
        self.receive();
        self.backlog.iter()
    }

    /// The calls that the guest dropped and that nothing will end.
    pub fn left_incomplete(&mut self) -> &LeftIncomplete {
        self.receive();
        &self.left_incomplete
    }

    /// Forgets the calls before `first` that stay without a terminal, or all of them.
    pub fn forget_left_incomplete(&mut self, first: Option<OplogIndex>) {
        let dropped = &mut self.left_incomplete.dropped;
        *dropped = match first {
            Some(first) => dropped.split_off(&first),
            None => BTreeSet::new(),
        };
    }

    /// The Store starts from the image of the record at `record`, whose open calls are `held`.
    pub fn started_from(&mut self, record: OplogIndex, held: Vec<OplogIndex>) {
        self.left_incomplete.image = Some((record, held));
    }

    /// Whether the guest dropped a durable stream whose source the agent has yet to cancel. Only
    /// the queue knows of it.
    pub fn has_dropped_input(&mut self) -> bool {
        self.queued()
            .any(|event| matches!(event, DropEvent::CancelDroppedDurableInput { .. }))
    }

    /// Whether the guest dropped the begin of a custom durable invocation whose entries are still
    /// being recorded, or could not be recorded. The next drain raises such a failure, and only the
    /// queue knows of it. A begin whose entries are recorded leaves only the cleanup of host state
    /// that a start does not have. It may stay in the queue for as long as a wait that began before
    /// the drop.
    pub fn has_unsettled_custom_begin(&mut self) -> bool {
        self.queued().any(|event| {
            matches!(
                event,
                DropEvent::SettleCustomInvocationBegin {
                    lifecycle,
                    terminal: Some(_),
                    ..
                } if !lifecycle.is_recorded()
            )
        })
    }

    /// The `Start` of each call that the guest dropped and that the agent has yet to cancel.
    pub fn dropped_calls(&mut self) -> BTreeSet<OplogIndex> {
        self.queued()
            .filter_map(|event| match event {
                DropEvent::UnfinishedCancellable { call }
                | DropEvent::UnfinishedNotCancellable { call } => Some(call.start_idx()),
                _ => None,
            })
            .collect()
    }
}

pub(super) struct AccessDropEventDrainGuard {
    sink: UnboundedSender<DropEvent>,
    pending: VecDeque<DropEvent>,
    current: Option<DropEvent>,
    disarmed: bool,
}

impl AccessDropEventDrainGuard {
    pub(super) fn new(sink: UnboundedSender<DropEvent>, events: Vec<DropEvent>) -> Self {
        Self {
            sink,
            pending: events.into(),
            current: None,
            disarmed: false,
        }
    }

    pub fn start_next(&mut self) -> bool {
        debug_assert!(self.current.is_none());
        self.current = self.pending.pop_front();
        self.current.is_some()
    }

    pub async fn record_cancellation(
        &mut self,
        oplog: Arc<dyn Oplog>,
    ) -> Result<DurableFunctionType, TerminalCallError> {
        let DropEvent::UnfinishedCancellable { call } = self.current_mut() else {
            unreachable!("cancellation drain requires an unfinished cancellable call");
        };
        let context = call.trap_context();
        let function_type = call.function_type().clone();
        call.wait_request_upload()
            .await
            .map_err(|error| TerminalCallError::new(error, context))?;
        call.append_cancelled_with_oplog(oplog, None)
            .await
            .map_err(|error| TerminalCallError::new(error, context))?;
        // Neutralize before the next await: a torn scope close must not append again.
        let live_call_permit = call.live_call_permit.take();
        self.replace_current(DropEvent::AwaitCompletionMarker {
            receipt: None,
            trap_context: context,
            live_call_permit,
        });
        Ok(function_type)
    }

    fn current_mut(&mut self) -> &mut DropEvent {
        self.current
            .as_mut()
            .expect("access dropped-call drain has an active event")
    }

    fn replace_current(&mut self, event: DropEvent) {
        self.current = Some(event);
    }

    fn finish_current(&mut self) {
        self.current = None;
    }

    pub(super) fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for AccessDropEventDrainGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        if let Some(event) = self.current.take() {
            let _ = self.sink.send(event);
        }
        while let Some(event) = self.pending.pop_front() {
            let _ = self.sink.send(event);
        }
    }
}
/// Drains the worker's currently queued dropped-call events and records their durable effects
/// (cancellable drops as `Cancelled`, deferred terminal joins, scope closes, span finishes).
///
/// Called from the next safe worker-access window after the events were enqueued — the start of
/// every `&mut ctx` durable call ([`DurableCallSession::begin`]). The helper deliberately drains only
/// currently available events; callers decide where to wait for more work.
pub async fn drain_queued_dropped_call_events<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
) -> Result<usize, TerminalCallError> {
    let mut recorded = 0;
    while let Some(event) = ctx.state.dropped_call_events.take_next() {
        let sink = ctx
            .state
            .dropped_call_event_sender()
            .expect("worker cleanup queue");
        let mut drain = AccessDropEventDrainGuard::new(sink, vec![event]);
        drain.start_next();
        if let DropEvent::UnfinishedCancellable { call } = drain.current_mut()
            && call.cancellation_recorder.is_some()
        {
            let context = call.trap_context();
            let function_type = drain.record_cancellation(ctx.state.oplog.clone()).await?;
            ctx.end_durable_function(&function_type, false)
                .await
                .map_err(|error| TerminalCallError::new(error, context))?;
        } else {
            let event = drain.current.take().expect("active cleanup event");
            record_dropped_call_event(ctx, event).await?;
        }
        drain.finish_current();
        drain.disarm();
        recorded += 1;
    }
    Ok(recorded)
}

async fn record_dropped_call_event<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    event: DropEvent,
) -> Result<(), TerminalCallError> {
    match event {
        DropEvent::UnfinishedCancellable { call } => {
            let context = call.trap_context();
            call.wait_request_upload()
                .await
                .map_err(|err| TerminalCallError::new(err, context))?;
            call.append_cancelled(ctx, None)
                .await
                .map_err(|err| TerminalCallError::new(err, context))?;
        }
        DropEvent::LeftIncomplete { .. } => {}
        DropEvent::UnfinishedNotCancellable { call } => {
            return Err(TerminalCallError::new(
                WorkerExecutorError::runtime(format!(
                    "non-cancellable durable call {} dropped without finish/cancel",
                    call.start_idx()
                )),
                call.trap_context(),
            ));
        }
        DropEvent::CleanupAfterTerminal {
            function_type,
            terminal,
            trap_context,
            // Bound (not `_`) so the permit is released only at the end of this arm, after the
            // terminal join and scope close.
            live_call_permit: _live_call_permit,
        } => {
            if let Some(terminal) = terminal {
                let joined = terminal.await.map_err(|err| {
                    WorkerExecutorError::runtime(format!(
                        "durable call terminal recorder task failed: {err}"
                    ))
                });
                match joined {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) | Err(err) => {
                        return Err(TerminalCallError::new(err, trap_context));
                    }
                }
            }
            ctx.end_durable_function(&function_type, false)
                .await
                .map_err(|err| TerminalCallError::new(err, trap_context))?;
        }
        DropEvent::AwaitCompletionMarker {
            mut receipt,
            trap_context,
            // Bound (not `_`) so the permit is released only at the end of this arm, after the
            // marker append is joined.
            live_call_permit: _live_call_permit,
        } => {
            if let Some(receipt) = &mut receipt {
                await_marker_receipt(receipt)
                    .await
                    .map_err(|err| TerminalCallError::new(err, trap_context))?;
            }
        }
        DropEvent::SettleCustomInvocationBegin {
            lifecycle,
            terminal,
            cancelled_start,
        } => {
            let cancelled_start = if let Some(terminal) = terminal {
                terminal
                    .await
                    .map_err(|err| {
                        TerminalCallError::new(
                            WorkerExecutorError::runtime(format!(
                                "custom invocation cancellation recorder task failed: {err}"
                            )),
                            ambient_trap_context(ctx),
                        )
                    })?
                    .map_err(|err| TerminalCallError::new(err, ambient_trap_context(ctx)))?
            } else {
                cancelled_start
            };
            if let Some(start_index) = cancelled_start {
                ctx.state.active_custom_invocations.remove(&start_index);
            }
            lifecycle.release_initiation();
        }
        DropEvent::DiscardRpcBinding { cleanup } => {
            cleanup
                .finish(ctx)
                .map_err(|err| TerminalCallError::new(err, ambient_trap_context(ctx)))?;
        }
        DropEvent::FinishP3HttpSpan { cleanup } => {
            let mut drain = AccessDropEventDrainGuard::new(
                ctx.state
                    .dropped_call_event_sender()
                    .expect("worker cleanup queue"),
                vec![DropEvent::FinishP3HttpSpan { cleanup }],
            );
            drain.start_next();
            let DropEvent::FinishP3HttpSpan { cleanup } = drain.current_mut() else {
                unreachable!("HTTP cleanup guard contains the HTTP cleanup event");
            };
            let result = async {
                cleanup.progress.clone().await?;
                finish_span_in_memory(ctx, &cleanup.finished.span_id)
            }
            .await;
            drain.finish_current();
            drain.disarm();
            result.map_err(|err| TerminalCallError::new(err, ambient_trap_context(ctx)))?;
        }
        DropEvent::DisposeToolProducer {
            mut disposal,
            trap_context,
        } => {
            disposal
                .finish(ctx)
                .await
                .map_err(|error| TerminalCallError::new(error, trap_context))?;
        }
        DropEvent::CancelDroppedDurableInput { cancellation } => {
            let result = cancel_dropped_durable_input_initiation(
                &mut InlineInitiationAccess::new(ctx),
                &cancellation,
            )
            .await;
            result.map_err(|error| TerminalCallError::new(error, ambient_trap_context(ctx)))?;
        }
        DropEvent::DurableInputDisposalFailed {
            error,
            trap_context,
        } => return Err(TerminalCallError::new(error, trap_context)),
    }
    Ok(())
}

pub(crate) async fn cancel_dropped_durable_input_access<T, D, Ctx>(
    store: &(impl DurableAccess<T, D> + ?Sized),
    get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
    cancellation: &DroppedDurableInput,
) -> Result<(), WorkerExecutorError>
where
    T: 'static,
    D: HasData + ?Sized,
    Ctx: WorkerCtx,
{
    cancel_dropped_durable_input_initiation(
        &mut InlineInitiationAccess::new(&mut AccessorContext::new(store, get_ctx)),
        cancellation,
    )
    .await
}

pub(crate) async fn cancel_dropped_durable_input_initiation<Ctx: WorkerCtx>(
    access: &mut impl InitiationAccess<Ctx>,
    cancellation: &DroppedDurableInput,
) -> Result<(), WorkerExecutorError> {
    let deferred = cancellation.clone();
    if access
        .window(move |ctx| deferred.defer_if_replaying(ctx))
        .await??
    {
        return Ok(());
    }
    process_pending_replay_events_initiation(access).await?;
    cancellation
        .cancel()
        .await
        .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))
}

/// [`DurableWorkerCtx::continue_live_at_replay_tail`] for host code that reaches the Store
/// through short access windows. Returns `false` when replay resumed instead.
pub(crate) async fn continue_live_at_replay_tail_access<T, D, Ctx>(
    store: &(impl DurableAccess<T, D> + ?Sized),
    get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
    replay_ended: bool,
    expected: String,
) -> Result<bool, WorkerExecutorError>
where
    T: 'static,
    D: HasData + ?Sized,
    Ctx: WorkerCtx,
{
    let transition = store.with(|mut access| {
        get_ctx(access.data_mut()).prepare_live_continuation_at_replay_tail(replay_ended, expected)
    });
    match transition.await? {
        BeginReplayToLive::ReplayResumed => Ok(false),
        BeginReplayToLive::Pending(pending) => {
            let primary = pending.role() == ReplayToLiveRole::PrimaryAgent;
            finish_prepared_access_to_live_at(pending, primary, store, get_ctx, None)
                .await?
                .require_live()?;
            Ok(true)
        }
    }
}

/// Waits for the natural end of replay and for an invocation that the recorded history did not
/// close ([`ReplayState::await_unclosed_invocation`]), and switches the Store to live there, so a
/// guest drop whose cancellation the recorded run never persisted can record it live.
pub(crate) async fn continue_live_at_natural_tail_end_access<T, D, Ctx>(
    store: &(impl DurableAccess<T, D> + ?Sized),
    get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
    replay: &ReplayState,
    activity: &TailActivity,
    operation: &str,
    boundary: Option<golem_common::model::oplog::payload::types::SerializableToolAdmissionRefusal>,
) -> Result<(), WorkerExecutorError>
where
    T: 'static,
    D: HasData + ?Sized,
    Ctx: WorkerCtx,
{
    let primary =
        store.with(|mut access| get_ctx(access.data_mut()).runtime == OwnerRuntime::Agent);
    loop {
        replay.await_natural_tail_end(Some(activity)).await?;
        if primary {
            replay.await_unclosed_invocation(activity).await;
        }
        let transition = store.with(|mut access| {
            get_ctx(access.data_mut())
                .prepare_live_continuation_at_replay_tail(true, operation.to_string())
        });
        match transition.await? {
            BeginReplayToLive::ReplayResumed => continue,
            BeginReplayToLive::Pending(pending) => {
                finish_prepared_access_to_live_at(
                    pending,
                    primary,
                    store,
                    get_ctx,
                    boundary.clone(),
                )
                .await?
                .require_live()?;
                return Ok(());
            }
        }
    }
}

/// Accessor-window variant of [`drain_queued_dropped_call_events`]. It drains the queue from a short
/// worker-state window, records `Cancelled` entries using owned oplog handles outside the window,
/// then closes the durable-function scope.
pub async fn drain_dropped_call_events_access<T, D, Ctx>(
    store: &Accessor<T, D>,
    get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
) -> Result<usize, TerminalCallError>
where
    T: 'static,
    D: HasData + ?Sized,
    Ctx: WorkerCtx,
{
    drain_dropped_call_events_context(store, get_ctx).await
}

pub(in crate::durable_host) async fn drain_dropped_call_events_context<T, D, Ctx>(
    store: &(impl DurableAccess<T, D> + ?Sized),
    get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
) -> Result<usize, TerminalCallError>
where
    T: 'static,
    D: HasData + ?Sized,
    Ctx: WorkerCtx,
{
    let context = store.with(|mut access| ambient_trap_context(get_ctx(access.data_mut())));
    drain_dropped_call_events_initiation(&mut InlineInitiationAccess::new(
        &mut AccessorContext::new(store, get_ctx),
    ))
    .await
    .map_err(|error| TerminalCallError::new(error, context))?
}

/// The outer error is a transport failure before the queue and its trap context were captured.
pub(in crate::durable_host) async fn drain_dropped_call_events_initiation<Ctx: WorkerCtx>(
    access: &mut impl InitiationAccess<Ctx>,
) -> Result<Result<usize, TerminalCallError>, WorkerExecutorError> {
    let (oplog, mut drain, context) = access
        .window(|ctx| {
            let sink = ctx
                .state
                .dropped_call_event_sender()
                .expect("dropped-call event sender is always available");
            let events = ctx.state.dropped_call_events.take_all();
            (
                ctx.state.oplog.clone(),
                AccessDropEventDrainGuard::new(sink, events),
                ambient_trap_context(ctx),
            )
        })
        .await?;
    let mut recorded = 0;
    let mut first_error = None;
    while drain.start_next() {
        match drain.current_mut() {
            DropEvent::UnfinishedCancellable { call } => {
                let context = call.trap_context();
                let result = drain.record_cancellation(oplog.clone()).await;
                match result {
                    Ok(function_type) => {
                        if let Err(err) =
                            end_durable_function_initiation(access, function_type, false).await
                            && first_error.is_none()
                        {
                            first_error = Some(TerminalCallError::new(err, context));
                        }
                        recorded += 1;
                    }
                    Err(err) => {
                        if first_error.is_none() {
                            first_error = Some(err);
                        }
                    }
                }
            }
            DropEvent::LeftIncomplete { .. } => {}
            DropEvent::UnfinishedNotCancellable { call } => {
                let context = call.trap_context();
                let start_idx = call.start_idx();
                first_error.get_or_insert_with(|| {
                    TerminalCallError::new(
                        WorkerExecutorError::runtime(format!(
                            "non-cancellable durable call {start_idx} dropped without finish/cancel"
                        )),
                        context,
                    )
                });
            }
            DropEvent::CleanupAfterTerminal {
                function_type,
                terminal,
                trap_context,
                // Left in place: the permit stays owned by the event, so it survives a torn drain
                // (the event is re-queued with the permit) and is released when the event is
                // finished or dropped.
                live_call_permit: _,
            } => {
                let function_type = function_type.clone();
                let trap_context = *trap_context;
                let mut terminal_recorded = true;
                if let Some(handle) = terminal {
                    match handle.await.map_err(|err| {
                        WorkerExecutorError::runtime(format!(
                            "durable call terminal recorder task failed: {err}"
                        ))
                    }) {
                        Ok(Ok(())) => {
                            *terminal = None;
                        }
                        Ok(Err(err)) | Err(err) => {
                            if first_error.is_none() {
                                first_error = Some(TerminalCallError::new(err, trap_context));
                            }
                            terminal_recorded = false;
                        }
                    }
                }
                if terminal_recorded {
                    if let Err(err) =
                        end_durable_function_initiation(access, function_type, false).await
                    {
                        if first_error.is_none() {
                            first_error = Some(TerminalCallError::new(err, trap_context));
                        }
                    } else {
                        recorded += 1;
                    }
                }
            }
            DropEvent::AwaitCompletionMarker {
                receipt,
                trap_context,
                // Left in place: the permit stays owned by the event, so it survives a torn drain
                // (the event is re-queued with the permit) and is released when the event is
                // finished or dropped.
                live_call_permit: _,
            } => {
                let trap_context = *trap_context;
                if let Some(pending) = receipt {
                    match await_marker_receipt(pending).await {
                        Ok(()) => {
                            *receipt = None;
                            recorded += 1;
                        }
                        Err(err) => {
                            if first_error.is_none() {
                                first_error = Some(TerminalCallError::new(err, trap_context));
                            }
                        }
                    }
                } else {
                    recorded += 1;
                }
            }
            DropEvent::SettleCustomInvocationBegin {
                lifecycle,
                terminal,
                cancelled_start,
            } => {
                if let Some(handle) = terminal {
                    match handle.await.map_err(|err| {
                        WorkerExecutorError::runtime(format!(
                            "custom invocation cancellation recorder task failed: {err}"
                        ))
                    }) {
                        Ok(Ok(start_index)) => {
                            *terminal = None;
                            *cancelled_start = start_index;
                            recorded += 1;
                        }
                        Ok(Err(err)) | Err(err) => {
                            if first_error.is_none() {
                                first_error = Some(TerminalCallError::new(err, context));
                            }
                        }
                    }
                }
                if terminal.is_none() {
                    if let Some(start_index) = *cancelled_start {
                        if let Err(error) = access
                            .window(move |ctx| {
                                ctx.state.active_custom_invocations.remove(&start_index);
                            })
                            .await
                        {
                            return Ok(Err(first_error
                                .unwrap_or_else(|| TerminalCallError::new(error, context))));
                        }
                        *cancelled_start = None;
                    }
                    lifecycle.release_initiation();
                }
            }
            DropEvent::DiscardRpcBinding { cleanup } => {
                let cleanup = cleanup.clone();
                let result = access
                    .window(move |ctx| cleanup.finish(ctx))
                    .await
                    .and_then(|result| result);
                if let Err(error) = result {
                    if first_error.is_none() {
                        first_error = Some(TerminalCallError::new(error, context));
                    }
                } else {
                    recorded += 1;
                }
            }
            DropEvent::FinishP3HttpSpan { cleanup } => {
                let result = async {
                    cleanup.progress.clone().await?;
                    let span_id = cleanup.finished.span_id.clone();
                    access
                        .window(move |ctx| finish_span_in_memory(ctx, &span_id))
                        .await?
                }
                .await;
                if let Err(error) = result {
                    if first_error.is_none() {
                        first_error = Some(TerminalCallError::new(error, context));
                    }
                } else {
                    recorded += 1;
                }
            }
            DropEvent::DisposeToolProducer {
                disposal,
                trap_context,
            } => {
                if let Err(error) = disposal.finish_initiation(access).await {
                    if first_error.is_none() {
                        first_error = Some(TerminalCallError::new(error, *trap_context));
                    }
                } else {
                    recorded += 1;
                }
            }
            DropEvent::CancelDroppedDurableInput { cancellation } => {
                if let Err(error) =
                    cancel_dropped_durable_input_initiation(access, cancellation).await
                {
                    if first_error.is_none() {
                        first_error = Some(TerminalCallError::new(error, context));
                    }
                } else {
                    recorded += 1;
                }
            }
            DropEvent::DurableInputDisposalFailed {
                error,
                trap_context,
            } => {
                if first_error.is_none() {
                    first_error = Some(TerminalCallError::new(error.clone(), *trap_context));
                }
            }
        }
        drain.finish_current();
    }
    if let Some(err) = first_error {
        return Ok(Err(err));
    }
    drain.disarm();
    Ok(Ok(recorded))
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::tests::InMemoryOplog;
    use super::*;
    use golem_common::model::environment::EnvironmentId;
    use golem_common::model::oplog::{SpanFinished, SpanOutcome};
    use golem_common::model::regions::DeletedRegions;
    use golem_common::model::{AgentId, OwnedAgentId};
    use test_r::test;

    fn noop() -> OplogEntry {
        OplogEntry::RemoveRetryPolicy {
            timestamp: Timestamp::now_utc(),
            entity_parent_start_index: None,
            name: "test-policy".to_string(),
            invocation_id: None,
        }
    }

    fn finished() -> SpanFinished {
        SpanFinished {
            span_id: SpanId::generate(),
            finished_at: "2025-03-12T13:14:15.123Z".parse().unwrap(),
            outcome: SpanOutcome::Abandoned,
        }
    }

    pub(crate) async fn cleanup_recorder(
        oplog: Arc<dyn Oplog>,
        live: bool,
        persisted: bool,
    ) -> (
        HttpSpanCleanupRecorder,
        tokio::sync::mpsc::UnboundedReceiver<DropEvent>,
    ) {
        let replay = ReplayState::new_for_owner(
            OwnedAgentId {
                environment_id: EnvironmentId::new(),
                agent_id: AgentId::from_parts(7, 1),
            },
            oplog.clone(),
            DeletedRegions::default(),
            None,
            crate::durable_host::tool::operation::OwnerToolOperations::new(),
            oplog.current_oplog_index().await,
            None,
            false,
            crate::durable_host::replay_state::ReplayOverlap::SERIAL,
        )
        .await
        .unwrap();
        cleanup_recorder_for_store(
            oplog,
            replay,
            StoreReplayState::incomplete_entity_for_test(Arc::new(
                std::sync::atomic::AtomicBool::new(live),
            )),
            persisted,
        )
    }

    pub(in crate::durable_host) fn cleanup_recorder_for_store(
        oplog: Arc<dyn Oplog>,
        replay: ReplayState,
        store_replay_state: StoreReplayState,
        persisted: bool,
    ) -> (
        HttpSpanCleanupRecorder,
        tokio::sync::mpsc::UnboundedReceiver<DropEvent>,
    ) {
        let (sink, receiver) = tokio::sync::mpsc::unbounded_channel();
        (
            HttpSpanCleanupRecorder {
                oplog,
                replay,
                store_replay_state,
                persisted,
                parent: None,
                send_start_index: OplogIndex::from_u64(17),
                sink,
            },
            receiver,
        )
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn http_cleanup_respects_the_recorded_send_close_owner() {
        for terminal_kind in ["closing-end", "cancelled", "open-end"] {
            let oplog = Arc::new(InMemoryOplog::new());
            oplog.add(noop()).await.unwrap();
            let send_index = oplog.add(OplogEntry::Start {
                timestamp: Timestamp::now_utc(),
                parent_start_index: None,
                function_name: golem_common::model::oplog::host_functions::P3HttpClientSend::HOST_FUNCTION_NAME,
                invocation_id: None,
                observational_owner: None,
                request: Some(OplogPayload::Inline(Box::new(golem_common::model::oplog::HostRequestNoInput {}.into()))),
                durable_function_type: DurableFunctionType::WriteRemote,
                span_started: None,
                denial: None,
            }).await.unwrap();
            let close = finished();
            let terminal = if terminal_kind == "cancelled" {
                OplogEntry::Cancelled {
                    timestamp: Timestamp::now_utc(),
                    start_index: send_index,
                    partial: None,
                    span_finished: Some(close.clone()),
                    awaited_rpc_binding: None,
                }
            } else {
                OplogEntry::End {
                    timestamp: Timestamp::now_utc(),
                    start_index: send_index,
                    response: Some(OplogPayload::Inline(Box::new(
                        golem_common::model::oplog::HostResponseGolemApiUnit { result: Ok(()) }
                            .into(),
                    ))),
                    forced_commit: false,
                    span_finished: (terminal_kind == "closing-end").then(|| close.clone()),
                    span_attributes: None,
                }
            };
            oplog.add(terminal).await.unwrap();
            for live in [true, false] {
                let (recorder, mut events) = cleanup_recorder(oplog.clone(), live, true).await;
                let before = oplog.length().await.unwrap();
                recorder.for_start(send_index).record(close.clone());
                let DropEvent::FinishP3HttpSpan { cleanup } = events.recv().await.unwrap() else {
                    panic!("cleanup event");
                };
                cleanup.progress.await.unwrap();
                assert_eq!(
                    oplog.length().await.unwrap(),
                    before + u64::from(live && terminal_kind == "open-end")
                );
                assert!(events.try_recv().is_err());
            }
        }
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn http_cleanup_freezes_store_liveness_when_queued() {
        for live_at_drop in [true, false] {
            let oplog = Arc::new(InMemoryOplog::new());
            oplog.add(noop()).await.unwrap();
            let (mut recorder, mut events) =
                cleanup_recorder(oplog.clone(), live_at_drop, true).await;
            let local_live_tail = Arc::new(std::sync::atomic::AtomicBool::new(live_at_drop));
            recorder.store_replay_state =
                StoreReplayState::incomplete_entity_for_test(local_live_tail.clone());
            recorder.record(finished());
            local_live_tail.store(!live_at_drop, std::sync::atomic::Ordering::Release);
            let DropEvent::FinishP3HttpSpan { cleanup } = events.try_recv().unwrap() else {
                panic!("cleanup event");
            };
            cleanup.progress.await.unwrap();
            assert_eq!(oplog.length().await.unwrap(), 1 + u64::from(live_at_drop));
        }
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn http_cleanup_receipt_survives_cancelled_drain_and_keeps_drop_time() {
        for cancel_before_actor_finishes in [true, false] {
            let (reached, mut reached_rx) = tokio::sync::mpsc::unbounded_channel();
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            let oplog = Arc::new(InMemoryOplog::with_end_gate(reached, gate.clone()));
            oplog.add(noop()).await.unwrap();
            let (mut recorder, mut receiver) = cleanup_recorder(oplog.clone(), true, true).await;
            // Hold the ordered writer before the hint. Polling cleanup must submit its append
            // and park on that receipt, not merely leave an unstarted future in the queue.
            let preceding = oplog.enqueue_add(OplogEntry::End {
                timestamp: Timestamp::now_utc(),
                start_index: OplogIndex::INITIAL,
                response: None,
                forced_commit: false,
                span_finished: None,
                span_attributes: None,
            });
            reached_rx.recv().await.unwrap();
            recorder.parent = Some(OplogIndex::from_u64(8));
            let sink = recorder.sink.clone();
            let closed = finished();
            recorder.record(closed.clone());
            let event = receiver.try_recv().unwrap();
            let mut drain = AccessDropEventDrainGuard::new(sink, vec![event]);
            assert!(drain.start_next());
            let DropEvent::FinishP3HttpSpan { cleanup } = drain.current_mut() else {
                panic!("expected cleanup");
            };
            assert!(futures::poll!(cleanup.progress.clone()).is_pending());
            assert_eq!(oplog.length().await.unwrap(), 1);
            if !cancel_before_actor_finishes {
                gate.add_permits(1);
                cleanup.progress.clone().await.unwrap();
            }
            drop(drain);
            if cancel_before_actor_finishes {
                gate.add_permits(1);
            }
            preceding.await.unwrap();
            let DropEvent::FinishP3HttpSpan { cleanup } = receiver.try_recv().unwrap() else {
                panic!("cancelled drain must retain cleanup");
            };
            cleanup.progress.clone().await.unwrap();
            cleanup.progress.await.unwrap();
            assert!(receiver.try_recv().is_err());
            assert_eq!(oplog.length().await.unwrap(), 3);
            let hint = oplog.read(OplogIndex::from_u64(3)).await.unwrap();
            assert!(
                matches!(hint, OplogEntry::SpanClosed { timestamp, entity_parent_start_index: Some(parent), resource_start_index: Some(start_index), span_finished }
                if start_index == OplogIndex::from_u64(17) && parent == OplogIndex::from_u64(8) && timestamp == closed.finished_at && span_finished == closed)
            );
        }
    }

    #[test]
    #[test_r::timeout("30s")]
    async fn http_cleanup_hint_does_not_block_an_existing_call_without_a_drop() {
        let oplog = Arc::new(InMemoryOplog::new());
        oplog.add(noop()).await.unwrap();
        let other_name = HostFunctionName::Custom("other-read".to_string());
        let other_index = oplog
            .add(OplogEntry::Start {
                timestamp: Timestamp::now_utc(),
                parent_start_index: None,
                observational_owner: None,
                function_name: other_name.clone(),
                invocation_id: None,
                request: Some(OplogPayload::Inline(Box::new(
                    golem_common::model::oplog::HostRequestNoInput {}.into(),
                ))),
                durable_function_type: DurableFunctionType::ReadRemote,
                span_started: None,
                denial: None,
            })
            .await
            .unwrap();
        let closed = finished();
        let (live, mut live_events) = cleanup_recorder(oplog.clone(), true, true).await;
        live.record(closed.clone());
        let DropEvent::FinishP3HttpSpan { cleanup } = live_events.try_recv().unwrap() else {
            panic!("expected cleanup")
        };
        cleanup.progress.await.unwrap();
        let other_end = oplog
            .add(OplogEntry::End {
                timestamp: Timestamp::now_utc(),
                start_index: other_index,
                response: None,
                forced_commit: false,
                span_finished: None,
                span_attributes: None,
            })
            .await
            .unwrap();
        let (recorder, _events) = cleanup_recorder(oplog.clone(), false, true).await;
        let replay = recorder.replay.clone();
        let crate::durable_host::replay_state::ReplayStartClaimOutcome::Claimed { handle, .. } =
            replay
                .claim_start_or_replay_end(crate::durable_host::replay_state::StartClaim::unowned(
                    &other_name,
                    &DurableFunctionType::ReadRemote,
                ))
                .await
                .unwrap()
        else {
            panic!("expected existing call Start");
        };
        let result = replay.await_resolution_outcome(handle).await.unwrap();
        assert!(
            matches!(result, ResolutionOutcome::Resolved(Resolution::Completed { end_idx, .. }) if end_idx == other_end)
        );
        assert_eq!(oplog.length().await.unwrap(), 4);
    }

    #[test]
    async fn http_cleanup_snapshot_provenance_suppresses_live_and_replay_work() {
        for live in [true, false] {
            let oplog = Arc::new(InMemoryOplog::new());
            oplog.add(noop()).await.unwrap();
            let (recorder, mut receiver) = cleanup_recorder(oplog.clone(), live, false).await;
            recorder.record(finished());
            let DropEvent::FinishP3HttpSpan { cleanup } = receiver.try_recv().unwrap() else {
                panic!("expected cleanup")
            };
            cleanup.progress.await.unwrap();
            assert_eq!(oplog.length().await.unwrap(), 1);
        }
    }
}

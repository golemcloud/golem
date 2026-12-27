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
use crate::worker::suspension::GuestBlockWaiter;

#[derive(Debug)]
pub struct MarkerReceipt(tokio::sync::oneshot::Receiver<Result<(), WorkerExecutorError>>);

impl MarkerReceipt {
    pub fn pending(
        receiver: tokio::sync::oneshot::Receiver<Result<(), WorkerExecutorError>>,
    ) -> Self {
        Self(receiver)
    }
}

fn marker_recorder_closed_error() -> WorkerExecutorError {
    WorkerExecutorError::runtime("completion-marker recorder dropped a command without replying")
}

#[derive(Debug, Clone, Copy)]
pub(super) enum CompletionMarkerKind {
    Delivered,
    Discarded,
}

#[derive(Debug)]
pub enum OrderedAppend {
    Task(tokio::task::JoinHandle<Result<(), WorkerExecutorError>>),
    Receipt(oneshot::Receiver<Result<(), WorkerExecutorError>>),
}

impl From<tokio::task::JoinHandle<Result<(), WorkerExecutorError>>> for OrderedAppend {
    fn from(task: tokio::task::JoinHandle<Result<(), WorkerExecutorError>>) -> Self {
        Self::Task(task)
    }
}

impl Future for OrderedAppend {
    type Output = Result<Result<(), WorkerExecutorError>, tokio::task::JoinError>;

    fn poll(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        match self.get_mut() {
            Self::Task(task) => Pin::new(task).poll(cx),
            Self::Receipt(receipt) => Pin::new(receipt).poll(cx).map(|result| {
                Ok(result.unwrap_or_else(|error| {
                    Err(WorkerExecutorError::runtime(format!(
                        "durable effect coordinator stopped without a receipt: {error}"
                    )))
                }))
            }),
        }
    }
}

impl OrderedAppend {
    async fn wait(self) -> Result<(), WorkerExecutorError> {
        self.await.map_err(|err| {
            WorkerExecutorError::runtime(format!("ordered oplog append task failed: {err}"))
        })?
    }
}

/// Records successful-completion delivery markers in the exact order their guest boundaries occur.
/// Delivered markers reserve their oplog position synchronously from Wasmtime's terminal observer.
/// Discards of pending terminals wait for persistence success before reserving a position.
#[derive(Clone)]
pub struct CompletionMarkerRecorder {
    oplog: Arc<dyn Oplog>,
    replay_state: ReplayState,
    runtime: Option<Arc<crate::worker::suspension::RuntimeStore>>,
}

impl std::fmt::Debug for CompletionMarkerRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompletionMarkerRecorder")
            .field("oplog", &self.oplog)
            .field("replay_state", &self.replay_state)
            .finish_non_exhaustive()
    }
}

impl CompletionMarkerRecorder {
    pub fn new(oplog: Arc<dyn Oplog>, replay_state: ReplayState) -> Self {
        Self {
            oplog,
            replay_state,
            runtime: None,
        }
    }

    pub(crate) fn for_store(
        mut self,
        runtime: Option<Arc<crate::worker::suspension::RuntimeStore>>,
    ) -> Self {
        self.runtime = runtime;
        self
    }

    pub(super) fn record(
        &self,
        start_idx: OplogIndex,
        kind: CompletionMarkerKind,
        pending_append: Option<OrderedAppend>,
    ) -> MarkerReceipt {
        let entry = match kind {
            CompletionMarkerKind::Delivered => OplogEntry::CompletionDelivered {
                timestamp: Timestamp::now_utc(),
                start_index: start_idx,
            },
            CompletionMarkerKind::Discarded => OplogEntry::CompletionDiscarded {
                timestamp: Timestamp::now_utc(),
                start_index: start_idx,
            },
        };

        // Guest delivery reserves its position before Wasmtime enters the guest callback.
        // A torn pending terminal has not proved successful completion: enqueue its discard
        // only after persistence succeeds, so an append failure cannot leave an orphan marker.
        let deferred_discard =
            matches!(kind, CompletionMarkerKind::Discarded) && pending_append.is_some();
        let marker_append = (!deferred_discard).then(|| self.oplog.enqueue_add(entry.clone()));
        let oplog = self.oplog.clone();
        let replay_state = self.replay_state.clone();
        let (done, receipt) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if let Some(append) = pending_append
                && let Err(error) = append.wait().await
            {
                let _ = done.send(Err(error));
                return;
            }
            let marker_append = marker_append.unwrap_or_else(|| oplog.enqueue_add(entry));
            // Reported, not panicked: the process is built with `panic = "abort"`, so panicking
            // in this task would take the whole executor down over one agent. The awaiter
            // classifies a fenced marker as `ShardLost` and gives that agent up on its own.
            let marker_idx = match marker_append.await {
                Ok(index) => index,
                Err(error) => {
                    let _ = done.send(Err(error.into()));
                    return;
                }
            };
            match kind {
                CompletionMarkerKind::Delivered => {
                    replay_state.record_delivered_completion(start_idx, marker_idx)
                }
                CompletionMarkerKind::Discarded => {
                    replay_state.record_discarded_completion(start_idx, marker_idx)
                }
            }
            let _ = done.send(Ok(()));
        });
        MarkerReceipt::pending(receipt)
    }
}

pub(super) struct CompletionMarkerRecord {
    pub(super) start_idx: OplogIndex,
    pub(super) recorder: CompletionMarkerRecorder,
}

/// Tells a torn armed delivery apart from a guest discard. A `Store` being unloaded (worker
/// interrupt, simulated crash, retry, eviction) or an executor shutting down drops every host
/// future it still owns, including tokens and terminal guards armed between a persisted `End`
/// and its guest delivery. That tear abandons the whole execution rather than discarding one
/// completion, so it must leave the `End` markerless — replay tail-gates it and delivers it to
/// the re-executed guest — instead of recording `CompletionDiscarded`, which would withhold the
/// completion from a guest that never saw it.
#[derive(Clone)]
pub struct TeardownProbe {
    executor_shutdown: tokio_util::sync::CancellationToken,
    runtime_teardown: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl TeardownProbe {
    pub fn new(
        executor_shutdown: tokio_util::sync::CancellationToken,
        runtime_teardown: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        Self {
            executor_shutdown,
            runtime_teardown,
        }
    }

    /// A probe that never reports teardown, for tokens whose tear can only be guest-initiated.
    #[cfg(test)]
    pub(super) fn never() -> Self {
        Self::new(
            tokio_util::sync::CancellationToken::new(),
            Arc::new(|| false),
        )
    }

    pub(super) fn is_executor_shutting_down(&self) -> bool {
        self.executor_shutdown.is_cancelled()
    }

    pub(super) fn is_runtime_tearing_down(&self) -> bool {
        (self.runtime_teardown)()
    }

    pub fn is_tearing_down(&self) -> bool {
        self.is_executor_shutting_down() || self.is_runtime_tearing_down()
    }
}

impl CompletionMarkerRecord {
    pub(super) fn record(
        self,
        kind: CompletionMarkerKind,
        pending_append: Option<OrderedAppend>,
    ) -> MarkerReceipt {
        self.recorder.record(self.start_idx, kind, pending_append)
    }
}

pub async fn await_marker_receipt(receipt: &mut MarkerReceipt) -> Result<(), WorkerExecutorError> {
    (&mut receipt.0)
        .await
        .map_err(|_| marker_recorder_closed_error())?
}

fn receipt_for_pending_append(append: OrderedAppend) -> MarkerReceipt {
    let (done, receipt) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = done.send(append.wait().await);
    });
    MarkerReceipt::pending(receipt)
}

pub(super) fn task_for_marker_receipt(
    mut receipt: MarkerReceipt,
) -> tokio::task::JoinHandle<Result<(), WorkerExecutorError>> {
    tokio::spawn(async move { await_marker_receipt(&mut receipt).await })
}

/// A deferred guest-delivery token returned by [`DurableCallSession::complete_access_deferred`] /
/// [`DurableCallSession::replay_access_deferred`] for call sites whose result crosses one more fallible
/// boundary *after* the durable terminal is recorded — a second-stage channel send to the guest
/// task, a span finish plus resource-state transition before the host method returns, or a wire
/// conversion. The plain `complete_access` boundary (the accessor terminal itself) is too early
/// for those sites: the guest can silently discard the persisted completion between the `End`
/// and the real delivery, which replay would otherwise deliver.
///
/// Live, the token stays armed after the `End` is persisted and the durable scope is closed:
/// - [`Self::delivered`] — the final guest-facing transfer succeeded; records a
///   `CompletionDelivered` marker at that boundary.
/// - [`Self::suppress`] — a post-`End` error is observed by the caller (the worker traps); no
///   marker.
/// - [`Self::discarded`] — the caller detected a silent discard (e.g. the guest dropped the
///   receiving end of the delivery channel); appends exactly one `CompletionDiscarded` marker
///   inline and returns once it is durable.
/// - `Drop` while armed — the delivering future itself was torn; spawns exactly one owned marker
///   append (ordered after the pending terminal) and hands its join plus
///   the in-flight [`LiveCallPermit`] to the drain queue via [`DropEvent::AwaitCompletionMarker`],
///   so invocation settlement cannot overtake the append. A tear caused by runtime teardown
///   ([`TeardownProbe`]) settles like [`Self::suppress`] instead: the `End` stays markerless.
///
/// On replay the token mirrors the recorded delivery status. A discarded completion parks at its
/// delivery boundary. A delivered completion first lets the host-side post-`End` continuation run,
/// then [`Self::prepare_delivery`] consumes its exact `CompletionDelivered` marker and holds the
/// global replay cursor until [`Self::delivered`] observes the actual guest-facing boundary.
pub struct CompletionDelivery {
    pub(super) state: CompletionDeliveryState,
    /// The contract that the replayed `End` names.
    pub(super) tool_contract: Option<RecordedToolContract>,
}

pub(super) enum CompletionDeliveryState {
    /// Live, armed: the `End` is persisted and a torn/failed delivery must record a marker.
    Live(Box<LiveDelivery>),
    /// Live, but the call was not persisted: nothing to reconcile.
    Unarmed,
    /// Replay of a recorded terminal the guest observed (or must observe): see [`ReplayDelivery`]
    /// for the per-disposition gating.
    ReplayDelivered(ReplayDelivery),
    /// Replay of a recorded discarded completion: the caller must not deliver and parks at the
    /// delivery boundary.
    ReplayDiscarded,
    /// Consumed (`delivered`/`suppress`/`discarded`).
    Done,
}

/// How a replayed guest-observed terminal is gated before it may cross to the guest. Produced
/// from a [`ReplayDeliveryDisposition`] by [`CompletionDelivery::replay_delivered`].
pub(super) enum ReplayDelivery {
    /// A guest-observed terminal that never carries a marker: a cancelled call's recorded partial
    /// result, delivered at the guest-initiated (and therefore deterministic) cancellation point.
    /// Nothing to gate or reconcile.
    Immediate,
    /// A completed `End` with a recorded `CompletionDelivered` marker: delivery is gated on
    /// consuming that exact marker ([`CompletionDelivery::prepare_delivery`]).
    AtMarker {
        replay_state: ReplayState,
        start_index: OplogIndex,
        marker_index: OplogIndex,
        runtime: Option<Arc<crate::worker::suspension::RuntimeStore>>,
    },
    /// The marker was consumed: the token owns the global cursor gate until the actual guest
    /// boundary acknowledges it.
    Armed(crate::durable_host::replay_state::ReplayDeliveryBarrier),
    /// A completed `End` with no delivery marker: the recorded run crashed after the `End` became
    /// durable but before the completion crossed to the guest. Delivery is withheld until the
    /// replay tail naturally exhausts ([`ReplayState::await_natural_tail_end`]) — no tail entry
    /// can depend on the never-happened delivery (a marker would precede any dependent entry) —
    /// and the token then converts to live-armed so the eventual real delivery or discard records
    /// its marker durably.
    AtReplayTail(Box<LiveDelivery>),
}

impl ReplayDelivery {
    fn fail(self, reason: impl Into<String>) -> WorkerExecutorError {
        let reason = reason.into();
        match self {
            Self::Immediate => {}
            Self::AtMarker {
                replay_state,
                start_index,
                marker_index,
                ..
            } => replay_state.fail_completion_delivery(start_index, marker_index, reason.clone()),
            Self::Armed(barrier) => barrier.fail(reason.clone()),
            // A still-tail-gated token settles silently: no marker exists and none may be
            // appended during replay, so the `End` simply stays markerless and the next recovery
            // tail-gates it again — exactly the recorded state.
            Self::AtReplayTail(_) => {}
        }
        WorkerExecutorError::runtime(format!(
            "replay could not reproduce a recorded successful completion delivery: {reason}"
        ))
    }
}

/// Pure classification of how a replayed guest-observed terminal must be gated, produced by
/// [`super::call::classify_replay_resolution`] and consumed by
/// [`CompletionDelivery::replay_delivered`]. The direct (non-accessor) replay path rejects
/// [`Self::AtMarker`] (markers are recorded only on accessor paths) and ignores the gating
/// otherwise: a direct call's guest task is synchronously blocked inside the host call, so its
/// delivery coincides with the host return and has no pre-delivery divergence window.
#[derive(Debug, Clone, Copy)]
pub enum ReplayDeliveryDisposition {
    /// A cancelled call's recorded partial result: guest-initiated, never marker-bearing.
    Immediate,
    /// A completed `End` with its recorded `CompletionDelivered` marker.
    AtMarker(OplogIndex),
    /// A completed `End` without a delivery marker (the recorded run crashed after the `End`
    /// became durable but before the completion crossed to the guest).
    AtReplayTail,
}

pub(super) struct LiveDelivery {
    pub(super) marker: CompletionMarkerRecord,
    pub(super) trap_context: DurableCallTrapContext,
    /// Keeps the call counted as in flight (for positional-boundary and snapshot checks) until
    /// the token is consumed or its drain event is processed. Settlement itself waits for the
    /// marker because both invocation exit paths drain the drop-event queue — joining any
    /// [`DropEvent::AwaitCompletionMarker`] — before writing their final oplog state.
    pub(super) live_call_permit: Option<LiveCallPermit>,
    pub(super) cleanup_sink: Option<UnboundedSender<DropEvent>>,
    /// The terminal append reserved before any completion marker.
    pub(super) pending_append: Option<OrderedAppend>,
    /// Consulted when the armed token is torn: a teardown tear records no marker.
    pub(super) teardown: TeardownProbe,
}

impl CompletionDelivery {
    pub(super) fn with_tool_contract(mut self, contract: Option<RecordedToolContract>) -> Self {
        self.tool_contract = contract;
        self
    }

    pub fn tool_contract(&self) -> Option<RecordedToolContract> {
        self.tool_contract
    }

    /// Owns an accepted terminal until persistence completes. Cancellation leaves the receipt
    /// with this token so discard and teardown settlement cannot overtake the terminal.
    pub async fn wait_terminal(
        &mut self,
        terminal: impl Into<OrderedAppend>,
    ) -> Result<(), TerminalCallError> {
        let CompletionDeliveryState::Live(live) = &mut self.state else {
            panic!("only a live completion can own a pending terminal");
        };
        let trap_context = live.trap_context;
        live.pending_append = Some(terminal.into());
        let Some(terminal) = &mut live.pending_append else {
            unreachable!();
        };
        let result = terminal
            .await
            .map_err(|err| {
                WorkerExecutorError::runtime(format!("ordered oplog append task failed: {err}"))
            })
            .and_then(|result| result);
        live.pending_append = None;
        if result.is_err() {
            self.settle();
        }
        result.map_err(|err| TerminalCallError::new(err, trap_context))
    }

    pub fn live(
        start_index: OplogIndex,
        recorder: CompletionMarkerRecorder,
        trap_context: DurableCallTrapContext,
        cleanup_sink: UnboundedSender<DropEvent>,
        live_call_permit: LiveCallPermit,
        teardown: TeardownProbe,
    ) -> Self {
        Self {
            tool_contract: None,
            state: CompletionDeliveryState::Live(Box::new(LiveDelivery {
                marker: CompletionMarkerRecord {
                    start_idx: start_index,
                    recorder,
                },
                trap_context,
                live_call_permit: Some(live_call_permit),
                cleanup_sink: Some(cleanup_sink),
                pending_append: None,
                teardown,
            })),
        }
    }

    pub(in crate::durable_host) fn unarmed() -> Self {
        Self {
            tool_contract: None,
            state: CompletionDeliveryState::Unarmed,
        }
    }

    /// Builds the replay token for a guest-observed terminal according to its recorded
    /// [`ReplayDeliveryDisposition`]. `recorder`, `trap_context`, `cleanup_sink` and `teardown`
    /// are needed only for [`ReplayDeliveryDisposition::AtReplayTail`], whose token converts to
    /// live-armed once the replay tail exhausts (see [`Self::prepare_delivery`]);
    /// `live_call_permit` stays `None` — a marker lost after a suspension just tail-gates the
    /// `End` again.
    pub fn replay_delivered(
        disposition: ReplayDeliveryDisposition,
        start_index: OplogIndex,
        recorder: CompletionMarkerRecorder,
        trap_context: DurableCallTrapContext,
        cleanup_sink: Option<UnboundedSender<DropEvent>>,
        teardown: TeardownProbe,
    ) -> Self {
        Self {
            tool_contract: None,
            state: CompletionDeliveryState::ReplayDelivered(match disposition {
                ReplayDeliveryDisposition::Immediate => ReplayDelivery::Immediate,
                ReplayDeliveryDisposition::AtMarker(marker_index) => ReplayDelivery::AtMarker {
                    replay_state: recorder.replay_state.clone(),
                    start_index,
                    marker_index,
                    runtime: recorder.runtime.clone(),
                },
                ReplayDeliveryDisposition::AtReplayTail => {
                    ReplayDelivery::AtReplayTail(Box::new(LiveDelivery {
                        marker: CompletionMarkerRecord {
                            start_idx: start_index,
                            recorder,
                        },
                        trap_context,
                        live_call_permit: None,
                        cleanup_sink,
                        pending_append: None,
                        teardown,
                    }))
                }
            }),
        }
    }

    pub(super) fn replay_discarded() -> Self {
        Self {
            tool_contract: None,
            state: CompletionDeliveryState::ReplayDiscarded,
        }
    }

    /// Whether the recorded run discarded this completion: the caller must not deliver the
    /// response to the guest and instead parks at the delivery boundary after finishing its
    /// deterministic post-`End` continuation.
    pub fn is_replay_discarded(&self) -> bool {
        matches!(self.state, CompletionDeliveryState::ReplayDiscarded)
    }

    /// Whether this replayed completion has a recorded delivery marker that must be reached
    /// before cancellation can settle the guest-facing transfer. Callers inspect this before
    /// [`Self::prepare_delivery`] replaces the marker position with an armed barrier.
    pub fn is_replay_at_marker(&self) -> bool {
        matches!(
            self.state,
            CompletionDeliveryState::ReplayDelivered(ReplayDelivery::AtMarker { .. })
        )
    }

    /// Whether the token is live and armed (a torn delivery would record a marker).
    pub fn is_live_armed(&self) -> bool {
        matches!(self.state, CompletionDeliveryState::Live(_))
    }

    /// Positions replay at this completion's recorded guest-delivery boundary. All deterministic
    /// host-side continuation after `End` must run before this call.
    ///
    /// For marker-bearing replay ([`ReplayDelivery::AtMarker`]) the token consumes its exact
    /// `CompletionDelivered` marker and owns the global cursor gate until [`Self::delivered`]
    /// acknowledges the actual callback/channel handoff.
    ///
    /// For markerless completed replay ([`ReplayDelivery::AtReplayTail`]) the delivery is
    /// withheld until the recorded tail naturally exhausts — nothing in the tail can depend on
    /// the never-happened delivery, while delivering earlier could make the replayed guest skip
    /// recorded entries — and the token then converts to live-armed, so the eventual real
    /// delivery or discard records its marker. Cancellation-safe: a tear mid-wait leaves the
    /// token tail-gated and settles it silently, keeping the `End` markerless for the next
    /// recovery.
    ///
    /// After the cursor boundary, live and replay both wait for one fresh guest block. This
    /// guest-driven wait may park across settlement, and so may a marker wait whose marker lies
    /// in a later invocation. Cursor transactions and marker waits within the current invocation
    /// stay active. Guest-initiated cancellation with a partial result remains immediate.
    pub async fn prepare_delivery(
        &mut self,
        activity: Option<&TailActivity>,
    ) -> Result<(), WorkerExecutorError> {
        self.prepare_delivery_for(activity, GuestBlockWaiter::Input)
            .await
    }

    /// [`Self::prepare_delivery`] whose guest block `waiter` waits for: the delivery of an
    /// import's own result may use a block that the import holds.
    async fn prepare_delivery_for(
        &mut self,
        activity: Option<&TailActivity>,
        waiter: GuestBlockWaiter,
    ) -> Result<(), WorkerExecutorError> {
        let runtime = match &self.state {
            CompletionDeliveryState::Live(live)
            | CompletionDeliveryState::ReplayDelivered(ReplayDelivery::AtReplayTail(live)) => {
                live.marker.recorder.runtime.clone()
            }
            CompletionDeliveryState::ReplayDelivered(ReplayDelivery::AtMarker {
                runtime, ..
            }) => runtime.clone(),
            _ => None,
        };
        self.prepare_host_delivery(activity).await?;
        if let Some(runtime) = runtime {
            if let Some(activity) = activity {
                activity.park(runtime.await_guest_blocked(waiter)).await;
            } else {
                runtime.await_guest_blocked(waiter).await;
            }
        }
        Ok(())
    }

    /// Host-only transfers do not release a waitable event to the guest.
    pub(crate) async fn prepare_host_delivery(
        &mut self,
        activity: Option<&TailActivity>,
    ) -> Result<(), WorkerExecutorError> {
        match &self.state {
            CompletionDeliveryState::ReplayDelivered(ReplayDelivery::AtMarker {
                replay_state,
                start_index,
                marker_index,
                ..
            }) => {
                let (replay_state, start_index, marker_index) =
                    (replay_state.clone(), *start_index, *marker_index);
                let barrier = replay_state
                    .await_completion_delivery(start_index, marker_index, activity)
                    .await?;
                self.state =
                    CompletionDeliveryState::ReplayDelivered(ReplayDelivery::Armed(barrier));
            }
            CompletionDeliveryState::ReplayDelivered(ReplayDelivery::AtReplayTail(live)) => {
                let replay_state = live.marker.recorder.replay_state.clone();
                replay_state.await_natural_tail_end(activity).await?;
                if replay_state.is_never_live() {
                    // Handing the completion to the guest after the tail is a live delivery. A
                    // never-live owner withholds it for good: the settler of the replay applies
                    // the update and ends the generation, which drops the still tail-gated
                    // token and leaves the `End` markerless.
                    let withheld = std::future::pending::<Result<(), WorkerExecutorError>>();
                    return match activity {
                        Some(activity) => activity.park(withheld).await,
                        None => withheld.await,
                    };
                }
                if let CompletionDeliveryState::ReplayDelivered(ReplayDelivery::AtReplayTail(
                    live,
                )) = std::mem::replace(&mut self.state, CompletionDeliveryState::Done)
                {
                    self.state = CompletionDeliveryState::Live(live);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The final guest-facing delivery succeeded. Synchronously queues a `CompletionDelivered`
    /// command so callback handoffs are serialized in their observed order, then hands its receipt
    /// and the in-flight permit to the drain queue. The next durable call and invocation settlement
    /// both wait for the marker to become durable.
    pub fn delivered(mut self) {
        match std::mem::replace(&mut self.state, CompletionDeliveryState::Done) {
            CompletionDeliveryState::Live(live) => {
                let receipt = live
                    .marker
                    .record(CompletionMarkerKind::Delivered, live.pending_append);
                Self::emit_await_event(
                    live.cleanup_sink,
                    receipt,
                    live.trap_context,
                    live.live_call_permit,
                );
            }
            CompletionDeliveryState::ReplayDelivered(ReplayDelivery::Armed(barrier)) => {
                barrier.acknowledge();
            }
            CompletionDeliveryState::ReplayDelivered(ReplayDelivery::Immediate) => {}
            CompletionDeliveryState::ReplayDelivered(pending @ ReplayDelivery::AtMarker { .. }) => {
                let _ = pending.fail("delivery occurred before its recorded marker was consumed");
            }
            CompletionDeliveryState::ReplayDelivered(ReplayDelivery::AtReplayTail(live)) => {
                // A delivery boundary fired while the markerless completion was still
                // tail-gated: the call site never awaited `prepare_delivery`. Poison replay
                // loudly instead of silently re-opening the crash window this gate closes.
                live.marker.recorder.replay_state.fail_tail_delivery(
                    live.marker.start_idx,
                    "delivery occurred while the markerless completion was still tail-gated \
                     (prepare_delivery was never awaited)",
                );
            }
            CompletionDeliveryState::ReplayDiscarded
            | CompletionDeliveryState::Unarmed
            | CompletionDeliveryState::Done => {}
        }
    }

    /// A post-`End` error is returned to (observed by) the caller — the worker traps — so the
    /// completion was not *silently* discarded: no marker.
    pub fn suppress(mut self) {
        self.settle();
    }

    /// Runs post-`End` setup before handing the token to the guest-delivery boundary.
    /// Returned errors suppress delivery; cancelling the setup still drops the armed token.
    pub(crate) async fn continue_with<T, E>(
        self,
        continuation: impl Future<Output = Result<T, E>>,
    ) -> Result<(T, Self), E> {
        match continuation.await {
            Ok(value) => Ok((value, self)),
            Err(error) => {
                self.suppress();
                Err(error)
            }
        }
    }

    /// A future transferred back into a host operation no longer has a guest terminal.
    /// Its recipient owns any later guest observation. A marker-bearing replay cannot change
    /// its destination; a markerless host result must not wait for that recipient's history.
    pub(crate) fn settle_host_internal(mut self) -> Result<(), WorkerExecutorError> {
        match std::mem::replace(&mut self.state, CompletionDeliveryState::Done) {
            CompletionDeliveryState::Live(live) => Self::settle_live_without_marker(*live),
            CompletionDeliveryState::ReplayDelivered(ReplayDelivery::AtReplayTail(_))
            | CompletionDeliveryState::Unarmed => {}
            CompletionDeliveryState::ReplayDelivered(replay) => {
                return Err(
                    replay.fail("a guest-observed completion was transferred to a host consumer")
                );
            }
            CompletionDeliveryState::ReplayDiscarded => {
                return Err(WorkerExecutorError::runtime(
                    "a discarded completion was transferred to a host consumer",
                ));
            }
            CompletionDeliveryState::Done => unreachable!("a completion is settled exactly once"),
        }
        Ok(())
    }

    /// Consumes the token by arming Wasmtime's terminal-consumption observer for the host
    /// subtask `store` belongs to: the *actual* guest-delivery boundary of a direct accessor
    /// host call. The host method returning its result is not that boundary — Wasmtime still
    /// lowers the result and queues the subtask's `Returned` event afterwards, and the guest can
    /// consume that event via `subtask.cancel` (or abandon it through a post-`End` cancellation)
    /// without ever observing the response.
    ///
    /// The observer maps Wasmtime's verdict onto the token:
    /// - `Delivered` (the guest received the successful terminal) → [`Self::delivered`].
    /// - `Discarded` / `Cancelled` (the guest consumed or abandoned the completion without
    ///   observing the result after the `End` was persisted) → the armed token is dropped, which
    ///   spawns the owned cancellation-safe `CompletionDiscarded` marker append and hands its
    ///   join to the drain queue, so invocation settlement waits for it.
    /// - Dropped without being invoked (a trap, a lowering failure, or store teardown — all of
    ///   which abandon the whole execution rather than silently discarding this one completion;
    ///   replay re-executes the guest to the same point and redelivers) → [`Self::suppress`].
    ///
    /// Starting a later durable call on the same host subtask while this observer is still armed
    /// is a forbidden host-function pattern (see
    /// [`DurableCallSession::supersede_prior_completion_delivery`], which hard-errors): host code must
    /// arm the observer only as the tail operation of its host function. That invariant is what
    /// lets a markerless `End` be tail-gated on replay — a completion consumed host-internally
    /// would legitimize durable tail entries that depend on an unmarked delivery.
    ///
    /// Recorded discarded completions stay pending until cancellation, after the caller has
    /// restored its resources. Unpersisted calls settle immediately; if the
    /// accessor has no guest-visible host subtask (e.g. a spawned background task), the token
    /// settles without a marker, matching the pre-observer behavior of consuming it at the host
    /// return. A tail-gated markerless replay token checks for that subtask *before* gating:
    /// live never recorded a marker in such a context, and the same background task may have
    /// recorded later durable calls in the tail, so gating would stall their claims — it
    /// delivers immediately instead, mirroring live.
    pub async fn deliver_at_accessor_terminal<T, D>(
        self,
        store: &Accessor<T, D>,
    ) -> Result<(), WorkerExecutorError>
    where
        T: 'static,
        D: HasData + ?Sized,
    {
        self.deliver_at_accessor_terminal_with_delivered(store, Box::new(|_| {}))
            .await
    }

    /// [`Self::deliver_at_accessor_terminal`] that runs `on_delivered` when the token settles as
    /// delivered: when the guest receives the terminal, live or at its recorded
    /// `CompletionDelivered` marker on replay, or at once for a token that needs no observer (an
    /// unpersisted live call, or a replayed partial result of a cancelled call). The observer
    /// runs it inside Wasmtime's event loop, so it must not access the store, block or panic. A
    /// completion that the guest discards, a replayed completion that waits for the replay tail
    /// without a guest-visible subtask, a token that no observer watches, and a dropped observer
    /// never run it.
    pub(crate) async fn deliver_at_accessor_terminal_with_delivered<T, D>(
        self,
        store: &Accessor<T, D>,
        on_delivered: OnDelivered,
    ) -> Result<(), WorkerExecutorError>
    where
        T: 'static,
        D: HasData + ?Sized,
    {
        self.deliver_at_accessor_terminal_with_result(store, || Ok(()), on_delivered)
            .await
    }

    /// Constructs the guest result after delivery admission, then arms its terminal observer
    /// without another await. A construction failure suppresses delivery instead of recording
    /// a discard. Captures of `on_delivered` remain owned until consumption or observer teardown.
    pub(crate) async fn deliver_at_accessor_terminal_with_result<T, D, R, E>(
        self,
        store: &Accessor<T, D>,
        construct: impl FnOnce() -> Result<R, E>,
        on_delivered: OnDelivered,
    ) -> Result<R, E>
    where
        T: 'static,
        D: HasData + ?Sized,
        E: From<WorkerExecutorError>,
    {
        self.deliver_at_accessor_terminal_with_owned_result(store, construct, on_delivered, None)
            .await
    }

    /// Retains result ownership until Wasmtime consumes the terminal. With tail registration,
    /// both delivery and cancellation of a returned terminal transfer its lowered resources
    /// to the guest. Cancellation before the final poll never installs this observer. The
    /// caller must return without another suspension after this method completes.
    pub(crate) async fn deliver_at_accessor_terminal_with_owned_result<T, D, R, E>(
        mut self,
        store: &Accessor<T, D>,
        construct: impl FnOnce() -> Result<R, E>,
        on_delivered: OnDelivered,
        on_consumed: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<R, E>
    where
        T: 'static,
        D: HasData + ?Sized,
        E: From<WorkerExecutorError>,
    {
        if self.is_replay_discarded() {
            // The caller has restored its resources after replaying the terminal. Withhold
            // the discarded result until cancellation tears down this delivery future.
            return std::future::pending().await;
        }
        if matches!(
            &self.state,
            CompletionDeliveryState::ReplayDelivered(ReplayDelivery::AtReplayTail(_))
        ) && !store.has_guest_visible_subtask()
        {
            self.state = CompletionDeliveryState::Done;
            return construct();
        }
        if store.has_guest_visible_subtask() {
            self.prepare_delivery_for(
                None,
                GuestBlockWaiter::of_activity(store.runtime_activity()),
            )
            .await?;
        } else {
            self.prepare_host_delivery(None).await?;
        }
        let result = match construct() {
            Ok(result) => result,
            Err(error) => {
                self.suppress();
                return Err(error);
            }
        };
        let replay_barrier = matches!(
            self.state,
            CompletionDeliveryState::ReplayDelivered(ReplayDelivery::Armed(_))
        );
        if !self.is_live_armed()
            && !replay_barrier
            && !(on_consumed.is_some() && store.has_guest_visible_subtask())
        {
            let recorded = matches!(self.state, CompletionDeliveryState::Unarmed);
            self.delivered();
            on_delivered(Delivery { recorded });
            return Ok(result);
        }
        let guard = AccessorDeliveryGuard {
            delivery: Some(self),
            on_delivered: Some(on_delivered),
            on_consumed,
        };
        if let Err(error) =
            store.register_terminal_observer(move |consumption| guard.consume(consumption))
        {
            // No guest-visible host subtask to observe (the guard is dropped by the failed
            // registration, suppressing the token — no marker).
            if replay_barrier {
                return Err(WorkerExecutorError::runtime(format!(
                    "recorded completion delivery has no guest-visible host subtask during replay: {error}"
                )).into());
            } else {
                tracing::debug!(
                    "durable call completion has no guest-visible host subtask to observe: {error}"
                );
            }
        }
        Ok(result)
    }

    fn settle(&mut self) {
        match std::mem::replace(&mut self.state, CompletionDeliveryState::Done) {
            CompletionDeliveryState::Live(live) => Self::settle_live_without_marker(*live),
            CompletionDeliveryState::ReplayDelivered(replay) => {
                let _ = replay.fail("delivery was suppressed before reaching the guest");
            }
            CompletionDeliveryState::ReplayDiscarded
            | CompletionDeliveryState::Unarmed
            | CompletionDeliveryState::Done => {}
        }
    }

    /// Settles a live-armed token without recording a marker. A still-pending terminal append
    /// stays settlement-accounted through the drain queue; otherwise the in-flight permit is
    /// simply released.
    fn settle_live_without_marker(live: LiveDelivery) {
        if let Some(pending) = live.pending_append {
            Self::emit_await_event(
                live.cleanup_sink,
                receipt_for_pending_append(pending),
                live.trap_context,
                live.live_call_permit,
            );
        }
    }

    /// The caller detected a silent discard of the persisted completion (e.g. the guest dropped
    /// the receiving end of the delivery channel): appends exactly one `CompletionDiscarded`
    /// marker — ordered after the pending terminal — and returns once it
    /// is durable. Cancellation-safe: marker persistence moves to an owned task *before* the
    /// first await, and a tear mid-wait hands the join plus the in-flight permit to the drain
    /// queue exactly like a torn armed drop, so the marker still lands and settlement still
    /// waits for it. No-op on replay.
    pub async fn discarded(mut self) -> Result<(), WorkerExecutorError> {
        match std::mem::replace(&mut self.state, CompletionDeliveryState::Done) {
            CompletionDeliveryState::Live(live) => {
                let LiveDelivery {
                    marker,
                    trap_context,
                    live_call_permit,
                    cleanup_sink,
                    pending_append,
                    teardown: _,
                } = *live;
                let guard = MarkerAwaitGuard {
                    receipt: Some(marker.record(CompletionMarkerKind::Discarded, pending_append)),
                    trap_context,
                    live_call_permit,
                    cleanup_sink,
                };
                guard.wait().await
            }
            CompletionDeliveryState::ReplayDelivered(replay) => Err(replay.fail(
                "the replayed guest discarded a completion that was delivered when recorded",
            )),
            CompletionDeliveryState::ReplayDiscarded
            | CompletionDeliveryState::Unarmed
            | CompletionDeliveryState::Done => Ok(()),
        }
    }

    fn emit_await_event(
        sink: Option<UnboundedSender<DropEvent>>,
        receipt: MarkerReceipt,
        trap_context: DurableCallTrapContext,
        live_call_permit: Option<LiveCallPermit>,
    ) {
        if let Some(sink) = &sink {
            let _ = sink.send(DropEvent::AwaitCompletionMarker {
                receipt: Some(receipt),
                trap_context,
                live_call_permit,
            });
        }
    }
}

/// Test-only [`CompletionDelivery`] factories for delivery-boundary unit tests outside this
/// module (e.g. the consume-body chunk transfer helper). They build real tokens — the live one
/// appends a real `CompletionDiscarded` marker to the given oplog — without exposing the token
/// internals.
#[cfg(test)]
impl CompletionDelivery {
    /// A live-armed token over `oplog` whose torn/failed delivery appends a
    /// `CompletionDiscarded` marker for `start_idx`, exactly as
    /// [`DurableCallSession::complete_access_deferred`] arms one for a persisted live call whose `End`
    /// is already durable. `oplog` must already contain the call's `Start`/`End` entries (the
    /// token's replay state is built over its current contents).
    pub(crate) async fn test_live_armed(
        oplog: Arc<dyn Oplog>,
        start_idx: OplogIndex,
    ) -> Result<Self, WorkerExecutorError> {
        let replay_state = ReplayState::new_for_owner(
            None,
            golem_common::model::OwnedAgentId {
                environment_id: golem_common::model::environment::EnvironmentId::new(),
                agent_id: golem_common::model::AgentId::from_parts(7, 1),
            },
            oplog.clone(),
            golem_common::model::regions::DeletedRegions::default(),
            None,
            crate::durable_host::tool::operation::OwnerToolOperations::new(),
            oplog.current_oplog_index().await,
            None,
            false,
            crate::durable_host::replay_state::ReplayOverlap::SERIAL,
        )
        .await?;
        let recorder = CompletionMarkerRecorder::new(oplog, replay_state);
        Ok(Self {
            tool_contract: None,
            state: CompletionDeliveryState::Live(Box::new(LiveDelivery {
                marker: CompletionMarkerRecord {
                    start_idx,
                    recorder,
                },
                trap_context: DurableCallTrapContext {
                    retry_from: start_idx,
                },
                live_call_permit: None,
                cleanup_sink: None,
                pending_append: None,
                teardown: TeardownProbe::never(),
            })),
        })
    }

    /// A replay token for a recorded discarded completion, as
    /// [`DurableCallSession::replay_access_deferred`] returns when the recorded run persisted the `End`
    /// but never delivered it.
    pub(crate) fn test_replay_discarded() -> Self {
        Self::replay_discarded()
    }

    /// A replay token for a guest-observed terminal that never carries a marker (a cancelled
    /// call's recorded partial result): delivered immediately, nothing to reconcile.
    pub(crate) fn test_replay_delivered_immediate() -> Self {
        Self {
            tool_contract: None,
            state: CompletionDeliveryState::ReplayDelivered(ReplayDelivery::Immediate),
        }
    }

    /// A tail-gated replay token for a markerless completed `End` (the recorded run crashed
    /// after the `End` became durable but before the completion crossed to the guest), exactly
    /// as [`DurableCallSession::replay_access_deferred`] builds one. `replay_state` must be the state
    /// replaying `oplog`, with the call's `Start` already claimed and resolved — as the real
    /// replay path guarantees before it constructs the token.
    pub(crate) fn test_replay_at_tail(
        oplog: Arc<dyn Oplog>,
        replay_state: ReplayState,
        start_idx: OplogIndex,
        cleanup_sink: Option<UnboundedSender<DropEvent>>,
    ) -> Self {
        let recorder = CompletionMarkerRecorder::new(oplog, replay_state);
        Self::replay_delivered(
            ReplayDeliveryDisposition::AtReplayTail,
            start_idx,
            recorder,
            DurableCallTrapContext {
                retry_from: start_idx,
            },
            cleanup_sink,
            TeardownProbe::never(),
        )
    }
}

impl Drop for CompletionDelivery {
    fn drop(&mut self) {
        match std::mem::replace(&mut self.state, CompletionDeliveryState::Done) {
            CompletionDeliveryState::Live(live) => {
                if live.teardown.is_tearing_down() {
                    // The Store (or the executor) is going away with the token still armed:
                    // the guest never had the chance to observe or discard the completion, so
                    // the `End` must stay markerless for replay to tail-gate and deliver it.
                    tracing::debug!(
                        start_idx = %live.marker.start_idx,
                        "completion-delivery token abandoned during runtime teardown"
                    );
                    Self::settle_live_without_marker(*live);
                    return;
                }
                // The delivering future was torn while the token was still armed: the guest
                // silently discarded a persisted successful completion. Chain the owned marker
                // append after the pending terminal and hand the join plus the
                // in-flight permit to the drain queue so invocation settlement waits for it.
                // Ownership is established synchronously; a pending terminal must succeed before
                // its discard is enqueued. Recording does not depend on the event surviving the drain.
                let receipt = live
                    .marker
                    .record(CompletionMarkerKind::Discarded, live.pending_append);
                Self::emit_await_event(
                    live.cleanup_sink,
                    receipt,
                    live.trap_context,
                    live.live_call_permit,
                );
            }
            CompletionDeliveryState::ReplayDelivered(replay) => {
                let _ = replay.fail(
                    "completion-delivery token was dropped before the recorded guest boundary",
                );
            }
            CompletionDeliveryState::ReplayDiscarded
            | CompletionDeliveryState::Unarmed
            | CompletionDeliveryState::Done => {}
        }
    }
}

/// Adapts a live armed [`CompletionDelivery`] token to a Wasmtime terminal observer (see
/// [`CompletionDelivery::deliver_at_accessor_terminal`]). The observer runs inside Wasmtime's
/// event loop and must not access the store: every branch below only consumes the token, which
/// touches Golem-owned channels and owned tasks.
pub(super) struct AccessorDeliveryGuard {
    pub(super) delivery: Option<CompletionDelivery>,
    pub(super) on_delivered: Option<OnDelivered>,
    pub(super) on_consumed: Option<Box<dyn FnOnce() + Send>>,
}

/// A hook that runs when the guest receives a completion; see
/// [`CompletionDelivery::deliver_at_accessor_terminal_with_delivered`].
pub(crate) type OnDelivered = Box<dyn FnOnce(Delivery) + Send>;

/// How a completion that an [`OnDelivered`] hook observes reached the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Delivery {
    /// The delivery is live: the token recorded its `CompletionDelivered` marker now, or the
    /// call is live and unpersisted. It is unset for a delivery that replay reproduces at a
    /// recorded marker or for a recorded partial result.
    pub(crate) recorded: bool,
}

impl AccessorDeliveryGuard {
    pub(super) fn consume(mut self, consumption: TerminalConsumption) {
        let delivery = self
            .delivery
            .take()
            .expect("terminal observers are invoked at most once");
        if matches!(
            consumption,
            TerminalConsumption::Delivered | TerminalConsumption::NotDelivered
        ) && let Some(callback) = self.on_consumed.take()
        {
            callback();
        }
        match consumption {
            // Queue the successful delivery marker immediately before Wasmtime enters the guest
            // callback (or after wait/poll/sync lowering handed the result to the guest).
            TerminalConsumption::Delivered => {
                let recorded = delivery.is_live_armed();
                delivery.delivered();
                if let Some(callback) = self.on_delivered.take() {
                    callback(Delivery { recorded });
                }
            }
            // The guest consumed the pending terminal without observing the persisted
            // completion (`subtask.cancel` on a returned terminal, or a cancellation).
            // Dropping the armed token spawns the owned cancellation-safe marker append and
            // hands its join to the drain queue, so invocation settlement waits for it.
            TerminalConsumption::NotDelivered => {
                if matches!(&delivery.state, CompletionDeliveryState::ReplayDelivered(_)) {
                    delivery.suppress();
                } else {
                    drop(delivery);
                }
            }
            // Observer replacement on an armed subtask is a forbidden pattern
            // (`supersede_prior_completion_delivery` hard-errors before a newer observer can be
            // registered), so this firing at all is an invariant breach. Log loudly and settle
            // without a marker: a marker-bearing replay token poisons replay via `suppress`,
            // while a live token stays markerless so recovery tail-gates the `End`.
            TerminalConsumption::Superseded => {
                tracing::error!(
                    "completion-delivery observer was superseded by a newer observer on the same \
                     host subtask; deliver_at_accessor_terminal must be the tail operation of its \
                     host function"
                );
                delivery.suppress();
            }
        }
    }
}

impl Drop for AccessorDeliveryGuard {
    fn drop(&mut self) {
        // Dropped without being invoked: the terminal was never consumed by the guest — a trap,
        // a lowering failure, or store teardown (or a later durable call in the same host
        // function superseding this observer). None of these silently discard the completion,
        // so no marker.
        if let Some(delivery) = self.delivery.take() {
            delivery.suppress();
        }
    }
}

/// RAII guard for awaiting an owned `CompletionDiscarded` marker command inline
/// ([`CompletionDelivery::discarded`]). The command already lives in the recorder actor; the
/// guard makes the *wait* cancellation-safe: a tear mid-wait hands the receipt plus the in-flight
/// [`LiveCallPermit`] to the drain queue via [`DropEvent::AwaitCompletionMarker`], so invocation
/// settlement still waits for the marker append.
struct MarkerAwaitGuard {
    /// `Some` until the receipt completes (successfully or not); a `Drop` with the receipt still
    /// pending emits the drain event.
    receipt: Option<MarkerReceipt>,
    trap_context: DurableCallTrapContext,
    live_call_permit: Option<LiveCallPermit>,
    cleanup_sink: Option<UnboundedSender<DropEvent>>,
}

impl MarkerAwaitGuard {
    async fn wait(mut self) -> Result<(), WorkerExecutorError> {
        let result = await_marker_receipt(
            self.receipt
                .as_mut()
                .expect("MarkerAwaitGuard is always constructed with a marker receipt"),
        )
        .await;
        self.receipt = None;
        result
    }
}

impl Drop for MarkerAwaitGuard {
    fn drop(&mut self) {
        if let Some(receipt) = self.receipt.take() {
            CompletionDelivery::emit_await_event(
                self.cleanup_sink.take(),
                receipt,
                self.trap_context,
                self.live_call_permit.take(),
            );
        }
    }
}

#[cfg(test)]
mod marker_receipt_tests {
    use super::*;
    use test_r::test;

    #[test]
    async fn marker_receipt_preserves_success_and_error_results() {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let mut receipt = MarkerReceipt::pending(receiver);
        sender.send(Ok(())).unwrap();
        await_marker_receipt(&mut receipt).await.unwrap();

        let (sender, receiver) = tokio::sync::oneshot::channel();
        let mut receipt = MarkerReceipt::pending(receiver);
        sender
            .send(Err(WorkerExecutorError::runtime("marker failed")))
            .unwrap();
        assert!(
            await_marker_receipt(&mut receipt)
                .await
                .unwrap_err()
                .to_string()
                .contains("marker failed")
        );
    }

    #[test]
    async fn marker_receipt_preserves_closed_sender_error() {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        drop(sender);
        let mut receipt = MarkerReceipt::pending(receiver);
        assert!(
            await_marker_receipt(&mut receipt)
                .await
                .unwrap_err()
                .to_string()
                .contains("completion-marker recorder dropped a command without replying")
        );
    }
}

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
use crate::durable_host::runtime_image::resources::PushResource;

/// A demand from the body stream producer to the durable [`HttpConsumeBodyTask`].
pub(in crate::durable_host::p3::http) enum HttpBodyDemand {
    /// Read and durably persist the next body chunk, replying on the channel.
    Read {
        reply: oneshot::Sender<HttpBodyChunkReply>,
        cancel: oneshot::Receiver<()>,
        cancel_ack: oneshot::Sender<()>,
        guest: bool,
    },
    /// The guest dropped/cancelled the stream with no read in flight. Finalize
    /// the durable consume-body parent without reading more upstream bytes, then
    /// acknowledge so the guest invocation cannot return with an incomplete
    /// parent scope in the oplog.
    Cancel(oneshot::Sender<()>),
}

/// The task's reply to a single producer demand.
pub(in crate::durable_host::p3::http) enum HttpBodyChunkReply {
    /// One non-empty body frame, already persisted to the oplog as a `Data`
    /// child chunk before being handed back for delivery to the guest.
    Data {
        bytes: Bytes,
        delivery: HttpBodyChunkDelivery,
    },
    /// The body stream reached its terminal (clean EOF, trailers, or a body
    /// error); there are no more bytes to deliver.
    End { delivery: HttpBodyChunkDelivery },
    /// The guest cancelled this pending body read before upstream bytes arrived.
    Cancelled { delivery: HttpBodyChunkDelivery },
    /// A durable failure occurred while persisting/replaying the body; the guest
    /// stream traps with this message, tagged with the failing call scope's trap
    /// context so post-trap retry grouping stays owned by that call.
    Failed {
        message: String,
        trap_context: DurableCallTrapContext,
    },
}

/// Settles a persisted frame when its first bytes (or EOF) reach the reader. Guest reads settle
/// through Wasmtime's consumption observer, not when the producer queues a buffer. Host reads
/// and explicit cancellation acknowledgements retain the producer handoff boundary.
pub(in crate::durable_host::p3::http) struct HttpBodyChunkDelivery {
    delivery: Option<CompletionDelivery>,
    observed: Option<oneshot::Sender<()>>,
}

impl HttpBodyChunkDelivery {
    pub(super) fn new(delivery: CompletionDelivery) -> (Self, oneshot::Receiver<()>) {
        let (observed, observation) = oneshot::channel();
        (
            Self {
                delivery: Some(delivery),
                observed: Some(observed),
            },
            observation,
        )
    }

    fn observed(mut self) {
        self.delivery
            .take()
            .expect("body chunk delivery is settled exactly once")
            .delivered();
        let _ = self
            .observed
            .take()
            .expect("body chunk observation is sent exactly once")
            .send(());
    }

    /// Settles the delivery when the read of `destination` completes, after `received`.
    fn observe_read<D>(
        self,
        store: &mut StoreContextMut<'_, D>,
        destination: &mut Destination<'_, u8, Bytes>,
        received: impl FnOnce() + Send + Sync + 'static,
    ) -> wasmtime::Result<()> {
        if destination.remaining(&mut *store).is_some() {
            destination.register_read_observer(&mut *store, move |consumption| {
                match consumption {
                    TerminalConsumption::Delivered => {
                        received();
                        self.observed();
                    }
                    TerminalConsumption::NotDelivered => drop(self),
                    TerminalConsumption::Superseded => {
                        // Dropping the token poisons replay rather than releasing a recorded
                        // guest boundary that was not reproduced.
                        tracing::error!("HTTP body read observer was superseded");
                        drop(self);
                    }
                }
            })
        } else {
            received();
            self.observed();
            Ok(())
        }
    }
}

/// Resolution delivered to the guest-facing trailers future once the body closes
/// (or the durable task fails before recording the terminal).
pub(in crate::durable_host::p3::http) enum HttpTrailersResolution {
    /// The body terminal: clean trailers (or a body `ErrorCode`).
    Outcome(HttpTrailersOutcome),
    /// A durability failure: the trailers future traps with this message, tagged
    /// with the failing call scope's trap context.
    Trap {
        message: String,
        trap_context: DurableCallTrapContext,
    },
}

enum HttpFutureDeliveryState {
    Awaiting,
    Armed(CompletionDelivery),
    Observed(Option<TerminalConsumption>),
    HostTransferred,
    Done,
}

pub(in crate::durable_host::p3::http) struct HttpFutureDelivery {
    state: Mutex<HttpFutureDeliveryState>,
    host_transfer: Notify,
}

impl HttpFutureDelivery {
    pub(in crate::durable_host::p3::http) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(HttpFutureDeliveryState::Awaiting),
            host_transfer: Notify::new(),
        })
    }

    pub(in crate::durable_host::p3::http) fn has_reader(&self) -> bool {
        matches!(
            *self
                .state
                .lock()
                .expect("HTTP future delivery lock poisoned"),
            HttpFutureDeliveryState::Awaiting | HttpFutureDeliveryState::Armed(_)
        )
    }

    pub(in crate::durable_host::p3::http) fn transfer_to_host(
        &self,
    ) -> Result<(), WorkerExecutorError> {
        let previous = {
            let mut state = self
                .state
                .lock()
                .expect("HTTP future delivery lock poisoned");
            std::mem::replace(&mut *state, HttpFutureDeliveryState::HostTransferred)
        };
        self.host_transfer.notify_one();
        match previous {
            HttpFutureDeliveryState::Armed(delivery) => delivery.settle_host_internal(),
            HttpFutureDeliveryState::Awaiting => Ok(()),
            _ => Err(WorkerExecutorError::runtime(
                "an observed HTTP future cannot be transferred to a host consumer",
            )),
        }
    }

    pub(in crate::durable_host::p3::http) async fn transferred_to_host(&self) {
        loop {
            let notified = self.host_transfer.notified();
            if matches!(
                *self
                    .state
                    .lock()
                    .expect("HTTP future delivery lock poisoned"),
                HttpFutureDeliveryState::HostTransferred
            ) {
                return;
            }
            notified.await;
        }
    }

    pub(in crate::durable_host::p3::http) fn arm(
        &self,
        delivery: CompletionDelivery,
    ) -> Result<(), WorkerExecutorError> {
        let observed = {
            let mut state = self
                .state
                .lock()
                .expect("HTTP future delivery lock poisoned");
            match &*state {
                HttpFutureDeliveryState::Awaiting => {
                    *state = HttpFutureDeliveryState::Armed(delivery);
                    return Ok(());
                }
                HttpFutureDeliveryState::HostTransferred => return delivery.settle_host_internal(),
                HttpFutureDeliveryState::Observed(observed) => {
                    let observed = *observed;
                    *state = HttpFutureDeliveryState::Done;
                    observed
                }
                HttpFutureDeliveryState::Armed(_) | HttpFutureDeliveryState::Done => {
                    unreachable!("HTTP future delivery is armed exactly once")
                }
            }
        };
        Self::settle(delivery, observed);
        Ok(())
    }

    pub(in crate::durable_host::p3::http) fn observe(&self, consumption: TerminalConsumption) {
        let delivery = {
            let mut state = self
                .state
                .lock()
                .expect("HTTP future delivery lock poisoned");
            match std::mem::replace(&mut *state, HttpFutureDeliveryState::Done) {
                HttpFutureDeliveryState::Awaiting => {
                    *state = HttpFutureDeliveryState::Observed(Some(consumption));
                    return;
                }
                HttpFutureDeliveryState::Armed(delivery) => delivery,
                HttpFutureDeliveryState::HostTransferred => {
                    *state = HttpFutureDeliveryState::HostTransferred;
                    return;
                }
                HttpFutureDeliveryState::Observed(_) | HttpFutureDeliveryState::Done => {
                    unreachable!("HTTP future terminal observer is invoked at most once")
                }
            }
        };
        Self::settle(delivery, Some(consumption));
    }

    pub(super) fn abandon(&self) {
        let delivery = {
            let mut state = self
                .state
                .lock()
                .expect("HTTP future delivery lock poisoned");
            match std::mem::replace(&mut *state, HttpFutureDeliveryState::Done) {
                HttpFutureDeliveryState::Awaiting => {
                    *state = HttpFutureDeliveryState::Observed(None);
                    return;
                }
                HttpFutureDeliveryState::Armed(delivery) => delivery,
                HttpFutureDeliveryState::HostTransferred => {
                    *state = HttpFutureDeliveryState::HostTransferred;
                    return;
                }
                HttpFutureDeliveryState::Observed(_) | HttpFutureDeliveryState::Done => return,
            }
        };
        delivery.suppress();
    }

    fn settle(delivery: CompletionDelivery, consumption: Option<TerminalConsumption>) {
        match consumption {
            Some(TerminalConsumption::Delivered) => delivery.delivered(),
            Some(TerminalConsumption::NotDelivered) => drop(delivery),
            Some(TerminalConsumption::Superseded) => {
                tracing::error!("HTTP future terminal observer was superseded");
                delivery.suppress();
            }
            None => delivery.suppress(),
        }
    }
}

pub(in crate::durable_host::p3::http) struct HttpFutureDeliveryGuard {
    delivery: Arc<HttpFutureDelivery>,
    observed: bool,
}

impl HttpFutureDeliveryGuard {
    pub(in crate::durable_host::p3::http) fn new(delivery: Arc<HttpFutureDelivery>) -> Self {
        Self {
            delivery,
            observed: false,
        }
    }

    pub(in crate::durable_host::p3::http) fn observe(mut self, consumption: TerminalConsumption) {
        self.observed = true;
        self.delivery.observe(consumption);
    }
}

impl Drop for HttpFutureDeliveryGuard {
    fn drop(&mut self) {
        if !self.observed {
            self.delivery.abandon();
        }
    }
}

/// Body stream returned to the guest from `consume-body`.
///
/// `consume-body` is a *synchronous* host function but durable persistence is
/// async, so the producer never touches the oplog (or the upstream body)
/// itself. Instead it bridges to the spawned [`HttpConsumeBodyTask`] with a
/// demand/reply protocol: when the guest needs more bytes the producer sends a
/// demand and parks; the task reads (live) or replays (on replay) exactly one
/// body frame, persists/claims it as a child durable call, and replies with the
/// bytes. [`OpenBody`] retains the frame's suffix across read-sized buffers, so the read observer
/// covers only the bytes accepted by that read. No further durable demand is made until the suffix
/// is drained. A fresh demand always parks; an already recorded suffix is available inline, both
/// live and on replay.
pub(in crate::durable_host::p3::http) struct DurableHttpBodyProducer {
    demand_tx: mpsc::Sender<HttpBodyDemand>,
    demand_signal: Arc<HttpBodyDemandSignal>,
    hook: Option<Arc<dyn P3HttpBodyProducerHook>>,
    pending: Option<PendingHttpBodyRead>,
    pending_cancel: Option<oneshot::Receiver<()>>,
    body: Arc<OpenBody>,
    pub(super) finished: bool,
}

pub(in crate::durable_host::p3::http) struct PendingHttpBodyRead {
    reply: oneshot::Receiver<HttpBodyChunkReply>,
    ready_reply: Option<HttpBodyChunkReply>,
    cancel: Option<oneshot::Sender<()>>,
    cancel_ack: Option<oneshot::Receiver<()>>,
    cancelling: bool,
}

impl DurableHttpBodyProducer {
    pub(super) fn new(
        demand_tx: mpsc::Sender<HttpBodyDemand>,
        demand_signal: Arc<HttpBodyDemandSignal>,
        hook: Option<Arc<dyn P3HttpBodyProducerHook>>,
        body: Arc<OpenBody>,
    ) -> Self {
        Self {
            demand_tx,
            demand_signal,
            hook,
            pending: None,
            pending_cancel: None,
            body,
            finished: false,
        }
    }

    /// Stops a native read of the body between reads, as a guest that drops the body stream
    /// does: the durable task finalizes the consume-body parent without reading more upstream
    /// bytes, and this waits for that acknowledgement.
    pub async fn cancel_native(&mut self) -> wasmtime::Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        let (ack, acknowledged) = oneshot::channel();
        match self.demand_tx.try_send(HttpBodyDemand::Cancel(ack)) {
            Ok(()) => self.demand_signal.observe(),
            Err(mpsc::error::TrySendError::Closed(_)) => return Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                return Err(wasmtime::Error::msg(
                    "consume-body demand channel unexpectedly full",
                ));
            }
        }
        let _ = acknowledged.await;
        Ok(())
    }

    pub async fn read_native(&mut self) -> wasmtime::Result<Option<Bytes>> {
        if self.finished {
            return Ok(None);
        }
        let pending = match self.pending.take() {
            Some(pending) => pending,
            None => {
                let (reply, received) = oneshot::channel();
                let (cancel, cancellation) = oneshot::channel();
                let (cancel_ack, acknowledged) = oneshot::channel();
                self.demand_tx
                    .try_send(HttpBodyDemand::Read {
                        reply,
                        cancel: cancellation,
                        cancel_ack,
                        guest: false,
                    })
                    .map_err(|error| {
                        wasmtime::Error::msg(format!("consume-body demand failed: {error}"))
                    })?;
                self.demand_signal.observe();
                PendingHttpBodyRead {
                    reply: received,
                    ready_reply: None,
                    cancel: Some(cancel),
                    cancel_ack: Some(acknowledged),
                    cancelling: false,
                }
            }
        };
        // Keep the demand on the producer across cancellation of the read future.
        let pending = self.pending.insert(pending);
        let reply = (&mut pending.reply).await;
        self.pending = None;
        match reply.map_err(|_| wasmtime::Error::msg("consume-body durable task is gone"))? {
            HttpBodyChunkReply::Data { bytes, delivery } => {
                self.body.received(&bytes);
                delivery.observed();
                Ok(Some(bytes))
            }
            HttpBodyChunkReply::End { delivery } => {
                delivery.observed();
                self.finished = true;
                Ok(None)
            }
            HttpBodyChunkReply::Cancelled { delivery } => {
                delivery.observed();
                self.finished = true;
                Ok(None)
            }
            HttpBodyChunkReply::Failed {
                message,
                trap_context,
            } => {
                self.finished = true;
                Err(wasmtime::Error::from_anyhow(
                    mark_durable_call_trap_context(anyhow::anyhow!(message), trap_context),
                ))
            }
        }
    }
}

impl<D> StreamProducer<D> for DurableHttpBodyProducer {
    type Item = u8;
    type Buffer = Bytes;

    fn poll_produce<'a>(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<'a, D>,
        mut dst: Destination<'a, Self::Item, Self::Buffer>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        loop {
            if self.finished {
                return Poll::Ready(Ok(StreamResult::Dropped));
            }

            if let Some(bytes) = self.body.take_buffered(dst.remaining(&mut store)) {
                dst.set_buffer(bytes);
                return Poll::Ready(Ok(StreamResult::Completed));
            }

            if let Some(rx) = self.pending_cancel.as_mut() {
                match Pin::new(rx).poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(_) => {
                        self.pending_cancel = None;
                        self.finished = true;
                        return Poll::Ready(Ok(StreamResult::Cancelled));
                    }
                }
            }

            let hook = self.hook.clone();
            if let Some(pending) = self.pending.as_mut() {
                if finish && !pending.cancelling {
                    if let Some(cancel) = pending.cancel.take() {
                        let _ = cancel.send(());
                    }
                    pending.cancelling = true;
                }
                let reply = match pending.ready_reply.take() {
                    Some(reply) => Poll::Ready(Ok(reply)),
                    None => Pin::new(&mut pending.reply).poll(cx),
                };
                let reply = match reply {
                    Poll::Ready(Ok(reply))
                        if !finish
                            && hook
                                .as_ref()
                                .is_some_and(|hook| hook.should_defer_ready_reply()) =>
                    {
                        pending.ready_reply = Some(reply);
                        hook.expect("the checked hook must exist")
                            .ready_reply_deferred();
                        return Poll::Pending;
                    }
                    reply => reply,
                };
                match reply {
                    Poll::Pending => {
                        // A reply that is already queued wins over cancellation: it may contain
                        // bytes that were copied into guest memory before cancel-read completed
                        // live. Only settle cancellation when no reply is ready.
                        if pending.cancelling
                            && let Some(cancel_ack) = pending.cancel_ack.as_mut()
                        {
                            match Pin::new(cancel_ack).poll(cx) {
                                Poll::Ready(_) => {
                                    self.pending = None;
                                    self.finished = true;
                                    return Poll::Ready(Ok(StreamResult::Cancelled));
                                }
                                Poll::Pending => {}
                            }
                        }
                        // A demand is in flight. If `finish` was set above, the
                        // durable task has also been signalled to stop the
                        // upstream read and record a terminal, so this pending
                        // wait is bounded by durable finalization rather than by
                        // the remote peer producing more body bytes.
                        return Poll::Pending;
                    }
                    Poll::Ready(Ok(HttpBodyChunkReply::Data {
                        mut bytes,
                        delivery,
                    })) => {
                        self.pending = None;
                        if bytes.is_empty() {
                            continue;
                        }
                        let capacity = dst.remaining(&mut store).unwrap_or(bytes.len());
                        let count = capacity.min(bytes.len());
                        let (body, chunk) = (self.body.clone(), bytes.clone());
                        delivery
                            .observe_read(&mut store, &mut dst, move || body.received(&chunk))?;
                        dst.set_buffer(bytes.split_to(count));
                        self.body.buffer(bytes);
                        return Poll::Ready(Ok(StreamResult::Completed));
                    }
                    Poll::Ready(Ok(HttpBodyChunkReply::End { delivery })) => {
                        let cancelling = pending.cancelling;
                        let cancel_ack = pending.cancel_ack.take();
                        self.pending = None;
                        if cancelling {
                            // A cancellation acknowledgement is not a successful EOF read. It
                            // must release the task before waiting for parent finalization.
                            delivery.observed();
                            if let Some(cancel_ack) = cancel_ack {
                                self.pending_cancel = Some(cancel_ack);
                                continue;
                            }
                            self.finished = true;
                            return Poll::Ready(Ok(StreamResult::Cancelled));
                        } else {
                            let body = self.body.clone();
                            delivery.observe_read(&mut store, &mut dst, move || body.ending())?;
                            self.finished = true;
                            return Poll::Ready(Ok(StreamResult::Dropped));
                        }
                    }
                    Poll::Ready(Ok(HttpBodyChunkReply::Cancelled { delivery })) => {
                        let cancel_ack = pending.cancel_ack.take();
                        self.pending = None;
                        delivery.observed();
                        if let Some(cancel_ack) = cancel_ack {
                            self.pending_cancel = Some(cancel_ack);
                            continue;
                        }
                        self.finished = true;
                        return Poll::Ready(Ok(StreamResult::Cancelled));
                    }
                    Poll::Ready(Ok(HttpBodyChunkReply::Failed {
                        message,
                        trap_context,
                    })) => {
                        self.pending = None;
                        self.finished = true;
                        return Poll::Ready(Err(wasmtime::Error::from_anyhow(
                            mark_durable_call_trap_context(
                                anyhow::Error::msg(message),
                                trap_context,
                            ),
                        )));
                    }
                    Poll::Ready(Err(_)) => {
                        self.finished = true;
                        return Poll::Ready(Err(wasmtime::Error::msg(
                            "consume-body durable task dropped before replying",
                        )));
                    }
                }
            }

            // No demand in flight.
            if dst.remaining(&mut store) == Some(0) {
                // Zero-length read: the guest is probing readiness, not reading.
                // Do not turn this into a durable body read.
                return Poll::Ready(Ok(StreamResult::Completed));
            }
            if finish {
                // The guest is cancelling the stream and we have nothing
                // buffered and no demand in flight. Ask the durable task to
                // finalize the parent scope and wait for that acknowledgement;
                // otherwise a component that drops the body and returns
                // immediately can leave an incomplete consume-body scope in the
                // oplog and fail on replay.
                let (tx, rx) = oneshot::channel();
                match self.demand_tx.try_send(HttpBodyDemand::Cancel(tx)) {
                    Ok(()) => self.demand_signal.observe(),
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        self.finished = true;
                        return Poll::Ready(Ok(StreamResult::Cancelled));
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        // The producer keeps at most one demand in flight, so the
                        // capacity-1 channel can never be full here.
                        self.finished = true;
                        return Poll::Ready(Err(wasmtime::Error::msg(
                            "consume-body demand channel unexpectedly full",
                        )));
                    }
                }
                self.pending_cancel = Some(rx);
                continue;
            }

            let (reply_tx, reply_rx) = oneshot::channel();
            let (cancel_tx, cancel_rx) = oneshot::channel();
            let (cancel_ack_tx, cancel_ack_rx) = oneshot::channel();
            match self.demand_tx.try_send(HttpBodyDemand::Read {
                reply: reply_tx,
                cancel: cancel_rx,
                cancel_ack: cancel_ack_tx,
                guest: dst.remaining(&mut store).is_some(),
            }) {
                Ok(()) => self.demand_signal.observe(),
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.finished = true;
                    return Poll::Ready(Err(wasmtime::Error::msg(
                        "consume-body durable task is gone",
                    )));
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // The producer keeps at most one demand in flight, so the
                    // capacity-1 channel can never be full here.
                    self.finished = true;
                    return Poll::Ready(Err(wasmtime::Error::msg(
                        "consume-body demand channel unexpectedly full",
                    )));
                }
            }
            self.pending = Some(PendingHttpBodyRead {
                reply: reply_rx,
                ready_reply: None,
                cancel: Some(cancel_tx),
                cancel_ack: Some(cancel_ack_rx),
                cancelling: false,
            });
            // Loop to register the receiver's waker (the reply is not ready yet).
        }
    }
}

/// Guest-facing trailers `FutureReader` producer. Awaits the terminal trailers
/// from the durable task and, only when read, materializes a `trailers`
/// resource in the store table.
pub(in crate::durable_host::p3::http) struct HttpTrailersFutureProducer<Ctx, U> {
    rx: oneshot::Receiver<HttpTrailersResolution>,
    _phantom: PhantomData<fn() -> (Ctx, U)>,
}

impl<Ctx, U> HttpTrailersFutureProducer<Ctx, U> {
    pub(in crate::durable_host::p3::http) fn new(
        rx: oneshot::Receiver<HttpTrailersResolution>,
    ) -> Self {
        Self {
            rx,
            _phantom: PhantomData,
        }
    }
}

impl<Ctx, U> FutureProducer<U> for HttpTrailersFutureProducer<Ctx, U>
where
    Ctx: WorkerCtx,
    U: 'static,
{
    type Item = Result<Option<Resource<Trailers>>, ErrorCode>;

    fn poll_produce(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<U>,
        finish: bool,
    ) -> Poll<wasmtime::Result<Option<Self::Item>>> {
        let this = self.get_mut();
        match Pin::new(&mut this.rx).poll(cx) {
            Poll::Pending if finish => Poll::Ready(Ok(None)),
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(HttpTrailersResolution::Outcome(outcome))) => {
                let item = match outcome {
                    Ok(None) => Ok(None),
                    Ok(Some(headers)) => {
                        let view = wasi_http_view::<Ctx, U>(store.data_mut());
                        match view
                            .table
                            .push_resource(FieldMap::new_immutable(view.hooks, headers))
                        {
                            Ok(resource) => Ok(Some(resource)),
                            Err(err) => {
                                return Poll::Ready(Err(wasmtime::Error::from(err)
                                    .context("failed to push consume-body trailers to table")));
                            }
                        }
                    }
                    Err(error) => Err(error),
                };
                Poll::Ready(Ok(Some(item)))
            }
            // A durability failure occurred before the terminal was recorded: the
            // trailers future must trap (carrying the failing call scope's trap
            // context) rather than resolve to a normal error that would mask it.
            Poll::Ready(Ok(HttpTrailersResolution::Trap {
                message,
                trap_context,
            })) => Poll::Ready(Err(wasmtime::Error::from_anyhow(
                mark_durable_call_trap_context(anyhow::Error::msg(message), trap_context),
            ))),
            // The channel is closed without any resolution: the durable task was
            // aborted before sending. On the normal path the task always sends a
            // resolution before dropping the sender, so a closed channel here is
            // a durability failure and must trap rather than resolve to a normal
            // error that would mask it.
            Poll::Ready(Err(_)) => Poll::Ready(Err(wasmtime::Error::msg(
                "consume-body durable task dropped before resolving trailers",
            ))),
        }
    }
}

/// Waits for the reader's delivery boundary after a child terminal is durable. Queueing a reply
/// or installing a Wasmtime buffer is not guest consumption; the read observer settles ordinary
/// data and EOF. Explicit cancellation acknowledgements settle at the producer handoff.
pub(super) async fn deliver_http_body_reply(
    activity: &TailActivity,
    mut demand: oneshot::Sender<HttpBodyChunkReply>,
    mut delivery: CompletionDelivery,
    guest: bool,
    reply: impl FnOnce(HttpBodyChunkDelivery) -> HttpBodyChunkReply,
) -> Result<DemandDelivery, WorkerExecutorError> {
    if delivery.is_replay_discarded() {
        debug!(
            "recorded consume-body completion was discarded before delivery; parking until the \
             replayed guest drops the body reader"
        );
        activity.park(demand.closed()).await;
        return Ok(DemandDelivery::Abandoned);
    }

    tokio::select! {
        biased;
        _ = demand.closed() => {
            delivery.discarded().await?;
            return Ok(DemandDelivery::Abandoned);
        }
        result = async {
            if guest {
                delivery.prepare_delivery(Some(activity)).await
            } else {
                delivery.prepare_host_delivery(Some(activity)).await
            }
        } => result?,
    }
    let (delivery, observed) = HttpBodyChunkDelivery::new(delivery);
    if let Err(reply) = demand.send(reply(delivery)) {
        // Dropping an armed delivery reserves the discard marker before waking this task.
        drop(reply);
    }

    if observed.await.is_ok() {
        Ok(DemandDelivery::Delivered)
    } else {
        debug!(
            "consume-body completion persisted but the guest dropped the body reader before \
             observing it"
        );
        Ok(DemandDelivery::Abandoned)
    }
}

#[cfg(test)]
mod tests;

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

//! The durable streams that a guest reads, in a runtime image.
//!
//! The journal of a session holds every item that the guest consumed, so an image only says which
//! stream of which session the guest reads, and how many items it has. A restore opens the session
//! again before it writes to the instance, so an image that does not fit the journal is rejected
//! like any other. It gives the guest's ends new producers that wait. When replay begins the
//! invocation that reads the stream, the reader continues after the consumed items: first with the
//! rest of the journal, and then, once the agent is live, from the source.

use super::input_outcome::{InputOutcomeProducer, OutcomeObserver};
use super::*;
use crate::durable_host::attribution::{Attributed, InvocationAttribution, InvocationKey};
use crate::durable_host::durability::GuestTaskContext;
use crate::durable_host::rpc::{CallerStreamsContext, caller_durable_rpc_streams};
use crate::durable_host::runtime_image::codec::{Decline, StreamInputImage};
use crate::services::HasWorker;
use golem_common::model::{InvocationId, OwnedAgentId};
use wasmtime::component::FutureProducer;

/// A durable stream whose readable end, or the future of its outcome, the guest holds.
pub(crate) struct OpenInput {
    session: StreamRegistrationInvocation,
    /// The invocation that reads the stream.
    consumer: InvocationId,
    role: SessionStreamRole,
    transport_stream_id: u64,
    /// How many items, with the terminal, the guest has consumed.
    consumed: Arc<AtomicU64>,
}

impl OpenInput {
    /// Records the stream. `start_of` gives the `AgentInvocationStarted` of an invocation in
    /// flight.
    ///
    /// An item that is on its way to the guest needs nothing here: a task of the Store delivers it
    /// and keeps the image from being taken, and before that the item is only in the source.
    pub(crate) fn record(
        &self,
        start_of: impl Fn(InvocationId) -> Option<OplogIndex>,
    ) -> Result<StreamInputImage, Decline> {
        Ok(StreamInputImage {
            invocation: start_of(self.consumer).ok_or_else(|| {
                Decline("a durable stream is read by no invocation in flight".to_string())
            })?,
            session: self.session.clone(),
            consumer: self.consumer,
            role: self.role,
            transport_stream_id: self.transport_stream_id,
            consumed: self.consumed.load(Ordering::Acquire),
        })
    }
}

impl DurableInputProducer {
    pub(super) fn open_input(&self) -> Arc<OpenInput> {
        Arc::new(OpenInput {
            session: self.input.streams.session_reference.clone(),
            consumer: self.input.streams.consumer_invocation.idempotency_key,
            role: self.input.role,
            transport_stream_id: self.input.transport_stream_id,
            consumed: self.guest_read_ordinal.clone(),
        })
    }
}

/// The producer of a restored end. It gives nothing until `ready` has the real one.
pub(crate) struct RestoredEnd<P> {
    ready: oneshot::Receiver<P>,
    producer: Option<Pin<Box<P>>>,
}

impl<P> RestoredEnd<P> {
    fn new() -> (oneshot::Sender<P>, Self) {
        let (sender, ready) = oneshot::channel();
        (
            sender,
            Self {
                ready,
                producer: None,
            },
        )
    }

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Pin<&mut P>> {
        if self.producer.is_none() {
            match Pin::new(&mut self.ready).poll(cx) {
                Poll::Ready(Ok(producer)) => self.producer = Some(Box::pin(producer)),
                // The Store ends before the invocation continues.
                Poll::Ready(Err(_)) | Poll::Pending => return Poll::Pending,
            }
        }
        Poll::Ready(
            self.producer
                .as_mut()
                .expect("the producer is set")
                .as_mut(),
        )
    }
}

impl<D, P: StreamProducer<D>> StreamProducer<D> for RestoredEnd<P> {
    type Item = P::Item;
    type Buffer = P::Buffer;

    fn poll_produce<'a>(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<'a, D>,
        destination: Destination<'a, Self::Item, Self::Buffer>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        match self.get_mut().poll_ready(cx) {
            Poll::Ready(producer) => producer.poll_produce(cx, store, destination, finish),
            Poll::Pending if finish => Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => Poll::Pending,
        }
    }

    fn try_into(me: Pin<Box<Self>>, ty: TypeId) -> Result<Box<dyn Any>, Pin<Box<Self>>> {
        let mut end = *Pin::into_inner(me);
        let producer = end
            .producer
            .take()
            .or_else(|| end.ready.try_recv().ok().map(Box::pin));
        let Some(producer) = producer else {
            return Err(Box::pin(end));
        };
        P::try_into(producer, ty).map_err(|producer| {
            end.producer = Some(producer);
            Box::pin(end)
        })
    }
}

impl<D, P: FutureProducer<D>> FutureProducer<D> for RestoredEnd<P> {
    type Item = P::Item;

    fn poll_produce(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<D>,
        finish: bool,
    ) -> Poll<wasmtime::Result<Option<Self::Item>>> {
        match self.get_mut().poll_ready(cx) {
            Poll::Ready(producer) => producer.poll_produce(cx, store, finish),
            Poll::Pending if finish => Poll::Ready(Ok(None)),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// A stream of an image, open after the items that the guest consumed.
pub(crate) struct ReopenedInput {
    streams: StreamSession,
    endpoint: DurableInputEndpoint,
    /// The last consumed item.
    last: Option<CommittedProducerStreamEvent>,
}

/// A restored stream whose invocation has not begun.
pub(crate) struct RestoredInput {
    image: StreamInputImage,
    reopened: ReopenedInput,
    pub(crate) open: Arc<OpenInput>,
    stream: Option<WaitingEnd<DurableInputProducer>>,
    outcome: Option<(WaitingEnd<InputOutcomeProducer>, OutcomeObserver)>,
}

struct WaitingEnd<P> {
    producer: oneshot::Sender<Attributed<P>>,
    /// The context of the guest task whose read waits.
    context: Option<Arc<GuestTaskContext>>,
}

impl<P> WaitingEnd<P> {
    fn continue_with(self, attribution: InvocationAttribution, key: InvocationKey, producer: P) {
        // Without a receiver the Store has dropped the end of the guest.
        let _ = self.producer.send(Attributed::continuing(
            attribution,
            key,
            self.context,
            producer,
        ));
    }
}

impl RestoredInput {
    pub(crate) fn new(image: &StreamInputImage, reopened: ReopenedInput) -> Self {
        Self {
            open: Arc::new(OpenInput {
                session: image.session.clone(),
                consumer: image.consumer,
                role: image.role,
                transport_stream_id: image.transport_stream_id,
                consumed: Arc::new(AtomicU64::new(image.consumed)),
            }),
            image: image.clone(),
            reopened,
            stream: None,
            outcome: None,
        }
    }

    /// The `AgentInvocationStarted` of the invocation that reads the stream.
    pub(crate) fn invocation(&self) -> OplogIndex {
        self.image.invocation
    }

    /// The producer of the readable end of the stream. `context` is that of the guest task whose
    /// read waits. None if the image has another such end.
    pub(crate) fn stream_end(
        &mut self,
        context: Option<Arc<GuestTaskContext>>,
    ) -> Option<RestoredEnd<Attributed<DurableInputProducer>>> {
        if self.stream.is_some() {
            return None;
        }
        let (producer, end) = RestoredEnd::new();
        self.stream = Some(WaitingEnd { producer, context });
        Some(end)
    }

    /// As [`Self::stream_end`] for the future of the outcome, with the observer of its reads.
    pub(crate) fn outcome_end(
        &mut self,
        context: Option<Arc<GuestTaskContext>>,
    ) -> Option<(
        RestoredEnd<Attributed<InputOutcomeProducer>>,
        OutcomeObserver,
    )> {
        if self.outcome.is_some() {
            return None;
        }
        let (producer, end) = RestoredEnd::new();
        let observer = OutcomeObserver::default();
        self.outcome = Some((WaitingEnd { producer, context }, observer.clone()));
        Some((end, observer))
    }

    /// Continues the stream for the invocation `key`.
    fn start<Ctx: WorkerCtx>(self, ctx: &DurableWorkerCtx<Ctx>, key: InvocationKey) {
        let Self {
            image,
            reopened:
                ReopenedInput {
                    mut streams,
                    endpoint: mut input,
                    last,
                },
            open,
            stream,
            outcome,
        } = self;
        // A call reads its result with the authority of the invocation that made it.
        if matches!(image.session, StreamRegistrationInvocation::Remote(_)) {
            streams = streams.with_auth_ctx(Arc::new(ctx.agent_auth_ctx()));
            input.streams = streams.clone();
        }
        let (mut sender, completion) = InputCompletionSender::new();
        if let Some((outcome, observer)) = outcome {
            let producer = InputOutcomeProducer::new(
                completion,
                streams.clone(),
                input.reader_id.clone(),
                observer,
                ctx.stream_runtime_teardown_probe(),
                open.clone(),
            );
            outcome.continue_with(ctx.attribution.clone(), key, producer);
        }
        match stream {
            Some(stream) => {
                let mut producer = DurableInputProducer::new(input).with_drop_cleanup(
                    ctx.state
                        .dropped_call_event_sender()
                        .expect("worker cleanup queue"),
                    ctx.stream_runtime_teardown_probe(),
                );
                producer.guest_read_ordinal = open.consumed.clone();
                producer.completion = Some(sender);
                producer.open = Some(open);
                stream.continue_with(ctx.attribution.clone(), key, producer);
            }
            // The guest consumed the terminal, which decides the outcome, or it dropped the
            // stream before, and then the outcome never comes.
            None => {
                if let Some(CommittedProducerStreamEvent {
                    payload: CommittedProducerStreamEventPayload::Terminal(terminal),
                    terminal_author,
                    offset,
                    ..
                }) = last
                {
                    sender.terminal(
                        terminal_author.unwrap_or(StreamTerminalAuthor::Protocol),
                        terminal,
                        offset,
                        image.consumed - 1,
                    );
                    sender.deliver();
                }
            }
        }
    }
}

impl DurableInputEndpoint {
    /// Skips the first `consumed` items of the journal, which the guest has, and gives the last of
    /// them.
    fn skip_consumed(
        &mut self,
        consumed: u64,
    ) -> Result<Option<CommittedProducerStreamEvent>, SessionError> {
        let mut last = None;
        for ordinal in self.consumer_read_ordinal..consumed {
            let event = self.journal.pop_front().ok_or_else(|| {
                format!("the journal of the stream ends at {ordinal}, before the {consumed} items that the guest has")
            })?;
            self.nested_mappings.remove(&event.offset);
            self.observations.remove(&ordinal);
            last = Some(event);
        }
        self.consumer_read_ordinal = consumed;
        Ok(last)
    }
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    /// Takes the durable streams that the restored image holds for the invocation of the loop.
    pub(crate) fn take_restored_inputs(&mut self) -> Vec<RestoredInput> {
        self.state
            .invocations
            .loop_entry_mut()
            .start_index
            .map(|start| self.state.host_ends.take_restored_inputs(start))
            .unwrap_or_default()
    }
}

/// Continues the restored streams `inputs` of the invocation of the loop, whose state the image
/// has set.
pub(crate) fn start_restored<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    inputs: Vec<RestoredInput>,
) {
    let key = ctx.invocation_key();
    for input in inputs {
        input.start(ctx, key);
    }
}

/// Opens the streams `images` again, each after the items that the guest consumed. Their readers
/// share one session where the captured ones did, because it numbers the streams inside the items.
/// An image that does not fit its session gives a runtime error.
pub(crate) async fn reopen<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    images: &[StreamInputImage],
) -> Result<Vec<ReopenedInput>, WorkerExecutorError> {
    let mut sessions: HashMap<StreamRegistrationInvocation, StreamSession> = HashMap::new();
    let mut inputs = Vec::with_capacity(images.len());
    for image in images {
        let streams = match sessions.get(&image.session) {
            Some(streams) => streams.clone(),
            None => {
                let streams = open_session(ctx, image).await?;
                sessions.insert(image.session.clone(), streams.clone());
                streams
            }
        };
        let input = ReopenedInput::new(streams, image)
            .await
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
        inputs.push(input);
    }
    Ok(inputs)
}

impl ReopenedInput {
    async fn new(streams: StreamSession, image: &StreamInputImage) -> Result<Self, SessionError> {
        let mapping = streams
            .mapping(image.transport_stream_id)
            .filter(|mapping| mapping.role == image.role)
            .ok_or_else(|| {
                format!(
                    "the session has no stream {} that the image reads",
                    image.transport_stream_id
                )
            })?;
        let mut endpoint = streams.endpoint_for_mapping(mapping, 0).await?;
        let last = endpoint.skip_consumed(image.consumed)?;
        Ok(Self {
            streams,
            endpoint,
            last,
        })
    }
}

/// Opens the session of the stream `image`: that of the invocation that reads it, which has its
/// input, or that of a call it made, which has the output of the target.
async fn open_session<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    image: &StreamInputImage,
) -> Result<StreamSession, WorkerExecutorError> {
    match &image.session {
        StreamRegistrationInvocation::Local(invocation) => {
            ctx.public_state
                .worker()
                .open_streaming_input_session(invocation)
                .await
        }
        StreamRegistrationInvocation::Remote(call) => {
            let (streams, _) = caller_durable_rpc_streams(
                CallerStreamsContext::of_invocation(ctx, image.consumer),
                &OwnedAgentId::new(call.callee_environment_id, &call.callee),
                call.callee_fingerprint,
                call.idempotency_key,
                call.clone(),
                ctx.agent_auth_ctx(),
            )
            .await
            .map_err(|error| {
                error
                    .downcast::<WorkerExecutorError>()
                    .unwrap_or_else(|error| {
                        WorkerExecutorError::runtime(format!(
                            "the session of a streaming call: {error:#}"
                        ))
                    })
            })?;
            Ok(streams)
        }
    }
}

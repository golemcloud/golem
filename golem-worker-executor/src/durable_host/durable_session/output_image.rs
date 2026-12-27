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

//! The streams that a guest writes after its method returned them, in a runtime image.
//!
//! The history of a stream holds every item that the host took from the guest, so an image only
//! says which stream of the result the guest writes, and how many items the host took. An image is
//! postponed until the history has all of them. When the history has the end of the stream, the
//! image is postponed until the guest has written every item before it, because the writer of an
//! ended stream has no drain after a restore. A restore opens the session again before it writes to
//! the instance, so an image that does not fit the history is rejected like any other. It gives the
//! guest's ends new consumers that take nothing. When replay begins the invocation, the drains of
//! its result start, and the consumers continue with the next item. An item that the history has
//! after the image is compared with it, as in a full replay.

use super::*;
use crate::durable_host::runtime_image::codec::{
    Decline, InvocationImage, InvocationReturn, StreamOutputImage,
};
use crate::durable_host::stream_outcome::{InvocationProducers, ProducerOutcomeConsumer};
use crate::durable_host::stream_transport::{
    LiveOutputConsumer, OutputStart, accounted_output_stream_pair,
};
use crate::services::HasWorker;
use golem_common::model::InvocationId;
use golem_common::schema::agent::contains_stream_in_graph;
use std::sync::atomic::AtomicBool;

/// What a runtime image needs to know about a stream that the guest writes.
#[derive(Default)]
pub(crate) struct OpenOutput {
    /// How many items the host took from the guest.
    accepted: AtomicU64,
    /// Whether the guest still waits for the end of the write of the last of them.
    writes: AtomicBool,
    /// Whether the host takes no more items.
    closed: AtomicBool,
    outcome_given: AtomicBool,
    destination: OnceLock<OutputDestination>,
}

/// The stream of an invocation's result that the items go to.
struct OutputDestination {
    producer: Arc<DurableStreamStore>,
    invocation: InvocationId,
    handle: DurableStreamHandle,
    transport_stream_id: u64,
    role: SessionStreamRole,
    /// Whether an item can hold a stream.
    holds_streams: bool,
}

impl OpenOutput {
    /// Sets the state of the consumer of the items after it ran.
    pub(crate) fn consumed(&self, accepted: u64, writes: bool, closed: bool) {
        self.accepted.store(accepted, Ordering::Release);
        self.writes.store(writes, Ordering::Release);
        self.closed.store(closed, Ordering::Release);
    }

    pub(crate) fn outcome_given(&self) {
        self.outcome_given.store(true, Ordering::Release);
    }

    fn bind(&self, destination: OutputDestination) {
        // A stream is returned once.
        let _ = self.destination.set(destination);
    }

    /// Records the stream for an image that is taken while the guest does not run. `invocation` is
    /// the invocation that returned the stream, and `start` its `AgentInvocationStarted`. Declines
    /// while the history lacks something that the guest has handed over.
    pub(crate) async fn record(
        &self,
        invocation: InvocationId,
        start: OplogIndex,
    ) -> Result<StreamOutputImage, Decline> {
        let decline =
            |reason: &str| Decline(format!("a stream of the invocation at {start} {reason}"));
        let destination = self
            .destination
            .get()
            .filter(|destination| destination.invocation == invocation)
            .ok_or_else(|| decline("is not in its result"))?;
        if self.writes.load(Ordering::Acquire) {
            return Err(decline("takes an item"));
        }
        if destination.holds_streams {
            return Err(decline("has items that can hold streams"));
        }
        let recorded = destination
            .producer
            .input_high_water(destination.handle.stream_id)
            .await
            .map_err(|error| decline(&format!("does not read: {error}")))?;
        let accepted = self.accepted.load(Ordering::Acquire);
        let outcome_given = self.outcome_given.load(Ordering::Acquire);
        let ended = recorded.as_ref().is_some_and(|recorded| recorded.terminal);
        if ended {
            let terminal = destination
                .producer
                .terminal_event(&destination.handle)
                .await
                .map_err(|error| decline(&format!("does not read: {error}")))?;
            if !terminal.is_some_and(|terminal| reached_end(&terminal, accepted, outcome_given)) {
                return Err(decline(
                    "has a recorded end that the guest has not reached again",
                ));
            }
        } else {
            if outcome_given || self.closed.load(Ordering::Acquire) {
                return Err(decline("is about to end"));
            }
            if item_count(recorded.as_ref()) != accepted {
                return Err(decline("has items that are not recorded yet"));
            }
        }
        Ok(StreamOutputImage {
            invocation: start,
            role: destination.role,
            transport_stream_id: destination.transport_stream_id,
            accepted,
            last: recorded
                .filter(|_| !ended)
                .map(|recorded| recorded.resulting_offset),
            ended,
            outcome_given,
        })
    }
}

/// Whether the guest is past everything that the history of its stream has, when the host took
/// `accepted` items and the history ends with `terminal`. An execution that writes recorded items
/// again finds the terminal in the history before it gets there, and the host still has to take
/// those items. The host can have taken more items than the history has, because a cancel can come
/// before them.
fn reached_end(
    terminal: &CommittedProducerStreamEvent,
    accepted: u64,
    outcome_given: bool,
) -> bool {
    let recorded = terminal.producer_sequence;
    match (terminal.terminal_origin, terminal.terminal_author) {
        // The guest did not make this end, so it does not have to repeat something for it.
        (Some(StreamTerminalOrigin::Control), _) => accepted >= recorded,
        (_, Some(StreamTerminalAuthor::Guest)) => accepted >= recorded && outcome_given,
        // Such an end stands in the place of an item that the host took and could not record. The
        // host also makes one when the channel of a stream closed without an end, and when the
        // task of a byte stream could not record the end that the guest gave. No item is missing
        // then, and the image is postponed. That holds back no healthy invocation: only the return
        // of a tool closes the channel of a stream, and an invocation ends when that task fails.
        _ => accepted > recorded,
    }
}

/// How many items the history has at `recorded`.
fn item_count(recorded: Option<&InputStreamHighWater>) -> u64 {
    recorded.map_or(0, |recorded| {
        recorded.highest_contiguous_sequence + u64::from(!recorded.terminal)
    })
}

impl StreamSession {
    /// Tells the state of `endpoint` that its items go to the stream `handle` of the result of the
    /// invocation of this session.
    pub(super) fn bind_output(
        &self,
        endpoint: &LiveStreamEndpoint,
        handle: &DurableStreamHandle,
        transport_stream_id: u64,
        role: SessionStreamRole,
        graph: &SchemaGraph,
        element_type: &SchemaType,
    ) {
        if let Some(output) = endpoint.output() {
            output.bind(OutputDestination {
                producer: self.producer.clone(),
                invocation: self.session_key.idempotency_key,
                handle: handle.clone(),
                transport_stream_id,
                role,
                holds_streams: contains_stream_in_graph(graph, element_type),
            });
        }
    }
}

/// The recorded result of an invocation whose guest still writes the streams in it, with its
/// session open.
pub(crate) struct ReopenedResult {
    /// The `AgentInvocationStarted` of the invocation.
    invocation: OplogIndex,
    streams: StreamSession,
    graph: Arc<SchemaGraph>,
    /// The result without its streams.
    value: SchemaValue,
    outputs: Vec<ReopenedOutput>,
}

struct ReopenedOutput {
    /// The position of the stream in the image.
    position: usize,
    handle: DurableStreamHandle,
    element_type: SchemaType,
}

/// Opens the results of those of `invocations` that returned streams, and the streams `images` in
/// them, each after the items that the host took from the guest. An image that does not fit its
/// session gives a runtime error.
pub(crate) async fn reopen_results<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    invocations: &[InvocationImage],
    images: &[StreamOutputImage],
) -> Result<Vec<ReopenedResult>, WorkerExecutorError> {
    let mut results = Vec::new();
    for image in invocations {
        let InvocationReturn::Streaming { invocation, .. } = image.returned else {
            continue;
        };
        let runtime_source = ctx
            .runtime_suspension
            .as_ref()
            .map(|runtime| runtime.source());
        let (method_name, streams) = ctx
            .public_state
            .worker()
            .open_streaming_result_session(&invocation, runtime_source)
            .await?;
        let (graph, root, _) =
            crate::worker::invocation::streaming_result_schema(ctx, &method_name)?;
        let result = ReopenedResult::new(
            image.start,
            streams,
            graph,
            &root,
            images
                .iter()
                .enumerate()
                .filter(|(_, output)| output.invocation == image.start),
        )
        .await
        .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?;
        results.push(result);
    }
    Ok(results)
}

impl ReopenedResult {
    async fn new<'a>(
        invocation: OplogIndex,
        streams: StreamSession,
        graph: SchemaGraph,
        root: &SchemaType,
        images: impl Iterator<Item = (usize, &'a StreamOutputImage)>,
    ) -> Result<Self, SessionError> {
        let position = streams
            .current_control_metadata()
            .await?
            .result_position()
            .ok_or_else(|| "the session has no result".to_string())?;
        let returned = streams
            .producer
            .read_invocation_result_value(position, streams.session_key.idempotency_key)
            .await?;
        streams.recover_session_mappings().await?;
        let mut element_types = HashMap::new();
        let value = decode_recursive_stream_value_with_schema(
            ProtoSchemaValue::decode(returned.value.as_slice())
                .map_err(|error| format!("the recorded result does not decode: {error}"))?,
            &graph,
            root,
            |handle_index, path| {
                let element = stream_element_schema(&graph, root, path)?;
                element_types.insert(
                    handle_index,
                    element.cloned().unwrap_or_else(SchemaType::u8),
                );
                Ok(SchemaValueStream::from_host_endpoint(()))
            },
        )?;
        let mut outputs = Vec::new();
        for (position, image) in images {
            let missing = || {
                format!(
                    "the result has no stream {} that the image writes",
                    image.transport_stream_id
                )
            };
            let handle_index = returned
                .stream_bindings
                .iter()
                .position(|binding| {
                    binding.transport_stream_id == image.transport_stream_id
                        && binding.role == image.role
                })
                .ok_or_else(missing)?;
            let handle = streams
                .handle(image.transport_stream_id)
                .ok_or_else(missing)?;
            streams.check_recorded(&handle, image).await?;
            outputs.push(ReopenedOutput {
                position,
                handle,
                element_type: element_types
                    .remove(&(handle_index as u64))
                    .ok_or_else(missing)?,
            });
        }
        Ok(Self {
            invocation,
            streams,
            graph: Arc::new(graph),
            value: strip_streams(value),
            outputs,
        })
    }
}

impl StreamSession {
    /// Checks that the history of the stream has the items that the guest wrote before `image`, and
    /// for an ended stream that it has nothing that the guest still has to write again.
    async fn check_recorded(
        &self,
        handle: &DurableStreamHandle,
        image: &StreamOutputImage,
    ) -> Result<(), SessionError> {
        let stream_id = handle.stream_id;
        let fits = if image.ended {
            self.producer
                .terminal_event(handle)
                .await?
                .is_some_and(|terminal| reached_end(&terminal, image.accepted, image.outcome_given))
        } else {
            let recorded = self.producer.input_high_water(stream_id).await?;
            let last = match image.last {
                Some(last) => Some(self.producer.item_sequence(stream_id, last).await?),
                None => None,
            };
            item_count(recorded.as_ref()) >= image.accepted && last == image.accepted.checked_sub(1)
        };
        if fits {
            Ok(())
        } else {
            Err(format!(
                "the history of the stream {stream_id} does not fit the {} items of the image",
                image.accepted
            )
            .into())
        }
    }
}

/// The host's parts of a restored stream.
pub(crate) struct RestoredOutput {
    pub(crate) open: Arc<OpenOutput>,
    /// Takes the items. Dropped for a writable end that the guest has closed, which ends the
    /// items.
    pub(in crate::durable_host) stream: Option<LiveOutputConsumer>,
    pub(crate) outcome: Option<ProducerOutcomeConsumer>,
}

/// A restored result whose invocation has not begun.
pub(crate) struct RestoredResult {
    invocation: OplogIndex,
    streams: StreamSession,
    graph: Arc<SchemaGraph>,
    value: SchemaValue,
    producers: InvocationProducers,
    drains: Vec<(ReopenedOutput, SessionStreamRole, LiveStreamEndpoint)>,
}

/// Makes the host's parts of the streams `images`, in their order, and the results that
/// [`RestoredResult::start`] continues.
pub(crate) fn restore_results<Ctx: WorkerCtx>(
    ctx: &mut DurableWorkerCtx<Ctx>,
    images: &[StreamOutputImage],
    reopened: Vec<ReopenedResult>,
) -> Result<(Vec<RestoredOutput>, Vec<RestoredResult>), String> {
    let mut outputs = images.iter().map(|_| None).collect::<Vec<_>>();
    let mut results = Vec::with_capacity(reopened.len());
    for ReopenedResult {
        invocation,
        streams,
        graph,
        value,
        outputs: reopened,
    } in reopened
    {
        let mut producers = InvocationProducers::default();
        let mut drains = Vec::with_capacity(reopened.len());
        for output in reopened {
            let image = &images[output.position];
            let producer = ctx.schema_producers.register(&mut producers);
            let (consumer, stream) = accounted_output_stream_pair(
                OutputStart {
                    sequence: image.accepted,
                    after: image.last,
                },
                ctx.live_stream_event_capacity(),
                ctx.stream_runtime_teardown_probe(),
                streams.runtime_source.clone(),
                ctx.create_interrupt_signal(),
                Some(producer.clone()),
            )?;
            let endpoint = stream.take_host_endpoint::<LiveStreamEndpoint>()?;
            producer.output().consumed(image.accepted, false, false);
            if image.outcome_given {
                producer.output().outcome_given();
            }
            streams.bind_output(
                &endpoint,
                &output.handle,
                image.transport_stream_id,
                image.role,
                &graph,
                &output.element_type,
            );
            outputs[output.position] = Some(RestoredOutput {
                open: producer.output().clone(),
                stream: Some(consumer),
                outcome: Some(producer.consumer()),
            });
            // Without its endpoint the stream takes no more items.
            if !image.ended {
                drains.push((output, image.role, endpoint));
            }
        }
        results.push(RestoredResult {
            invocation,
            streams,
            graph,
            value,
            producers,
            drains,
        });
    }
    let outputs = outputs
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| "a stream of the image belongs to no returned invocation".to_string())?;
    Ok((outputs, results))
}

impl RestoredResult {
    /// The `AgentInvocationStarted` of the invocation that returned the result.
    pub(crate) fn invocation(&self) -> OplogIndex {
        self.invocation
    }

    /// Continues the streams for the invocation of the loop, whose state the image has set, and
    /// gives the result without them.
    pub(crate) fn start<Ctx: WorkerCtx>(
        self,
        ctx: &mut DurableWorkerCtx<Ctx>,
    ) -> Result<SchemaValue, WorkerExecutorError> {
        let Self {
            streams,
            graph,
            value,
            producers,
            drains,
            ..
        } = self;
        ctx.state
            .invocations
            .loop_entry_mut()
            .streams_mut()
            .producers_mut()
            .adopt(producers);
        if drains.is_empty() {
            return Ok(value);
        }
        let drains = drains
            .into_iter()
            .map(|(output, role, endpoint)| PendingOwnedStreamDrain {
                activity: streams.drain_activity(&endpoint),
                handle: output.handle,
                endpoint,
                element_type: output.element_type,
                role,
            })
            .collect();
        let source = streams.runtime_source.clone();
        let activity = source.as_ref().map(RuntimeSource::external_activity);
        ctx.schema_output_spawner()?.spawn(async move {
            streams
                .drain_materialized_result(drains, graph, source, activity, true)
                .await
                .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))
        })?;
        Ok(value)
    }
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    /// Takes the result that the restored image holds for the invocation of the loop.
    pub(crate) fn take_restored_result(&mut self) -> Option<RestoredResult> {
        let start = self.state.invocations.loop_entry_mut().start_index?;
        self.state.host_ends.take_restored_result(start)
    }
}

#[cfg(test)]
mod tests;

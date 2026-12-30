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

//! The streams and futures that a guest holds an end of, in a runtime image.
//!
//! The host's part of an HTTP body or transmission is a producer that a task of the Store feeds. An image cannot hold
//! the task. It holds what the task needs to start again: which consume-body call it runs, how
//! far the guest has read, and how to send the request again. A restore makes new producers for
//! the guest's ends, and the task starts when replay begins the invocation that opened the body.
//! It claims its recorded `Start`, and continues the body after the bytes that the guest has.
//!
//! A TCP stream has such a task too (`p3::sockets::in_flight`). This registry counts it with the HTTP
//! tasks, and gives its ends their identifiers.
//!
//! The state of the durable streams that the guest reads or writes is in
//! `durable_session::input_image` and `durable_session::output_image`. This registry only gives their
//! ends identifiers.

use super::request_body::{
    DurableRequestBody, OpenTransmission, RestoredTransmission, TransmissionWiring,
    sent_transmission_task,
};
use super::response_body::{BodyTask, HttpTrailersFutureProducer, OpenBody, RestoredBody};
use super::send::HttpSendAccess;
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::attribution::InvocationKey;
use crate::durable_host::concurrent::InvocationIdSource;
use crate::durable_host::durability::GuestTaskContext;
use crate::durable_host::durable_session::{
    OpenInput, OpenOutput, ReopenedInput, ReopenedResult, RestoredInput, RestoredResult,
    restore_results,
};
use crate::durable_host::golem::agent_invocation_context::restored_cancel_requested;
use crate::durable_host::p3::sockets::in_flight::{
    OpenTcpStream, RestoredTcpStream, RestoredTcpTask, TcpGuestEnd,
};
use crate::durable_host::p3::sockets::tcp::wait_tcp_stream_result;
use crate::durable_host::p3::{DurableP3, durable_p3_view, durable_worker_ctx};
use crate::durable_host::runtime_image::codec::{
    Decline, GuestTasks, HostEndRecord, HostEndState, HostPart, ResponseBodyImage, StoreImage,
    StreamInputImage, StreamOutputImage, TcpStreamImage, TransmissionImage,
};
use crate::durable_host::runtime_image::suspended::FeedingCall;
use crate::workerctx::WorkerCtx;
use golem_common::model::oplog::payload::types::SerializableP3HttpClientSend;
use golem_common::model::oplog::{DurableInvocationId, OplogEntry, OplogIndex};
use golem_schema::schema::wit::wire::{SchemaValueTree, StreamOutcome};
use http_body_util::{BodyExt, Empty};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use tokio::sync::oneshot;
use wasmtime::component::{Accessor, FutureConsumer, Resource, Source};
use wasmtime::snapshot::{HostEnd, HostEndImage, SuspendedLocals};
use wasmtime::{AsContextMut, StoreContextMut};
use wasmtime_wasi_http::p3::bindings::http::client;
use wasmtime_wasi_http::p3::bindings::http::types::{ErrorCode, Response};

/// The identifier of every future that a guest gives to `consume-body`. The host does the same
/// with each of them, so they need no identity of their own.
pub(super) const BODY_RESULT_ID: u64 = 0;

/// The identifier of every future between the HTTP machinery of Wasmtime and the host's own
/// transmission task. The host has both ends of these.
pub(super) const RAW_TRANSMISSION_ID: u64 = u64::MAX;

/// What a TCP receive has between its socket and its durable task: a stream and a result future.
const TCP_RELAY_PAIRS: usize = 2;

/// The host's parts of the streams and futures that the guest holds an end of, and the HTTP sends
/// that have no response yet.
#[derive(Default)]
pub(crate) struct HostEnds {
    last_id: u64,
    parts: HashMap<u64, OpenPart>,
    tasks: Arc<AtomicUsize>,
    /// The restored HTTP and TCP tasks, by the invocation that starts them.
    restored: BTreeMap<OplogIndex, Vec<RestoredTask>>,
    /// The wiring of the restored transmission futures of sends that run again, by the `Start`
    /// of the send.
    restored_wiring: BTreeMap<OplogIndex, TransmissionWiring>,
    sends: Sends,
    /// The restored durable streams, by the invocation that reads them.
    restored_inputs: BTreeMap<OplogIndex, Vec<RestoredInput>>,
    /// The restored results with streams, by the invocation that returned them.
    restored_results: BTreeMap<OplogIndex, RestoredResult>,
    /// The request resources that [`send_again`] made.
    sent_again: HashMap<u32, SentAgain>,
}

enum RestoredTask {
    Body(BodyTask),
    Transmission(TransmissionWiring, DurableInvocationId),
    Tcp(RestoredTcpTask),
}

/// A request that an image sends again.
pub(super) struct SentAgain {
    /// Takes the result of the transmission, if the guest holds its future.
    pub(super) transmission: Option<oneshot::Sender<Result<(), ErrorCode>>>,
}

type Sends = Arc<Mutex<HashMap<OplogIndex, DurableRequestBody>>>;

/// Keeps a send registered until it is dropped.
pub(super) struct PendingSend {
    sends: Sends,
    start: OplogIndex,
}

impl Drop for PendingSend {
    fn drop(&mut self) {
        self.sends
            .lock()
            .expect("pending HTTP sends lock poisoned")
            .remove(&self.start);
    }
}

enum OpenPart {
    BodyStream(Weak<OpenBody>),
    BodyTrailers(Weak<OpenBody>),
    Transmission(Weak<OpenTransmission>),
    CancelRequested(Weak<OplogIndex>),
    InputStream(Weak<OpenInput>),
    InputOutcome(Weak<OpenInput>),
    OutputStream(Weak<OpenOutput>),
    OutputOutcome(Weak<OpenOutput>),
    TcpStream(Weak<OpenTcpStream>),
    TcpResult(Weak<OpenTcpStream>),
    /// The streams and futures between the socket of a receive and its durable task. The host has
    /// both ends of these.
    TcpRelay(Weak<OpenTcpStream>),
}

impl OpenPart {
    fn is_open(&self) -> bool {
        match self {
            Self::BodyStream(body) | Self::BodyTrailers(body) => body.strong_count() > 0,
            Self::CancelRequested(invocation) => invocation.strong_count() > 0,
            Self::InputStream(input) | Self::InputOutcome(input) => input.strong_count() > 0,
            Self::OutputStream(output) | Self::OutputOutcome(output) => output.strong_count() > 0,
            Self::TcpStream(stream) | Self::TcpResult(stream) | Self::TcpRelay(stream) => {
                stream.strong_count() > 0
            }
            Self::Transmission(transmission) => transmission
                .upgrade()
                .is_some_and(|transmission| transmission.has_reader()),
        }
    }
}

/// Counts a task of the Store until it is dropped.
pub(crate) struct LiveTask(Arc<AtomicUsize>);

impl Drop for LiveTask {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl HostEnds {
    fn add(&mut self, part: OpenPart) -> u64 {
        self.parts.retain(|_, part| part.is_open());
        self.last_id += 1;
        self.parts.insert(self.last_id, part);
        self.last_id
    }

    /// The identifier of the stream that gives `body` to the guest.
    pub(super) fn body_stream(&mut self, body: &Arc<OpenBody>) -> u64 {
        self.add(OpenPart::BodyStream(Arc::downgrade(body)))
    }

    /// The identifier of the future that gives the trailers of `body` to the guest.
    pub(super) fn body_trailers(&mut self, body: &Arc<OpenBody>) -> u64 {
        self.add(OpenPart::BodyTrailers(Arc::downgrade(body)))
    }

    /// The identifier of a future that tells of the cancel request of the invocation with the
    /// `AgentInvocationStarted` `invocation`. The producer keeps `invocation`.
    pub(crate) fn cancel_requested(&mut self, invocation: &Arc<OplogIndex>) -> u64 {
        self.add(OpenPart::CancelRequested(Arc::downgrade(invocation)))
    }

    /// The identifier of the stream that gives the items of `input` to the guest.
    pub(crate) fn input_stream(&mut self, input: &Arc<OpenInput>) -> u64 {
        self.add(OpenPart::InputStream(Arc::downgrade(input)))
    }

    /// The identifier of the future that gives the outcome of `input` to the guest.
    pub(crate) fn input_outcome(&mut self, input: &Arc<OpenInput>) -> u64 {
        self.add(OpenPart::InputOutcome(Arc::downgrade(input)))
    }

    /// The identifier of the stream whose items the guest writes to `output`.
    pub(crate) fn output_stream(&mut self, output: &Arc<OpenOutput>) -> u64 {
        self.add(OpenPart::OutputStream(Arc::downgrade(output)))
    }

    /// The identifier of the future whose outcome the guest gives to `output`.
    pub(crate) fn output_outcome(&mut self, output: &Arc<OpenOutput>) -> u64 {
        self.add(OpenPart::OutputOutcome(Arc::downgrade(output)))
    }

    /// The identifiers of the stream and of the result future of `stream`.
    pub(crate) fn tcp_stream(&mut self, stream: &Arc<OpenTcpStream>) -> (u64, u64) {
        (
            self.add(OpenPart::TcpStream(Arc::downgrade(stream))),
            self.add(OpenPart::TcpResult(Arc::downgrade(stream))),
        )
    }

    /// The identifier of what is between the socket of `stream` and its durable task.
    pub(crate) fn tcp_relay(&mut self, stream: &Arc<OpenTcpStream>) -> u64 {
        self.add(OpenPart::TcpRelay(Arc::downgrade(stream)))
    }

    /// Whether the guest holds, at one of `ids`, the end of `stream` itself.
    fn holds_tcp_stream(
        &self,
        mut ids: impl Iterator<Item = u64>,
        stream: &Arc<OpenTcpStream>,
    ) -> bool {
        ids.any(|id| {
            matches!(self.parts.get(&id), Some(OpenPart::TcpStream(open))
                if open.as_ptr() == Arc::as_ptr(stream))
        })
    }

    /// Declines unless each of `pairs`, the streams and futures that have both ends in the host, is
    /// known: the raw one of a transmission, or the relay of one of the recorded TCP streams
    /// `streams`. The guest holds the transmission future that such a raw one decides, which
    /// [`record`] checks, or nobody waits for its result.
    pub(crate) fn check_pairs(
        &self,
        pairs: &[u64],
        streams: &HashMap<*const OpenTcpStream, u32>,
    ) -> Result<(), Decline> {
        let mut relays = HashMap::new();
        for id in pairs.iter().filter(|id| **id != RAW_TRANSMISSION_ID) {
            let is_held = matches!(self.parts.get(id), Some(OpenPart::TcpRelay(stream))
                if streams.contains_key(&stream.as_ptr()));
            let count = relays.entry(*id).or_insert(0);
            *count += 1;
            if !is_held || *count > TCP_RELAY_PAIRS {
                return Err(Decline(
                    "the host holds both ends of a stream or future".to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Takes the restored result of the invocation that started at `start`.
    pub(crate) fn take_restored_result(&mut self, start: OplogIndex) -> Option<RestoredResult> {
        self.restored_results.remove(&start)
    }

    /// Takes the restored durable streams of the invocation that started at `start`.
    pub(crate) fn take_restored_inputs(&mut self, start: OplogIndex) -> Vec<RestoredInput> {
        self.restored_inputs.remove(&start).unwrap_or_default()
    }

    /// Counts a task that is about to be spawned in the Store.
    pub(crate) fn task(&self) -> LiveTask {
        self.tasks.fetch_add(1, Ordering::AcqRel);
        LiveTask(self.tasks.clone())
    }

    /// The identifier of the transmission future that the guest gets.
    pub(super) fn transmission(&mut self, transmission: &Arc<OpenTransmission>) -> u64 {
        self.add(OpenPart::Transmission(Arc::downgrade(transmission)))
    }

    /// Takes the transmission future `id` out, if the guest still held it.
    pub(super) fn take_transmission(&mut self, id: u64) -> Option<Arc<OpenTransmission>> {
        let Some(OpenPart::Transmission(transmission)) = self.parts.get(&id) else {
            return None;
        };
        let transmission = transmission
            .upgrade()
            .filter(|transmission| transmission.has_reader());
        self.parts.remove(&id);
        transmission
    }

    /// Registers the send at `start`, whose request body is `body`, while it has no response.
    pub(super) fn send(&self, start: OplogIndex, body: DurableRequestBody) -> PendingSend {
        self.sends
            .lock()
            .expect("pending HTTP sends lock poisoned")
            .insert(start, body);
        PendingSend {
            sends: self.sends.clone(),
            start,
        }
    }

    /// Whether the send at `start` can run again from its record alone: its whole request body is
    /// in the oplog.
    pub(crate) fn can_send_again(&self, start: OplogIndex) -> bool {
        self.sends
            .lock()
            .expect("pending HTTP sends lock poisoned")
            .get(&start)
            .is_some_and(DurableRequestBody::is_recorded_to_its_end)
    }

    /// What [`send_again`] keeps for the request resource `rep`, if it made that.
    pub(super) fn take_sent_again(&mut self, rep: u32) -> Option<SentAgain> {
        self.sent_again.remove(&rep)
    }

    /// A bound of the bytes that the guest has not read of the open streams. An HTTP body counts
    /// once for each end that the guest can hold.
    pub(crate) fn unread_bytes(&self) -> usize {
        self.parts
            .values()
            .map(|part| match part {
                OpenPart::BodyStream(body) | OpenPart::BodyTrailers(body) => {
                    body.upgrade().map_or(0, |body| body.unread_bytes())
                }
                OpenPart::TcpStream(stream) => {
                    stream.upgrade().map_or(0, |stream| stream.unread_bytes())
                }
                _ => 0,
            })
            .sum()
    }

    /// A bound of the bytes that an image copies for the host's ends, without the unread data of
    /// the streams.
    pub(crate) fn copy_bound<Ctx: WorkerCtx>(
        &self,
        ctx: &DurableWorkerCtx<Ctx>,
    ) -> Result<usize, Decline> {
        // An end has at most one record, with its position, its call and the `Arc` of an output.
        // The lists grow by pushes, so each has room for four elements, or for twice its length.
        const RECORDS: usize = size_of::<TransmissionImage>()
            + size_of::<StreamInputImage>()
            + size_of::<StreamOutputImage>()
            + size_of::<TcpStreamImage>()
            + size_of::<Option<HostPart>>()
            + size_of::<FeedingCall>()
            + size_of::<[u64; 8]>();
        let mut bytes = self.parts.len() * 4 * RECORDS;
        let mut bodies = HashSet::new();
        for part in self.parts.values() {
            if let OpenPart::BodyStream(body) | OpenPart::BodyTrailers(body) = part
                && let Some(body) = body.upgrade()
                && bodies.insert(Arc::as_ptr(&body))
            {
                bytes += body.copy_bound(ctx)?;
            }
        }
        Ok(bytes)
    }

    /// The HTTP and TCP tasks in the Store.
    pub(crate) fn live_tasks(&self) -> usize {
        self.tasks.load(Ordering::Acquire)
    }
}

/// The part of an image that is for the host's ends.
#[derive(Default)]
pub(crate) struct OpenHostEnds {
    /// What the host does at each end, in the order of the ends.
    pub(crate) parts: Vec<Option<HostPart>>,
    pub(crate) bodies: Vec<ResponseBodyImage>,
    pub(crate) transmissions: Vec<TransmissionImage>,
    pub(crate) inputs: Vec<StreamInputImage>,
    pub(crate) tcp_streams: Vec<TcpStreamImage>,
    /// The durable calls of the bodies, transmissions and TCP streams.
    pub(crate) feeding: Vec<FeedingCall>,
}

/// Records the host's parts of the guest's `ends`, whose identifiers are in `locals`. Declines when
/// one of them, a live HTTP or TCP task, or a stream that the host has for itself cannot be in an
/// image. `outputs` are the streams in the results of the invocations that returned, and `start_of`
/// gives the `AgentInvocationStarted` of an invocation in flight.
pub(crate) fn record<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    ends: &[HostEndImage],
    locals: &SuspendedLocals,
    entries: &BTreeMap<OplogIndex, OplogEntry>,
    outputs: &[Arc<OpenOutput>],
    start_of: impl Fn(Option<InvocationKey>) -> Option<OplogIndex>,
    is_in_flight: impl Fn(OplogIndex) -> bool,
) -> Result<OpenHostEnds, Decline> {
    let http = &ctx.state.host_ends;
    let mut open = OpenHostEnds::default();
    let mut positions = HashMap::new();
    let mut input_positions = HashMap::new();
    let mut tcp_positions = HashMap::new();
    let mut tasks = 0;
    let open_ends = || {
        ends.iter()
            .zip(&locals.host_ends)
            .filter(|(end, _)| !end.state.is_done())
            .filter_map(|(_, id)| *id)
    };
    for (end, id) in ends.iter().zip(&locals.host_ends) {
        if end.state.is_done() {
            open.parts.push(None);
            continue;
        }
        let id = id.ok_or_else(|| Decline("the host's part of a stream is unknown".to_string()))?;
        if id == BODY_RESULT_ID {
            open.parts.push(Some(HostPart::BodyResult));
            continue;
        }
        let part = http
            .parts
            .get(&id)
            .ok_or_else(|| Decline("a stream of the guest has no open host part".to_string()))?;
        let body = match part {
            OpenPart::BodyStream(body) | OpenPart::BodyTrailers(body) => body,
            OpenPart::CancelRequested(invocation) => {
                let invocation = invocation
                    .upgrade()
                    .filter(|start| is_in_flight(**start))
                    .ok_or_else(|| {
                        Decline("a cancel future belongs to no invocation in flight".to_string())
                    })?;
                open.parts
                    .push(Some(HostPart::CancelRequested(*invocation)));
                continue;
            }
            OpenPart::InputStream(input) | OpenPart::InputOutcome(input) => {
                let input = input
                    .upgrade()
                    .ok_or_else(|| Decline("a durable stream is gone".to_string()))?;
                let position = match input_positions.get(&Arc::as_ptr(&input)) {
                    Some(position) => *position,
                    None => {
                        let position = open.inputs.len() as u32;
                        open.inputs.push(input.record(|consumer| {
                            start_of(Some(InvocationKey::Invocation(consumer)))
                        })?);
                        input_positions.insert(Arc::as_ptr(&input), position);
                        position
                    }
                };
                open.parts.push(Some(match part {
                    OpenPart::InputStream(_) => HostPart::InputStream(position),
                    _ => HostPart::InputOutcome(position),
                }));
                continue;
            }
            OpenPart::OutputStream(output) | OpenPart::OutputOutcome(output) => {
                let position = outputs
                    .iter()
                    .position(|open| std::ptr::eq(Arc::as_ptr(open), output.as_ptr()))
                    .ok_or_else(|| {
                        Decline("the guest writes a stream that no returned result has".to_string())
                    })? as u32;
                open.parts.push(Some(match part {
                    OpenPart::OutputStream(_) => HostPart::OutputStream(position),
                    _ => HostPart::OutputOutcome(position),
                }));
                continue;
            }
            OpenPart::TcpStream(stream) | OpenPart::TcpResult(stream) => {
                let stream = stream
                    .upgrade()
                    .ok_or_else(|| Decline("a TCP stream is gone".to_string()))?;
                let position = match tcp_positions.get(&Arc::as_ptr(&stream)) {
                    Some(position) => *position,
                    None => {
                        let holds_stream = http.holds_tcp_stream(open_ends(), &stream);
                        let (image, feeding) = stream.record(entries, &start_of, holds_stream)?;
                        let position = open.tcp_streams.len() as u32;
                        open.tcp_streams.push(image);
                        open.feeding.push(feeding);
                        tcp_positions.insert(Arc::as_ptr(&stream), position);
                        tasks += usize::from(stream.has_task());
                        position
                    }
                };
                open.parts.push(Some(match part {
                    OpenPart::TcpStream(_) => HostPart::TcpStream(position),
                    _ => HostPart::TcpResult(position),
                }));
                continue;
            }
            OpenPart::TcpRelay(_) => {
                return Err(Decline(
                    "the guest holds a stream of the host itself".to_string(),
                ));
            }
            OpenPart::Transmission(transmission) => {
                let transmission = transmission
                    .upgrade()
                    .ok_or_else(|| Decline("an HTTP transmission is gone".to_string()))?;
                let (image, feeding) = transmission.record(&is_in_flight)?;
                open.parts.push(Some(
                    HostPart::Transmission(open.transmissions.len() as u32),
                ));
                open.transmissions.push(image);
                open.feeding.extend(feeding);
                tasks += usize::from(transmission.has_task());
                continue;
            }
        };
        let body = body
            .upgrade()
            .ok_or_else(|| Decline("the task of an HTTP body is gone".to_string()))?;
        let position = match positions.get(&Arc::as_ptr(&body)) {
            Some(position) => *position,
            None => {
                let (image, feeding) = body.record(ctx, entries, &start_of)?;
                let position = open.bodies.len() as u32;
                open.bodies.push(image);
                open.feeding.push(feeding);
                positions.insert(Arc::as_ptr(&body), position);
                tasks += usize::from(body.has_task());
                position
            }
        };
        open.parts.push(Some(match part {
            OpenPart::BodyStream(_) => HostPart::BodyStream(position),
            _ => HostPart::BodyTrailers(position),
        }));
    }
    if http.live_tasks() != tasks {
        return Err(Decline(format!(
            "{} HTTP and TCP tasks run, and {tasks} of them are for what the guest holds",
            http.live_tasks()
        )));
    }
    http.check_pairs(&locals.host_pairs, &tcp_positions)?;
    // Without the stream the task is about to end the body, and a new task cannot know how.
    for (position, body) in open.bodies.iter().enumerate() {
        if body.send.is_some()
            && !open
                .parts
                .contains(&Some(HostPart::BodyStream(position as u32)))
        {
            return Err(Decline(format!(
                "the HTTP response body at {} is being closed",
                body.start
            )));
        }
    }
    Ok(open)
}

/// The durable streams of an image, opened again.
#[derive(Default)]
pub(crate) struct ReopenedStreams {
    pub(crate) inputs: Vec<ReopenedInput>,
    pub(crate) results: Vec<ReopenedResult>,
}

/// Makes the host's parts of the guest's ends in `saved` again. Keeps their tasks until [`start_tasks`],
/// and the wiring of a transmission whose send runs again until [`send_again`]. `images` are the
/// ends in the form that Wasmtime takes, and `contexts` has the context of each guest task.
pub(crate) fn restore<Ctx: WorkerCtx>(
    store: &mut StoreContextMut<'_, Ctx>,
    images: &[HostEndImage],
    saved: &StoreImage,
    contexts: &[Option<Arc<GuestTaskContext>>],
    reopened: ReopenedStreams,
) -> Result<Vec<HostEnd>, String> {
    let StoreImage {
        guest_tasks: guest,
        bodies,
        transmissions,
        inputs,
        outputs,
        tcp_streams,
        ..
    } = saved;
    let hook = store.data().p3_http_body_producer_hook();
    let mut restored = bodies
        .iter()
        .map(|body| {
            let activity = store.data().durable_ctx().tail_work_tracker().activity();
            RestoredBody::new(body, hook.clone(), activity)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut transmissions = transmissions.iter().map(Some).collect::<Vec<_>>();
    let mut restored_tcp = tcp_streams
        .iter()
        .map(|stream| {
            let activity = store.data().durable_ctx().tail_work_tracker().activity();
            RestoredTcpStream::new(stream, activity)
        })
        .collect::<Vec<_>>();
    let mut inputs = inputs
        .iter()
        .zip(reopened.inputs)
        .map(|(image, reopened)| RestoredInput::new(image, reopened))
        .collect::<Vec<_>>();
    let (mut outputs, results) = restore_results(
        store.data_mut().durable_ctx_mut(),
        outputs,
        reopened.results,
    )?;
    let mut host_ends = Vec::with_capacity(guest.host_ends.len());
    for (image, end) in images.iter().zip(&guest.host_ends) {
        host_ends.push(match end.host {
            None if image.state.is_done() => continue,
            None => return Err("an open end of the image has no host part".to_string()),
            Some(HostPart::BodyStream(body)) => {
                let body = body_at(&mut restored, body)?;
                let producer = body
                    .stream
                    .take()
                    .ok_or_else(|| "two ends of the image read the same body".to_string())?;
                let id = store
                    .data_mut()
                    .durable_ctx_mut()
                    .state
                    .host_ends
                    .body_stream(&body.open);
                image.produce_stream(store.as_context_mut(), producer, move |store, reader| {
                    reader.set_host_end_id(store, id)
                })
            }
            Some(HostPart::BodyTrailers(body)) => {
                let body = body_at(&mut restored, body)?;
                let (trailers, guard) = body
                    .trailers
                    .take()
                    .ok_or_else(|| "two ends of the image read the same trailers".to_string())?;
                let id = store
                    .data_mut()
                    .durable_ctx_mut()
                    .state
                    .host_ends
                    .body_trailers(&body.open);
                // As in `consume-body`: the body stays open after its task has ended.
                let observed_body = body.open.clone();
                image.produce_future(
                    store.as_context_mut(),
                    HttpTrailersFutureProducer::<Ctx, Ctx>::new(trailers),
                    move |mut store, reader| {
                        reader.set_host_end_id(store.as_context_mut(), id)?;
                        reader.register_terminal_observer(store, move |consumption| {
                            let _body = observed_body;
                            guard.observe(consumption);
                        })
                    },
                )
            }
            Some(HostPart::Transmission(position)) => {
                let transmission = transmissions
                    .get_mut(position as usize)
                    .and_then(Option::take)
                    .ok_or_else(|| format!("no transmission {position} for an end of the image"))?;
                restore_transmission(store, guest, image, transmission)?
            }
            Some(HostPart::CancelRequested(invocation)) => {
                restored_cancel_requested(store, image, invocation)
            }
            Some(part @ (HostPart::InputStream(position) | HostPart::InputOutcome(position))) => {
                let input = inputs.get_mut(position as usize).ok_or_else(|| {
                    format!("no durable stream {position} for an end of the image")
                })?;
                let context = waiting_context(contexts, end)?;
                let ends = &mut store.data_mut().durable_ctx_mut().state.host_ends;
                let twice = || format!("two ends of the image read the durable stream {position}");
                if matches!(part, HostPart::InputStream(_)) {
                    let id = ends.input_stream(&input.open);
                    let producer = input.stream_end(context).ok_or_else(twice)?;
                    image.produce_stream(store.as_context_mut(), producer, move |store, reader| {
                        reader.set_host_end_id(store, id)
                    })
                } else {
                    let id = ends.input_outcome(&input.open);
                    let (producer, observer) = input.outcome_end(context).ok_or_else(twice)?;
                    image.produce_future(
                        store.as_context_mut(),
                        producer,
                        move |mut store, reader| {
                            reader.set_host_end_id(store.as_context_mut(), id)?;
                            observer.register(store, reader)
                        },
                    )
                }
            }
            Some(part @ (HostPart::OutputStream(position) | HostPart::OutputOutcome(position))) => {
                let output = outputs.get_mut(position as usize).ok_or_else(|| {
                    format!("no result stream {position} for an end of the image")
                })?;
                let ends = &mut store.data_mut().durable_ctx_mut().state.host_ends;
                let twice = || format!("two ends of the image write the result stream {position}");
                if matches!(part, HostPart::OutputStream(_)) {
                    let id = ends.output_stream(&output.open);
                    let consumer = output.stream.take().ok_or_else(twice)?;
                    image.consume_stream::<Ctx, SchemaValueTree>(
                        store.as_context_mut(),
                        move |mut store, mut reader| {
                            reader.set_host_end_id(store.as_context_mut(), id)?;
                            reader.pipe(store, consumer)
                        },
                    )
                } else {
                    let id = ends.output_outcome(&output.open);
                    let consumer = output.outcome.take().ok_or_else(twice)?;
                    image.consume_future::<Ctx, Option<StreamOutcome>>(
                        store.as_context_mut(),
                        move |mut store, mut reader| {
                            reader.set_host_end_id(store.as_context_mut(), id)?;
                            reader.pipe(store, consumer)
                        },
                    )
                }
            }
            Some(part @ (HostPart::TcpStream(position) | HostPart::TcpResult(position))) => {
                let stream = restored_tcp
                    .get_mut(position as usize)
                    .ok_or_else(|| format!("no TCP stream {position} for an end of the image"))?;
                let ends = &mut store.data_mut().durable_ctx_mut().state.host_ends;
                let (stream_id, result_id) = ends.tcp_stream(&stream.open);
                let twice = || format!("two ends of the image use the TCP stream {position}");
                if matches!(part, HostPart::TcpResult(_)) {
                    let result = stream.result.take().ok_or_else(twice)?;
                    image.produce_future(
                        store.as_context_mut(),
                        wait_tcp_stream_result(result, stream.open.clone()),
                        move |store, reader| reader.set_host_end_id(store, result_id),
                    )
                } else {
                    match stream.stream.take().ok_or_else(twice)? {
                        TcpGuestEnd::Receive(producer) => image.produce_stream(
                            store.as_context_mut(),
                            producer,
                            move |store, reader| reader.set_host_end_id(store, stream_id),
                        ),
                        TcpGuestEnd::Send(consumer) => image.consume_stream::<Ctx, u8>(
                            store.as_context_mut(),
                            move |mut store, mut reader| {
                                reader.set_host_end_id(store.as_context_mut(), stream_id)?;
                                reader.pipe(store, consumer)
                            },
                        ),
                    }
                }
            }
            Some(HostPart::BodyResult) => image.consume_future::<Ctx, Result<(), ErrorCode>>(
                store.as_context_mut(),
                |mut store, mut reader| {
                    reader.set_host_end_id(store.as_context_mut(), BODY_RESULT_ID)?;
                    reader.pipe(store, DiscardedBodyResult)
                },
            ),
        });
    }
    let ends = &mut store.data_mut().durable_ctx_mut().state.host_ends;
    for input in inputs {
        ends.restored_inputs
            .entry(input.invocation())
            .or_default()
            .push(input);
    }
    for result in results {
        ends.restored_results.insert(result.invocation(), result);
    }
    for (body, image) in restored.into_iter().zip(bodies) {
        ends.restored
            .entry(image.invocation)
            .or_default()
            .push(RestoredTask::Body(body.into_task()));
    }
    for (stream, image) in restored_tcp.into_iter().zip(tcp_streams) {
        ends.restored
            .entry(image.invocation)
            .or_default()
            .push(RestoredTask::Tcp(stream.into_task()));
    }
    Ok(host_ends)
}

/// The context of the guest task whose read of `end` waits, if any.
fn waiting_context(
    contexts: &[Option<Arc<GuestTaskContext>>],
    end: &HostEndRecord,
) -> Result<Option<Arc<GuestTaskContext>>, String> {
    let HostEndState::Readable {
        pending: Some(read),
    } = &end.state
    else {
        return Ok(None);
    };
    contexts
        .get(read.task as usize)
        .cloned()
        .ok_or_else(|| format!("a read of the image names the missing task {}", read.task))
}

fn restore_transmission<Ctx: WorkerCtx>(
    store: &mut StoreContextMut<'_, Ctx>,
    guest: &GuestTasks,
    end: &HostEndImage,
    image: &TransmissionImage,
) -> Result<HostEnd, String> {
    let RestoredTransmission {
        open,
        producer,
        guard,
        wiring,
    } = RestoredTransmission::new(image);
    let ends = &mut store.data_mut().durable_ctx_mut().state.host_ends;
    let id = ends.transmission(&open);
    if guest.calls.iter().any(|call| call.start == image.send) {
        ends.restored_wiring.insert(image.send, wiring);
    } else {
        let id = image
            .id
            .ok_or_else(|| format!("the send at {} does not run again", image.send))?;
        ends.restored
            .entry(id.anchor)
            .or_default()
            .push(RestoredTask::Transmission(wiring, id));
    }
    Ok(end.produce_future(
        store.as_context_mut(),
        producer,
        move |mut store, reader| {
            reader.set_host_end_id(store.as_context_mut(), id)?;
            reader.register_terminal_observer(store, move |consumption| guard.observe(consumption))
        },
    ))
}

fn body_at(bodies: &mut [RestoredBody], position: u32) -> Result<&mut RestoredBody, String> {
    bodies
        .get_mut(position as usize)
        .ok_or_else(|| format!("an end of the image names the missing body {position}"))
}

/// Starts the restored tasks of the invocation of the loop. The state of the image must be in the
/// invocation already, because the tasks close spans of it.
pub(crate) fn start_tasks<Ctx: WorkerCtx>(
    store: &mut StoreContextMut<'_, Ctx>,
) -> wasmtime::Result<()> {
    let ctx = store.data_mut().durable_ctx_mut();
    let Some(tasks) = ctx
        .state
        .invocations
        .loop_entry_mut()
        .start_index
        .and_then(|start| ctx.state.host_ends.restored.remove(&start))
    else {
        return Ok(());
    };
    let key = ctx.invocation_key();
    for task in tasks {
        let ctx = store.data_mut().durable_ctx_mut();
        let attribution = ctx.attribution.clone();
        let captured = attribution.with_scope(Some(key), || attribution.capture());
        match task {
            RestoredTask::Body(task) => {
                let live = (ctx.state.host_ends.task(), task.presence());
                let task = task.start::<Ctx>(ctx).map_err(wasmtime::Error::msg)?;
                store.as_context_mut().spawn(async move |accessor| {
                    let _live = live;
                    let accessor = accessor.with_getter::<DurableP3<Ctx>>(durable_p3_view::<Ctx>);
                    captured.run(task.run(&accessor)).await
                })?;
            }
            RestoredTask::Tcp(task) => {
                let live = (ctx.state.host_ends.task(), task.begin(key));
                store.as_context_mut().spawn(async move |accessor| {
                    let _live = live;
                    let accessor = accessor.with_getter::<DurableP3<Ctx>>(durable_p3_view::<Ctx>);
                    captured.run(task.run(&accessor)).await
                })?;
            }
            RestoredTask::Transmission(wiring, id) => {
                let (task, live) = sent_transmission_task(
                    ctx,
                    wiring.pending,
                    None,
                    InvocationIdSource::Reserved(Some(id)),
                );
                store.as_context_mut().spawn(async move |accessor| {
                    let _live = live;
                    let accessor = accessor.with_getter::<DurableP3<Ctx>>(durable_p3_view::<Ctx>);
                    captured.run(task.run(&accessor)).await
                })?;
            }
        }
    }
    Ok(())
}

/// Makes the `client.send` call at `start` again. `request` is the recorded head. The guest wrote
/// the request body before the image, so the new request has none: the send reads the body from
/// its recorded frames, as it does when it repairs a send without a response.
pub(crate) async fn send_again<Ctx: WorkerCtx>(
    accessor: &Accessor<Ctx, DurableP3<Ctx>>,
    start: OplogIndex,
    request: SerializableP3HttpClientSend,
) -> wasmtime::Result<Result<Resource<Response>, ErrorCode>> {
    let body = Empty::new()
        .map_err(|never: std::convert::Infallible| match never {})
        .boxed_unsync();
    let request = accessor.rebuild_request(&request, &[], &[], body)?;
    accessor.with(|mut access| {
        let state = &mut durable_worker_ctx::<Ctx, Ctx>(access.data_mut()).state;
        let transmission = state
            .host_ends
            .restored_wiring
            .remove(&start)
            .and_then(|wiring| {
                state
                    .p3_http_transmissions
                    .requests
                    .insert(request.rep(), wiring.pending);
                wiring.raw
            });
        state
            .host_ends
            .sent_again
            .insert(request.rep(), SentAgain { transmission });
    });
    match <DurableP3<Ctx> as client::HostWithStore<Ctx>>::send(accessor, request).await {
        Ok(response) => Ok(Ok(response)),
        Err(error) => error.downcast().map(Err),
    }
}

/// Takes the result that the guest gives to `consume-body`. The connection of a restored body
/// is gone, so nothing waits for the result.
struct DiscardedBodyResult;

impl<U: 'static> FutureConsumer<U> for DiscardedBodyResult {
    type Item = Result<(), ErrorCode>;

    fn poll_consume(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        store: StoreContextMut<U>,
        mut source: Source<'_, Self::Item>,
        _finish: bool,
    ) -> Poll<wasmtime::Result<()>> {
        source.read(store, &mut None)?;
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable_host::runtime_image::codec::{StreamEnd, StreamRead, TransmitType};
    use test_r::test;

    #[test]
    fn the_waiting_reads_of_a_guest_task_share_its_context() {
        let end = |task| HostEndRecord {
            instance: 0,
            ty: TransmitType::Stream(0),
            end: StreamEnd {
                handle: 1,
                set: None,
            },
            state: HostEndState::Readable {
                pending: Some(StreamRead {
                    task,
                    options: 0,
                    address: 0,
                    count: 1,
                }),
            },
            host: None,
        };
        let contexts = [None, Some(Arc::new(GuestTaskContext::default()))];
        assert!(waiting_context(&contexts, &end(0)).unwrap().is_none());
        for _ in 0..2 {
            let context = waiting_context(&contexts, &end(1)).unwrap().unwrap();
            assert!(Arc::ptr_eq(&context, contexts[1].as_ref().unwrap()));
        }
        assert!(waiting_context(&contexts, &end(2)).is_err());
    }
}

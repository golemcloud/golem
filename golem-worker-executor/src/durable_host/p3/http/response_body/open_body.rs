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

use super::super::recipe::ResendSource;
use super::*;
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::attribution::InvocationKey;
use crate::durable_host::golem::recipe::{SpanChainRecord, record_span, restore_span, span_bound};
use crate::durable_host::runtime_image::codec::{
    BodySegmentImage, BodySendImage, Decline, ResponseBodyImage,
};
use crate::durable_host::runtime_image::suspended::FeedingCall;
use golem_common::base_model::diff::Hash;
use golem_common::model::oplog::{DurableInvocationId, OplogEntry};
use std::collections::BTreeMap;

/// How far the guest has read a response body. The durable task and the producer of the body
/// share it, so that it is right whenever the event loop of the Store does not run.
///
/// The guest receives a chunk when its read completes, and the task learns that only when it
/// runs again. The producer therefore records what the guest received.
pub(in crate::durable_host::p3::http) struct OpenBody {
    send: Option<BodySend>,
    state: Mutex<OpenBodyState>,
}

/// The send that gave the response of a body.
#[derive(Clone)]
struct BodySend {
    span: P3HttpSendSpan,
    method: String,
    uri: String,
    resend: Option<ResendSource>,
}

#[derive(Default)]
struct OpenBodyState {
    /// The invocation that opened the body. A restored body gets it when that invocation begins.
    invocation: Option<InvocationKey>,
    /// The `Start` of the consume-body call, once the task has it.
    start: Option<OplogIndex>,
    phase: BodyPhase,
    delivered: DeliveredBody,
    /// The rest of a chunk whose first bytes the guest received. All of the chunk counts as
    /// delivered.
    buffered: Bytes,
    /// Whether the durable task of the body is in the Store.
    has_task: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::durable_host::p3::http) enum BodyPhase {
    Reading {
        /// The `Start` of the chunk that the task produces for the guest.
        undelivered: Option<OplogIndex>,
    },
    /// The guest reads no more chunks, and the consume-body call has no result yet.
    Ending,
    /// The consume-body call has its result, which the trailers future gives to the guest.
    Ended,
}

impl Default for BodyPhase {
    fn default() -> Self {
        Self::Reading { undelivered: None }
    }
}

impl OpenBody {
    pub(super) fn new(
        invocation: Option<InvocationKey>,
        response: Option<&OpenP3HttpResponseState>,
    ) -> Arc<Self> {
        Arc::new(Self {
            send: response.map(|response| BodySend {
                span: response.span.clone(),
                method: response.method.clone(),
                uri: response.uri.clone(),
                resend: response.resend.as_ref().map(ResendSource::of),
            }),
            state: Mutex::new(OpenBodyState {
                invocation,
                ..Default::default()
            }),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, OpenBodyState> {
        self.state.lock().expect("open HTTP body lock poisoned")
    }

    pub(in crate::durable_host::p3::http) fn has_task(&self) -> bool {
        self.state().has_task
    }

    pub(in crate::durable_host::p3::http) fn unread_bytes(&self) -> usize {
        self.state().buffered.len()
    }

    /// A bound of the bytes that [`Self::record`] copies, without the unread data.
    pub(in crate::durable_host::p3::http) fn copy_bound<Ctx: WorkerCtx>(
        &self,
        ctx: &DurableWorkerCtx<Ctx>,
    ) -> Result<usize, Decline> {
        let ended = matches!(self.state().phase, BodyPhase::Ended);
        let send = match &self.send {
            // The record of an ended body has no send.
            Some(send) if !ended => {
                let resend = match &send.resend {
                    Some(resend) => resend.copy_bound()?,
                    None => 0,
                };
                span_bound(ctx, &send.span.span_id) + send.method.len() + send.uri.len() + resend
            }
            _ => 0,
        };
        // The segments are copied once more on the way to the image.
        let segments = self.state().delivered.segment_count();
        // The list of the bodies grows by pushes.
        Ok(4 * size_of::<ResponseBodyImage>()
            + 2 * (segments + 1) * size_of::<BodySegmentImage>()
            + send)
    }

    /// Marks the task of the body as present until the result is dropped.
    pub(in crate::durable_host::p3::http) fn task(self: &Arc<Self>) -> BodyTaskPresence {
        self.state().has_task = true;
        BodyTaskPresence(self.clone())
    }

    /// The body in an image, and what replay needs of its consume-body call.
    pub(in crate::durable_host::p3::http) fn record<Ctx: WorkerCtx>(
        &self,
        ctx: &DurableWorkerCtx<Ctx>,
        entries: &BTreeMap<OplogIndex, OplogEntry>,
        start_of: impl Fn(Option<InvocationKey>) -> Option<OplogIndex>,
    ) -> Result<(ResponseBodyImage, FeedingCall), Decline> {
        let decline = |reason: &str| Decline(format!("an open HTTP response body {reason}"));
        let state = self.state();
        let start = state.start.ok_or_else(|| decline("has no Start yet"))?;
        let invocation = start_of(state.invocation)
            .ok_or_else(|| decline("belongs to no invocation in flight"))?;
        let Some(OplogEntry::Start {
            invocation_id: Some(id),
            ..
        }) = entries.get(&start)
        else {
            return Err(decline("has no durable identity"));
        };
        let (undelivered, send) = match state.phase {
            BodyPhase::Reading { undelivered } => {
                let send = self
                    .send
                    .as_ref()
                    .ok_or_else(|| decline("belongs to no send"))?;
                let resend = send
                    .resend
                    .clone()
                    .ok_or_else(|| decline("cannot be requested again"))?;
                let send = BodySendImage {
                    span: record_span(ctx, &send.span.span_id)
                        .ok_or_else(|| decline("has no span"))?,
                    persisted: send.span.persisted,
                    send_start_index: send.span.send_start_index,
                    method: send.method.clone(),
                    uri: send.uri.clone(),
                    resend: resend.record()?,
                };
                (undelivered, Some(send))
            }
            BodyPhase::Ending => return Err(decline("is being closed")),
            BodyPhase::Ended => (None, None),
        };
        Ok((
            ResponseBodyImage {
                invocation,
                start,
                id: *id,
                delivered: state
                    .delivered
                    .segments()
                    .into_iter()
                    .map(|segment| BodySegmentImage {
                        bytes: segment.bytes,
                        digest: Hash::new(segment.digest),
                    })
                    .collect(),
                buffered: state.buffered.to_vec(),
                send,
            },
            FeedingCall { start, undelivered },
        ))
    }

    pub(super) fn opened(&self, start: OplogIndex) {
        self.state().start = Some(start);
    }

    pub(super) fn producing(&self, chunk: Option<OplogIndex>) {
        self.state().phase = BodyPhase::Reading { undelivered: chunk };
    }

    /// The guest received the first bytes of the chunk `bytes`.
    pub(super) fn received(&self, bytes: &[u8]) {
        let mut state = self.state();
        state.delivered.add(bytes);
        state.phase = BodyPhase::Reading { undelivered: None };
    }

    pub(super) fn ending(&self) {
        self.state().phase = BodyPhase::Ending;
    }

    pub(super) fn ended(&self) {
        self.state().phase = BodyPhase::Ended;
    }

    pub(super) fn delivered(&self) -> DeliveredBody {
        self.state().delivered.clone()
    }

    /// Keeps the rest of a chunk for the next reads.
    pub(super) fn buffer(&self, rest: Bytes) {
        self.state().buffered = rest;
    }

    /// Takes the next buffered bytes, at most `capacity` if there is one. `None` means that
    /// nothing is buffered.
    pub(super) fn take_buffered(&self, capacity: Option<usize>) -> Option<Bytes> {
        let mut state = self.state();
        if state.buffered.is_empty() {
            return None;
        }
        let count = capacity.map_or(state.buffered.len(), |capacity| {
            capacity.min(state.buffered.len())
        });
        Some(state.buffered.split_to(count))
    }
}

pub(in crate::durable_host::p3::http) struct BodyTaskPresence(Arc<OpenBody>);

impl Drop for BodyTaskPresence {
    fn drop(&mut self) {
        self.0.state().has_task = false;
    }
}

/// A body of an image: the producers for the guest's ends, and the task that feeds them.
pub(in crate::durable_host::p3::http) struct RestoredBody {
    pub(in crate::durable_host::p3::http) open: Arc<OpenBody>,
    pub(in crate::durable_host::p3::http) stream: Option<DurableHttpBodyProducer>,
    pub(in crate::durable_host::p3::http) trailers: Option<(
        oneshot::Receiver<HttpTrailersResolution>,
        HttpFutureDeliveryGuard,
    )>,
    task: BodyTask,
}

/// The task of a restored body, before the invocation that opened it continues.
pub(in crate::durable_host::p3::http) struct BodyTask {
    open: Arc<OpenBody>,
    demand_rx: mpsc::Receiver<HttpBodyDemand>,
    demand_signal: Arc<HttpBodyDemandSignal>,
    trailers_tx: oneshot::Sender<HttpTrailersResolution>,
    trailers_delivery: Arc<HttpFutureDelivery>,
    activity: TailActivity,
    id: DurableInvocationId,
    span: Option<SpanChainRecord>,
    resend: Option<P3HttpSendRebuild>,
}

impl RestoredBody {
    pub(in crate::durable_host::p3::http) fn new(
        image: &ResponseBodyImage,
        hook: Option<Arc<dyn P3HttpBodyProducerHook>>,
        activity: TailActivity,
    ) -> Result<Self, String> {
        let resend = image
            .send
            .as_ref()
            .map(|send| P3HttpSendRebuild::from(send.resend.clone()));
        let send = match &image.send {
            Some(send) => Some(BodySend {
                span: P3HttpSendSpan::restored(
                    send.span
                        .span_id()
                        .ok_or_else(|| "the send of an HTTP body has no span".to_string())?
                        .clone(),
                    send.persisted,
                    send.send_start_index,
                ),
                method: send.method.clone(),
                uri: send.uri.clone(),
                resend: resend.as_ref().map(ResendSource::of),
            }),
            None => None,
        };
        let open = Arc::new(OpenBody {
            send,
            state: Mutex::new(OpenBodyState {
                delivered: DeliveredBody::restored(
                    image
                        .delivered
                        .iter()
                        .map(|segment| BodySegment {
                            bytes: segment.bytes,
                            digest: segment.digest.into_blake3(),
                        })
                        .collect(),
                ),
                buffered: Bytes::from(image.buffered.clone()),
                ..Default::default()
            }),
        });
        let (demand_tx, demand_rx) = demand_channel();
        let demand_signal = Arc::new(HttpBodyDemandSignal::default());
        let (trailers_tx, trailers_rx) = oneshot::channel();
        let trailers_delivery = HttpFutureDelivery::new();
        let mut stream =
            DurableHttpBodyProducer::new(demand_tx, demand_signal.clone(), hook, open.clone());
        // The consume-body call has its result, so the task takes no more demands.
        stream.finished = image.send.is_none();
        Ok(Self {
            open: open.clone(),
            stream: Some(stream),
            trailers: Some((
                trailers_rx,
                HttpFutureDeliveryGuard::new(trailers_delivery.clone()),
            )),
            task: BodyTask {
                open,
                demand_rx,
                demand_signal,
                trailers_tx,
                trailers_delivery,
                activity,
                id: image.id,
                span: image.send.as_ref().map(|send| send.span.clone()),
                resend,
            },
        })
    }

    /// The task, once the ends that the guest holds took their producers.
    pub(in crate::durable_host::p3::http) fn into_task(self) -> BodyTask {
        if let Some((_, guard)) = self.trailers {
            // The guest dropped the trailers future before the image.
            guard.observe(TerminalConsumption::NotDelivered);
        }
        self.task
    }
}

impl BodyTask {
    pub(in crate::durable_host::p3::http) fn presence(&self) -> BodyTaskPresence {
        self.open.task()
    }

    /// Gives the task the state that it takes over from the response, now that the invocation
    /// has its spans.
    pub(in crate::durable_host::p3::http) fn start<Ctx: WorkerCtx>(
        self,
        ctx: &mut DurableWorkerCtx<Ctx>,
    ) -> Result<HttpConsumeBodyTask<Ctx>, String> {
        if let Some(span) = self.span {
            restore_span(ctx, span)?;
        }
        self.open.state().invocation = Some(ctx.invocation_key());
        let response = self.open.send.clone().map(|send| OpenP3HttpResponseState {
            span: send.span,
            method: send.method,
            uri: send.uri,
            resend: self.resend,
            body_is_placeholder: true,
            observational_owner: None,
        });
        Ok(HttpConsumeBodyTask::new(
            http_body_util::Empty::new()
                .map_err(|never: std::convert::Infallible| match never {})
                .boxed_unsync(),
            self.demand_rx,
            self.demand_signal,
            self.trailers_tx,
            self.trailers_delivery,
            response,
            InvocationIdSource::Reserved(Some(self.id)),
            self.activity,
            self.open,
        ))
    }
}

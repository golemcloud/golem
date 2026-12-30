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

mod open_transmission;

pub(super) use open_transmission::*;

use super::in_flight::LiveTask;
use super::request_write::HttpRequestWriteInterceptor;
use super::response_body::{HttpFutureDelivery, HttpFutureDeliveryGuard};
use super::serialization::{
    deserialize_error_code, deserialize_headers, serialize_error_code, serialize_headers,
};
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::attribution::with_import_access;
use crate::durable_host::concurrent::{
    AccessClaimOptions, DeferredCallReplayOutcome, DurableCallSession, InvocationIdSource,
    LeaveIncompleteOnDrop, import_invocation_id, resolve_current_observational_owner,
};
use crate::durable_host::durability::{
    DurableCallTrapContext, GuestTaskContext, mark_durable_call_trap_context,
};
use crate::durable_host::p3::{
    DurableP3, durable_worker_ctx, observe_function_call_store, wasi_http_view,
};
use crate::durable_host::tail_work::TailActivity;
use crate::services::oplog::{Oplog, OplogError, OplogFence, OplogOps};
use crate::workerctx::WorkerCtx;
use bytes::Bytes;
use golem_common::model::InterruptKind;
use golem_common::model::oplog::host_functions::P3HttpClientRequestBodyTransmission;
use golem_common::model::oplog::payload::types::{
    SerializableHttpErrorCode, SerializableP3HttpRequestBodyFrame,
};
use golem_common::model::oplog::{
    DurableFunctionType, HostRequest, HostRequestNoInput, HostRequestP3HttpClientRequestBodyFrame,
    HostResponseP3HttpClientRequestBodyTransmission, HostStreamKind, OplogEntry, OplogIndex,
};
use golem_common::serialization::serialize;
use http::HeaderMap;
use http_body::Body as HttpBody;
use http_body::Frame;
use http_body::SizeHint;
use http_body_util::BodyExt as _;
use http_body_util::combinators::UnsyncBoxBody;
use std::collections::HashMap;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use tokio::sync::oneshot;
use wasmtime::component::{
    Access, Accessor, FutureAny, FutureConsumer, FutureProducer, FutureReader, Resource, Source,
    StreamAny, StreamReader,
};
use wasmtime::{AsContextMut, StoreContextMut};
use wasmtime_wasi_http::WasiHttp;
use wasmtime_wasi_http::p3::bindings::http::types;
use wasmtime_wasi_http::p3::bindings::http::types::{
    ErrorCode, Headers, Request, RequestOptions, Trailers,
};

/// Upper bound on the number of request-body frame recordings that may be in
/// flight (spawned but not yet appended to the oplog) at the same time. When
/// the window is full, pulling the next frame from the guest body waits until
/// a recording lands, so oplog backpressure propagates to the request-body
/// write side and the in-memory footprint of unrecorded frames stays bounded.
const REQUEST_BODY_RECORDING_WINDOW: usize = 4;

/// Byte budget for keeping pulled request-body frames in memory for resends.
/// Frames within the budget are served synchronously by a resend attempt's
/// view, so the HTTP client writes the whole request (head and body) in one
/// flush. Without this, each resend frame is loaded from the oplog
/// asynchronously: the client flushes the request head first and the body
/// lands on the wire a moment later, and a server that answers the head early
/// without draining the request body (as Node.js-style chaos backends do)
/// then parses the late body bytes as a new, malformed request. Bodies beyond
/// the budget fall back to oplog loads, keeping resend memory bounded.
const REQUEST_BODY_RESEND_CACHE_BYTES: usize = 256 * 1024;

/// Time allowed for a finite upload to end before retrying an incomplete send.
/// A writer that needs the response before closing must not block that retry forever.
const REQUEST_BODY_TRANSPORT_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Durable recorder and resend source for the outgoing request body of a p3
/// `client::send`.
///
/// The live guest body is pulled only on demand: by the active attempt's
/// [`DurableRequestBodyView`] while the request is written to the network, or
/// by [`Self::drain_to_terminal`] when a complete recording is needed.
/// A status retry replays the recorded prefix and continues the live writer
/// without waiting for it to close. Every pulled frame is persisted as a
/// `HostStreamFrame` hint entry (kind [`HostStreamKind::P3HttpRequestBody`])
/// attached to the send's `Start` index, through a bounded in-flight window.
/// Only the oplog index of each recorded frame is kept in memory — never the
/// bytes — so resending an arbitrarily large body needs bounded memory. A
/// terminal frame (`End` or `Error`) is always recorded, including for
/// bodiless sends, also when the HTTP client drops the body before its end. Contents or
/// trailers that the client does not send, such as those of a `GET`, stay unrecorded. While a snapshot is being taken, recording is skipped: the
/// body still streams, but only an unpulled body can be resent.
#[derive(Clone)]
pub(super) struct DurableRequestBody {
    oplog: Arc<dyn Oplog>,
    pub(super) recovery: RequestBodyRecovery,
    recorded_prefix: Option<Arc<RecordedRequestBodyScan>>,
    parent_start_index: OplogIndex,
    recording_enabled: bool,
    state: Arc<Mutex<DurableRequestBodyState>>,
    recording_tasks: Arc<crate::worker::tasks::RuntimeAppendTasks>,
    /// How many writes of contents the guest started. Not set when the host does not see them.
    pub(super) contents_writes: Option<Arc<AtomicUsize>>,
    /// Whether the guest ended the body without an error.
    ended: Arc<AtomicBool>,
}

struct DurableRequestBodyState {
    inner: Pin<Box<UnsyncBoxBody<Bytes, ErrorCode>>>,
    /// One slot per pulled data/trailers frame, in pull order. Terminal frames
    /// get no slot: the in-memory `terminal` drives the views instead.
    slots: Vec<RecordedFrameSlot>,
    /// Byte offset of the next data frame (cumulative pulled data length).
    next_offset: u64,
    /// Number of data/trailers frames pulled from the live guest body,
    /// independent of whether they were recorded. Distinguishes a genuinely
    /// empty body (replayable even without a recording) from a pulled body
    /// whose frames were not recorded (not replayable).
    pulled_frames: usize,
    /// Frame recordings spawned but not yet appended to the oplog.
    pending_recordings: usize,
    /// Bytes of frame payloads currently cached in slots for synchronous
    /// resends; capped by [`REQUEST_BODY_RESEND_CACHE_BYTES`].
    cached_resend_bytes: usize,
    terminal: Option<RequestBodyTerminal>,
    /// First frame-recording failure; refuses resends and fails views.
    recording_failed: Option<OplogError>,
    live_polled: bool,
    active_live_view: bool,
    /// The views that the HTTP client holds. It can drop one before the end of the body: it does
    /// not read the body of a `GET` without a length, and no body beyond its length. The view of an
    /// abandoned attempt can outlive the start of the next one.
    views: usize,
    /// What [`DurableRequestBody::poll_unread_end`] read instead of the end of the body: the
    /// trailers or an error. It is not recorded, and the next read of the live body gives it.
    next_frame: Option<Result<Frame<Bytes>, ErrorCode>>,
    /// Bumped when an attempt's view is revoked (the attempt was abandoned
    /// for a retry). Views created before the bump fail their next poll
    /// instead of serving more frames, so the HTTP client aborts the
    /// abandoned attempt's body write instead of streaming the remaining
    /// frames onto a connection whose response was already consumed.
    revoke_epoch: u64,
    wakers: Vec<Waker>,
}

struct RecordedFrameSlot {
    /// Data length of the frame (0 for trailers), for size hints.
    data_len: u64,
    recording: FrameRecording,
    /// The frame's payload kept in memory while the shared
    /// [`REQUEST_BODY_RESEND_CACHE_BYTES`] budget allows, so a resend view can
    /// serve it synchronously (no oplog round-trip between the request head
    /// and body writes).
    cached: Option<CachedResendFrame>,
}

/// In-memory copy of a pulled request-body frame for synchronous resends.
enum CachedResendFrame {
    Data(Bytes),
    Trailers(HeaderMap),
}

enum FrameRecording {
    /// The recording task is spawned; the oplog index is not known yet.
    InFlight,
    /// The frame's `HostStreamFrame` entry lives at this oplog index.
    Recorded(OplogIndex),
}

enum RequestBodyTerminal {
    End,
    Error(ErrorCode),
}

/// Outcome of [`DurableRequestBody::drain_to_terminal`].
pub(super) enum DurableRequestBodyDrainOutcome {
    /// The whole body (up to a clean end) is recorded: a resend can replay it.
    Replayable,
    /// The guest body failed, a frame recording failed, or the pulled frames
    /// were not recorded: resending is refused.
    NotReplayable,
}

impl DurableRequestBodyState {
    fn wake_all(&mut self) {
        for waker in self.wakers.drain(..) {
            waker.wake();
        }
    }

    fn park(&mut self, cx: &Context<'_>) {
        let waker = cx.waker();
        if !self.wakers.iter().any(|existing| existing.will_wake(waker)) {
            self.wakers.push(waker.clone());
        }
    }

    fn poll_live_frame(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, ErrorCode>>> {
        match self.next_frame.take() {
            Some(frame) => Poll::Ready(Some(frame)),
            None => self.inner.as_mut().poll_frame(cx),
        }
    }

    fn is_unpulled(&self) -> bool {
        !self.live_polled && self.slots.is_empty() && self.terminal.is_none()
    }
}

impl DurableRequestBody {
    pub(super) fn new(
        body: UnsyncBoxBody<Bytes, ErrorCode>,
        oplog: Arc<dyn Oplog>,
        parent_start_index: OplogIndex,
        recording_enabled: bool,
        recording_tasks: Arc<crate::worker::tasks::RuntimeAppendTasks>,
    ) -> Self {
        Self {
            oplog,
            recovery: RequestBodyRecovery::default(),
            recorded_prefix: None,
            parent_start_index,
            recording_enabled,
            recording_tasks,
            contents_writes: None,
            ended: Default::default(),
            state: Arc::new(Mutex::new(DurableRequestBodyState {
                inner: Box::pin(body),
                slots: Vec::new(),
                next_offset: 0,
                pulled_frames: 0,
                pending_recordings: 0,
                cached_resend_bytes: 0,
                terminal: None,
                recording_failed: None,
                live_polled: false,
                active_live_view: false,
                views: 0,
                next_frame: None,
                revoke_epoch: 0,
                wakers: Vec::new(),
            })),
        }
    }

    pub(super) fn from_recording(
        continuation: UnsyncBoxBody<Bytes, ErrorCode>,
        oplog: Arc<dyn Oplog>,
        parent_start_index: OplogIndex,
        recording_tasks: Arc<crate::worker::tasks::RuntimeAppendTasks>,
        scan: RecordedRequestBodyScan,
        recovery: RequestBodyRecovery,
    ) -> Self {
        let mut body = Self::new(
            continuation,
            oplog,
            parent_start_index,
            true,
            recording_tasks,
        );
        {
            let mut state = body.lock_state();
            state.next_offset = scan.covered_len;
            state.pulled_frames = scan.data_frames.len();
            state.terminal = match &scan.terminal {
                Some(RecordedRequestBodyTerminal::End) => Some(RequestBodyTerminal::End),
                Some(RecordedRequestBodyTerminal::Error(error)) => Some(
                    RequestBodyTerminal::Error(deserialize_error_code(error.clone())),
                ),
                None => None,
            };
            let ended = matches!(state.terminal, Some(RequestBodyTerminal::End));
            body.ended.store(ended, Ordering::Release);
        }
        body.recorded_prefix = Some(Arc::new(scan));
        body.recovery = recovery;
        body
    }

    /// A body for one send attempt: serves the already-recorded frames from
    /// the oplog first, then claims the live guest body and continues pulling
    /// (recording as it goes). At most one view may be live at a time.
    pub(super) fn replayer(&self) -> DurableRequestBodyView {
        let epoch = {
            let mut state = self.lock_state();
            state.views += 1;
            state.revoke_epoch
        };
        DurableRequestBodyView {
            shared: self.clone(),
            prefix: self.recorded_prefix.as_ref().map(|scan| {
                recorded_request_body_replay(self.oplog.clone(), scan, self.recovery.clone())
            }),
            pos: 0,
            live_claimed: false,
            pending_load: None,
            epoch,
        }
    }

    /// The refusal a frame recording met, if the storage refused one: the send then failed because
    /// this agent's shard has a new owner, not because of the request.
    pub(super) fn recording_fence(&self) -> Option<OplogFence> {
        match &self.lock_state().recording_failed {
            Some(OplogError::Fenced(fence)) => Some(fence.clone()),
            _ => None,
        }
    }

    /// Whether a failed send attempt may be retried by resending this body:
    /// nothing was pulled yet (a fresh body), or the body ended cleanly with
    /// every frame recorded for replay. A guest body error, a recording
    /// failure, or unrecorded pulled frames refuse the resend.
    pub(super) fn can_replay_after_send_failure(&self) -> bool {
        let state = self.lock_state();
        if state.recording_failed.is_some() || state.pending_recordings != 0 {
            return false;
        }
        match &state.terminal {
            Some(RequestBodyTerminal::Error(_)) => false,
            Some(RequestBodyTerminal::End) => self.recording_enabled || state.pulled_frames == 0,
            None => state.is_unpulled(),
        }
    }

    /// Whether this body can be resent after accepted recordings settle: nothing
    /// was pulled yet, or every pulled frame is recorded, and neither the guest
    /// body nor a frame recording failed. Unlike
    /// [`Self::can_replay_after_send_failure`], a body still streaming counts.
    pub(super) fn may_replay_after_send_failure(&self) -> bool {
        let state = self.lock_state();
        state.recording_failed.is_none()
            && !matches!(state.terminal, Some(RequestBodyTerminal::Error(_)))
            && (self.recording_enabled || state.pulled_frames == 0)
    }

    /// Settle accepted recordings without waiting for the writer to close. The
    /// next view replays that prefix, then continues the same live writer.
    pub(super) async fn prepare_for_status_retry(&self) -> bool {
        self.recovery.settle_recordings().await;
        self.may_replay_after_send_failure()
    }

    /// Whether any data or trailers frames were already pulled from the live
    /// guest body — i.e. a failed attempt had started writing the request
    /// body to the network. Terminal frames alone (a bodiless send) do not
    /// count.
    pub(super) fn frames_consumed(&self) -> bool {
        self.lock_state().pulled_frames > 0
    }

    /// Whether the recording is complete *right now*: the body reached a
    /// terminal, every spawned frame append (including the terminal frame's)
    /// has landed in the oplog, and none failed. Appends run concurrently with
    /// the send, so a `false` here is not final — the recording may still
    /// complete later; a replayed drain then finds the terminal by scanning.
    pub(super) fn recording_complete(&self) -> bool {
        self.is_recorded_until(|_| true)
    }

    /// Tells later whether the guest ended the body without an error, without keeping the body.
    pub(super) fn ended(&self) -> Arc<AtomicBool> {
        self.ended.clone()
    }

    /// Whether the whole body is recorded, and the guest ended it without an error.
    pub(super) fn is_recorded_to_its_end(&self) -> bool {
        self.is_recorded_until(|terminal| matches!(terminal, RequestBodyTerminal::End))
    }

    fn is_recorded_until(&self, terminal: impl FnOnce(&RequestBodyTerminal) -> bool) -> bool {
        let state = self.lock_state();
        self.recording_enabled
            && state.terminal.as_ref().is_some_and(terminal)
            && state.pending_recordings == 0
            && state.recording_failed.is_none()
    }

    /// Revokes the abandoned attempt's view: force-releases its live claim
    /// (the attempt's request/connection may be dropped asynchronously), so a
    /// drain or a subsequent view can pull the body, and bumps the revoke
    /// epoch so the abandoned view's next poll fails instead of serving more
    /// frames. Without the revocation, the HTTP client task that still owns
    /// the abandoned view would keep writing the remaining body frames onto
    /// the old connection after its (rejected) response was already taken —
    /// a server that answered early without draining the request body then
    /// parses those late bytes as a new, malformed request.
    pub(super) fn abandon_active_live_view(&self) {
        let mut state = self.lock_state();
        state.active_live_view = false;
        state.revoke_epoch += 1;
        state.wake_all();
    }

    /// Drain mode for transport retries and response-resend rebuilds that need a
    /// complete recording: pulls the rest of the guest body without an attempt
    /// demanding it, recording every frame, and resolves once the terminal is known.
    pub(super) async fn drain_to_terminal(&self) -> DurableRequestBodyDrainOutcome {
        futures::future::poll_fn(|cx| self.poll_drain(cx)).await
    }

    /// Give a finite upload time to finish, without waiting forever for a writer
    /// that needs the response before closing. Accepted recordings finish before
    /// the caller hands an incomplete send back to reconstruction.
    pub(super) async fn drain_for_transport_retry(
        &self,
    ) -> Result<DurableRequestBodyDrainOutcome, tokio::time::error::Elapsed> {
        let outcome = tokio::time::timeout(
            REQUEST_BODY_TRANSPORT_DRAIN_TIMEOUT,
            self.drain_to_terminal(),
        )
        .await;
        self.recovery.settle_recordings().await;
        outcome
    }

    /// Records the end of a body that the HTTP client released before the end, once the guest ends
    /// it. Does not read when the guest started a write that the client did not take: the client
    /// does not send it, and a read would let a guest that waits for it write on.
    pub(super) fn poll_unread_end(&self, cx: &mut Context<'_>) {
        let Some(writes) = &self.contents_writes else {
            return;
        };
        // The frames of a recorded prefix do not tell how many writes the client took.
        if !self.recording_enabled || self.recorded_prefix.is_some() {
            return;
        }
        let mut state = self.lock_state();
        if state.views > 0 || state.terminal.is_some() || state.recording_failed.is_some() {
            state.park(cx);
            return;
        }
        if state.next_frame.is_some() || writes.load(Ordering::Acquire) > state.pulled_frames {
            return;
        }
        match state.inner.as_mut().poll_frame(cx) {
            Poll::Ready(None) => {
                state.live_polled = true;
                self.record_terminal(&mut state, RequestBodyTerminal::End);
            }
            Poll::Ready(Some(frame)) => state.next_frame = Some(frame),
            Poll::Pending => {}
        }
    }

    fn poll_drain(&self, cx: &mut Context<'_>) -> Poll<DurableRequestBodyDrainOutcome> {
        let mut state = self.lock_state();
        loop {
            if state.recording_failed.is_some() {
                return Poll::Ready(DurableRequestBodyDrainOutcome::NotReplayable);
            }
            match &state.terminal {
                Some(RequestBodyTerminal::End) => {
                    return Poll::Ready(if self.recording_enabled || state.pulled_frames == 0 {
                        DurableRequestBodyDrainOutcome::Replayable
                    } else {
                        DurableRequestBodyDrainOutcome::NotReplayable
                    });
                }
                Some(RequestBodyTerminal::Error(_)) => {
                    return Poll::Ready(DurableRequestBodyDrainOutcome::NotReplayable);
                }
                None => {}
            }
            if state.active_live_view {
                state.park(cx);
                return Poll::Pending;
            }
            if self.recording_enabled && state.pending_recordings >= REQUEST_BODY_RECORDING_WINDOW {
                state.park(cx);
                return Poll::Pending;
            }
            match state.poll_live_frame(cx) {
                Poll::Ready(Some(Ok(frame))) => {
                    state.live_polled = true;
                    let _ = self.accept_live_frame(&mut state, frame);
                }
                Poll::Ready(Some(Err(error))) => {
                    state.live_polled = true;
                    self.record_terminal(&mut state, RequestBodyTerminal::Error(error));
                }
                Poll::Ready(None) => {
                    state.live_polled = true;
                    self.record_terminal(&mut state, RequestBodyTerminal::End);
                }
                Poll::Pending => {
                    state.park(cx);
                    return Poll::Pending;
                }
            }
        }
    }

    /// Bookkeeping for one frame pulled from the live guest body: records it
    /// (when recording is enabled) and returns it for delivery. Frames that
    /// are neither data nor trailers are dropped (`None`).
    fn accept_live_frame(
        &self,
        state: &mut DurableRequestBodyState,
        frame: Frame<Bytes>,
    ) -> Option<Frame<Bytes>> {
        match frame.into_data().map_err(Frame::into_trailers) {
            Ok(data) => {
                state.pulled_frames += 1;
                if self.recording_enabled {
                    let cached = (state.cached_resend_bytes + data.len()
                        <= REQUEST_BODY_RESEND_CACHE_BYTES)
                        .then(|| {
                            state.cached_resend_bytes += data.len();
                            CachedResendFrame::Data(data.clone())
                        });
                    self.spawn_frame_recording(
                        state,
                        Some((data.len() as u64, cached)),
                        SerializableP3HttpRequestBodyFrame::Data {
                            offset: state.next_offset,
                            bytes: data.to_vec(),
                        },
                    );
                }
                state.next_offset = state.next_offset.saturating_add(data.len() as u64);
                Some(Frame::data(data))
            }
            Err(Ok(trailers)) => {
                state.pulled_frames += 1;
                if self.recording_enabled {
                    let cached = (state.cached_resend_bytes <= REQUEST_BODY_RESEND_CACHE_BYTES)
                        .then(|| CachedResendFrame::Trailers(trailers.clone()));
                    self.spawn_frame_recording(
                        state,
                        Some((0, cached)),
                        SerializableP3HttpRequestBodyFrame::Trailers(Some(serialize_headers(
                            &trailers,
                        ))),
                    );
                }
                Some(Frame::trailers(trailers))
            }
            Err(Err(_)) => None,
        }
    }

    fn record_terminal(&self, state: &mut DurableRequestBodyState, terminal: RequestBodyTerminal) {
        if self.recording_enabled {
            let frame = match &terminal {
                RequestBodyTerminal::End => SerializableP3HttpRequestBodyFrame::End,
                RequestBodyTerminal::Error(error) => {
                    SerializableP3HttpRequestBodyFrame::Error(serialize_error_code(error))
                }
            };
            self.spawn_frame_recording(state, None, frame);
        }
        if matches!(terminal, RequestBodyTerminal::End) {
            self.ended.store(true, Ordering::Release);
        }
        state.terminal = Some(terminal);
        state.wake_all();
    }

    /// Spawns the oplog append of one frame. With `slot_data` set, a
    /// replayable slot is pushed for the frame (data length plus the optional
    /// in-memory resend copy); terminal frames pass `None`.
    fn spawn_frame_recording(
        &self,
        state: &mut DurableRequestBodyState,
        slot_data: Option<(u64, Option<CachedResendFrame>)>,
        frame: SerializableP3HttpRequestBodyFrame,
    ) {
        let Some(recording) = self.recording_tasks.register() else {
            state.recording_failed = Some(OplogError::Payload(
                "request body belongs to an abandoned runtime".to_string(),
            ));
            self.recovery.producer.lock().unwrap().error = state.recording_failed.clone();
            state.wake_all();
            return;
        };
        let slot = slot_data.map(|(data_len, cached)| {
            state.slots.push(RecordedFrameSlot {
                data_len,
                recording: FrameRecording::InFlight,
                cached,
            });
            state.slots.len() - 1
        });
        state.pending_recordings += 1;
        let recovery = self.recovery.clone();
        recovery.producer.lock().unwrap().pending += 1;
        let oplog = self.oplog.clone();
        let parent_start_index = self.parent_start_index;
        let shared = self.state.clone();
        tokio::task::spawn(async move {
            let _recording = recording;
            let result = record_frame_entry(oplog, parent_start_index, frame).await;
            {
                let mut producer = recovery.producer.lock().unwrap();
                producer.pending -= 1;
                if let Err(error) = &result
                    && (producer.error.is_none() || matches!(error, OplogError::Fenced(_)))
                {
                    producer.error = Some(error.clone());
                }
                for waker in producer.wakers.drain(..) {
                    waker.wake();
                }
            }
            let mut state = shared
                .lock()
                .expect("p3 durable request body mutex poisoned");
            state.pending_recordings -= 1;
            match result {
                Ok(index) => {
                    if let Some(slot) = slot {
                        state.slots[slot].recording = FrameRecording::Recorded(index);
                    }
                }
                Err(error) => {
                    if state.recording_failed.is_none() {
                        state.recording_failed = Some(error);
                    }
                }
            }
            state.wake_all();
        });
    }

    #[cfg(test)]
    fn has_pending_recordings(&self) -> bool {
        self.lock_state().pending_recordings > 0
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, DurableRequestBodyState> {
        self.state
            .lock()
            .expect("p3 durable request body mutex poisoned")
    }
}

/// Serializes one request-body frame and appends its `HostStreamFrame` hint
/// entry, returning the assigned index. The payload reference is built without
/// an in-memory cache: reading it back goes through the oplog (inline bytes or
/// blob storage), which is what keeps resends bounded-memory.
pub(super) async fn record_frame_entry(
    oplog: Arc<dyn Oplog>,
    parent_start_index: OplogIndex,
    frame: SerializableP3HttpRequestBodyFrame,
) -> Result<OplogIndex, OplogError> {
    let request = HostRequest::from(HostRequestP3HttpClientRequestBodyFrame { frame });
    let bytes = serialize(&request)?;
    let raw = oplog.upload_raw_payload(bytes).await?;
    let payload = raw.into_payload::<HostRequest>()?;
    oplog
        .add(OplogEntry::host_stream_frame(
            parent_start_index,
            HostStreamKind::P3HttpRequestBody,
            payload,
        ))
        .await
}

/// Loads one recorded data/trailers frame back from its `HostStreamFrame`
/// entry. The canonical read merges not-yet-committed buffered entries,
/// so a resend within the same session can replay frames that have not been
/// committed yet.
async fn load_recorded_frame(
    oplog: Arc<dyn Oplog>,
    index: OplogIndex,
) -> Result<Frame<Bytes>, RecordedFrameError> {
    let internal = RecordedFrameError::Corrupt;
    let entry = oplog.read(index).await?;
    let OplogEntry::HostStreamFrame { payload, .. } = entry else {
        return Err(internal(format!(
            "oplog entry at {index} is not a recorded request-body frame"
        )));
    };
    let request = oplog
        .download_payload_classified::<HostRequest>(payload)
        .await
        .map_err(RecordedFrameError::from)?;
    let HostRequest::P3HttpClientRequestBodyFrame(frame) = request else {
        return Err(internal(format!(
            "oplog entry at {index} carries an unexpected payload type"
        )));
    };
    match frame.frame {
        SerializableP3HttpRequestBodyFrame::Data { bytes, .. } => {
            Ok(Frame::data(Bytes::from(bytes)))
        }
        SerializableP3HttpRequestBodyFrame::Trailers(trailers) => Ok(Frame::trailers(
            deserialize_headers(trailers.unwrap_or_default()),
        )),
        SerializableP3HttpRequestBodyFrame::End | SerializableP3HttpRequestBodyFrame::Error(_) => {
            Err(internal(format!(
                "recorded request-body frame at {index} is a terminal frame"
            )))
        }
    }
}

/// Summary of the `HostStreamFrame` request-body recording found in the oplog
/// for one send, merged by offset across crash/re-exec generations.
pub(super) struct RecordedRequestBodyScan {
    /// Contiguously covered byte length from offset 0. Data frames from
    /// different generations may duplicate or overlap; coverage stops at the
    /// first gap.
    pub(super) covered_len: u64,
    /// Every recorded data frame, sorted by `(offset, len)`. Only the oplog
    /// index of each frame is kept — never the bytes.
    pub(super) data_frames: Vec<RecordedDataFrame>,
    /// The entry of the first recorded trailers frame, if any. Generations may
    /// record the trailers more than once; the guest re-produces the same
    /// trailers deterministically, so any one of them is authoritative.
    pub(super) trailers_index: Option<OplogIndex>,
    /// The recorded terminal frame, if any: the recording is complete and
    /// needs no continuation. If generations disagree (which a deterministic
    /// guest never produces), the error terminal wins.
    pub(super) terminal: Option<RecordedRequestBodyTerminal>,
}

/// Location and extent of one recorded request-body data frame.
pub(super) struct RecordedDataFrame {
    pub(super) offset: u64,
    pub(super) len: u64,
    pub(super) index: OplogIndex,
}

/// The recorded terminal frame of a request-body recording.
pub(super) enum RecordedRequestBodyTerminal {
    End,
    Error(SerializableHttpErrorCode),
}

/// Facts observed while reproducing the guest request body up to EOF or a live handoff.
/// Recovery compares them with the healed recording before physically re-issuing the request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ReplayedRequestBodyRecordingProof {
    pub(super) final_length: u64,
    pub(super) trailers_present: bool,
}

impl RecordedRequestBodyScan {
    pub(super) fn trailers_recorded(&self) -> bool {
        self.trailers_index.is_some()
    }

    pub(super) fn terminal_recorded(&self) -> bool {
        self.terminal.is_some()
    }

    pub(super) fn validate_reproduction(
        &self,
        reproduced: Option<ReplayedRequestBodyRecordingProof>,
        has_live_continuation: bool,
    ) -> Result<(), RecordedFrameError> {
        match &self.terminal {
            Some(RecordedRequestBodyTerminal::End) => {}
            Some(RecordedRequestBodyTerminal::Error(error)) => {
                return Err(format!(
                    "the recorded request body ended with a guest body error: {error:?}"
                )
                .into());
            }
            None if has_live_continuation => {}
            None => {
                return Err(
                    "the recorded request body is incomplete (no terminal frame was recorded)"
                        .to_string()
                        .into(),
                );
            }
        }
        if let Some(reproduced) = reproduced {
            if self.covered_len != reproduced.final_length
                || self
                    .data_frames
                    .iter()
                    .any(|frame| frame.offset.saturating_add(frame.len) > reproduced.final_length)
            {
                return Err(format!(
                    "the request-body recording does not cover the reproduced {} bytes",
                    reproduced.final_length
                )
                .into());
            }
            if self.trailers_recorded() != reproduced.trailers_present {
                return Err("the request-body recording's trailers do not match replay"
                    .to_string()
                    .into());
            }
        }
        Ok(())
    }
}

/// Storage availability and corrupt history require different recovery paths.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RecordedFrameError {
    Infrastructure(String),
    Fenced(OplogFence),
    Corrupt(String),
    /// The oplog of the agent failed for good: an archive layer did not store it, or it does not
    /// read. The agent fails with this error.
    OplogFailed(golem_service_base::error::worker_executor::WorkerExecutorError),
}

impl From<OplogError> for RecordedFrameError {
    fn from(error: OplogError) -> Self {
        use golem_service_base::error::worker_executor::WorkerExecutorError;
        match (error.agent_failure(), error) {
            (_, OplogError::Fenced(fence)) => Self::Fenced(fence),
            (Some(failure @ WorkerExecutorError::OplogFailed { .. }), _) => {
                Self::OplogFailed(failure)
            }
            (_, error) => Self::Infrastructure(error.to_string()),
        }
    }
}

impl RecordedFrameError {
    pub(super) fn recovery_error(
        &self,
    ) -> Option<golem_service_base::error::worker_executor::WorkerExecutorError> {
        use golem_service_base::error::worker_executor::WorkerExecutorError;
        match self {
            Self::Infrastructure(message) => {
                Some(WorkerExecutorError::recovery_required(message.clone()))
            }
            Self::Fenced(fence) => Some(OplogError::Fenced(fence.clone()).into()),
            Self::OplogFailed(error) => Some(error.clone()),
            Self::Corrupt(_) => None,
        }
    }
}

impl From<String> for RecordedFrameError {
    fn from(message: String) -> Self {
        Self::Corrupt(message)
    }
}

/// A read that failed because the storage did not answer is retried by a recovery; any other
/// read failure is an oplog that failed for good, which fails the agent.
impl From<crate::services::oplog::UnreadableOplog> for RecordedFrameError {
    fn from(error: crate::services::oplog::UnreadableOplog) -> Self {
        if error.is_transient() {
            Self::Infrastructure(error.to_string())
        } else {
            Self::OplogFailed(error.into())
        }
    }
}

impl From<crate::services::oplog::OplogPayloadDownloadError> for RecordedFrameError {
    fn from(error: crate::services::oplog::OplogPayloadDownloadError) -> Self {
        use crate::services::oplog::OplogPayloadDownloadError;
        match error {
            OplogPayloadDownloadError::Backend(error) => Self::Infrastructure(error.to_string()),
            OplogPayloadDownloadError::Corrupt(error) => Self::Corrupt(error.to_string()),
        }
    }
}

/// Carries storage failures across the HTTP transport's binding-specific body error channel.
#[derive(Clone, Default)]
pub(super) struct RequestBodyRecovery {
    recovery: Arc<Mutex<Option<golem_service_base::error::worker_executor::WorkerExecutorError>>>,
    producer: Arc<Mutex<RequestBodyRecordings>>,
}

#[derive(Default)]
struct RequestBodyRecordings {
    pending: usize,
    error: Option<OplogError>,
    wakers: Vec<std::task::Waker>,
}

impl RequestBodyRecovery {
    pub(super) fn transport_error(&self, error: RecordedFrameError) -> ErrorCode {
        if let RecordedFrameError::Fenced(fence) = &error {
            self.producer.lock().unwrap().error = Some(OplogError::Fenced(fence.clone()));
        }
        if matches!(
            error,
            RecordedFrameError::Infrastructure(_) | RecordedFrameError::OplogFailed(_)
        ) && let Some(recovery) = error.recovery_error()
        {
            self.recovery.lock().unwrap().get_or_insert(recovery);
        }
        ErrorCode::InternalError(Some(error.to_string()))
    }

    pub(super) fn error(
        &self,
    ) -> Option<golem_service_base::error::worker_executor::WorkerExecutorError> {
        if let Some(error) = &self.producer.lock().unwrap().error {
            return RecordedFrameError::from(error.clone()).recovery_error();
        }
        self.recovery.lock().unwrap().clone()
    }

    async fn settle_recordings(&self) {
        std::future::poll_fn(|cx| {
            let mut producer = self.producer.lock().unwrap();
            if producer.pending == 0 {
                Poll::Ready(())
            } else {
                producer.wakers.push(cx.waker().clone());
                Poll::Pending
            }
        })
        .await
    }
}

impl std::fmt::Display for RecordedFrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Infrastructure(message) | Self::Corrupt(message) => f.write_str(message),
            Self::Fenced(fence) => write!(f, "{fence:?}"),
            Self::OplogFailed(error) => write!(f, "{error}"),
        }
    }
}

/// Scans matching request-body hints directly, independently of the replay cursor.
/// Frames are downloaded one at a time and merged by offset across generations.
pub(super) async fn scan_recorded_request_body_frames(
    oplog: Arc<dyn Oplog>,
    parent_start_index: OplogIndex,
) -> Result<RecordedRequestBodyScan, RecordedFrameError> {
    const SCAN_CHUNK: u64 = 1024;
    let scan_end = oplog.current_oplog_index().await;
    let mut data_frames: Vec<RecordedDataFrame> = Vec::new();
    let mut trailers_index: Option<OplogIndex> = None;
    let mut terminal: Option<RecordedRequestBodyTerminal> = None;
    let mut next = parent_start_index.next();
    while next <= scan_end {
        let available = scan_end.as_u64() - next.as_u64() + 1;
        let entries = oplog.read_exact(next, SCAN_CHUNK.min(available)).await?;
        for (index, entry) in &entries {
            let OplogEntry::HostStreamFrame {
                parent_start_index: frame_parent,
                kind,
                payload,
                ..
            } = entry
            else {
                continue;
            };
            if *frame_parent != parent_start_index || *kind != HostStreamKind::P3HttpRequestBody {
                continue;
            }
            let request = oplog
                .download_payload_classified::<HostRequest>(payload.clone())
                .await
                .map_err(|error| {
                    use crate::services::oplog::OplogPayloadDownloadError;
                    let message =
                        format!("failed to read recorded request-body frame at {index}: {error}");
                    match error {
                        OplogPayloadDownloadError::Backend(_) => {
                            RecordedFrameError::Infrastructure(message)
                        }
                        OplogPayloadDownloadError::Corrupt(_) => {
                            RecordedFrameError::Corrupt(message)
                        }
                    }
                })?;
            let HostRequest::P3HttpClientRequestBodyFrame(frame) = request else {
                return Err(RecordedFrameError::Corrupt(format!(
                    "oplog entry at {index} carries an unexpected payload type"
                )));
            };
            match frame.frame {
                SerializableP3HttpRequestBodyFrame::Data { offset, bytes } => {
                    data_frames.push(RecordedDataFrame {
                        offset,
                        len: bytes.len() as u64,
                        index: *index,
                    });
                }
                SerializableP3HttpRequestBodyFrame::Trailers(_) => {
                    trailers_index.get_or_insert(*index);
                }
                SerializableP3HttpRequestBodyFrame::End => {
                    if terminal.is_none() {
                        terminal = Some(RecordedRequestBodyTerminal::End);
                    }
                }
                SerializableP3HttpRequestBodyFrame::Error(error) => {
                    terminal = Some(RecordedRequestBodyTerminal::Error(error));
                }
            }
        }
        next = next.range_end(entries.len() as u64).next();
    }
    data_frames.sort_unstable_by_key(|frame| (frame.offset, frame.len));
    let mut covered_len = 0u64;
    for frame in &data_frames {
        if frame.offset > covered_len {
            break;
        }
        covered_len = covered_len.max(frame.offset.saturating_add(frame.len));
    }
    Ok(RecordedRequestBodyScan {
        covered_len,
        data_frames,
        trailers_index,
        terminal,
    })
}

/// A resend body streamed entirely from a completed oplog recording: replays
/// the contiguous data coverage (splitting overlapped frames from merged
/// crash/re-exec generations), then the recorded trailers, then ends. Frame
/// payloads are loaded from the oplog one at a time and dropped after
/// delivery, so resending an arbitrarily large recorded body needs bounded
/// memory. The caller must have verified that the recorded terminal is a clean
/// `End`.
pub(super) fn recorded_request_body_replay(
    oplog: Arc<dyn Oplog>,
    scan: &RecordedRequestBodyScan,
    recovery: RequestBodyRecovery,
) -> UnsyncBoxBody<Bytes, ErrorCode> {
    struct ReplayState {
        oplog: Arc<dyn Oplog>,
        recovery: RequestBodyRecovery,
        /// `(frame index, bytes to skip at its start)` per planned load.
        plan: std::collections::VecDeque<(OplogIndex, usize)>,
        trailers: Option<OplogIndex>,
    }

    let mut plan = std::collections::VecDeque::new();
    let mut pos = 0u64;
    for frame in &scan.data_frames {
        let end = frame.offset.saturating_add(frame.len);
        if end <= pos {
            continue;
        }
        if frame.offset > pos {
            break;
        }
        plan.push_back((frame.index, (pos - frame.offset) as usize));
        pos = end;
    }
    let state = ReplayState {
        oplog,
        recovery,
        plan,
        trailers: scan.trailers_index,
    };
    let stream = futures::stream::try_unfold(state, |mut state| async move {
        if let Some((index, skip)) = state.plan.pop_front() {
            let frame = load_recorded_frame(state.oplog.clone(), index)
                .await
                .map_err(|error| state.recovery.transport_error(error))?;
            let data = frame.into_data().map_err(|_| {
                ErrorCode::InternalError(Some(format!(
                    "recorded request-body frame at {index} is no longer a data frame"
                )))
            })?;
            return Ok(Some((Frame::data(data.slice(skip..)), state)));
        }
        if let Some(index) = state.trailers.take() {
            let frame = load_recorded_frame(state.oplog.clone(), index)
                .await
                .map_err(|error| state.recovery.transport_error(error))?;
            return Ok(Some((frame, state)));
        }
        Ok(None)
    });
    http_body_util::StreamBody::new(stream).boxed_unsync()
}

/// An in-flight load of one recorded body frame from the oplog.
type PendingFrameLoad =
    Pin<Box<dyn Future<Output = Result<Frame<Bytes>, RecordedFrameError>> + Send>>;

/// One attempt's request body handed to the HTTP client: replays the recorded
/// frame prefix from the oplog, then continues with the live guest body.
pub(super) struct DurableRequestBodyView {
    shared: DurableRequestBody,
    prefix: Option<UnsyncBoxBody<Bytes, ErrorCode>>,
    pos: usize,
    live_claimed: bool,
    pending_load: Option<PendingFrameLoad>,
    /// Revoke epoch at creation; when the shared state's epoch moves past it
    /// (the attempt was abandoned for a retry) the view fails its next poll
    /// so the HTTP client aborts the body write.
    epoch: u64,
}

impl Drop for DurableRequestBodyView {
    fn drop(&mut self) {
        let mut state = self.shared.lock_state();
        if self.epoch == state.revoke_epoch && self.live_claimed {
            state.active_live_view = false;
        }
        state.views -= 1;
        state.wake_all();
    }
}

impl HttpBody for DurableRequestBodyView {
    type Data = Bytes;
    type Error = ErrorCode;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if this.epoch < this.shared.lock_state().revoke_epoch {
            return Poll::Ready(Some(Err(ErrorCode::InternalError(Some(
                "request body attempt abandoned for retry".to_string(),
            )))));
        }
        if let Some(prefix) = &mut this.prefix {
            match std::task::ready!(Pin::new(prefix).poll_frame(cx)) {
                Some(frame) => return Poll::Ready(Some(frame)),
                None => this.prefix = None,
            }
        }
        loop {
            if let Some(load) = this.pending_load.as_mut() {
                let frame = std::task::ready!(load.as_mut().poll(cx));
                this.pending_load = None;
                this.pos += 1;
                return Poll::Ready(Some(
                    frame.map_err(|error| this.shared.recovery.transport_error(error)),
                ));
            }
            let shared = this.shared.clone();
            let mut state = shared.lock_state();
            if this.epoch < state.revoke_epoch {
                return Poll::Ready(Some(Err(ErrorCode::InternalError(Some(
                    "request body attempt abandoned for retry".to_string(),
                )))));
            }
            if let Some(error) = &state.recording_failed {
                return Poll::Ready(Some(Err(ErrorCode::InternalError(Some(error.to_string())))));
            }
            if this.pos < state.slots.len() {
                // A cached frame is served synchronously (even while its oplog
                // append is still in flight), so a resend writes the request
                // head and body in one flush instead of dribbling the body
                // after an oplog round-trip.
                if let Some(cached) = &state.slots[this.pos].cached {
                    let frame = match cached {
                        CachedResendFrame::Data(bytes) => Frame::data(bytes.clone()),
                        CachedResendFrame::Trailers(trailers) => Frame::trailers(trailers.clone()),
                    };
                    this.pos += 1;
                    return Poll::Ready(Some(Ok(frame)));
                }
                match &state.slots[this.pos].recording {
                    FrameRecording::Recorded(index) => {
                        this.pending_load =
                            Some(Box::pin(load_recorded_frame(shared.oplog.clone(), *index)));
                        drop(state);
                        continue;
                    }
                    FrameRecording::InFlight => {
                        state.park(cx);
                        return Poll::Pending;
                    }
                }
            }
            match &state.terminal {
                Some(RequestBodyTerminal::Error(error)) => {
                    let error = error.clone();
                    return Poll::Ready(Some(Err(error)));
                }
                Some(RequestBodyTerminal::End) => {
                    return Poll::Ready(None);
                }
                None => {}
            }
            if !this.live_claimed {
                assert!(
                    !state.active_live_view,
                    "only one p3 durable request body live view may be active"
                );
                state.active_live_view = true;
                this.live_claimed = true;
            }
            if shared.recording_enabled && state.pending_recordings >= REQUEST_BODY_RECORDING_WINDOW
            {
                state.park(cx);
                return Poll::Pending;
            }
            match state.poll_live_frame(cx) {
                Poll::Ready(Some(Ok(frame))) => {
                    state.live_polled = true;
                    match shared.accept_live_frame(&mut state, frame) {
                        Some(frame) => {
                            this.pos = state.slots.len();
                            return Poll::Ready(Some(Ok(frame)));
                        }
                        None => {
                            drop(state);
                            continue;
                        }
                    }
                }
                Poll::Ready(Some(Err(error))) => {
                    state.live_polled = true;
                    shared.record_terminal(&mut state, RequestBodyTerminal::Error(error.clone()));
                    return Poll::Ready(Some(Err(error)));
                }
                Poll::Ready(None) => {
                    state.live_polled = true;
                    shared.record_terminal(&mut state, RequestBodyTerminal::End);
                    return Poll::Ready(None);
                }
                Poll::Pending => {
                    // Parking here (in addition to the inner body's own waker)
                    // lets a revoke wake this view so it can fail the write.
                    state.park(cx);
                    return Poll::Pending;
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        if self.prefix.is_some() || self.pending_load.is_some() {
            return false;
        }
        let state = self.shared.lock_state();
        if self.epoch < state.revoke_epoch {
            // A revoked view must be polled so it can fail the body write.
            return false;
        }
        self.pos >= state.slots.len() && matches!(state.terminal, Some(RequestBodyTerminal::End))
    }

    fn size_hint(&self) -> SizeHint {
        if self.prefix.is_some() {
            return SizeHint::default();
        }
        let state = self.shared.lock_state();
        let start = self.pos.min(state.slots.len());
        let prefix_len: u64 = state.slots[start..].iter().map(|slot| slot.data_len).sum();
        let inner = state.inner.size_hint();
        let mut hint = SizeHint::new();
        hint.set_lower(prefix_len.saturating_add(inner.lower()));
        if let Some(upper) = inner.upper() {
            hint.set_upper(prefix_len.saturating_add(upper));
        }
        hint
    }
}

pub(super) struct BodyWithState<B, T> {
    pub(super) body: B,
    pub(super) _state: T,
}

impl<B, T> HttpBody for BodyWithState<B, T>
where
    B: HttpBody + Unpin,
    T: Unpin,
{
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// Resolution delivered to the guest-facing request-body transmission future
/// (the `FutureReader<Result<(), ErrorCode>>` returned by the durable
/// `request::new`) once the transmission outcome is known.
pub(crate) enum HttpTransmissionResolution {
    /// The transmission terminal: recorded (live), replayed, or — for a request
    /// consumed without a `client::send` — the deterministic passthrough value.
    Outcome(Result<(), ErrorCode>),
    /// A durability failure: the transmission future traps with this message,
    /// tagged with the failing call scope's trap context.
    Trap {
        message: String,
        trap_context: DurableCallTrapContext,
    },
}

type HttpRequestTrailersWrite = (
    FutureAny,
    HttpRequestWriteInterceptor<Result<Option<Resource<Trailers>>, ErrorCode>>,
);

/// Wiring of a P3 request or response body transmission future, interposed between
/// the built-in `WasiHttp` future and its guest or transferred host consumer.
///
/// `raw_rx` carries the *raw* transmission result produced by the built-in
/// machinery (the request-body I/O result of a live send, a deterministic
/// body-validation error, the guest-supplied `consume-body` future's value, or
/// `Ok(())` when the wiring is dropped — mirroring the built-in
/// sender-dropped-means-success rule). `resolution_tx` resolves the guest-held
/// future. `demand_rx` fires on the first real read by the guest or a host pipe
/// ([`HttpTransmissionFutureProducer`]); a transmission that is never demanded
/// writes no oplog entries — see
/// [`HttpRequestBodyTransmissionTask`].
///
/// Registered in `HttpTransmissionRegistry::requests` keyed by the request
/// resource rep, and detached by the host call that consumes the request:
/// `client::send` records/replays the result durably
/// ([`HttpRequestBodyTransmissionTask`]), as does `consume-body` with a host-created input.
/// Guest-written input and request drop forward the deterministic raw value with no
/// recording ([`HttpRequestTransmissionPassthroughTask`]).
pub(crate) struct PendingHttpRequestBodyTransmission {
    raw_rx: oneshot::Receiver<Result<(), ErrorCode>>,
    resolution_tx: oneshot::Sender<HttpTransmissionResolution>,
    demand_rx: oneshot::Receiver<()>,
    pub(super) open: Arc<OpenTransmission>,
    contents_write: Option<(StreamAny, HttpRequestWriteInterceptor<u8>)>,
    trailers_write: Option<HttpRequestTrailersWrite>,
    /// See [`DurableRequestBody::contents_writes`].
    pub(super) contents_writes: Option<Arc<AtomicUsize>>,
    pub(super) recovery: RequestBodyRecovery,
}

impl PendingHttpRequestBodyTransmission {
    pub(super) fn install_write_interceptors<U: 'static>(
        &mut self,
        mut store: impl AsContextMut<Data = U>,
    ) -> wasmtime::Result<()> {
        if let Some((reader, interceptor)) = self.contents_write.take() {
            StreamReader::try_from_stream_any(reader)?
                .intercept_guest_writes(store.as_context_mut(), interceptor)?;
        }
        if let Some((reader, interceptor)) = self.trailers_write.take() {
            FutureReader::try_from_future_any(reader)?
                .intercept_guest_writes(store.as_context_mut(), interceptor)?;
        }
        Ok(())
    }
}

/// Resident wiring of the transmission futures of the requests and responses that the guest made.
#[derive(Default)]
pub(crate) struct HttpTransmissionRegistry {
    pub(super) requests: HashMap<u32, PendingHttpRequestBodyTransmission>,
    pub(super) responses: HashMap<u32, PendingHttpRequestBodyTransmission>,
}

pub(super) fn interpose_transmission<Ctx: WorkerCtx, U: Send + 'static>(
    store: &mut Access<U, DurableP3<Ctx>>,
    mut inner: FutureReader<Result<(), ErrorCode>>,
) -> wasmtime::Result<(
    FutureReader<Result<(), ErrorCode>>,
    PendingHttpRequestBodyTransmission,
)> {
    let (raw_tx, raw_rx) = oneshot::channel();
    let open = OpenTransmission::new();
    inner.set_host_end_id(
        store.as_context_mut(),
        super::in_flight::RAW_TRANSMISSION_ID,
    )?;
    inner.pipe(
        store.as_context_mut(),
        HttpTransmissionResultForwarder {
            raw_tx: Some(raw_tx),
            open: open.clone(),
        },
    )?;
    let (producer, pending) = transmission_ends(open.clone(), raw_rx);
    let mut transmission = FutureReader::new(store.as_context_mut(), producer)?;
    let id = {
        let mut access = store.as_context_mut();
        durable_worker_ctx::<Ctx, U>(access.data_mut())
            .state
            .host_ends
            .transmission(&open)
    };
    transmission.set_host_end_id(store.as_context_mut(), id)?;
    let guard = HttpFutureDeliveryGuard::new(open.delivery.clone());
    transmission.register_terminal_observer(store.as_context_mut(), move |consumption| {
        guard.observe(consumption)
    })?;
    Ok((transmission, pending))
}

/// The producer of a transmission future, and the wiring behind it.
fn transmission_ends(
    open: Arc<OpenTransmission>,
    raw_rx: oneshot::Receiver<Result<(), ErrorCode>>,
) -> (
    HttpTransmissionFutureProducer,
    PendingHttpRequestBodyTransmission,
) {
    let (resolution_tx, rx) = oneshot::channel();
    let (demand_tx, demand_rx) = oneshot::channel();
    (
        HttpTransmissionFutureProducer {
            rx,
            demand_tx: Some(demand_tx),
            open: open.clone(),
        },
        PendingHttpRequestBodyTransmission {
            raw_rx,
            resolution_tx,
            demand_rx,
            open,
            contents_write: None,
            trailers_write: None,
            contents_writes: None,
            recovery: RequestBodyRecovery::default(),
        },
    )
}

/// Marks `future`, which the guest passed to the host, as consumed by the host if it is one of
/// the transmission futures. Returns whether it is one.
pub(super) fn transfer_transmission_to_host<Ctx: WorkerCtx, U: Send + 'static>(
    store: &mut Access<U, DurableP3<Ctx>>,
    future: &FutureReader<Result<(), ErrorCode>>,
) -> wasmtime::Result<bool> {
    let mut access = store.as_context_mut();
    let Some(id) = future.host_end_id(&mut access)? else {
        return Ok(false);
    };
    let transferred = durable_worker_ctx::<Ctx, U>(access.data_mut())
        .state
        .host_ends
        .take_transmission(id);
    let Some(open) = transferred else {
        return Ok(false);
    };
    open.delivery.transfer_to_host()?;
    Ok(true)
}

/// Host-side consumer forwarding the built-in transmission future's value into
/// the plain `raw_rx` channel of [`PendingHttpRequestBodyTransmission`]
/// (mirroring the built-in `BodyResultConsumer`), so the durable tasks can
/// await it without store access.
pub(super) struct HttpTransmissionResultForwarder {
    raw_tx: Option<oneshot::Sender<Result<(), ErrorCode>>>,
    open: Arc<OpenTransmission>,
}

impl<U> FutureConsumer<U> for HttpTransmissionResultForwarder
where
    U: 'static,
{
    type Item = Result<(), ErrorCode>;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        store: StoreContextMut<U>,
        mut src: Source<'_, Self::Item>,
        _finish: bool,
    ) -> Poll<wasmtime::Result<()>> {
        let mut result = None;
        src.read(store, &mut result)?;
        let result = result
            .ok_or_else(|| wasmtime::Error::msg("transmission result value missing from source"))?;
        self.open.resolved(&result);
        let tx = self.raw_tx.take().ok_or_else(|| {
            wasmtime::Error::msg("transmission result forwarder polled after completion")
        })?;
        let _ = tx.send(result);
        Poll::Ready(Ok(()))
    }
}

/// Guest-facing request-body transmission `FutureReader` producer, mirroring
/// [`HttpTrailersFutureProducer`]: awaits the resolution from the durable (or
/// passthrough) task and delivers it to the guest.
///
/// The first *real* read (a poll that is not an immediate cancellation) sends
/// a one-shot demand: the durable recording task gates its oplog entries on
/// it. Guest reads and host pipes both demand results; only actual guest consumption
/// records a delivery marker. Undemanded transmissions record nothing.
pub(super) struct HttpTransmissionFutureProducer {
    rx: oneshot::Receiver<HttpTransmissionResolution>,
    demand_tx: Option<oneshot::Sender<()>>,
    open: Arc<OpenTransmission>,
}

impl HttpTransmissionFutureProducer {
    fn demand(&mut self) {
        if let Some(demand_tx) = self.demand_tx.take() {
            self.open.demanded();
            // The send fails silently when the owning task is a
            // non-recording passthrough (which drops `demand_rx`) or is gone.
            let _ = demand_tx.send(());
        }
    }
}

impl<U> FutureProducer<U> for HttpTransmissionFutureProducer
where
    U: 'static,
{
    type Item = Result<(), ErrorCode>;

    fn poll_produce(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        _store: StoreContextMut<U>,
        finish: bool,
    ) -> Poll<wasmtime::Result<Option<Self::Item>>> {
        let this = self.get_mut();
        if !finish {
            this.demand();
        }
        match Pin::new(&mut this.rx).poll(cx) {
            Poll::Pending if finish => Poll::Ready(Ok(None)),
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(HttpTransmissionResolution::Outcome(result))) => {
                Poll::Ready(Ok(Some(result)))
            }
            // A durability failure occurred before the terminal was recorded: the
            // transmission future must trap (carrying the failing call scope's
            // trap context) rather than resolve to a normal error value that
            // would mask it.
            Poll::Ready(Ok(HttpTransmissionResolution::Trap {
                message,
                trap_context,
            })) => Poll::Ready(Err(wasmtime::Error::from_anyhow(
                mark_durable_call_trap_context(anyhow::Error::msg(message), trap_context),
            ))),
            // The channel closed without a resolution: the owning task was
            // dropped before sending. The normal paths always send a resolution
            // first, so this is a durability failure and must trap.
            Poll::Ready(Err(_)) => Poll::Ready(Err(wasmtime::Error::msg(
                "request-body transmission task dropped before resolving",
            ))),
        }
    }
}

pub(super) fn serialize_transmission_result(
    result: &Result<(), ErrorCode>,
) -> Result<(), SerializableHttpErrorCode> {
    result.as_ref().map(|_| ()).map_err(serialize_error_code)
}

pub(super) fn deserialize_transmission_result(
    result: Result<(), SerializableHttpErrorCode>,
) -> Result<(), ErrorCode> {
    result.map_err(deserialize_error_code)
}

/// Starts the demand-gated durable recording of a sent request's body transmission result by
/// spawning [`HttpRequestBodyTransmissionTask`] for
/// the request's transmission wiring. The spawn happens at this deterministic
/// point — right after the send terminal and its span entries — so that when
/// the guest demands the result, the task's `Start` append/claim lands at a
/// stable position relative to the send's own entries. `None` means the
/// request carried no durable transmission wiring (not created via the
/// durable `request::new`); nothing is recorded then, identically on both
/// paths.
pub(super) fn start_transmission_recording<Ctx, U>(
    store: &Accessor<U, DurableP3<Ctx>>,
    pending: Option<PendingHttpRequestBodyTransmission>,
    observational_owner: Option<OplogIndex>,
    invocation_id: InvocationIdSource,
) -> wasmtime::Result<()>
where
    Ctx: WorkerCtx,
    U: Send + 'static,
{
    if let Some(pending) = pending {
        let (task, live) = store.with(|mut access| {
            sent_transmission_task(
                durable_worker_ctx::<Ctx, U>(access.data_mut()),
                pending,
                observational_owner,
                invocation_id,
            )
        });
        let captured = with_import_access(store, |mut access| {
            durable_worker_ctx::<Ctx, U>(access.data_mut())
                .attribution
                .capture()
        });
        store.spawn(async move |store| {
            let _live = live;
            captured.run(task.run(store)).await
        })?;
    }
    Ok(())
}

/// The durable task of the transmission of a send that has its result, and what counts the task
/// while it is in the Store.
pub(super) fn sent_transmission_task<Ctx: WorkerCtx>(
    ctx: &DurableWorkerCtx<Ctx>,
    pending: PendingHttpRequestBodyTransmission,
    observational_owner: Option<OplogIndex>,
    invocation_id: InvocationIdSource,
) -> (
    HttpRequestBodyTransmissionTask<Ctx>,
    (LiveTask, TransmissionTaskPresence),
) {
    let live = (
        ctx.state.host_ends.task(),
        pending
            .open
            .task(invocation_id, observational_owner.is_some()),
    );
    let task = HttpRequestBodyTransmissionTask::new(
        pending,
        observational_owner,
        invocation_id,
        ctx.tail_work_tracker().activity(),
        false,
    );
    (task, live)
}

/// Fail the durable transmission task loudly on a durability-machinery error,
/// mirroring [`fail_consume_body_task`]: the guest-facing transmission future
/// is resolved with a [`HttpTransmissionResolution::Trap`] carrying the failing
/// call scope's trap context, and the task itself returns `Err` (surfaced as a
/// trap by the runtime).
pub(super) fn fail_transmission_task(
    resolution_tx: oneshot::Sender<HttpTransmissionResolution>,
    error: wasmtime::Error,
    trap_context: DurableCallTrapContext,
) -> wasmtime::Result<()> {
    let _ = resolution_tx.send(HttpTransmissionResolution::Trap {
        message: "request-body transmission durable persistence failed".to_string(),
        trap_context,
    });
    Err(error)
}

/// Durable recorder for a body transmission result.
///
/// The recording is **demand-gated**: the task first parks on `demand_rx` (a
/// plain oneshot fired by the first real guest or host-pipe read of the transmission
/// future) and touches no durable machinery until then. Replayed reads repeat
/// demand, so recorded `Start` entries are claimed even if the guest cancels before
/// consuming the result. This gating is what keeps a fire-and-forget send safe:
/// `run_concurrent` returns before spawned tasks settle, and a task left
/// parked on replay-cursor machinery when the invocation's event loop exits
/// would strand the fair cursor lock and deadlock the worker. Parked on the
/// plain demand channel, an undemanded task is inert.
///
/// On demand — live: awaits the raw transmission result (the send's
/// request-body I/O outcome, fed through [`HttpTransmissionResultForwarder`];
/// a closed channel means the wiring was dropped, which the built-in
/// machinery treats as success), records it as the `body-transmission`
/// `Start`/`End`, and resolves the guest future with the recorded value.
/// The cancellation of an entity body ends the live wait for the raw result
/// and leaves the `Start` incomplete: the body may hold the request body open,
/// so the result could otherwise arrive only after its Store unwinds.
/// Replay: claims the recorded `Start` and resolves the guest future from the
/// recorded `End`; an incomplete `Start` re-executes against the raw channel,
/// which on replay carries [`consume_replayed_request`]'s drain-derived
/// result (the documented best-effort fallback for a run that crashed before
/// observing the real outcome).
///
/// A guest awaiting the demanded resolution keeps the invocation (and thus
/// the store's event loop) alive until the `End` is recorded, so a demanded
/// transmission's entries land before `AgentInvocationFinished`. A guest that
/// demands, *cancels* the read, and immediately finishes the invocation can
/// still leave this task parked on the replay cursor past `run_concurrent`
/// exit. The invocation-end tail-work drain keeps driving the store until the
/// task finishes or reaches a safe park point.
///
/// A consume-body recipient also parks on its raw input before opening the call.
/// Its source can remain guest-owned across invocations. Sent requests instead
/// open the call on demand and own the active network wait for their raw result.
pub(super) struct HttpRequestBodyTransmissionTask<Ctx> {
    raw_rx: oneshot::Receiver<Result<(), ErrorCode>>,
    resolution_tx: oneshot::Sender<HttpTransmissionResolution>,
    demand_rx: oneshot::Receiver<()>,
    recovery: RequestBodyRecovery,
    observational_owner: Option<OplogIndex>,
    /// The invocation id reserved by the send or consume-body import.
    invocation_id: InvocationIdSource,
    open: Arc<OpenTransmission>,
    activity: TailActivity,
    wait_for_input: bool,
    _phantom: PhantomData<fn() -> Ctx>,
}

impl<Ctx> HttpRequestBodyTransmissionTask<Ctx> {
    fn new(
        pending: PendingHttpRequestBodyTransmission,
        observational_owner: Option<OplogIndex>,
        invocation_id: InvocationIdSource,
        activity: TailActivity,
        wait_for_input: bool,
    ) -> Self {
        Self {
            raw_rx: pending.raw_rx,
            resolution_tx: pending.resolution_tx,
            demand_rx: pending.demand_rx,
            recovery: pending.recovery,
            observational_owner,
            invocation_id,
            open: pending.open,
            activity,
            wait_for_input,
            _phantom: PhantomData,
        }
    }
}

impl<Ctx> HttpRequestBodyTransmissionTask<Ctx>
where
    Ctx: WorkerCtx,
{
    pub(super) async fn run<U: 'static>(
        self,
        accessor: &Accessor<U, DurableP3<Ctx>>,
    ) -> wasmtime::Result<()> {
        let Self {
            raw_rx,
            resolution_tx,
            demand_rx,
            recovery,
            observational_owner,
            invocation_id,
            open,
            activity,
            wait_for_input,
            ..
        } = self;
        let delivery = &open.delivery;

        // Gate all durable work on the guest's demand. A closed channel means
        // the guest dropped the transmission future without ever reading it:
        // nothing to record, nothing to resolve. Safe park: waiting for guest
        // demand, which may never come.
        if activity.park(demand_rx).await.is_err() {
            return Ok(());
        }

        // A consume-body input may belong to an unconsumed resource retained by the
        // guest. Wait before opening a durable call: only a later guest action may
        // resolve it.
        let mut raw_rx = Some(raw_rx);
        let input = if wait_for_input {
            Some(
                activity
                    .park(raw_rx.take().unwrap())
                    .await
                    .unwrap_or(Ok(())),
            )
        } else {
            None
        };

        // `ReadRemote` + `LeaveIncompleteOnDrop`: the call only *observes* the
        // upload outcome (the send itself is the write), so an incomplete
        // `Start` (crash before the upload result was recorded) safely
        // re-executes on replay instead of failing the worker.
        let handle = match DurableCallSession::<
            P3HttpClientRequestBodyTransmission,
            LeaveIncompleteOnDrop,
        >::start_access_with_options(
            accessor,
            durable_worker_ctx::<Ctx, U>,
            DurableFunctionType::ReadRemote,
            AccessClaimOptions {
                parent_start_index: None,
                observational_owner,
                invocation_id,
                ..Default::default()
            },
            HostRequestNoInput {},
        )
        .await
        {
            Ok(handle) => handle,
            // No handle exists yet, so there is no call scope to tag the trap
            // with; drop the resolution sender so a still-polling guest traps
            // loudly on the closed channel.
            Err(error) => {
                drop(resolution_tx);
                return Err(error);
            }
        };
        open.started(handle.start_index());

        let trap_context = handle.trap_context();
        let replay = if handle.is_live() {
            DeferredCallReplayOutcome::Incomplete(handle)
        } else {
            match handle
                .replay_access_deferred(accessor, durable_worker_ctx::<Ctx, U>)
                .await
            {
                Ok(outcome) => outcome,
                Err(error) => {
                    return fail_transmission_task(
                        resolution_tx,
                        wasmtime::Error::from_anyhow(mark_durable_call_trap_context(
                            anyhow::Error::from(error),
                            trap_context,
                        )),
                        trap_context,
                    );
                }
            }
        };

        let (response, mut token) = match replay {
            DeferredCallReplayOutcome::Replayed(response, token) => (response, token),
            DeferredCallReplayOutcome::Incomplete(mut handle) => {
                // A sent request owns actual network I/O, which must remain active until
                // durable. A consume-body recipient has already waited for its input.
                let raw = match input {
                    Some(raw) => raw,
                    None => {
                        // A tool body may hold the request body open, so the result can arrive
                        // only after the body's Store unwinds. The body's cancellation token
                        // therefore ends the wait, and `abandon_for_trap` leaves the `Start`
                        // incomplete under the body's `Cancelled`, as `websocket::client::receive`
                        // does. Other interrupts keep waiting for the network result.
                        let cancellation = accessor.with(|mut access| {
                            durable_worker_ctx::<Ctx, U>(access.data_mut()).entity_cancellation()
                        });
                        let cancelled = async {
                            match &cancellation {
                                Some(cancellation) => cancellation.cancelled().await,
                                None => std::future::pending().await,
                            }
                        };
                        tokio::select! {
                            biased;
                            raw = raw_rx.unwrap() => raw.unwrap_or(Ok(())),
                            () = cancelled => {
                                accessor.with(|mut access| {
                                    durable_worker_ctx::<Ctx, U>(access.data_mut())
                                        .tool_trap_disposal
                                        .store(true, std::sync::atomic::Ordering::Release);
                                });
                                handle.abandon_for_trap();
                                return Err(wasmtime::Error::from_anyhow(
                                    InterruptKind::EntityCancellation.into(),
                                ));
                            }
                        }
                    }
                };
                recovery.settle_recordings().await;
                if let Some(error) = recovery.error() {
                    handle.abandon_for_trap();
                    return fail_transmission_task(
                        resolution_tx,
                        wasmtime::Error::from_anyhow(mark_durable_call_trap_context(
                            error.into(),
                            trap_context,
                        )),
                        trap_context,
                    );
                }
                match handle
                    .complete_access_deferred(
                        accessor,
                        durable_worker_ctx::<Ctx, U>,
                        HostResponseP3HttpClientRequestBodyTransmission {
                            result: serialize_transmission_result(&raw),
                        },
                    )
                    .await
                {
                    Ok(completed) => completed,
                    Err(error) => {
                        return fail_transmission_task(
                            resolution_tx,
                            wasmtime::Error::from(error),
                            trap_context,
                        );
                    }
                }
            }
        };

        let mut resolution_tx = resolution_tx;
        // A lifted future is consumed by a host pipe, not a guest terminal. Its recipient
        // records any guest-visible completion instead. Transfers can follow a cancelled read,
        // so reclassification must also wake an already pending guest-delivery wait.
        tokio::select! {
            biased;
            _ = delivery.transferred_to_host() => {
                token.settle_host_internal()?;
                let _ = resolution_tx.send(HttpTransmissionResolution::Outcome(
                    deserialize_transmission_result(response.result),
                ));
                return Ok(());
            }
            result = async {
                if token.is_replay_discarded() {
                    activity.park(resolution_tx.closed()).await;
                    Ok(())
                } else {
                    tokio::select! {
                        biased;
                        _ = resolution_tx.closed() => Ok(()),
                        result = token.prepare_delivery(Some(&activity)) => result,
                    }
                }
            } => {
                result.map_err(|error| wasmtime::Error::from_anyhow(
                    mark_durable_call_trap_context(error.into(), trap_context),
                ))?;
            },
        }
        if token.is_replay_discarded() {
            return Ok(());
        }
        // A channel send is not guest consumption. Retain the token until the transmission
        // FutureReader's observer fires, just as for response trailers, and replay its boundary
        // before waking the guest. Otherwise an early upload result can reorder body consumers.
        delivery.arm(token)?;
        let _ = resolution_tx.send(HttpTransmissionResolution::Outcome(
            deserialize_transmission_result(response.result),
        ));
        Ok(())
    }
}

/// Forwards the deterministic raw transmission result to the guest future for
/// a request consumed *without* a `client::send`: a guest-side `consume-body`
/// (the value comes from the guest-supplied future) or a request `drop`
/// (`Ok(())`, matching the built-in sender-dropped rule). No durable entries
/// are written — the value is a pure function of replayed guest behaviour.
pub(super) struct HttpRequestTransmissionPassthroughTask<Ctx> {
    raw_rx: oneshot::Receiver<Result<(), ErrorCode>>,
    resolution_tx: oneshot::Sender<HttpTransmissionResolution>,
    activity: TailActivity,
    _phantom: PhantomData<fn() -> Ctx>,
}

impl<Ctx> HttpRequestTransmissionPassthroughTask<Ctx> {
    fn new(pending: PendingHttpRequestBodyTransmission, activity: TailActivity) -> Self {
        Self {
            raw_rx: pending.raw_rx,
            resolution_tx: pending.resolution_tx,
            activity,
            _phantom: PhantomData,
        }
    }
}

impl<Ctx> HttpRequestTransmissionPassthroughTask<Ctx>
where
    Ctx: WorkerCtx,
{
    async fn run<U: 'static>(
        self,
        _accessor: &Accessor<U, DurableP3<Ctx>>,
    ) -> wasmtime::Result<()> {
        // Safe park: the raw value is a pure function of guest behaviour (a
        // guest-side `consume-body` or `drop`), and forwarding it writes no
        // durable entries.
        let result = self.activity.park(self.raw_rx).await.unwrap_or(Ok(()));
        let _ = self
            .resolution_tx
            .send(HttpTransmissionResolution::Outcome(result));
        Ok(())
    }
}

/// Detaches the transmission wiring of a request consumed without a
/// `client::send` (guest-side `consume-body` or `drop`) and spawns the
/// non-durable passthrough forwarder for it. Must run in the same host call
/// that deletes the request resource, before the delete, so a reused rep can
/// never alias a stale entry.
pub(super) fn detach_request_transmission_passthrough<Ctx: WorkerCtx, U: Send + 'static>(
    store: &mut Access<U, DurableP3<Ctx>>,
    request_rep: u32,
) -> wasmtime::Result<()> {
    let pending = {
        let mut store_ctx = store.as_context_mut();
        let ctx = durable_worker_ctx::<Ctx, U>(store_ctx.data_mut());
        ctx.state
            .p3_http_transmissions
            .requests
            .remove(&request_rep)
    };
    finish_transmission::<Ctx, U>(store, pending, false)
}

pub(super) fn finish_transmission<Ctx: WorkerCtx, U: Send + 'static>(
    store: &mut Access<U, DurableP3<Ctx>>,
    pending: Option<PendingHttpRequestBodyTransmission>,
    host_input: bool,
) -> wasmtime::Result<()> {
    if let Some(mut pending) = pending {
        drop(pending.contents_write.take());
        drop(pending.trailers_write.take());
        let activity = {
            let mut store_ctx = store.as_context_mut();
            durable_worker_ctx::<Ctx, U>(store_ctx.data_mut())
                .tail_work_tracker()
                .activity()
        };
        if host_input {
            let custom_invocation_context = store
                .as_context_mut()
                .guest_task_context::<GuestTaskContext>()?;
            let (observational_owner, invocation_id) = {
                let mut access = store.as_context_mut();
                let ctx = durable_worker_ctx::<Ctx, U>(access.data_mut());
                let owner =
                    resolve_current_observational_owner(ctx, custom_invocation_context.as_deref())?;
                (owner, import_invocation_id(ctx, owner)?)
            };
            let task = HttpRequestBodyTransmissionTask::<Ctx>::new(
                pending,
                observational_owner,
                invocation_id,
                activity,
                true,
            );
            let captured = {
                let mut store_ctx = store.as_context_mut();
                durable_worker_ctx::<Ctx, U>(store_ctx.data_mut())
                    .attribution
                    .capture()
            };
            store.spawn(async move |store| captured.run(task.run(store)).await)?;
        } else {
            let task = HttpRequestTransmissionPassthroughTask::<Ctx>::new(pending, activity);
            store.spawn(async move |store| task.run(store).await)?;
        }
    }
    Ok(())
}

/// Renders the request URI of a serialized outgoing p3 HTTP request the same
/// way the P2 `http::outgoing_handler::handle` path does, for span attributes
/// and retry properties.
impl<U: Send + 'static, Ctx: WorkerCtx> types::HostRequestWithStore<U> for DurableP3<Ctx> {
    fn new(
        mut store: Access<U, Self>,
        headers: Resource<Headers>,
        mut contents: Option<StreamReader<u8>>,
        mut trailers: FutureReader<Result<Option<Resource<Trailers>>, ErrorCode>>,
        options: Option<Resource<RequestOptions>>,
    ) -> wasmtime::Result<(Resource<Request>, FutureReader<Result<(), ErrorCode>>)> {
        observe_function_call_store::<Ctx, U>(
            store.as_context_mut().data_mut(),
            "http::types::request",
            "new",
        );
        let task_context = store
            .as_context_mut()
            .guest_task_context::<GuestTaskContext>()?;
        let intercept_writes = {
            let mut access = store.as_context_mut();
            let ctx = durable_worker_ctx::<Ctx, U>(access.data_mut());
            let owner = resolve_current_observational_owner(ctx, task_context.as_deref())?;
            owner.is_none() && ctx.runtime == crate::durable_host::OwnerRuntime::Agent
        };
        // Recovering a host-produced HTTP body can also close its trailers reader.
        // Only guest-produced bodies keep both aliases alive until send.
        let guest_body = match &contents {
            Some(contents) => contents.is_guest_produced(store.as_context_mut())?,
            None => true,
        };
        let mut contents_writes = contents.is_none().then(Default::default);
        let contents_write = if intercept_writes && guest_body && contents.is_some() {
            let interceptor = super::request_write::write_interceptor::<
                Ctx,
                U,
                golem_common::model::oplog::host_functions::P3HttpRequestContentsWrite,
                u8,
            >(&mut store)?;
            contents_writes = Some(interceptor.started());
            let reader = contents
                .take()
                .unwrap()
                .try_into_stream_any(store.as_context_mut())?;
            contents = Some(StreamReader::try_from_stream_any(reader.clone())?);
            Some((reader, interceptor))
        } else {
            None
        };
        let trailers_write = if intercept_writes
            && guest_body
            && trailers.is_guest_produced(store.as_context_mut())?
        {
            let interceptor = super::request_write::write_interceptor::<
                Ctx,
                U,
                golem_common::model::oplog::host_functions::P3HttpRequestTrailersWrite,
                _,
            >(&mut store)?;
            let reader = trailers.try_into_future_any(store.as_context_mut())?;
            trailers = FutureReader::try_from_future_any(reader.clone())?;
            Some((reader, interceptor))
        } else {
            None
        };
        // The transmission pipes wait for the guest to send, consume or drop the request.
        let _relays = super::response_body::relays::<Ctx, U>(&mut store);
        let (req, inner_transmission) = {
            let http_store =
                Access::<U, WasiHttp>::new(store.as_context_mut(), wasi_http_view::<Ctx, U>);
            <WasiHttp as types::HostRequestWithStore<U>>::new(
                http_store, headers, contents, trailers, options,
            )?
        };

        // Interpose on the request-body transmission future: the guest gets our
        // own `FutureReader` and the built-in one is piped into a plain channel.
        // The host call that later consumes the request decides how the guest
        // future resolves: `client::send` records/replays the (otherwise
        // non-deterministic) result durably, as does consuming a host-created
        // input. Guest-written consume input and drop use deterministic passthrough.
        let (transmission, mut pending) =
            interpose_transmission::<Ctx, U>(&mut store, inner_transmission)?;
        pending.contents_write = contents_write;
        pending.trailers_write = trailers_write;
        pending.contents_writes = contents_writes;

        // Register the wiring only after every fallible construction succeeded
        // (a failure above traps and tears the store down, so no partial state
        // survives).
        {
            let mut store_ctx = store.as_context_mut();
            let ctx = durable_worker_ctx::<Ctx, U>(store_ctx.data_mut());
            ctx.state
                .p3_http_transmissions
                .requests
                .insert(req.rep(), pending);
        }
        Ok((req, transmission))
    }

    fn consume_body(
        mut store: Access<U, Self>,
        req: Resource<Request>,
        fut: FutureReader<Result<(), ErrorCode>>,
    ) -> wasmtime::Result<(
        StreamReader<u8>,
        FutureReader<Result<Option<Resource<Trailers>>, ErrorCode>>,
    )> {
        observe_function_call_store::<Ctx, U>(
            store.as_context_mut().data_mut(),
            "http::types::request",
            "consume-body",
        );
        let _relays = super::response_body::relays::<Ctx, U>(&mut store);
        let host_input = transfer_transmission_to_host::<Ctx, U>(&mut store, &fut)?;
        let pending = {
            let mut access = store.as_context_mut();
            durable_worker_ctx::<Ctx, U>(access.data_mut())
                .state
                .p3_http_transmissions
                .requests
                .remove(&req.rep())
        };
        finish_transmission::<Ctx, U>(&mut store, pending, host_input)?;
        let store = Access::<U, WasiHttp>::new(store.as_context_mut(), wasi_http_view::<Ctx, U>);
        <WasiHttp as types::HostRequestWithStore<U>>::consume_body(store, req, fut)
    }

    fn drop(mut store: Access<U, Self>, req: Resource<Request>) -> wasmtime::Result<()> {
        observe_function_call_store::<Ctx, U>(
            store.as_context_mut().data_mut(),
            "http::types::request",
            "drop",
        );
        detach_request_transmission_passthrough::<Ctx, U>(&mut store, req.rep())?;
        let store = Access::<U, WasiHttp>::new(store.as_context_mut(), wasi_http_view::<Ctx, U>);
        <WasiHttp as types::HostRequestWithStore<U>>::drop(store, req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable_host::durability::DurableCallTrapContext;
    use crate::durable_host::p3::http::test_support::*;
    use golem_common::model::oplog::OplogIndex;
    use http::HeaderMap;
    use std::time::Duration;
    use test_r::{test, timeout};
    use wasmtime::{AsContextMut, Engine, Store};

    async fn wait_for_recordings(body: &DurableRequestBody) {
        while body.has_pending_recordings() {
            tokio::task::yield_now().await;
        }
    }

    #[test]
    #[timeout("10s")]
    async fn terminal_body_waits_for_accepted_recordings_before_transport_retry() {
        use golem_service_base::error::worker_executor::WorkerExecutorError;
        let oplog = FrameTestOplog::gated();
        let durable = DurableRequestBody::new(
            frame_body(vec![Frame::data(Bytes::from_static(b"upload"))], None),
            oplog.clone(),
            OplogIndex::INITIAL,
            true,
            Default::default(),
        );
        let (data, _) = collect_view(durable.replayer()).await;
        assert_eq!(data, b"upload");
        assert!(durable.has_pending_recordings());
        assert!(durable.recovery.error().is_none());

        assert!(
            !durable.can_replay_after_send_failure(),
            "a terminal body must not bypass recording settlement before a transport retry"
        );
        let drain = durable.drain_for_transport_retry();
        tokio::pin!(drain);
        assert!(futures::poll!(&mut drain).is_pending());
        oplog.fail_uploads();
        drain.await.unwrap();

        assert!(matches!(
            durable.recovery.error(),
            Some(WorkerExecutorError::RecoveryRequired { .. })
        ));
        assert!(!durable.can_replay_after_send_failure());
    }

    #[test]
    #[timeout("10s")]
    async fn transmission_settles_late_accepted_frame_upload_failure() {
        use golem_service_base::error::worker_executor::WorkerExecutorError;
        let oplog = FrameTestOplog::gated();
        let durable = DurableRequestBody::new(
            frame_body(vec![Frame::data(Bytes::from_static(b"upload"))], None),
            oplog.clone(),
            OplogIndex::INITIAL,
            true,
            Default::default(),
        );
        let mut view = durable.replayer();
        assert!(view.frame().await.unwrap().is_ok());
        assert!(durable.has_pending_recordings());
        let settlement = durable.recovery.settle_recordings();
        tokio::pin!(settlement);
        assert!(futures::poll!(&mut settlement).is_pending());
        assert!(durable.recovery.error().is_none());
        oplog.fail_uploads();
        settlement.await;
        assert!(matches!(
            durable.recovery.error(),
            Some(WorkerExecutorError::RecoveryRequired { .. })
        ));
        assert!(oplog.recorded_frames_for(OplogIndex::INITIAL).is_empty());
    }

    /// Splits recorded frames into (data frames sorted by offset, trailers
    /// count, end count, error count). Frame recordings are appended by
    /// concurrent tasks, so their oplog order is not the pull order; the
    /// offset-keyed frame shape exists precisely so ordering does not matter.
    fn partition_frames(
        frames: Vec<SerializableP3HttpRequestBodyFrame>,
    ) -> (Vec<(u64, Vec<u8>)>, usize, usize, usize) {
        let mut data = Vec::new();
        let mut trailers = 0;
        let mut ends = 0;
        let mut errors = 0;
        for frame in frames {
            match frame {
                SerializableP3HttpRequestBodyFrame::Data { offset, bytes } => {
                    data.push((offset, bytes))
                }
                SerializableP3HttpRequestBodyFrame::Trailers(_) => trailers += 1,
                SerializableP3HttpRequestBodyFrame::End => ends += 1,
                SerializableP3HttpRequestBodyFrame::Error(_) => errors += 1,
            }
        }
        data.sort_by_key(|(offset, _)| *offset);
        (data, trailers, ends, errors)
    }

    /// Collects a view's frames into (data bytes, trailers), asserting a clean
    /// end of stream.
    async fn collect_view(mut view: DurableRequestBodyView) -> (Vec<u8>, Option<HeaderMap>) {
        let mut data = Vec::new();
        let mut trailers = None;
        while let Some(frame) = view.frame().await {
            let frame = frame.expect("view must not fail");
            match frame.into_data().map_err(Frame::into_trailers) {
                Ok(bytes) => data.extend_from_slice(&bytes),
                Err(Ok(t)) => trailers = Some(t),
                Err(Err(_)) => panic!("unexpected frame kind"),
            }
        }
        (data, trailers)
    }

    /// A live pull must record every data/trailers frame plus the `End`
    /// terminal as offset-keyed `HostStreamFrame` entries, and a subsequent
    /// view must replay the identical body purely from the oplog.
    #[test]
    #[timeout("10s")]
    async fn durable_request_body_records_and_replays_from_oplog() {
        let oplog = FrameTestOplog::new();
        let mut trailer_map = HeaderMap::new();
        trailer_map.insert("x-checksum", "abc123".parse().unwrap());
        let body = frame_body(
            vec![
                Frame::data(Bytes::from_static(b"hello")),
                Frame::data(Bytes::from_static(b" world")),
                Frame::trailers(trailer_map.clone()),
            ],
            None,
        );
        let durable = DurableRequestBody::new(
            body,
            oplog.clone(),
            OplogIndex::INITIAL,
            true,
            Default::default(),
        );

        let (data, trailers) = collect_view(durable.replayer()).await;
        assert_eq!(data, b"hello world");
        assert_eq!(trailers, Some(trailer_map.clone()));
        wait_for_recordings(&durable).await;

        let frames = oplog.recorded_frames_for(OplogIndex::INITIAL);
        assert_eq!(frames.len(), 4);
        let (data_frames, trailer_count, end_count, error_count) = partition_frames(frames);
        assert_eq!(
            data_frames,
            vec![(0, b"hello".to_vec()), (5, b" world".to_vec())]
        );
        assert_eq!(trailer_count, 1);
        assert_eq!(end_count, 1);
        assert_eq!(error_count, 0);

        assert!(durable.can_replay_after_send_failure());
        let (data, trailers) = collect_view(durable.replayer()).await;
        assert_eq!(data, b"hello world");
        assert_eq!(trailers, Some(trailer_map));
    }

    /// A bodiless send must still record the `End` terminal frame, so that
    /// "recording present" is unambiguous, and must stay replayable.
    #[test]
    #[timeout("10s")]
    async fn durable_request_body_records_end_terminal_for_bodiless_send() {
        let oplog = FrameTestOplog::new();
        let body = frame_body(vec![], None);
        let durable = DurableRequestBody::new(
            body,
            oplog.clone(),
            OplogIndex::INITIAL,
            true,
            Default::default(),
        );

        assert!(matches!(
            durable.drain_to_terminal().await,
            DurableRequestBodyDrainOutcome::Replayable
        ));
        wait_for_recordings(&durable).await;

        let frames = oplog.recorded_frames_for(OplogIndex::INITIAL);
        assert_eq!(frames.len(), 1);
        assert!(matches!(
            &frames[0],
            SerializableP3HttpRequestBodyFrame::End
        ));
        assert!(durable.can_replay_after_send_failure());

        let (data, trailers) = collect_view(durable.replayer()).await;
        assert!(data.is_empty());
        assert!(trailers.is_none());
    }

    /// The HTTP client does not read the body of a `GET`. The end of an empty one is recorded.
    #[test]
    #[timeout("10s")]
    async fn an_empty_body_that_the_client_leaves_unread_records_its_end() {
        let oplog = FrameTestOplog::new();
        let mut durable = DurableRequestBody::new(
            frame_body(vec![], None),
            oplog.clone(),
            OplogIndex::INITIAL,
            true,
            Default::default(),
        );
        durable.contents_writes = Some(Default::default());
        let mut cx = Context::from_waker(std::task::Waker::noop());

        let view = durable.replayer();
        durable.poll_unread_end(&mut cx);
        assert_eq!(oplog.entry_count(), 0, "the client can still read the body");
        assert!(!view.is_end_stream());

        drop(view);
        durable.poll_unread_end(&mut cx);
        wait_for_recordings(&durable).await;
        assert!(matches!(
            oplog.recorded_frames_for(OplogIndex::INITIAL).as_slice(),
            [SerializableP3HttpRequestBodyFrame::End]
        ));
        assert!(durable.is_recorded_to_its_end());
    }

    /// A body whose contents the guest writes through a channel for one frame, as in Wasmtime. The
    /// client took the first frame and dropped the body. `writes` is how many the guest started.
    async fn body_dropped_after_one_frame(
        oplog: Arc<FrameTestOplog>,
        writes: usize,
    ) -> (DurableRequestBody, tokio::sync::mpsc::Sender<&'static [u8]>) {
        let (contents, mut written) = tokio::sync::mpsc::channel::<&'static [u8]>(1);
        let frames = futures::stream::poll_fn(move |cx| {
            written
                .poll_recv(cx)
                .map(|data| data.map(|data| Ok(Frame::data(Bytes::from_static(data)))))
        });
        let mut durable = DurableRequestBody::new(
            http_body_util::StreamBody::new(frames).boxed_unsync(),
            oplog,
            OplogIndex::INITIAL,
            true,
            Default::default(),
        );
        durable.contents_writes = Some(Arc::new(AtomicUsize::new(writes)));
        contents.try_send(b"first").unwrap();
        let mut view = durable.replayer();
        view.frame().await.unwrap().unwrap();
        drop(view);
        (durable, contents)
    }

    /// The HTTP client drops a body with a length after its last byte.
    #[test]
    #[timeout("10s")]
    async fn a_body_that_the_client_took_whole_records_its_end() {
        let oplog = FrameTestOplog::new();
        let (durable, contents) = body_dropped_after_one_frame(oplog.clone(), 1).await;
        let mut cx = Context::from_waker(std::task::Waker::noop());

        durable.poll_unread_end(&mut cx);
        assert!(!durable.ended().load(Ordering::Acquire));

        drop(contents);
        durable.poll_unread_end(&mut cx);
        wait_for_recordings(&durable).await;
        assert!(durable.is_recorded_to_its_end());
        assert!(durable.ended().load(Ordering::Acquire));
        let (data, _, ends, _) = partition_frames(oplog.recorded_frames_for(OplogIndex::INITIAL));
        assert_eq!((data, ends), (vec![(0, b"first".to_vec())], 1));
    }

    /// The guest wrote more than the client took. It waits for that write as if the host did not
    /// look for the end.
    #[test]
    #[timeout("10s")]
    async fn a_write_that_the_client_does_not_take_stays_in_the_body() {
        let (durable, contents) = body_dropped_after_one_frame(FrameTestOplog::new(), 2).await;
        contents.try_send(b"second").unwrap();

        durable.poll_unread_end(&mut Context::from_waker(std::task::Waker::noop()));
        assert!(
            contents.try_send(b"third").is_err(),
            "the body is still full"
        );
    }

    /// Trailers that the client leaves unread are not recorded, and a later attempt still gets
    /// them.
    #[test]
    #[timeout("10s")]
    async fn trailers_that_the_client_leaves_unread_stay_for_the_next_attempt() {
        let oplog = FrameTestOplog::new();
        let mut trailers = HeaderMap::new();
        trailers.insert("x-checksum", "abc123".parse().unwrap());
        let mut durable = DurableRequestBody::new(
            frame_body(vec![Frame::trailers(trailers.clone())], None),
            oplog.clone(),
            OplogIndex::INITIAL,
            true,
            Default::default(),
        );
        durable.contents_writes = Some(Default::default());
        let mut cx = Context::from_waker(std::task::Waker::noop());

        drop(durable.replayer());
        durable.poll_unread_end(&mut cx);
        durable.poll_unread_end(&mut cx);
        assert_eq!(oplog.entry_count(), 0);
        assert!(!durable.is_recorded_to_its_end());
        assert!(durable.can_replay_after_send_failure());

        let (_, sent) = collect_view(durable.replayer()).await;
        assert_eq!(sent, Some(trailers));
    }

    /// The view of a failed attempt that the client drops late does not release the body that the
    /// next attempt reads.
    #[test]
    #[timeout("10s")]
    async fn a_view_dropped_late_does_not_release_the_view_of_the_next_attempt() {
        #[derive(Default)]
        struct Woken(std::sync::atomic::AtomicBool);
        impl std::task::Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Release);
            }
        }

        let oplog = FrameTestOplog::new();
        let mut durable = DurableRequestBody::new(
            frame_body(Vec::new(), None),
            oplog.clone(),
            OplogIndex::INITIAL,
            true,
            Default::default(),
        );
        durable.contents_writes = Some(Default::default());
        let woken = Arc::new(Woken::default());
        let waker = Waker::from(woken.clone());
        let mut cx = Context::from_waker(&waker);

        let failed = durable.replayer();
        let next = durable.replayer();
        drop(failed);
        durable.poll_unread_end(&mut cx);
        wait_for_recordings(&durable).await;
        assert!(!durable.is_recorded_to_its_end());

        woken.0.store(false, Ordering::Release);
        drop(next);
        assert!(woken.0.load(Ordering::Acquire));
        durable.poll_unread_end(&mut cx);
        wait_for_recordings(&durable).await;
        assert!(durable.is_recorded_to_its_end());
    }

    /// `frames_consumed` distinguishes the request-body-write phase: false for
    /// a fresh body and for a bodiless send (terminal only), true once a data
    /// frame was pulled from the live guest body.
    #[test]
    #[timeout("10s")]
    async fn durable_request_body_frames_consumed_tracks_body_write_phase() {
        let oplog = FrameTestOplog::new();
        let body = frame_body(
            vec![
                Frame::data(Bytes::from_static(b"first")),
                Frame::data(Bytes::from_static(b"second")),
            ],
            None,
        );
        let durable = DurableRequestBody::new(
            body,
            oplog.clone(),
            OplogIndex::INITIAL,
            true,
            Default::default(),
        );
        assert!(!durable.frames_consumed());

        let mut view = durable.replayer();
        let first = view.frame().await.unwrap().unwrap();
        assert_eq!(first.into_data().unwrap(), Bytes::from_static(b"first"));
        assert!(durable.frames_consumed());
        drop(view);

        let bodiless_oplog = FrameTestOplog::new();
        let bodiless = DurableRequestBody::new(
            frame_body(Vec::new(), None),
            bodiless_oplog,
            OplogIndex::INITIAL,
            true,
            Default::default(),
        );
        assert!(matches!(
            bodiless.drain_to_terminal().await,
            DurableRequestBodyDrainOutcome::Replayable
        ));
        assert!(!bodiless.frames_consumed());
    }

    /// The demand-to-drain transition: after an attempt's view pulled a prefix
    /// of the body, `drain_to_terminal` must pull and record the rest and
    /// report the body replayable.
    #[test]
    #[timeout("10s")]
    async fn durable_request_body_drains_rest_after_partial_view_pull() {
        let oplog = FrameTestOplog::new();
        let body = frame_body(
            vec![
                Frame::data(Bytes::from_static(b"first")),
                Frame::data(Bytes::from_static(b"second")),
            ],
            None,
        );
        let durable = DurableRequestBody::new(
            body,
            oplog.clone(),
            OplogIndex::INITIAL,
            true,
            Default::default(),
        );

        let mut view = durable.replayer();
        let first = view.frame().await.unwrap().unwrap();
        assert_eq!(first.into_data().unwrap(), Bytes::from_static(b"first"));
        drop(view);

        assert!(matches!(
            durable.drain_to_terminal().await,
            DurableRequestBodyDrainOutcome::Replayable
        ));
        wait_for_recordings(&durable).await;

        let frames = oplog.recorded_frames_for(OplogIndex::INITIAL);
        assert_eq!(frames.len(), 3);
        let (data_frames, trailer_count, end_count, error_count) = partition_frames(frames);
        assert_eq!(
            data_frames,
            vec![(0, b"first".to_vec()), (5, b"second".to_vec())]
        );
        assert_eq!(trailer_count, 0);
        assert_eq!(end_count, 1);
        assert_eq!(error_count, 0);

        let (data, _) = collect_view(durable.replayer()).await;
        assert_eq!(data, b"firstsecond");
    }

    #[test]
    #[timeout("10s")]
    async fn status_retry_replays_prefix_then_continues_open_writer() {
        let oplog = FrameTestOplog::gated();
        let (writer, reader) = tokio::sync::mpsc::unbounded_channel();
        let stream = futures::stream::unfold(reader, |mut reader| async {
            reader.recv().await.map(|frame| (frame, reader))
        });
        let durable = DurableRequestBody::new(
            http_body_util::StreamBody::new(stream).boxed_unsync(),
            oplog.clone(),
            OplogIndex::INITIAL,
            true,
            Default::default(),
        );
        writer
            .send(Ok(Frame::data(Bytes::from_static(b"first"))))
            .unwrap();
        let mut rejected = durable.replayer();
        assert_eq!(
            rejected
                .frame()
                .await
                .unwrap()
                .unwrap()
                .into_data()
                .unwrap(),
            b"first"[..]
        );
        durable.abandon_active_live_view();
        assert!(rejected.frame().await.unwrap().is_err());
        {
            let preparation = durable.prepare_for_status_retry();
            tokio::pin!(preparation);
            assert!(futures::poll!(&mut preparation).is_pending());
            oplog.release_uploads(1);
            assert!(preparation.await);
        }
        let mut retry = durable.replayer();
        assert_eq!(
            retry.frame().await.unwrap().unwrap().into_data().unwrap(),
            b"first"[..]
        );
        assert!(futures::poll!(retry.frame()).is_pending());
        drop(rejected);
        writer
            .send(Ok(Frame::data(Bytes::from_static(b"second"))))
            .unwrap();
        drop(writer);
        assert!(futures::poll!(std::pin::pin!(durable.drain_to_terminal())).is_pending());
        assert_eq!(collect_view(retry).await.0, b"second");
        oplog.release_uploads(2);
        wait_for_recordings(&durable).await;
        let (frames, _, ends, errors) =
            partition_frames(oplog.recorded_frames_for(OplogIndex::INITIAL));
        assert_eq!(
            frames,
            vec![(0, b"first".to_vec()), (5, b"second".to_vec())]
        );
        assert_eq!(ends, 1);
        assert_eq!(errors, 0);
    }

    #[test]
    #[timeout("10s")]
    async fn abandoned_request_body_waits_for_accepted_append_and_refuses_late_recording() {
        let oplog = FrameTestOplog::gated();
        let tasks = Arc::new(crate::worker::tasks::RuntimeAppendTasks::default());
        let body = frame_body(
            vec![
                Frame::data(Bytes::from_static(b"first")),
                Frame::data(Bytes::from_static(b"late")),
            ],
            None,
        );
        let durable = DurableRequestBody::new(
            body,
            oplog.clone(),
            OplogIndex::INITIAL,
            true,
            tasks.clone(),
        );
        let mut transport_view = durable.replayer();
        transport_view.frame().await.unwrap().unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), tasks.seal_and_wait())
                .await
                .is_err(),
            "the accepted payload upload must delay the horizon"
        );
        assert!(tasks.register().is_none(), "old admission remains sealed");
        oplog.release_uploads(1);
        tasks.seal_and_wait().await;
        assert_eq!(oplog.recorded_frames_for(OplogIndex::INITIAL).len(), 1);

        // The transport still owns the body after runtime teardown. Even a subsequent poll
        // cannot register an append in the next generation.
        let _ = transport_view.frame().await;
        tasks.seal_and_wait().await;
        assert_eq!(oplog.recorded_frames_for(OplogIndex::INITIAL).len(), 1);
        assert!(!durable.can_replay_after_send_failure());
    }

    /// The bounded in-flight window: with recordings stuck (oplog uploads
    /// gated), pulling stalls after `REQUEST_BODY_RECORDING_WINDOW` frames and
    /// resumes as recordings land.
    #[test]
    #[timeout("10s")]
    async fn durable_request_body_bounds_in_flight_recordings() {
        let oplog = FrameTestOplog::gated();
        let total_frames = REQUEST_BODY_RECORDING_WINDOW + 2;
        let body = frame_body(
            (0..total_frames)
                .map(|i| Frame::data(Bytes::from(vec![i as u8; 3])))
                .collect(),
            None,
        );
        let durable = DurableRequestBody::new(
            body,
            oplog.clone(),
            OplogIndex::INITIAL,
            true,
            Default::default(),
        );

        let mut view = durable.replayer();
        for _ in 0..REQUEST_BODY_RECORDING_WINDOW {
            view.frame().await.unwrap().unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), view.frame())
                .await
                .is_err(),
            "pulling past the recording window must stall while recordings are in flight"
        );

        oplog.release_uploads(1);
        view.frame()
            .await
            .expect("a landed recording must unblock the next pull")
            .unwrap();

        oplog.release_uploads(total_frames * 2);
        while view.frame().await.is_some() {}
        wait_for_recordings(&durable).await;

        let frames = oplog.recorded_frames_for(OplogIndex::INITIAL);
        assert_eq!(frames.len(), total_frames + 1);
        let (data_frames, _, end_count, error_count) = partition_frames(frames);
        assert_eq!(data_frames.len(), total_frames);
        assert_eq!(end_count, 1);
        assert_eq!(error_count, 0);
    }

    /// A guest body error must be recorded as the `Error` terminal frame and
    /// must refuse both the drain outcome and a resend.
    #[test]
    #[timeout("10s")]
    async fn durable_request_body_error_terminal_refuses_resend() {
        let oplog = FrameTestOplog::new();
        let body = frame_body(
            vec![Frame::data(Bytes::from_static(b"partial"))],
            Some(ErrorCode::InternalError(Some(
                "guest body failed".to_string(),
            ))),
        );
        let durable = DurableRequestBody::new(
            body,
            oplog.clone(),
            OplogIndex::INITIAL,
            true,
            Default::default(),
        );

        let mut view = durable.replayer();
        view.frame().await.unwrap().unwrap();
        let error = view.frame().await.unwrap().unwrap_err();
        assert!(matches!(error, ErrorCode::InternalError(_)));
        drop(view);

        assert!(!durable.can_replay_after_send_failure());
        assert!(matches!(
            durable.drain_to_terminal().await,
            DurableRequestBodyDrainOutcome::NotReplayable
        ));
        wait_for_recordings(&durable).await;
        assert!(!durable.prepare_for_status_retry().await);

        let frames = oplog.recorded_frames_for(OplogIndex::INITIAL);
        assert_eq!(frames.len(), 2);
        let (data_frames, _, end_count, error_count) = partition_frames(frames);
        assert_eq!(data_frames, vec![(0, b"partial".to_vec())]);
        assert_eq!(end_count, 0);
        assert_eq!(error_count, 1);
    }

    /// With recording disabled during snapshotting, the body
    /// must still stream but write no oplog entries, and a pulled non-empty
    /// body must not claim to be replayable.
    #[test]
    #[timeout("10s")]
    async fn durable_request_body_skips_recording_when_disabled() {
        let oplog = FrameTestOplog::new();
        let body = frame_body(vec![Frame::data(Bytes::from_static(b"data"))], None);
        let durable = DurableRequestBody::new(
            body,
            oplog.clone(),
            OplogIndex::INITIAL,
            false,
            Default::default(),
        );

        assert!(durable.can_replay_after_send_failure());
        let (data, _) = collect_view(durable.replayer()).await;
        assert_eq!(data, b"data");

        assert!(oplog.recorded_frames_for(OplogIndex::INITIAL).is_empty());
        assert!(!durable.can_replay_after_send_failure());
        assert!(!durable.prepare_for_status_retry().await);
        assert!(matches!(
            durable.drain_to_terminal().await,
            DurableRequestBodyDrainOutcome::NotReplayable
        ));
    }

    /// With recording disabled, an unpulled (bodiless) body stays replayable:
    /// resending it sends the same empty body.
    #[test]
    #[timeout("10s")]
    async fn durable_request_body_disabled_recording_keeps_empty_body_replayable() {
        let oplog = FrameTestOplog::new();
        let body = frame_body(vec![], None);
        let durable = DurableRequestBody::new(
            body,
            oplog.clone(),
            OplogIndex::INITIAL,
            false,
            Default::default(),
        );

        assert!(matches!(
            durable.drain_to_terminal().await,
            DurableRequestBodyDrainOutcome::Replayable
        ));
        assert!(durable.can_replay_after_send_failure());
        assert!(oplog.recorded_frames_for(OplogIndex::INITIAL).is_empty());
    }

    /// The recorded `body-transmission` terminal must replay unchanged: the
    /// serializable transmission result round-trips through the live p3
    /// `ErrorCode` for every error variant (and the success case).
    #[test]
    fn transmission_result_conversion_roundtrips() {
        let mut cases: Vec<Result<(), SerializableHttpErrorCode>> = vec![Ok(())];
        cases.extend(all_serializable_error_codes().into_iter().map(Err));
        for case in cases {
            let roundtripped =
                serialize_transmission_result(&deserialize_transmission_result(case.clone()));
            assert_eq!(roundtripped, case);
        }
    }

    /// The guest-facing transmission future must deliver the resolved outcome
    /// (here: the recorded/replayed transmission error) and stay pending until
    /// the owning task resolves it. Its first real poll must fire the one-shot
    /// demand that gates the durable recording, exactly once.
    #[test]
    fn transmission_future_producer_delivers_outcome_and_demands_once() {
        let engine = Engine::default();
        let mut store = Store::new(&engine, TestHttpCtx::default());
        let (tx, rx) = oneshot::channel();
        let (demand_tx, mut demand_rx) = oneshot::channel();
        let mut producer = HttpTransmissionFutureProducer {
            rx,
            demand_tx: Some(demand_tx),
            open: OpenTransmission::new(),
        };
        let mut cx = Context::from_waker(std::task::Waker::noop());

        assert!(matches!(
            Pin::new(&mut producer).poll_produce(&mut cx, store.as_context_mut(), false),
            Poll::Pending
        ));
        assert!(
            demand_rx.try_recv().is_ok(),
            "the first real poll must fire the recording demand"
        );

        assert!(
            tx.send(HttpTransmissionResolution::Outcome(Err(
                ErrorCode::ConnectionTerminated
            )))
            .is_ok()
        );
        let produced = Pin::new(&mut producer).poll_produce(&mut cx, store.as_context_mut(), false);
        assert!(
            matches!(
                produced,
                Poll::Ready(Ok(Some(Err(ErrorCode::ConnectionTerminated))))
            ),
            "producer must deliver the resolved transmission outcome"
        );
        assert!(
            producer.demand_tx.is_none(),
            "the demand must fire exactly once"
        );
    }

    /// A cancellation-only poll (`finish == true` while pending) must not fire
    /// the recording demand: a guest that never really reads the transmission
    /// future must leave no durable trace.
    #[test]
    fn transmission_future_producer_does_not_demand_on_cancellation() {
        let engine = Engine::default();
        let mut store = Store::new(&engine, TestHttpCtx::default());
        let (_tx, rx) = oneshot::channel();
        let (demand_tx, mut demand_rx) = oneshot::channel::<()>();
        let mut producer = HttpTransmissionFutureProducer {
            rx,
            demand_tx: Some(demand_tx),
            open: OpenTransmission::new(),
        };
        let mut cx = Context::from_waker(std::task::Waker::noop());

        let produced = Pin::new(&mut producer).poll_produce(&mut cx, store.as_context_mut(), true);
        assert!(matches!(produced, Poll::Ready(Ok(None))));
        assert!(
            matches!(
                demand_rx.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ),
            "a cancellation-only poll must not fire the recording demand"
        );
        assert!(producer.demand_tx.is_some());
    }

    /// A durability failure (a `Trap` resolution, or the resolution channel
    /// closing without a resolution) must trap the guest-facing transmission
    /// future rather than resolve it to a normal value that would mask the
    /// failure.
    #[test]
    fn transmission_future_producer_traps_on_durability_failure() {
        let engine = Engine::default();
        let mut store = Store::new(&engine, TestHttpCtx::default());
        let mut cx = Context::from_waker(std::task::Waker::noop());

        let (trap_tx, trap_rx) = oneshot::channel();
        let mut trap_producer = HttpTransmissionFutureProducer {
            rx: trap_rx,
            demand_tx: None,
            open: OpenTransmission::new(),
        };
        assert!(
            trap_tx
                .send(HttpTransmissionResolution::Trap {
                    message: "request-body transmission durable persistence failed".to_string(),
                    trap_context: DurableCallTrapContext {
                        retry_from: OplogIndex::INITIAL,
                    },
                })
                .is_ok()
        );
        assert!(
            matches!(
                Pin::new(&mut trap_producer).poll_produce(&mut cx, store.as_context_mut(), false),
                Poll::Ready(Err(_))
            ),
            "a Trap resolution must trap the transmission future"
        );

        let (closed_tx, closed_rx) = oneshot::channel::<HttpTransmissionResolution>();
        drop(closed_tx);
        let mut closed_producer = HttpTransmissionFutureProducer {
            rx: closed_rx,
            demand_tx: None,
            open: OpenTransmission::new(),
        };
        assert!(
            matches!(
                Pin::new(&mut closed_producer).poll_produce(&mut cx, store.as_context_mut(), false),
                Poll::Ready(Err(_))
            ),
            "a resolution channel closed without a resolution must trap the transmission future"
        );
    }

    /// The interposition installed by the durable `request::new` pipes the
    /// built-in transmission `FutureReader` into a plain channel via
    /// [`HttpTransmissionResultForwarder`]; the piped value must arrive on the
    /// raw channel so the durable/passthrough tasks can await it without store
    /// access. The pipe transfer only runs while the store's event loop is
    /// driven, so the receive happens inside `run_concurrent`.
    #[test]
    #[timeout("10s")]
    async fn transmission_result_forwarder_forwards_piped_value() {
        let mut config = wasmtime::Config::new();
        config.concurrency_support(true);
        let engine = Engine::new(&config).unwrap();
        let mut store = Store::new(&engine, TestHttpCtx::default());

        let (raw_tx, raw_rx) = oneshot::channel();
        let raw = store
            .run_concurrent(
                async move |accessor| -> wasmtime::Result<Result<(), ErrorCode>> {
                    accessor.with(|mut store| -> wasmtime::Result<()> {
                        let reader = FutureReader::new(&mut store, async {
                            Ok::<Result<(), ErrorCode>, wasmtime::Error>(Err(
                                ErrorCode::ConnectionTerminated,
                            ))
                        })?;
                        reader.pipe(
                            &mut store,
                            HttpTransmissionResultForwarder {
                                raw_tx: Some(raw_tx),
                                open: OpenTransmission::new(),
                            },
                        )
                    })?;
                    Ok(raw_rx.await.unwrap_or(Ok(())))
                },
            )
            .await
            .unwrap()
            .unwrap();

        assert!(
            matches!(raw, Err(ErrorCode::ConnectionTerminated)),
            "the piped transmission result must arrive on the raw channel, got {raw:?}"
        );
    }

    /// A request-body frame the archive did not store, or one that does not read for good, fails
    /// the agent with `OplogFailed`; a storage that did not answer recovers it.
    #[test]
    fn a_failed_oplog_fails_the_agent_and_an_unavailable_one_recovers_it() {
        use crate::services::oplog::{OplogReadError, OplogReadSource, UnreadableOplog};
        use golem_service_base::error::worker_executor::WorkerExecutorError;

        let agent_id = golem_common::model::AgentId::from_parts(7, 1);
        let archive_write = RecordedFrameError::from(OplogError::ArchiveWrite(
            crate::services::oplog::ArchiveWriteFailure {
                agent_id,
                level: 1,
                details: "archive refused the write".to_string(),
            },
        ));
        let corrupt = RecordedFrameError::from(UnreadableOplog::new(
            &agent_id,
            OplogReadError::corruption(OplogReadSource::Archive(1), "bad chunk"),
        ));
        let unavailable = RecordedFrameError::from(OplogError::Unreadable(UnreadableOplog::new(
            &agent_id,
            OplogReadError::source_unavailable(OplogReadSource::Archive(1), "outage"),
        )));
        for failed in [archive_write, corrupt] {
            assert!(matches!(
                failed.recovery_error(),
                Some(WorkerExecutorError::OplogFailed { .. })
            ));
            let recovery = RequestBodyRecovery::default();
            recovery.transport_error(failed);
            assert!(matches!(
                recovery.error(),
                Some(WorkerExecutorError::OplogFailed { .. })
            ));
        }
        assert!(matches!(
            unavailable.recovery_error(),
            Some(WorkerExecutorError::RecoveryRequired { .. })
        ));
    }

    #[test]
    async fn recorded_request_payload_storage_failure_requires_recovery() {
        use golem_common::model::oplog::{OplogPayload, PayloadId};
        use golem_service_base::error::worker_executor::WorkerExecutorError;

        let oplog = FrameTestOplog::new();
        let index = oplog
            .add(OplogEntry::host_stream_frame(
                OplogIndex::NONE,
                HostStreamKind::P3HttpRequestBody,
                OplogPayload::External {
                    payload_id: PayloadId::new(),
                    md5_hash: Vec::new(),
                    cached: None,
                },
            ))
            .await
            .unwrap();
        let error = scan_recorded_request_body_frames(oplog.clone(), OplogIndex::NONE)
            .await
            .err()
            .expect("storage failure must not become an empty recording");
        assert!(matches!(error, RecordedFrameError::Infrastructure(_)));
        let recovery = RequestBodyRecovery::default();
        recovery.transport_error(error);
        assert!(matches!(
            recovery.error(),
            Some(WorkerExecutorError::RecoveryRequired { .. })
        ));

        let error = load_recorded_frame(oplog.clone(), index).await.unwrap_err();
        assert!(matches!(error, RecordedFrameError::Infrastructure(_)));
        let recovery = RequestBodyRecovery::default();
        recovery.transport_error(error);
        assert!(matches!(
            recovery.error(),
            Some(WorkerExecutorError::RecoveryRequired { .. })
        ));

        let scan = RecordedRequestBodyScan {
            covered_len: 1,
            data_frames: vec![RecordedDataFrame {
                offset: 0,
                len: 1,
                index,
            }],
            trailers_index: None,
            terminal: Some(RecordedRequestBodyTerminal::End),
        };
        let recovery = RequestBodyRecovery::default();
        assert!(
            recorded_request_body_replay(oplog, &scan, recovery.clone())
                .collect()
                .await
                .is_err()
        );
        assert!(matches!(
            recovery.error(),
            Some(WorkerExecutorError::RecoveryRequired { .. })
        ));

        let corrupt = RequestBodyRecovery::default();
        corrupt.transport_error(RecordedFrameError::Corrupt("wrong payload".to_string()));
        assert!(
            corrupt.error().is_none(),
            "corrupt history must remain a refusal"
        );
    }

    #[test]
    async fn restored_body_lazy_payload_outage_is_not_recorded_as_a_guest_error() {
        let oplog = FrameTestOplog::new();
        let index = record_frame_entry(
            oplog.clone(),
            OplogIndex::NONE,
            SerializableP3HttpRequestBodyFrame::Data {
                offset: 0,
                bytes: b"prefix".to_vec(),
            },
        )
        .await
        .unwrap();
        record_frame_entry(
            oplog.clone(),
            OplogIndex::NONE,
            SerializableP3HttpRequestBodyFrame::End,
        )
        .await
        .unwrap();
        let scan = scan_recorded_request_body_frames(oplog.clone(), OplogIndex::NONE)
            .await
            .unwrap();
        let recovery = RequestBodyRecovery::default();
        let durable = DurableRequestBody::from_recording(
            frame_body(Vec::new(), None),
            oplog.clone(),
            OplogIndex::NONE,
            Default::default(),
            scan,
            recovery.clone(),
        );
        let mut view = durable.replayer();
        assert!(!view.is_end_stream());
        assert_ne!(view.size_hint().upper(), Some(0));
        oplog.make_frame_payload_unavailable(index);
        assert!(view.frame().await.unwrap().is_err());
        assert!(matches!(
            recovery.error(),
            Some(
                golem_service_base::error::worker_executor::WorkerExecutorError::RecoveryRequired { .. }
            )
        ));
        wait_for_recordings(&durable).await;
        assert_eq!(
            oplog.entry_count(),
            2,
            "a storage failure must not append a guest Error frame or terminal"
        );
    }

    /// Overlapping frames from merged generations must not duplicate delivered bytes.
    #[test]
    #[timeout("10s")]
    async fn recorded_request_body_replay_splits_overlapping_generations() {
        const PARENT: OplogIndex = OplogIndex::NONE;
        let oplog = FrameTestOplog::new();
        for frame in [
            SerializableP3HttpRequestBodyFrame::Data {
                offset: 3,
                bytes: b"lo!".to_vec(),
            },
            SerializableP3HttpRequestBodyFrame::Data {
                offset: 0,
                bytes: b"hel".to_vec(),
            },
            SerializableP3HttpRequestBodyFrame::Data {
                offset: 0,
                bytes: b"hell".to_vec(),
            },
            SerializableP3HttpRequestBodyFrame::Trailers(Some(
                [("x-check".to_string(), vec![b"sum".to_vec()])]
                    .into_iter()
                    .collect(),
            )),
            SerializableP3HttpRequestBodyFrame::End,
        ] {
            record_frame_entry(oplog.clone(), PARENT, frame)
                .await
                .expect("failed to record a test frame");
        }

        let scan = scan_recorded_request_body_frames(oplog.clone(), PARENT)
            .await
            .expect("scan failed");
        assert_eq!(scan.covered_len, 6);
        assert!(matches!(
            scan.terminal,
            Some(RecordedRequestBodyTerminal::End)
        ));

        let collected = recorded_request_body_replay(oplog, &scan, RequestBodyRecovery::default())
            .collect()
            .await
            .expect("replay body failed");
        let trailers = collected.trailers().cloned();
        assert_eq!(collected.to_bytes().as_ref(), b"hello!");
        let trailers = trailers.expect("recorded trailers must be re-emitted");
        assert_eq!(
            trailers.get("x-check").map(|value| value.as_bytes()),
            Some(b"sum".as_slice())
        );
    }

    /// A bodiless recording (terminal frame only) replays as an empty body
    /// without trailers.
    #[test]
    #[timeout("10s")]
    async fn recorded_request_body_replay_of_bodiless_recording_is_empty() {
        const PARENT: OplogIndex = OplogIndex::NONE;
        let oplog = FrameTestOplog::new();
        record_frame_entry(
            oplog.clone(),
            PARENT,
            SerializableP3HttpRequestBodyFrame::End,
        )
        .await
        .expect("failed to record a test frame");

        let scan = scan_recorded_request_body_frames(oplog.clone(), PARENT)
            .await
            .expect("scan failed");
        assert_eq!(scan.covered_len, 0);
        assert!(matches!(
            scan.terminal,
            Some(RecordedRequestBodyTerminal::End)
        ));

        let collected = recorded_request_body_replay(oplog, &scan, RequestBodyRecovery::default())
            .collect()
            .await
            .expect("replay body failed");
        assert!(collected.trailers().is_none());
        assert!(collected.to_bytes().is_empty());
    }
}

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
use crate::durable_host::runtime_image::codec::{Decline, TransmissionImage};
use crate::durable_host::runtime_image::suspended::FeedingCall;

/// What an image needs of a transmission future that the guest holds. The producer of the future,
/// its durable task and the consumer of the raw result share it.
pub(in crate::durable_host::p3::http) struct OpenTransmission {
    pub(super) delivery: Arc<HttpFutureDelivery>,
    state: Mutex<OpenTransmissionState>,
}

#[derive(Default)]
struct OpenTransmissionState {
    /// The `Start` of the send that transmits the body.
    send: Option<OplogIndex>,
    /// The identity of the call that records the result. The task of the call has it, and the
    /// task starts when the send has its result.
    id: Option<InvocationIdSource>,
    /// Whether the call belongs to a custom durable invocation.
    is_observational: bool,
    has_task: bool,
    /// Whether the guest or a host pipe read the future.
    demanded: bool,
    /// The `Start` of the call that records the result.
    start: Option<OplogIndex>,
    raw: Option<Result<(), ErrorCode>>,
    /// Whether the guest ended the body that a send transmits. Not set when the send is replayed:
    /// the result then comes from the guest's body itself.
    body_ended: Option<Arc<AtomicBool>>,
}

impl OpenTransmission {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            delivery: HttpFutureDelivery::new(),
            state: Default::default(),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, OpenTransmissionState> {
        self.state
            .lock()
            .expect("open HTTP transmission lock poisoned")
    }

    pub(in crate::durable_host::p3::http) fn sent(&self, send: OplogIndex) {
        self.state().send = Some(send);
    }

    pub(in crate::durable_host::p3::http) fn transmits(&self, body_ended: Arc<AtomicBool>) {
        self.state().body_ended = Some(body_ended);
    }

    pub(super) fn demanded(&self) {
        self.state().demanded = true;
    }

    pub(super) fn started(&self, start: OplogIndex) {
        self.state().start = Some(start);
    }

    pub(super) fn resolved(&self, raw: &Result<(), ErrorCode>) {
        self.state().raw = Some(raw.clone());
    }

    /// Whether the guest still holds the future.
    pub(in crate::durable_host::p3::http) fn has_reader(&self) -> bool {
        self.delivery.has_reader()
    }

    pub(in crate::durable_host::p3::http) fn has_task(&self) -> bool {
        self.state().has_task
    }

    /// Marks the durable task as present until the result is dropped.
    pub(super) fn task(
        self: &Arc<Self>,
        id: InvocationIdSource,
        is_observational: bool,
    ) -> TransmissionTaskPresence {
        let mut state = self.state();
        state.id = Some(id);
        state.is_observational = is_observational;
        state.has_task = true;
        drop(state);
        TransmissionTaskPresence(self.clone())
    }

    /// The transmission in an image, and its durable call if that has a `Start`.
    pub(in crate::durable_host::p3::http) fn record(
        &self,
        is_in_flight: impl Fn(OplogIndex) -> bool,
    ) -> Result<(TransmissionImage, Option<FeedingCall>), Decline> {
        let decline = |reason: &str| Decline(format!("an HTTP transmission future {reason}"));
        let state = self.state();
        let send = state.send.ok_or_else(|| decline("belongs to no send"))?;
        // A replay does not transmit the request again. It takes the result from how the guest ended
        // the body, so the image must have the same one. A send that still waits runs again, and
        // needs its whole body in the oplog.
        if let Some(Err(_)) = state.raw {
            return Err(decline("has an error that is not in the oplog"));
        }
        let body_is_open = state
            .body_ended
            .as_ref()
            .is_some_and(|ended| !ended.load(Ordering::Acquire));
        if state.id.is_some() && body_is_open {
            return Err(decline("belongs to a request body without a known end"));
        }
        let id = match state.id {
            None => None,
            Some(InvocationIdSource::Reserved(Some(id))) if !state.is_observational => {
                if !is_in_flight(id.anchor) {
                    return Err(decline("belongs to no invocation in flight"));
                }
                if state.demanded && state.start.is_none() {
                    return Err(decline("has no Start yet"));
                }
                Some(id)
            }
            Some(_) => return Err(decline("has no durable identity")),
        };
        Ok((
            TransmissionImage {
                send,
                id,
                start: state.start,
                demanded: state.demanded,
                transmitted: state.raw.is_some(),
            },
            state.start.map(|start| FeedingCall {
                start,
                undelivered: None,
            }),
        ))
    }
}

pub(in crate::durable_host::p3::http) struct TransmissionTaskPresence(Arc<OpenTransmission>);

impl Drop for TransmissionTaskPresence {
    fn drop(&mut self) {
        self.0.state().has_task = false;
    }
}

/// A transmission future of an image: the producer for the guest's end, and the host's wiring
/// behind it.
pub(in crate::durable_host::p3::http) struct RestoredTransmission {
    pub(in crate::durable_host::p3::http) open: Arc<OpenTransmission>,
    pub(in crate::durable_host::p3::http) producer: HttpTransmissionFutureProducer,
    pub(in crate::durable_host::p3::http) guard: HttpFutureDeliveryGuard,
    pub(in crate::durable_host::p3::http) wiring: TransmissionWiring,
}

/// The wiring of a restored transmission future, before its send or its invocation continues.
pub(in crate::durable_host::p3::http) struct TransmissionWiring {
    pub(in crate::durable_host::p3::http) pending: PendingHttpRequestBodyTransmission,
    /// Takes the raw result of a send that runs again. Without a result, the transmission
    /// succeeded: an image has only sends whose whole request body is recorded.
    pub(in crate::durable_host::p3::http) raw: Option<oneshot::Sender<Result<(), ErrorCode>>>,
}

impl RestoredTransmission {
    pub(in crate::durable_host::p3::http) fn new(image: &TransmissionImage) -> Self {
        let open = Arc::new(OpenTransmission {
            delivery: HttpFutureDelivery::new(),
            state: Mutex::new(OpenTransmissionState {
                send: Some(image.send),
                id: image.id.map(|id| InvocationIdSource::Reserved(Some(id))),
                demanded: image.demanded,
                raw: image.transmitted.then_some(Ok(())),
                ..Default::default()
            }),
        });
        let (raw_tx, raw_rx) = oneshot::channel();
        let raw_tx = if image.transmitted {
            let _ = raw_tx.send(Ok(()));
            None
        } else {
            Some(raw_tx)
        };
        let (mut producer, pending) = transmission_ends(open.clone(), raw_rx);
        if image.demanded {
            producer.demand();
        }
        Self {
            guard: HttpFutureDeliveryGuard::new(open.delivery.clone()),
            open,
            producer,
            wiring: TransmissionWiring {
                pending,
                raw: raw_tx,
            },
        }
    }
}

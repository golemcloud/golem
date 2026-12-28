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

//! The TCP streams that a guest holds an end of, in a runtime image.
//!
//! The connection does not survive the Store, so an image holds no socket. It holds what the durable
//! task of a stream needs to go on as in a full replay: which `send` or `receive` call it runs, and
//! the bytes of the last chunk that the guest has not read. A restore makes new host parts for the
//! guest's ends, and the task starts, without a socket, when replay begins the invocation that made
//! the call. It claims its recorded `Start`, gives the chunks that were recorded after the image, and
//! ends the stream with `connection-broken` after them.
//!
//! [`HostEnds`](crate::durable_host::p3::http::in_flight::HostEnds) gives the ends their identifiers.

use super::tcp::{
    DurableTcpReceiveProducer, DurableTcpSendConsumer, TcpReceiveDemand, TcpSendDemand,
    TcpSocketReceiveTask, TcpSocketSendTask, TcpStreamResolution,
};
use crate::durable_host::TcpSocketStreamDirection;
use crate::durable_host::attribution::InvocationKey;
use crate::durable_host::concurrent::{InvocationIdSource, demand_channel};
use crate::durable_host::p3::DurableP3;
use crate::durable_host::runtime_image::codec::{Decline, TcpStreamImage};
use crate::durable_host::runtime_image::suspended::FeedingCall;
use crate::durable_host::tail_work::TailActivity;
use crate::workerctx::WorkerCtx;
use bytes::Bytes;
use golem_common::model::oplog::{DurableInvocationId, OplogEntry, OplogIndex};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::{mpsc, oneshot};
use wasmtime::component::Accessor;

/// How far the guest and the durable task of a TCP stream are. The host parts of the guest's ends and
/// the task share it, so that it is right whenever the event loop of the Store does not run.
pub(crate) struct OpenTcpStream {
    direction: TcpSocketStreamDirection,
    state: Mutex<OpenTcpStreamState>,
}

#[derive(Default)]
struct OpenTcpStreamState {
    /// The invocation that made the call. A restored stream gets it when that invocation begins.
    invocation: Option<InvocationKey>,
    /// The `Start` of the `send` or `receive` call, once the task has it.
    start: Option<OplogIndex>,
    phase: TcpStreamPhase,
    /// The rest of a received chunk whose first bytes the guest has.
    buffered: Bytes,
    /// Whether the durable task of the stream is in the Store.
    has_task: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TcpStreamPhase {
    Open {
        /// The `Start` of the chunk whose result the guest does not have.
        undelivered: Option<OplogIndex>,
    },
    /// No more chunks come, and the call has no result yet.
    Ending,
    /// The call has its result, which the result future gives to the guest.
    Ended,
}

impl Default for TcpStreamPhase {
    fn default() -> Self {
        Self::Open { undelivered: None }
    }
}

impl OpenTcpStream {
    pub(super) fn new(direction: TcpSocketStreamDirection) -> Arc<Self> {
        Arc::new(Self {
            direction,
            state: Mutex::default(),
        })
    }

    fn state(&self) -> MutexGuard<'_, OpenTcpStreamState> {
        self.state.lock().expect("open TCP stream lock poisoned")
    }

    pub(in crate::durable_host::p3) fn unread_bytes(&self) -> usize {
        self.state().buffered.len()
    }

    pub(super) fn belongs_to(&self, invocation: Option<InvocationKey>) {
        self.state().invocation = invocation;
    }

    pub(super) fn opened(&self, start: OplogIndex) {
        self.state().start = Some(start);
    }

    /// The task handles the chunk whose `Start` is `chunk`.
    pub(super) fn handling(&self, chunk: Option<OplogIndex>) {
        self.state().phase = TcpStreamPhase::Open { undelivered: chunk };
    }

    /// The guest has the result of the chunk that the task handled.
    pub(super) fn settled(&self) {
        self.handling(None);
    }

    /// Takes over a received chunk, for the next reads of the guest.
    pub(super) fn received(&self, chunk: Bytes) {
        self.settled();
        self.state().buffered = chunk;
    }

    /// Takes the next bytes of the received chunk, at most `capacity` if there is one. `None` means
    /// that the guest has all of it.
    pub(super) fn take_buffered(&self, capacity: Option<usize>) -> Option<Bytes> {
        let buffered = &mut self.state().buffered;
        if buffered.is_empty() {
            return None;
        }
        let count = capacity.map_or(buffered.len(), |capacity| capacity.min(buffered.len()));
        Some(buffered.split_to(count))
    }

    pub(super) fn ending(&self) {
        self.state().phase = TcpStreamPhase::Ending;
    }

    pub(super) fn ended(&self) {
        self.state().phase = TcpStreamPhase::Ended;
    }

    pub(crate) fn has_task(&self) -> bool {
        self.state().has_task
    }

    /// Marks the task of the stream as present until the result is dropped.
    pub(crate) fn task(self: &Arc<Self>) -> TcpTaskPresence {
        self.state().has_task = true;
        TcpTaskPresence(self.clone())
    }

    /// The stream in an image, and what replay needs of its call. `holds_stream` tells whether the
    /// guest holds the end of the stream itself, not only that of the result.
    pub(crate) fn record(
        &self,
        entries: &BTreeMap<OplogIndex, OplogEntry>,
        start_of: impl Fn(Option<InvocationKey>) -> Option<OplogIndex>,
        holds_stream: bool,
    ) -> Result<(TcpStreamImage, FeedingCall), Decline> {
        let decline = |reason: &str| Decline(format!("an open TCP stream {reason}"));
        let state = self.state();
        let start = state.start.ok_or_else(|| decline("has no Start yet"))?;
        let invocation = start_of(state.invocation)
            .ok_or_else(|| decline("belongs to no invocation in flight"))?;
        let Some(OplogEntry::Start {
            invocation_id: Some(id),
            observational_owner,
            ..
        }) = entries.get(&start)
        else {
            return Err(decline("has no durable identity"));
        };
        if observational_owner.is_some() {
            return Err(decline("belongs to a custom durable invocation"));
        }
        let (undelivered, ended) = match state.phase {
            TcpStreamPhase::Open { undelivered } => (undelivered, false),
            TcpStreamPhase::Ending => return Err(decline("is being closed")),
            TcpStreamPhase::Ended => (None, true),
        };
        // Without the end the task is about to close the stream. An ended stream has no end that the
        // guest can still use.
        if holds_stream == ended {
            return Err(decline("is closed at one end only"));
        }
        Ok((
            TcpStreamImage {
                invocation,
                start,
                id: *id,
                direction: self.direction,
                buffered: state.buffered.to_vec(),
            },
            FeedingCall { start, undelivered },
        ))
    }
}

pub(crate) struct TcpTaskPresence(Arc<OpenTcpStream>);

impl Drop for TcpTaskPresence {
    fn drop(&mut self) {
        self.0.state().has_task = false;
    }
}

/// The host's part of the end of a TCP stream that the guest holds.
pub(crate) enum TcpGuestEnd {
    Receive(DurableTcpReceiveProducer),
    Send(DurableTcpSendConsumer),
}

/// A TCP stream of an image: the host parts for the guest's ends, and the task behind them.
pub(crate) struct RestoredTcpStream {
    pub(crate) open: Arc<OpenTcpStream>,
    pub(crate) stream: Option<TcpGuestEnd>,
    pub(crate) result: Option<oneshot::Receiver<TcpStreamResolution>>,
    task: RestoredTcpTask,
}

/// The task of a restored stream, before the invocation that made the call continues.
pub(crate) struct RestoredTcpTask {
    open: Arc<OpenTcpStream>,
    demands: TcpDemands,
    result_tx: oneshot::Sender<TcpStreamResolution>,
    id: DurableInvocationId,
    activity: TailActivity,
}

enum TcpDemands {
    Receive(mpsc::Receiver<TcpReceiveDemand>),
    Send(mpsc::Receiver<TcpSendDemand>),
}

impl RestoredTcpStream {
    pub(crate) fn new(image: &TcpStreamImage, activity: TailActivity) -> Self {
        let open = OpenTcpStream::new(image.direction);
        open.state().buffered = Bytes::from(image.buffered.clone());
        let (stream, demands) = match image.direction {
            TcpSocketStreamDirection::Receive => {
                let (demand_tx, demand_rx) = demand_channel();
                (
                    TcpGuestEnd::Receive(DurableTcpReceiveProducer::new(demand_tx, open.clone())),
                    TcpDemands::Receive(demand_rx),
                )
            }
            TcpSocketStreamDirection::Send => {
                let (demand_tx, demand_rx) = demand_channel();
                (
                    TcpGuestEnd::Send(DurableTcpSendConsumer::new(demand_tx, open.clone())),
                    TcpDemands::Send(demand_rx),
                )
            }
        };
        let (result_tx, result) = oneshot::channel();
        Self {
            open: open.clone(),
            stream: Some(stream),
            result: Some(result),
            task: RestoredTcpTask {
                open,
                demands,
                result_tx,
                id: image.id,
                activity,
            },
        }
    }

    /// The task, once the ends that the guest holds took their host parts. Without the end of the
    /// stream the task gets no demand, and gives the recorded result.
    pub(crate) fn into_task(self) -> RestoredTcpTask {
        self.task
    }
}

impl RestoredTcpTask {
    /// Gives the stream to the invocation `key`, which made its call.
    pub(crate) fn begin(&self, key: InvocationKey) -> TcpTaskPresence {
        self.open.belongs_to(Some(key));
        self.open.task()
    }

    pub(crate) async fn run<Ctx: WorkerCtx, U: Send + 'static>(
        self,
        accessor: &Accessor<U, DurableP3<Ctx>>,
    ) -> wasmtime::Result<()> {
        let id = InvocationIdSource::Reserved(Some(self.id));
        match self.demands {
            TcpDemands::Receive(demands) => {
                TcpSocketReceiveTask::<Ctx>::new(
                    None,
                    demands,
                    self.result_tx,
                    None,
                    id,
                    self.activity,
                    self.open,
                )
                .run(accessor)
                .await
            }
            TcpDemands::Send(demands) => {
                TcpSocketSendTask::<Ctx>::new(
                    None,
                    demands,
                    self.result_tx,
                    None,
                    id,
                    self.activity,
                    self.open,
                )
                .run(accessor)
                .await
            }
        }
    }
}

#[cfg(test)]
mod tests;

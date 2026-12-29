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

//! The delivery of an invocation's cancel request to the guest code of its Store.
//!
//! A request reaches the guest through the future of `cancel-requested`, as an async input, at a
//! guest block that no import holds. The producer of that future drives the delivery, so the
//! Store polls it: the block is consumed and the delivery decided in one poll, while no guest
//! code runs. Live, the delivery waits for the committed request and for such a block, and
//! reserves `InvocationCancelDelivered` there. Replay delivers a recorded request at its marker:
//! it waits until the marker is at the cursor head, holds the cursor there, waits for a guest
//! block, and releases the cursor. A request that no guest code waits for records no marker.
//!
//! Closing the invocation's entry, at its settlement or at a terminal that settles it, closes the
//! delivery under the same lock that reserves the marker, so no marker follows the settlement.
//!
//! The wait for a request is passive: it is not tail work of the invocation and holds back neither
//! its settlement nor idle. Only a request that still has to reach a guest that waits for it holds
//! back the settlement ([`CancelDelivery::must_deliver_before_settlement`]).

use super::replay_state::{ReplayDeliveryBarrier, ReplayState};
use crate::services::HasWorker;
use crate::services::oplog::Oplog;
use crate::worker::cancel_requests::CancelRequests;
use crate::worker::suspension::RuntimeStore;
use golem_common::model::InvocationCancelScope;
use golem_common::model::Timestamp;
use golem_common::model::oplog::{OplogEntry, OplogIndex};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::sync::Arc;
use tokio::sync::{Mutex, Notify, watch};
use tracing::{Instrument, warn};
use wasmtime_wasi::runtime::AbortOnDropJoinHandle;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The request has not reached the guest code.
    Open,
    /// The request reached the guest code.
    Delivered,
    /// The invocation's entry closed before the request reached the guest code.
    Closed,
}

/// The delivery of one invocation's cancel request, shared by the futures of `cancel-requested`
/// that the invocation's guest code takes.
pub struct CancelDelivery {
    scope: InvocationCancelScope,
    requests: Arc<CancelRequests>,
    replay_state: ReplayState,
    oplog: Arc<dyn Oplog>,
    runtime: Arc<RuntimeStore>,
    /// Takes the Store live at the replay tail. `None` for a Store that never goes live.
    continue_live: Option<ContinueLive>,
    phase: watch::Sender<Phase>,
    /// Held by the future that drives the delivery; another future takes over when it drops.
    driver: Mutex<()>,
    /// The replay barrier at the recorded marker, held until the request reaches the guest code.
    /// A task of the delivery takes it, not the driving future: the cursor operation that takes
    /// it runs on its own, so a guest that drops the driving future would drop the barrier with
    /// it. Only closing or dropping the delivery fails a barrier that is held.
    barrier: std::sync::Mutex<BarrierSlot>,
    barrier_changed: Notify,
}

type ContinueLive = Box<
    dyn Fn() -> futures::future::BoxFuture<'static, Result<(), WorkerExecutorError>> + Send + Sync,
>;

enum BarrierSlot {
    Idle,
    Taking { _task: AbortOnDropJoinHandle<()> },
    Held(ReplayDeliveryBarrier),
    Failed(WorkerExecutorError),
    Released,
}

impl CancelDelivery {
    pub fn new<Ctx: crate::workerctx::WorkerCtx>(
        scope: InvocationCancelScope,
        ctx: &super::DurableWorkerCtx<Ctx>,
    ) -> Option<Self> {
        let runtime = ctx.runtime_suspension.clone()?;
        let replay = ctx.state.replay_state.clone();
        let role = ctx.state.store_replay_state.clone();
        let stays_replaying =
            ctx.rejects_live_continuation_at_replay_tail() && !role.is_live(false);
        let transition = Arc::new(
            ctx.live_continuation_at_replay_tail_factory(true, "cancel delivery".to_string()),
        );
        // The wait for the request can be all that the guest does after its recorded calls. No
        // host call then takes the Store live at the replay tail, so the delivery does.
        let continue_live: ContinueLive = Box::new(move || {
            let replay = replay.clone();
            let role = role.clone();
            let transition = transition.clone();
            Box::pin(async move {
                loop {
                    if role.is_live(replay.is_live_published()) {
                        return Ok(());
                    }
                    replay.await_natural_tail_end(None).await?;
                    match transition().await? {
                        super::BeginReplayToLive::ReplayResumed => continue,
                        super::BeginReplayToLive::Pending(pending) => {
                            return pending.finish_at(None).await?.require_live();
                        }
                    }
                }
            })
        });
        Some(Self {
            scope,
            requests: ctx.public_state.worker().cancel_requests().clone(),
            replay_state: ctx.state.replay_state.clone(),
            oplog: ctx.state.oplog.clone(),
            runtime,
            continue_live: (!stays_replaying).then_some(continue_live),
            phase: watch::Sender::new(Phase::Open),
            driver: Mutex::new(()),
            barrier: std::sync::Mutex::new(BarrierSlot::Idle),
            barrier_changed: Notify::new(),
        })
    }

    /// Closes the delivery: a request that has not reached the guest code no longer does.
    pub fn close(&self) {
        self.phase.send_if_modified(|phase| {
            let open = *phase == Phase::Open;
            if open {
                *phase = Phase::Closed;
            }
            open
        });
        // A barrier still held here means replay did not reach the recorded delivery.
        let slot = std::mem::replace(&mut *self.barrier.lock().unwrap(), BarrierSlot::Released);
        drop(slot);
    }

    /// Whether guest code waits for the request, and the request must reach it before the
    /// invocation settles: replay has its recorded marker ahead, or the request is committed and
    /// the recorded history does not settle the invocation without a delivery.
    pub fn must_deliver_before_settlement(&self) -> bool {
        // The future that drives the delivery holds the lock while the guest waits.
        if *self.phase.borrow() != Phase::Open || self.driver.try_lock().is_ok() {
            return false;
        }
        let invocation_id = self.scope.invocation_id;
        self.replay_state
            .cancel_delivery_marker(invocation_id, self.scope.entity_parent_start_index)
            .is_some()
            || (self.continue_live.is_some()
                && self.requests.is_requested(&self.scope)
                && !self.replay_state.settles_in_history(invocation_id))
    }

    /// Completes once the request reached the guest code, and delivers it while the Store polls
    /// it. It completes in its first poll when the request already reached the guest code, and
    /// never completes after the delivery closed.
    pub fn delivered(
        self: &Arc<Self>,
    ) -> impl Future<Output = Result<(), WorkerExecutorError>> + Send + 'static {
        let delivery = self.clone();
        async move {
            let mut phase = delivery.phase.subscribe();
            loop {
                let current = *phase.borrow_and_update();
                match current {
                    Phase::Delivered => return Ok(()),
                    Phase::Closed => return std::future::pending().await,
                    Phase::Open => {}
                }
                tokio::select! {
                    driver = delivery.driver.lock() => {
                        let open = *phase.borrow() == Phase::Open;
                        if open {
                            let mut closed = phase.clone();
                            tokio::select! {
                                biased;
                                _ = closed.wait_for(|phase| *phase == Phase::Closed) => {}
                                result = delivery.deliver() => result?,
                            }
                        }
                        drop(driver);
                    }
                    _ = phase.changed() => {}
                }
            }
        }
    }

    /// Waits until the delivery's task took the replay barrier at `marker`, and starts that task
    /// when no driving future started it before.
    async fn take_barrier(self: &Arc<Self>, marker: OplogIndex) -> Result<(), WorkerExecutorError> {
        loop {
            let changed = self.barrier_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut slot = self.barrier.lock().unwrap();
                match &*slot {
                    BarrierSlot::Idle => {
                        let delivery = Arc::downgrade(self);
                        let replay_state = self.replay_state.clone();
                        let scope = self.scope;
                        let task = wasmtime_wasi::runtime::spawn(
                            async move {
                                let result = replay_state
                                    .await_cancel_delivery(
                                        scope.invocation_id,
                                        scope.entity_parent_start_index,
                                        marker,
                                    )
                                    .await;
                                let Some(delivery) = delivery.upgrade() else {
                                    return;
                                };
                                let mut slot = delivery.barrier.lock().unwrap();
                                if matches!(&*slot, BarrierSlot::Taking { .. }) {
                                    *slot = match result {
                                        Ok(barrier) => BarrierSlot::Held(barrier),
                                        Err(error) => BarrierSlot::Failed(error),
                                    };
                                }
                                drop(slot);
                                delivery.barrier_changed.notify_waiters();
                            }
                            .in_current_span(),
                        );
                        *slot = BarrierSlot::Taking { _task: task };
                    }
                    BarrierSlot::Taking { .. } => {}
                    BarrierSlot::Held(_) => return Ok(()),
                    BarrierSlot::Failed(error) => return Err(error.clone()),
                    BarrierSlot::Released => {}
                }
            }
            // A released slot never changes again, so the wait never ends. The slot is released
            // only at delivery or at close, and `delivered()` stops on either phase first.
            changed.await;
        }
    }

    async fn deliver(self: &Arc<Self>) -> Result<(), WorkerExecutorError> {
        tracing::debug!(scope = ?self.scope, "Cancel delivery is being polled");
        if let Some(marker) = self.replay_state.cancel_delivery_marker(
            self.scope.invocation_id,
            self.scope.entity_parent_start_index,
        ) {
            self.take_barrier(marker).await?;
            // Cancellation can let the guest return and drop the Store tasks restoring its
            // accepted writes. Writes accepted after delivery can depend on the signal itself.
            if let Some(body) = self.scope.entity_parent_start_index {
                self.replay_state
                    .await_tool_attachment_reconstruction_before(body, Some(marker))
                    .await?;
            }
            self.runtime.hold_cancel_delivery().guest_block().await;
            self.phase.send_if_modified(|phase| {
                let open = *phase == Phase::Open;
                if open {
                    *phase = Phase::Delivered;
                }
                open
            });
            let slot = std::mem::replace(&mut *self.barrier.lock().unwrap(), BarrierSlot::Released);
            if let BarrierSlot::Held(barrier) = slot {
                barrier.acknowledge();
            }
            return Ok(());
        }
        self.requests.requested(self.scope).await;
        tracing::debug!(scope = ?self.scope, "Cancel delivery observed its committed request");
        let Some(continue_live) = &self.continue_live else {
            return std::future::pending().await;
        };
        // An agent that suspends now is not started again for this request, because the request
        // precedes its `Suspend`.
        let _suspension_hold = self.runtime.hold_cancel_delivery();
        continue_live().await?;
        tracing::debug!(scope = ?self.scope, "Cancel delivery waits for a guest block");
        self.runtime.hold_cancel_delivery().guest_block().await;
        tracing::debug!(scope = ?self.scope, "Cancel delivery reached a guest block");
        // The marker's place is reserved before the guest can react to the request, and only
        // while the entry is open, so it precedes the settlement.
        let mut append = None;
        self.phase.send_if_modified(|phase| {
            let open = *phase == Phase::Open;
            if open {
                append = Some(
                    self.oplog
                        .enqueue_add(OplogEntry::InvocationCancelDelivered {
                            timestamp: Timestamp::now_utc(),
                            invocation_id: self.scope.invocation_id,
                            entity_parent_start_index: self.scope.entity_parent_start_index,
                        }),
                );
                *phase = Phase::Delivered;
            }
            open
        });
        if let Some(append) = append {
            // The guest receives the request in this poll; the append completes on its own. A
            // failed append fails the Store on its own path, so it is only reported here.
            let replay_state = self.replay_state.clone();
            let scope = self.scope;
            tokio::spawn(
                async move {
                    match append.await {
                        Ok(marker) => {
                            replay_state.record_cancel_delivery(scope.invocation_id, scope.entity_parent_start_index, marker)
                        }
                        Err(error) => {
                            warn!(%error, invocation_id = %scope.invocation_id, "Cancel delivery marker not appended")
                        }
                    }
                }
                .in_current_span(),
            );
        }
        Ok(())
    }
}

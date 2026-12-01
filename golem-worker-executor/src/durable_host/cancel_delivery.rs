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

//! The delivery of an invocation's cancel request to the primary Store that runs it.
//!
//! A request reaches the guest as an async input, at a guest block that no import holds. Live,
//! the delivery waits for the committed request and for such a block, and appends
//! `InvocationCancelDelivered` there. Replay delivers a recorded request at its marker: it waits
//! until the marker is at the cursor head, holds the cursor there, waits for a guest block, and
//! releases the cursor. A request without a marker is delivered live once the Store is live, while
//! the invocation's entry is still open; closing the entry drops the delivery, and the
//! invocation's settlement stops it first, so no marker follows `AgentInvocationSettled`.
//!
//! The delivery is passive: it is not tail work of the invocation and holds back neither its
//! settlement nor idle.

use super::replay_state::ReplayState;
use crate::services::oplog::Oplog;
use crate::worker::cancel_requests::CancelRequests;
use crate::worker::suspension::RuntimeStore;
use golem_common::model::InvocationId;
use golem_common::model::Timestamp;
use golem_common::model::oplog::OplogEntry;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::sync::Arc;
use tokio::sync::watch;
use tracing::{Instrument, warn};
use wasmtime_wasi::runtime::AbortOnDropJoinHandle;

pub(super) struct CancelDelivery {
    pub(super) invocation_id: InvocationId,
    pub(super) requests: Arc<CancelRequests>,
    pub(super) replay_state: ReplayState,
    pub(super) oplog: Arc<dyn Oplog>,
    pub(super) runtime: Arc<RuntimeStore>,
}

/// The running delivery of one invocation's cancel request.
pub(super) struct CancelDeliveryHandle {
    task: AbortOnDropJoinHandle<()>,
    delivered: watch::Receiver<bool>,
}

impl CancelDeliveryHandle {
    /// Completes once the request reached the invocation. It never completes when the delivery
    /// stops first, because the invocation's entry closed.
    pub(super) fn delivered(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut delivered = self.delivered.clone();
        async move {
            if delivered.wait_for(|delivered| *delivered).await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// Stops the delivery and waits until it stopped.
    pub(super) async fn stop(self) {
        self.task.cancel().await;
    }
}

impl CancelDelivery {
    pub(super) fn spawn(self) -> CancelDeliveryHandle {
        let invocation_id = self.invocation_id;
        let (sender, delivered) = watch::channel(false);
        let task = wasmtime_wasi::runtime::spawn(
            async move {
                // The Store stops at a failure of its replay or of its oplog on its own path; this
                // task only reports it.
                if let Err(error) = self.deliver(sender).await {
                    warn!(%error, %invocation_id, "Cancel request not delivered");
                }
            }
            .in_current_span(),
        );
        CancelDeliveryHandle { task, delivered }
    }

    async fn deliver(self, delivered: watch::Sender<bool>) -> Result<(), WorkerExecutorError> {
        let Self {
            invocation_id,
            requests,
            replay_state,
            oplog,
            runtime,
        } = self;
        if let Some(marker) = replay_state.cancel_delivery_marker(invocation_id, None) {
            let barrier = replay_state
                .await_cancel_delivery(invocation_id, None, marker)
                .await?;
            runtime.hold_cancel_delivery().guest_block().await;
            delivered.send_replace(true);
            barrier.acknowledge();
            return Ok(());
        }
        requests.requested(invocation_id).await;
        replay_state.await_live_published().await;
        runtime.hold_cancel_delivery().guest_block().await;
        // The marker's place is reserved before the guest can react to the request.
        let append = oplog.enqueue_add(OplogEntry::InvocationCancelDelivered {
            timestamp: Timestamp::now_utc(),
            invocation_id,
            entity_parent_start_index: None,
        });
        delivered.send_replace(true);
        let marker = append.await?;
        replay_state.record_cancel_delivery(invocation_id, None, marker);
        Ok(())
    }
}

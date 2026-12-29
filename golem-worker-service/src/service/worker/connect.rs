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

use super::WorkerStream;
use crate::service::connection_registry::ConnectionRegistration;
use crate::service::limit::{LimitService, LimitServiceError};
use futures::{Stream, StreamExt};
use golem_api_grpc::proto::golem::worker::LogEvent;
use golem_common::model::AgentId;
use golem_common::model::account::AccountId;
use golem_service_support::tracing::TraceOrigin;
use std::sync::Arc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tonic::Status;

pub struct ConnectWorkerStream {
    stream: WorkerStream<LogEvent>,
    /// Drops with this stream. The transport holds the stream until it stops serving, so the
    /// drop tells a waiting removal that the connection stopped.
    registration: ConnectionRegistration,
    agent_id: AgentId,
    account_id: AccountId,
    limit_service: Arc<dyn LimitService>,
    /// The request that opened this connection. Carried on the stream so that work
    /// outliving the request - the websocket proxy - can link back to it without the
    /// caller having to know where the span was still current.
    origin: TraceOrigin,
}

impl ConnectWorkerStream {
    pub fn new(
        stream: WorkerStream<LogEvent>,
        registration: ConnectionRegistration,
        agent_id: AgentId,
        account_id: AccountId,
        limit_service: Arc<dyn LimitService>,
    ) -> Self {
        Self {
            stream,
            registration,
            agent_id,
            account_id,
            limit_service,
            // Captured here rather than at any use site: this constructor is only
            // reached from `WorkerService::connect`, which the API layer runs under
            // the `connect_worker` request span, so that span is current exactly
            // here. See `TraceOrigin::capture_current` for the rule.
            origin: TraceOrigin::capture_current(),
        }
    }

    /// The request this connection was opened by, for linking longer-lived work back
    /// to it.
    pub fn origin(&self) -> TraceOrigin {
        self.origin.clone()
    }

    /// Cancelled when a removal of authority closes this connection.
    pub fn cancellation(&self) -> CancellationToken {
        self.registration.cancellation()
    }
}

impl Stream for ConnectWorkerStream {
    type Item = Result<LogEvent, Status>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<LogEvent, Status>>> {
        self.stream.poll_next_unpin(cx)
    }
}

impl Drop for ConnectWorkerStream {
    fn drop(&mut self) {
        tracing::info!(
            account_id = %self.account_id,
            "Dropping worker {} connections",
            self.agent_id
        );
        tokio::spawn(decrement(
            self.limit_service.clone(),
            self.account_id,
            self.agent_id,
        ));
    }
}

/// The connection count increment of a connect that did not return its stream yet. The registry
/// can apply an increment that the connect stops waiting for, so the increment runs in its own
/// task. When the connect stops first, the drop waits for the increment in the background and
/// takes the count back if the registry applied it.
pub(crate) struct ConnectionCountIncrement {
    task: Option<JoinHandle<Result<(), LimitServiceError>>>,
    limit_service: Arc<dyn LimitService>,
    account_id: AccountId,
    agent_id: AgentId,
}

impl ConnectionCountIncrement {
    pub(crate) fn start(
        limit_service: Arc<dyn LimitService>,
        account_id: AccountId,
        agent_id: AgentId,
    ) -> Self {
        let task = tokio::spawn({
            let limit_service = limit_service.clone();
            async move {
                limit_service
                    .update_worker_connection_limit(account_id, &agent_id, true)
                    .await
            }
        });
        Self {
            task: Some(task),
            limit_service,
            account_id,
            agent_id,
        }
    }

    /// Waits for the increment. A drop of this future before the increment finished keeps the
    /// increment pending, so the drop of `self` still takes the count back.
    pub(crate) async fn finished(&mut self) -> Result<(), LimitServiceError> {
        let Some(task) = self.task.as_mut() else {
            return Ok(());
        };
        let result = task.await;
        self.task = None;
        result.map_err(|error| {
            LimitServiceError::InternalError(anyhow::anyhow!(
                "the connection count update stopped: {error}"
            ))
        })?
    }
}

impl Drop for ConnectionCountIncrement {
    fn drop(&mut self) {
        let Some(task) = self.task.take() else {
            return;
        };
        let limit_service = self.limit_service.clone();
        let (account_id, agent_id) = (self.account_id, self.agent_id);
        tokio::spawn(async move {
            if let Ok(Ok(())) = task.await {
                decrement(limit_service, account_id, agent_id).await;
            }
        });
    }
}

async fn decrement(limit_service: Arc<dyn LimitService>, account_id: AccountId, agent_id: AgentId) {
    let result = limit_service
        .update_worker_connection_limit(account_id, &agent_id, false)
        .await;

    if let Err(error) = result {
        tracing::error!(
            account_id = %account_id,
            "Decrement active connections failed {error}",
        );
    }
}

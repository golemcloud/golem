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

//! Bounds how long the streams of a session stay open after its connection is lost.
//!
//! A session whose streams end with its connection has one client, such as a WebSocket. The worker
//! service that holds the client replaces a lost attachment within its retry deadline, and ends the
//! open streams when the client goes. When the worker service is gone itself, or the invocation
//! returns its output only after the client went, the executor ends them after the attachment
//! lease.
//!
//! The timer is a persisted scheduler action that names the lost attachment epoch. It is scheduled
//! when the attachment detaches. A crashed executor detaches nothing, so an agent that is loaded
//! schedules it for every such session that it finds.

use crate::durable_host::durable_stream::{SessionError, StreamStoreError};
use crate::services::scheduler::SchedulerService;
use crate::worker::*;
use golem_common::model::ScheduledAction;
use golem_common::model::durable_stream::{StreamRegistrationInvocation, StreamSessionKey};

/// Schedules the end of the streams of `session`, whose transport closed, when they end with its
/// connection and no later attempt took over.
pub async fn schedule_detached_connection_loss(
    scheduler: &dyn SchedulerService,
    lease: Duration,
    session: &StreamSession,
) {
    match session.lost_connection_epoch().await {
        Ok(Some(epoch)) => {
            schedule_connection_loss(scheduler, lease, session.session_key(), epoch).await
        }
        Ok(None) => {}
        // The agent schedules the loss itself when it is loaded again.
        Err(error) => {
            tracing::warn!(%error, "failed to read the attachment of a closed transport");
        }
    }
}

async fn schedule_connection_loss(
    scheduler: &dyn SchedulerService,
    lease: Duration,
    session_key: &StreamSessionKey,
    epoch: u64,
) {
    scheduler
        .schedule(
            jiff::Timestamp::now() + lease,
            ScheduledAction::EndDisconnectedSessionStreams {
                owned_agent_id: OwnedAgentId::new(
                    session_key.callee_environment_id,
                    &session_key.callee,
                ),
                target_agent_fingerprint: session_key.callee_fingerprint,
                session_key: session_key.idempotency_key,
                epoch,
            },
        )
        .await;
}

impl<Ctx: WorkerCtx> Worker<Ctx> {
    /// Schedules the end of the streams of every session whose attachment an earlier executor may
    /// have lost. An action for an attachment that is still live has no effect.
    pub async fn schedule_connection_losses_after_load(&self, status: &AgentStatusRecord) {
        for (key, session) in status.durable_stream_sessions.iter() {
            if let Some(epoch) = session.connection_epoch() {
                self.schedule_connection_loss(key, epoch).await;
            }
        }
    }

    async fn schedule_connection_loss(&self, session_key: InvocationId, epoch: u64) {
        schedule_connection_loss(
            self.deps.scheduler_service().as_ref(),
            self.deps.config().durable_stream.lease_ttl,
            &self.connection_session_key(session_key),
            epoch,
        )
        .await;
    }

    fn connection_session_key(&self, session_key: InvocationId) -> StreamSessionKey {
        StreamSessionKey {
            callee_environment_id: self.owned_agent_id.environment_id,
            callee: self.owned_agent_id.agent_id,
            callee_fingerprint: self.initial_worker_metadata.fingerprint,
            idempotency_key: session_key,
        }
    }

    /// Ends the open streams of the session as interrupted, unless another attachment replaced the
    /// one of `epoch` or a transport still holds it. This never cancels the invocation: a prepared
    /// session has started it.
    pub async fn deliver_connection_loss(
        self: &Arc<Self>,
        session_key: InvocationId,
        epoch: u64,
    ) -> Result<(), WorkerExecutorError> {
        let producer = self.durable_stream_producer().await?;
        let key = self.connection_session_key(session_key);
        let worker = self.clone();
        let queued = producer
            .run_admitted(None, 0, true, move |owner, admission| async move {
                let guard = owner.session_lock(&key).lock_owned().await;
                let Some(session) = worker.durable_stream_session_status(&session_key).await?
                else {
                    return Ok(false);
                };
                if session.connection_epoch() != Some(epoch) || owner.has_connection(&key) {
                    return Ok(false);
                }
                let Some(prepared) = worker.prepared_stream_session(&session_key).await? else {
                    return Ok(true);
                };
                let streams = StreamSession::open(
                    owner.clone(),
                    worker.oplog.clone(),
                    StreamRegistrationInvocation::Local(session_key),
                    prepared.stream_mappings.iter().cloned(),
                )
                .await?;
                streams
                    .interrupt_streams_owned(&admission, epoch, guard)
                    .await?;
                Ok::<_, ConnectionLossError>(false)
            })
            .await
            .map_err(|ConnectionLossError(error)| error)?;
        if queued {
            // The invocation waits behind another one, so its streams do not exist yet.
            self.schedule_connection_loss(session_key, epoch).await;
        }
        Ok(())
    }
}

struct ConnectionLossError(WorkerExecutorError);

impl From<StreamStoreError> for ConnectionLossError {
    fn from(error: StreamStoreError) -> Self {
        Self(error.into_worker_executor_error(WorkerExecutorError::runtime))
    }
}

impl From<SessionError> for ConnectionLossError {
    fn from(error: SessionError) -> Self {
        Self(error.into_worker_executor_error(WorkerExecutorError::runtime))
    }
}

impl From<WorkerExecutorError> for ConnectionLossError {
    fn from(error: WorkerExecutorError) -> Self {
        Self(error)
    }
}

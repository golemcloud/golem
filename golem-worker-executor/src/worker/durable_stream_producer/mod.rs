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

use crate::durable_host::durable_stream::{
    DurableStreamCommit, DurableStreamInputWake, DurableStreamStore, StreamStoreError,
};
use crate::services::activity::ActivityGate;
use futures::FutureExt;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::watch;

type LoadResult = Result<Arc<DurableStreamStore>, StreamStoreError>;
pub(super) type EphemeralArchival = watch::Sender<Option<Result<(), StreamStoreError>>>;

/// Owns initialization and replacement independently of the callers waiting for a producer.
#[derive(Default)]
pub(super) struct DurableStreamProducerSlot {
    state: Mutex<SlotState>,
    state_changed: tokio::sync::Notify,
}

#[derive(Default)]
struct SlotState {
    responses: usize,
    projections: usize,
    projection_admission_closed: bool,
    producer: Option<Arc<DurableStreamStore>>,
    loading: Option<watch::Receiver<Option<LoadResult>>>,
    failure: Option<StreamStoreError>,
    retired: bool,
    retirement: Option<watch::Receiver<Option<Result<(), StreamStoreError>>>>,
    archival: Option<watch::Receiver<Option<Result<(), StreamStoreError>>>>,
}

/// Keeps normal ephemeral archival behind the response and all of its stream readers.
/// Explicit owner retirement and executor shutdown do not wait for these leases.
pub struct EphemeralResponseLease {
    slot: Arc<DurableStreamProducerSlot>,
}

impl Drop for EphemeralResponseLease {
    fn drop(&mut self) {
        self.slot
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .responses -= 1;
        self.slot.state_changed.notify_waiters();
    }
}

/// Keeps an admitted attachment's journal authority until its projection and detach finish.
pub struct SessionProjectionLease {
    slot: Arc<DurableStreamProducerSlot>,
}

impl Drop for SessionProjectionLease {
    fn drop(&mut self) {
        self.slot
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .projections -= 1;
        self.slot.state_changed.notify_waiters();
    }
}

impl DurableStreamProducerSlot {
    pub(super) fn changed(&self) -> &tokio::sync::Notify {
        &self.state_changed
    }

    pub fn retain_projection(
        self: &Arc<Self>,
    ) -> Result<Arc<SessionProjectionLease>, StreamStoreError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.retired || state.projection_admission_closed {
            return Err(StreamStoreError::RecoveryRequired);
        }
        state.projections += 1;
        Ok(Arc::new(SessionProjectionLease { slot: self.clone() }))
    }

    pub fn close_projection_admission(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .projection_admission_closed = true;
        self.state_changed.notify_waiters();
    }

    /// Whether admitted projections are still open. After `close_projection_admission` the count
    /// only falls, so once this returns `false`, it stays `false`.
    pub fn has_open_projections(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        !state.retired && state.projections > 0
    }

    /// Closes projection admission and waits until the admitted projections end, the producer
    /// fails, or `cancelled` fires.
    pub async fn wait_for_projections(&self, cancelled: &tokio_util::sync::CancellationToken) {
        self.close_projection_admission();
        loop {
            let changed = self.state_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let producer = {
                let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                if state.retired || state.projections == 0 {
                    return;
                }
                state.producer.clone()
            };
            let wait = async {
                match producer {
                    Some(producer) => producer
                        .remote_until_retired(async {
                            changed.await;
                            Ok(())
                        })
                        .await
                        .is_ok(),
                    None => {
                        changed.await;
                        true
                    }
                }
            };
            tokio::select! {
                biased;
                _ = cancelled.cancelled() => return,
                healthy = wait => if !healthy { return; },
            }
        }
    }

    pub(super) fn retain_response(
        self: &Arc<Self>,
    ) -> Result<Arc<EphemeralResponseLease>, StreamStoreError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.retired {
            return Err(StreamStoreError::RecoveryRequired);
        }
        state.responses += 1;
        Ok(Arc::new(EphemeralResponseLease { slot: self.clone() }))
    }

    /// A missing lease means normal archival completed; the caller must resolve a new owner.
    pub(super) async fn retain_response_or_wait_for_archive(
        self: &Arc<Self>,
    ) -> Result<Option<Arc<EphemeralResponseLease>>, StreamStoreError> {
        let archival = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if !state.retired {
                state.responses += 1;
                return Ok(Some(Arc::new(EphemeralResponseLease {
                    slot: self.clone(),
                })));
            }
            state
                .archival
                .clone()
                .ok_or(StreamStoreError::RecoveryRequired)?
        };
        wait_for_result(archival).await?;
        Ok(None)
    }

    pub(super) async fn wait_for_responses_and_fence(&self) -> Option<EphemeralArchival> {
        loop {
            let changed = self.state_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                if state.retired {
                    return None;
                }
                if state.responses == 0 && state.projections == 0 {
                    // Publish the full archive join before another request can see the fence.
                    let (reply, archival) = watch::channel(None);
                    state.archival = Some(archival);
                    state.retired = true;
                    self.state_changed.notify_waiters();
                    if let Some(producer) = &state.producer {
                        producer.poison();
                    }
                    return Some(reply);
                }
            }
            changed.await;
        }
    }

    pub(super) fn is_retired(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retired
    }

    pub(super) fn fence(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.retired = true;
        if let Some(producer) = &state.producer {
            producer.poison();
        }
        self.state_changed.notify_waiters();
    }

    pub(super) fn retire(
        self: &Arc<Self>,
        commit: DurableStreamCommit,
    ) -> impl Future<Output = Result<(), StreamStoreError>> + Send + 'static {
        self.retire_with_commit(Some(commit))
    }

    /// Fences new work and drains admitted writes without flushing unrelated buffered host calls.
    /// An already-started retirement is joined, including its previously admitted final commit.
    pub(super) fn shutdown(
        self: &Arc<Self>,
    ) -> impl Future<Output = Result<(), StreamStoreError>> + Send + 'static {
        self.retire_with_commit(None)
    }

    fn retire_with_commit(
        self: &Arc<Self>,
        commit: Option<DurableStreamCommit>,
    ) -> impl Future<Output = Result<(), StreamStoreError>> + Send + 'static {
        let retirement = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.retired = true;
            self.state_changed.notify_waiters();
            if let Some(producer) = &state.producer {
                producer.poison();
            }
            if let Some(retirement) = &state.retirement {
                retirement.clone()
            } else {
                let loading = state.loading.clone();
                let slot = self.clone();
                let (reply, retirement) = watch::channel(None);
                state.retirement = Some(retirement.clone());
                tokio::spawn(async move {
                    let activity = ActivityGate::new();
                    let guard = activity.try_enter().unwrap();
                    let result = std::panic::AssertUnwindSafe(guard.scope(async {
                        if let Some(loading) = loading {
                            // A failed load still has to finish its owned metadata work.
                            let _ = wait_for_result(loading).await;
                        }
                        let producer = slot
                            .state
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .producer
                            .clone();
                        if let Some(producer) = producer {
                            producer.wait_durable_drained().await;
                        }
                        if let Some(commit) = commit {
                            commit(None).await;
                        }
                    }))
                    .catch_unwind()
                    .await
                    .map_err(|_| {
                        StreamStoreError::Oplog(
                            "durable stream producer retirement panicked".to_string(),
                        )
                    });
                    activity.close();
                    activity.wait_drained().await;
                    reply.send_replace(Some(result));
                });
                retirement
            }
        };
        wait_for_result(retirement)
    }

    pub(super) fn try_retire_quiescent(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.responses != 0 || state.projections != 0 {
            return false;
        }
        if state.retired {
            return state
                .retirement
                .as_ref()
                .is_none_or(|retirement| matches!(&*retirement.borrow(), Some(Ok(()))));
        }
        if state.loading.is_some() || state.failure.is_some() {
            return false;
        }
        if let Some(producer) = &state.producer
            && !producer.try_retire_quiescent()
        {
            return false;
        }
        state.retired = true;
        self.state_changed.notify_waiters();
        true
    }

    pub(super) fn has_history(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.producer.is_some() || state.loading.is_some() || state.failure.is_some()
    }

    /// The error of a remote request for which this slot gave no producer. The slot keeps the
    /// failure of a reload for as long as its owner lives, so a later request gets the same one
    /// even when the storage works again. The caller must not wait for that.
    pub(super) fn remote_error(
        &self,
        error: StreamStoreError,
    ) -> DurableStreamRemoteError<WorkerExecutorError> {
        let reload_failed = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .failure
            .is_some();
        match error {
            StreamStoreError::Unreadable(unreadable)
                if reload_failed && unreadable.is_transient() =>
            {
                WorkerExecutorError::runtime(unreadable.to_string()).into()
            }
            error => DurableStreamRemoteError::from_producer(error, WorkerExecutorError::runtime),
        }
    }

    pub(super) async fn get_or_load<F, Fut>(
        self: &Arc<Self>,
        commit: DurableStreamCommit,
        load: F,
    ) -> LoadResult
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = LoadResult> + Send + 'static,
    {
        let loading = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.retired {
                return Err(StreamStoreError::RecoveryRequired);
            }
            if let Some(failure) = &state.failure {
                return Err(failure.clone());
            }
            if let Some(producer) = &state.producer
                && producer.owns_current_activity()
            {
                // A reload drains this producer; a nested lookup must not wait on itself.
                return producer.ensure_healthy().map(|()| producer.clone());
            }
            if let Some(loading) = &state.loading {
                loading.clone()
            } else if let Some(producer) = &state.producer
                && producer.ensure_healthy().is_ok()
            {
                return Ok(producer.clone());
            } else {
                let previous = state.producer.clone();
                let slot = self.clone();
                let (reply, loading) = watch::channel(None);
                state.loading = Some(loading.clone());
                self.state_changed.notify_waiters();
                tokio::spawn(async move {
                    let activity = ActivityGate::new();
                    let guard = activity.try_enter().unwrap();
                    let mut result = std::panic::AssertUnwindSafe(guard.scope(async {
                        if let Some(previous) = previous {
                            previous.poison();
                            previous.wait_durable_drained().await;
                            // Complete the actor's full commit and fold, not its early receipt.
                            commit(None).await;
                        }
                        load().await
                    }))
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|_| {
                        Err(StreamStoreError::Oplog(
                            "durable stream producer loading panicked".to_string(),
                        ))
                    });
                    activity.close();
                    activity.wait_drained().await;
                    let mut state = slot.state.lock().unwrap_or_else(PoisonError::into_inner);
                    match &result {
                        Ok(producer) => {
                            if state.retired {
                                producer.poison();
                            }
                            state.producer = Some(producer.clone());
                        }
                        Err(error) if state.producer.is_some() => {
                            state.failure = Some(error.clone());
                        }
                        Err(_) => {}
                    }
                    if state.retired {
                        result = Err(StreamStoreError::RecoveryRequired);
                    }
                    state.loading = None;
                    reply.send_replace(Some(result));
                    drop(state);
                    slot.state_changed.notify_waiters();
                });
                loading
            }
        };
        wait_for_result(loading).await
    }
}

async fn wait_for_result<T: Clone>(
    mut receiver: watch::Receiver<Option<Result<T, StreamStoreError>>>,
) -> Result<T, StreamStoreError> {
    loop {
        if let Some(result) = receiver.borrow_and_update().clone() {
            return result;
        }
        receiver.changed().await.map_err(|_| {
            StreamStoreError::Oplog("durable stream producer operation stopped".to_string())
        })?;
    }
}

#[cfg(test)]
mod tests;

use crate::services::HasWorkerActivator;
use crate::services::worker_activator::ExactExistingDelivery;
use crate::worker::*;
use std::sync::atomic::AtomicBool;

impl<Ctx: WorkerCtx> Worker<Ctx> {
    pub(crate) fn notify_stream_invocation_result(&self) {
        if let Some(producer) = &self
            .durable_stream_producer
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .producer
        {
            producer.notify_session_records_changed(None);
        }
    }

    pub(crate) fn durable_stream_consumer_journal(&self) -> Arc<dyn DurableStreamConsumerJournal> {
        Arc::new(WorkerDurableStreamConsumerJournal {
            state_actor: self.state_actor.clone(),
            worker_service: self.worker_service(),
            owner: self.owned_agent_id.clone(),
            mode: self.agent_mode(),
            fingerprint: self.initial_worker_metadata.fingerprint,
        })
    }
    pub(crate) async fn durable_stream_producer(
        &self,
    ) -> Result<Arc<DurableStreamStore>, WorkerExecutorError> {
        self.load_durable_stream_producer()
            .await
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))
    }
    /// Fences an idle producer before cache eviction; admitted mutations keep the owner resident.
    pub fn try_retire_durable_stream_producer(&self) -> bool {
        self.durable_stream_producer.try_retire_quiescent()
    }
    pub(crate) fn retire_durable_stream_producer(
        &self,
    ) -> impl Future<Output = Result<(), WorkerExecutorError>> + Send + 'static {
        let retirement = self
            .durable_stream_producer
            .retire(self.durable_stream_commit());
        async move {
            retirement
                .await
                .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))
        }
    }
    pub(in crate::worker) async fn durable_stream_producer_for(
        &self,
        data: &ResolvedWorkerData<Ctx>,
    ) -> Result<Arc<DurableStreamStore>, WorkerExecutorError> {
        let commit = Self::durable_stream_commit_for(data);
        let oplog = data.oplog.clone();
        let owner = self.owned_agent_id.clone();
        let fingerprint = data.initial_worker_metadata.fingerprint;
        let capacity = self
            .deps
            .config()
            .limits
            .live_stream_event_broadcast_capacity
            .get();
        let service = self.worker_service();
        let mode = data.initial_worker_metadata.agent_mode;
        let tasks = data.tasks.clone();
        let published_horizon = Self::durable_stream_published_horizon_for(data);
        let input_wake = self.durable_stream_input_wake(fingerprint);
        data.durable_stream_producer
            .get_or_load(commit.clone(), move || async move {
                let producer = DurableStreamStore::load_indexed_with_commit(
                    oplog,
                    owner,
                    fingerprint,
                    Some(capacity),
                    commit,
                    service,
                    mode,
                )
                .await?;
                producer.set_worker_tasks(tasks);
                producer.set_published_horizon(published_horizon);
                producer.set_input_wake(input_wake);
                Ok(producer)
            })
            .await
            .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))
    }
    /// Resumes the agent after external input is appended: a consumer suspended while waiting
    /// for that input reads it on replay. At most one wake is in flight per producer.
    fn durable_stream_input_wake(&self, fingerprint: AgentFingerprint) -> DurableStreamInputWake {
        let activator = self.deps.worker_activator();
        let owner = self.owned_agent_id.clone();
        let in_flight = Arc::new(AtomicBool::new(false));
        Arc::new(move || {
            if in_flight.swap(true, Ordering::AcqRel) {
                return;
            }
            let activator = activator.clone();
            let owner = owner.clone();
            let in_flight = in_flight.clone();
            tokio::spawn(async move {
                in_flight.store(false, Ordering::Release);
                if let Err(error) = activator
                    .enqueue_exact_existing(&owner, fingerprint, ExactExistingDelivery::Resume)
                    .await
                {
                    warn!(error = %error, "Failed to resume the agent after appended stream input");
                }
            });
        })
    }
    pub(in crate::worker) fn durable_stream_commit_for(
        data: &ResolvedWorkerData<Ctx>,
    ) -> DurableStreamCommit {
        let state_actor = data.state_actor.clone();
        Arc::new(move |committed| {
            let state_actor = state_actor.clone();
            Box::pin(async move {
                // Refusals reach the producer through the receipt; publication and retirement
                // remain owned by the actor even if this producer disappears.
                let _ = if let Some(committed) = committed {
                    state_actor
                        .commit_and_update_state_notifying(
                            CommitLevel::Always,
                            state_actor::CommitReceipt::Refusable(committed),
                        )
                        .await
                } else {
                    state_actor
                        .commit_and_update_state(CommitLevel::Always)
                        .await
                };
            })
        })
    }
    /// The status task publishes a durable agent's status only after it folds a successful commit
    /// that flushed every entry through the status index. An ephemeral agent's weaker commit levels
    /// fold without reaching storage, and a detached status is not a fold of the oplog.
    pub(in crate::worker) fn durable_stream_published_horizon_for(
        data: &ResolvedWorkerData<Ctx>,
    ) -> DurableStreamPublishedHorizon {
        let durable = data.initial_worker_metadata.agent_mode == AgentMode::Durable;
        let status = data.last_known_status.clone();
        let detached = data.last_known_status_detached.clone();
        Arc::new(move || {
            (durable && !detached.load(Ordering::Acquire)).then(|| status.load().oplog_idx)
        })
    }
    pub(in crate::worker) fn durable_stream_commit(&self) -> DurableStreamCommit {
        Self::durable_stream_commit_for(self)
    }
    /// The producer for a request of another agent.
    pub(in crate::worker) async fn remote_durable_stream_producer(
        &self,
    ) -> Result<Arc<DurableStreamStore>, DurableStreamRemoteError<WorkerExecutorError>> {
        self.load_durable_stream_producer()
            .await
            .map_err(|error| self.durable_stream_producer.remote_error(error))
    }
    pub(in crate::worker) async fn load_durable_stream_producer(
        &self,
    ) -> Result<Arc<DurableStreamStore>, crate::durable_host::durable_stream::StreamStoreError>
    {
        let data: &ResolvedWorkerData<Ctx> = self;
        let commit = Self::durable_stream_commit_for(data);
        let oplog = data.oplog.clone();
        let owner = self.owned_agent_id.clone();
        let fingerprint = data.initial_worker_metadata.fingerprint;
        let capacity = self
            .deps
            .config()
            .limits
            .live_stream_event_broadcast_capacity
            .get();
        let service = self.worker_service();
        let mode = data.initial_worker_metadata.agent_mode;
        let tasks = data.tasks.clone();
        let published_horizon = Self::durable_stream_published_horizon_for(data);
        let input_wake = self.durable_stream_input_wake(fingerprint);
        data.durable_stream_producer
            .get_or_load(commit.clone(), move || async move {
                let producer = DurableStreamStore::load_indexed_with_commit(
                    oplog,
                    owner,
                    fingerprint,
                    Some(capacity),
                    commit,
                    service,
                    mode,
                )
                .await?;
                producer.set_worker_tasks(tasks);
                producer.set_published_horizon(published_horizon);
                producer.set_input_wake(input_wake);
                Ok(producer)
            })
            .await
    }
}

#[async_trait::async_trait]
#[golem_async_trait::region_simple]
impl<Ctx: WorkerCtx> DurableStreamConsumerJournal for WorkerDurableStreamConsumerJournal<Ctx> {
    #[tracing::instrument(name = "durable_stream.consumer.commit", level = "debug", skip_all)]
    async fn commit(&self) -> Result<(), SessionError> {
        self.state_actor
            .commit_and_update_state(CommitLevel::Always)
            .await
            .map_err(|refusal| SessionError::from(OplogError::from(refusal)))?;
        Ok(())
    }

    async fn committed_finished_index(
        &self,
        session: &StreamSessionKey,
    ) -> Result<Option<OplogIndex>, SessionError> {
        Ok(self
            .worker_service
            .lookup_durable_stream_control_metadata(
                &self.owner,
                self.mode,
                self.fingerprint,
                session,
            )
            .await?
            .finished_position())
    }
}

pub(in crate::worker) mod attachments;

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

use crate::services::HasAll;
use crate::services::oplog::ArchiveWait;
use crate::worker::{CreateIntent, Worker};
use crate::workerctx::WorkerCtx;
use async_trait::async_trait;
use golem_common::base_model::agent::AgentMode;
use golem_common::model::agent::{AgentConfigEntryDto, InvocationFreshnessDisposition};
use golem_common::model::caller::Caller;
use golem_common::model::component::{ComponentId, ComponentRevision};
use golem_common::model::invocation_context::InvocationContextStack;
use golem_common::model::oplog::OplogIndex;
use golem_common::model::{
    AgentFingerprint, AgentId, AgentInvocation, InvocationId, OwnedAgentId, PromiseId, Timestamp,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tracing::warn;

/// Work delivered only to the already existing scheduling incarnation.
pub enum ExactExistingDelivery {
    WakeInvocation(InvocationId),
    Resume,
    /// Starts the agent only when its status leaves work that only a start runs.
    StartPendingWork,
    CompletePromise(PromiseId),
    /// Fails the manual update that the request `update` asked for, unless the agent became idle
    /// for it by `deadline`.
    ExpireUpdateDrain {
        update: InvocationId,
        deadline: Timestamp,
        drain_timeout: Duration,
    },
}

/// Service for activating workers in the background
#[async_trait]
pub trait WorkerActivator<Ctx: WorkerCtx>: Send + Sync {
    /// Returns the fingerprint of an active in-memory worker without touching persistent storage.
    async fn active_worker_fingerprint(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Option<AgentFingerprint>;

    /// Whether `ActiveAgents` holds a constructed worker for the agent, loaded or not. One still
    /// being created does not count. Unlike [`Self::active_worker_fingerprint`] it leaves the
    /// entry's last access alone, so asking repeatedly does not keep an unloaded worker from
    /// expiring.
    async fn worker_is_cached(&self, owned_agent_id: &OwnedAgentId) -> bool;

    /// Makes sure an already existing worker is active in a background task. Returns immediately.
    ///
    /// `Ok(())` means the worker is running, was already running, or no longer exists. `Err` means
    /// it could not be activated and still needs to be: callers driving a scheduled action must not
    /// acknowledge it, or the agent stays suspended with nothing left to wake it.
    async fn activate_worker(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<(), WorkerExecutorError>;

    async fn archive_oplog(
        &self,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
        last_oplog_index: OplogIndex,
        wait: ArchiveWait,
    ) -> Result<Option<bool>, WorkerExecutorError>;

    /// Deletes a finished standalone owner if due; otherwise returns its later deadline.
    /// Missing or replaced incarnations and unfinished owners are left alone.
    async fn delete_finished_invocation(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> Result<Option<jiff::Timestamp>, WorkerExecutorError>;

    async fn expire_durable_stream_session(
        &self,
        owned_agent_id: &OwnedAgentId,
        target_agent_fingerprint: AgentFingerprint,
        public_session_id: String,
        session_key: InvocationId,
        expected_deadline_millis: u64,
    ) -> Result<(), WorkerExecutorError>;

    /// Gets or creates a worker in suspended state
    async fn get_or_create_suspended(
        &self,
        owned_agent_id: &OwnedAgentId,
        worker_env: Option<Vec<(String, String)>>,
        worker_agent_config: Vec<AgentConfigEntryDto>,
        component_revision: Option<ComponentRevision>,
        parent: Option<AgentId>,
        invocation_context: &InvocationContextStack,
        caller: Caller,
        create_intent: CreateIntent,
    ) -> Result<Arc<Worker<Ctx>>, WorkerExecutorError>;

    /// Gets or creates a worker and starts it
    async fn get_or_create_running(
        &self,
        owned_agent_id: &OwnedAgentId,
        worker_env: Option<Vec<(String, String)>>,
        worker_agent_config: Vec<AgentConfigEntryDto>,
        component_revision: Option<ComponentRevision>,
        parent: Option<AgentId>,
        invocation_context: &InvocationContextStack,
        caller: Caller,
    ) -> Result<Arc<Worker<Ctx>>, WorkerExecutorError>;

    async fn enqueue_exact_existing(
        &self,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: AgentFingerprint,
        delivery: ExactExistingDelivery,
    ) -> Result<bool, WorkerExecutorError>;

    async fn enqueue_oplog_processor(
        &self,
        owned_agent_id: &OwnedAgentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        invocation: AgentInvocation,
    ) -> Result<(), WorkerExecutorError>;
}

pub struct LazyWorkerActivator<Ctx: WorkerCtx> {
    worker_activator: Arc<Mutex<Option<Weak<dyn WorkerActivator<Ctx> + 'static>>>>,
}

impl<Ctx: WorkerCtx> LazyWorkerActivator<Ctx> {
    pub fn new() -> Self {
        Self {
            worker_activator: Arc::new(Mutex::new(None)),
        }
    }

    pub fn set(&self, worker_activator: Arc<dyn WorkerActivator<Ctx> + 'static>) {
        *self.worker_activator.lock().unwrap() = Some(Arc::downgrade(&worker_activator));
    }
}

impl<Ctx: WorkerCtx> Default for LazyWorkerActivator<Ctx> {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl<Ctx: WorkerCtx> WorkerActivator<Ctx> for LazyWorkerActivator<Ctx> {
    async fn archive_oplog(
        &self,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
        last_oplog_index: OplogIndex,
        wait: ArchiveWait,
    ) -> Result<Option<bool>, WorkerExecutorError> {
        let activator = self
            .worker_activator
            .lock()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade);
        match activator {
            Some(activator) => {
                activator
                    .archive_oplog(owned_agent_id, expected_fingerprint, last_oplog_index, wait)
                    .await
            }
            None => Err(WorkerExecutorError::runtime(
                "WorkerActivator is disabled, not archiving oplog",
            )),
        }
    }

    async fn expire_durable_stream_session(
        &self,
        owned_agent_id: &OwnedAgentId,
        target_agent_fingerprint: AgentFingerprint,
        public_session_id: String,
        session_key: InvocationId,
        expected_deadline_millis: u64,
    ) -> Result<(), WorkerExecutorError> {
        let activator = self
            .worker_activator
            .lock()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or_else(|| {
                WorkerExecutorError::runtime("WorkerActivator is disabled, not expiring session")
            })?;
        activator
            .expire_durable_stream_session(
                owned_agent_id,
                target_agent_fingerprint,
                public_session_id,
                session_key,
                expected_deadline_millis,
            )
            .await
    }

    async fn active_worker_fingerprint(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Option<AgentFingerprint> {
        let maybe_worker_activator = self
            .worker_activator
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|w| w.upgrade());
        match maybe_worker_activator {
            Some(worker_activator) => {
                worker_activator
                    .active_worker_fingerprint(owned_agent_id)
                    .await
            }
            None => None,
        }
    }

    async fn worker_is_cached(&self, owned_agent_id: &OwnedAgentId) -> bool {
        let maybe_worker_activator = self
            .worker_activator
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|w| w.upgrade());
        match maybe_worker_activator {
            Some(worker_activator) => worker_activator.worker_is_cached(owned_agent_id).await,
            None => false,
        }
    }

    async fn activate_worker(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<(), WorkerExecutorError> {
        let maybe_worker_activator = self
            .worker_activator
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|w| w.upgrade());
        match maybe_worker_activator {
            Some(worker_activator) => worker_activator.activate_worker(owned_agent_id).await,
            None => Err(WorkerExecutorError::runtime(
                "WorkerActivator is disabled, not activating instance",
            )),
        }
    }

    async fn get_or_create_suspended(
        &self,
        owned_agent_id: &OwnedAgentId,
        worker_env: Option<Vec<(String, String)>>,
        worker_agent_config: Vec<AgentConfigEntryDto>,
        component_revision: Option<ComponentRevision>,
        parent: Option<AgentId>,
        invocation_context: &InvocationContextStack,
        caller: Caller,
        create_intent: CreateIntent,
    ) -> Result<Arc<Worker<Ctx>>, WorkerExecutorError> {
        let maybe_worker_activator = self
            .worker_activator
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|w| w.upgrade());
        match maybe_worker_activator {
            Some(worker_activator) => {
                worker_activator
                    .get_or_create_suspended(
                        owned_agent_id,
                        worker_env,
                        worker_agent_config,
                        component_revision,
                        parent,
                        invocation_context,
                        caller,
                        create_intent,
                    )
                    .await
            }
            None => Err(WorkerExecutorError::runtime(
                "WorkerActivator is disabled, not creating instance",
            )),
        }
    }

    async fn get_or_create_running(
        &self,
        owned_agent_id: &OwnedAgentId,
        worker_env: Option<Vec<(String, String)>>,
        worker_agent_config: Vec<AgentConfigEntryDto>,
        component_revision: Option<ComponentRevision>,
        parent: Option<AgentId>,
        invocation_context: &InvocationContextStack,
        caller: Caller,
    ) -> Result<Arc<Worker<Ctx>>, WorkerExecutorError> {
        let maybe_worker_activator = self
            .worker_activator
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|w| w.upgrade());
        match maybe_worker_activator {
            Some(worker_activator) => {
                worker_activator
                    .get_or_create_running(
                        owned_agent_id,
                        worker_env,
                        worker_agent_config,
                        component_revision,
                        parent,
                        invocation_context,
                        caller,
                    )
                    .await
            }
            None => Err(WorkerExecutorError::runtime(
                "WorkerActivator is disabled, not creating instance",
            )),
        }
    }

    async fn delete_finished_invocation(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> Result<Option<jiff::Timestamp>, WorkerExecutorError> {
        let activator = self
            .worker_activator
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|w| w.upgrade())
            .ok_or_else(|| {
                WorkerExecutorError::runtime("WorkerActivator is disabled, not deleting invocation")
            })?;
        activator
            .delete_finished_invocation(owned_agent_id, fingerprint)
            .await
    }

    async fn enqueue_exact_existing(
        &self,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: AgentFingerprint,
        delivery: ExactExistingDelivery,
    ) -> Result<bool, WorkerExecutorError> {
        let activator = self
            .worker_activator
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|w| w.upgrade())
            .ok_or_else(|| {
                WorkerExecutorError::runtime("WorkerActivator is disabled, not invoking instance")
            })?;
        activator
            .enqueue_exact_existing(owned_agent_id, expected_fingerprint, delivery)
            .await
    }

    async fn enqueue_oplog_processor(
        &self,
        owned_agent_id: &OwnedAgentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        invocation: AgentInvocation,
    ) -> Result<(), WorkerExecutorError> {
        let activator = self
            .worker_activator
            .lock()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or_else(|| {
                WorkerExecutorError::runtime("WorkerActivator is disabled, not invoking processor")
            })?;
        activator
            .enqueue_oplog_processor(owned_agent_id, component_id, component_revision, invocation)
            .await
    }
}

#[derive(Clone)]
pub struct DefaultWorkerActivator<Ctx: WorkerCtx, Svcs: HasAll<Ctx>> {
    all: Svcs,
    ctx: PhantomData<Ctx>,
}

impl<Ctx: WorkerCtx, Svcs: HasAll<Ctx>> DefaultWorkerActivator<Ctx, Svcs> {
    pub fn new(all: Svcs) -> Self {
        Self {
            all,
            ctx: PhantomData,
        }
    }
}

#[async_trait]
#[golem_async_trait::region_simple]
impl<Ctx: WorkerCtx, Svcs: HasAll<Ctx> + Send + Sync + 'static> WorkerActivator<Ctx>
    for DefaultWorkerActivator<Ctx, Svcs>
{
    async fn archive_oplog(
        &self,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
        last_oplog_index: OplogIndex,
        wait: ArchiveWait,
    ) -> Result<Option<bool>, WorkerExecutorError> {
        match self
            .all
            .active_agents()
            .get_existing_with_fingerprint(&self.all, owned_agent_id, expected_fingerprint)
            .await
        {
            Ok(worker) => worker.archive_oplog(last_oplog_index, wait).await,
            Err(WorkerExecutorError::AgentNotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn expire_durable_stream_session(
        &self,
        owned_agent_id: &OwnedAgentId,
        target_agent_fingerprint: AgentFingerprint,
        public_session_id: String,
        session_key: InvocationId,
        expected_deadline_millis: u64,
    ) -> Result<(), WorkerExecutorError> {
        let worker = match self
            .all
            .active_agents()
            .get_existing(&self.all, owned_agent_id)
            .await
        {
            Ok(worker) => worker,
            Err(WorkerExecutorError::AgentNotFound { .. }) => {
                let publication_pending = self
                    .all
                    .oplog_service()
                    .staged_exists(
                        owned_agent_id,
                        AgentMode::Durable,
                        target_agent_fingerprint.0,
                    )
                    .await
                    .map_err(WorkerExecutorError::runtime)?;
                if publication_pending {
                    return Err(WorkerExecutorError::runtime(
                        "durable stream target publication is still in progress",
                    ));
                }
                match self
                    .all
                    .active_agents()
                    .get_existing(&self.all, owned_agent_id)
                    .await
                {
                    Ok(worker) => worker,
                    Err(WorkerExecutorError::AgentNotFound { .. }) => {
                        if self
                            .all
                            .oplog_service()
                            .exists(owned_agent_id, AgentMode::Durable)
                            .await?
                        {
                            return Err(WorkerExecutorError::runtime(
                                "durable stream target was published during activation",
                            ));
                        }
                        return Ok(());
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        if worker.get_initial_worker_metadata().fingerprint != target_agent_fingerprint {
            return Ok(());
        }
        worker
            .deliver_stream_session_expiry(public_session_id, session_key, expected_deadline_millis)
            .await
    }

    async fn active_worker_fingerprint(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Option<AgentFingerprint> {
        self.all
            .active_agents()
            .try_get(owned_agent_id)
            .await
            .map(|worker| worker.get_initial_worker_metadata().fingerprint)
    }

    async fn worker_is_cached(&self, owned_agent_id: &OwnedAgentId) -> bool {
        self.all
            .active_agents()
            .contains_cached_agent(owned_agent_id)
            .await
    }

    async fn activate_worker(
        &self,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<(), WorkerExecutorError> {
        if self
            .active_worker_fingerprint(owned_agent_id)
            .await
            .is_some()
        {
            return Ok(());
        }

        // A metadata read that *failed* is not evidence that the worker is gone, so it propagates:
        // only the two outcomes below are conclusive.
        match self.all.worker_service().get(owned_agent_id).await? {
            Some(metadata) => {
                match Worker::get_existing_running_with_fingerprint(
                    &self.all,
                    owned_agent_id,
                    metadata.initial_worker_metadata.fingerprint,
                )
                .await
                {
                    Ok(_) | Err(WorkerExecutorError::AgentNotFound { .. }) => Ok(()),
                    Err(error) => Err(error),
                }
            }
            // No oplog: the worker was deleted. There is nothing to activate and no retry that
            // could bring it back, so this is a success rather than a failure to report upwards.
            None => {
                warn!("WorkerActivator::activate_worker: worker not found");
                Ok(())
            }
        }
    }

    async fn get_or_create_suspended(
        &self,
        owned_agent_id: &OwnedAgentId,
        worker_env: Option<Vec<(String, String)>>,
        worker_agent_config: Vec<AgentConfigEntryDto>,
        component_revision: Option<ComponentRevision>,
        parent: Option<AgentId>,
        invocation_context: &InvocationContextStack,
        caller: Caller,
        create_intent: CreateIntent,
    ) -> Result<Arc<Worker<Ctx>>, WorkerExecutorError> {
        Worker::get_or_create_suspended_with_freshness(
            &self.all,
            owned_agent_id,
            worker_env,
            worker_agent_config,
            component_revision,
            parent,
            invocation_context,
            caller,
            InvocationFreshnessDisposition::MayExist,
            create_intent,
        )
        .await
    }

    async fn get_or_create_running(
        &self,
        owned_agent_id: &OwnedAgentId,
        worker_env: Option<Vec<(String, String)>>,
        worker_agent_config: Vec<AgentConfigEntryDto>,
        component_revision: Option<ComponentRevision>,
        parent: Option<AgentId>,
        invocation_context: &InvocationContextStack,
        caller: Caller,
    ) -> Result<Arc<Worker<Ctx>>, WorkerExecutorError> {
        Worker::get_or_create_running(
            &self.all,
            owned_agent_id,
            worker_env,
            worker_agent_config,
            component_revision,
            parent,
            invocation_context,
            caller,
        )
        .await
    }

    async fn delete_finished_invocation(
        &self,
        owned_agent_id: &OwnedAgentId,
        fingerprint: AgentFingerprint,
    ) -> Result<Option<jiff::Timestamp>, WorkerExecutorError> {
        let worker = match self
            .all
            .active_agents()
            .get_existing_with_fingerprint(&self.all, owned_agent_id, Some(fingerprint))
            .await
        {
            Ok(worker) => worker,
            Err(WorkerExecutorError::AgentNotFound { .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some(deadline) = worker.finished_invocation_deadline().await? else {
            return Ok(None);
        };
        if deadline > jiff::Timestamp::now() {
            return Ok(Some(deadline));
        }
        match Worker::<Ctx>::delete(&self.all, owned_agent_id, fingerprint).await {
            Ok(()) | Err(WorkerExecutorError::AgentNotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn enqueue_exact_existing(
        &self,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: AgentFingerprint,
        delivery: ExactExistingDelivery,
    ) -> Result<bool, WorkerExecutorError> {
        let worker = match self
            .all
            .active_agents()
            .get_existing_with_fingerprint(&self.all, owned_agent_id, Some(expected_fingerprint))
            .await
        {
            Ok(worker) => worker,
            Err(WorkerExecutorError::AgentNotFound { .. }) => return Ok(false),
            Err(error) => return Err(error),
        };
        match delivery {
            ExactExistingDelivery::WakeInvocation(key) => {
                // A stopped actor or a detached projection that still cannot be repaired
                // cannot prove that the scheduled work is no longer pending.
                let status = worker.try_get_repaired_status().await?;
                let now = golem_common::model::Timestamp::now_utc();
                let pending = status.pending_invocations.iter().find(|pending| {
                    pending.has_idempotency_key(&key) && pending.not_before.is_some()
                });
                let Some(pending) = pending else {
                    return Ok(false);
                };
                if !pending.is_due(now) {
                    return Err(WorkerExecutorError::runtime(
                        "scheduled invocation wake arrived before its committed deadline",
                    ));
                }
                // The recovery index follows status changes, and this entry was not yet due at
                // the last one. The wake is acknowledged once the start begins, so the index must
                // hold the target first: otherwise a crash before the invocation starts loses it.
                self.all
                    .worker_service()
                    .set_assignment_tracking(owned_agent_id, expected_fingerprint, &status)
                    .await
                    .map_err(WorkerExecutorError::runtime)?;
            }
            ExactExistingDelivery::Resume => {}
            ExactExistingDelivery::StartPendingWork => {
                Worker::start_for_pending_work(worker).await?;
                return Ok(true);
            }
            ExactExistingDelivery::ExpireUpdateDrain {
                update,
                deadline,
                drain_timeout,
            } => {
                worker
                    .expire_update_drain(update, deadline, drain_timeout)
                    .await?;
                return Ok(true);
            }
            ExactExistingDelivery::CompletePromise(promise_id) => {
                let oplog_service = self.all.oplog_service();
                let lifecycle = oplog_service.lock_lifecycle(&owned_agent_id.agent_id).await;
                let identity = self
                    .all
                    .worker_service()
                    .resolve_agent_identity(owned_agent_id)
                    .await?;
                if !identity.is_some_and(|identity| identity.fingerprint == expected_fingerprint) {
                    return Ok(false);
                }
                self.all
                    .promise_service()
                    .complete_without_wakeup(owned_agent_id.environment_id, promise_id, vec![])
                    .await?;
                drop(lifecycle);
            }
        }
        Worker::start_if_needed(worker).await?;
        Ok(true)
    }

    async fn enqueue_oplog_processor(
        &self,
        owned_agent_id: &OwnedAgentId,
        component_id: ComponentId,
        component_revision: ComponentRevision,
        invocation: AgentInvocation,
    ) -> Result<(), WorkerExecutorError> {
        Worker::enqueue_oplog_processor(
            &self.all,
            owned_agent_id,
            component_id,
            component_revision,
            invocation,
        )
        .await
    }
}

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

use golem_common::model::caller::Caller;
use uuid::Uuid;

use golem_common::model::IdempotencyKey;
use golem_common::model::InvocationId;

use crate::services::active_agents::existing::ExistingWorkerReadiness;
use crate::services::oplog::{OpenContext, OplogOpenPurpose, OplogReadAttempt, SealService};
use crate::services::worker::WorkerMetadataReadAuthority;
use crate::worker::state_actor::{InvocationAppendOutcome, StoredAppend};
use crate::worker::*;

pub enum ExistingWorkerAcquisitionError {
    RetiredForSeal,
    Executor(WorkerExecutorError),
}

#[derive(Clone)]
pub struct AcquisitionAdmission {
    pub mode: Option<AgentMode>,
    pub freshness_key: Option<IdempotencyKey>,
    pub after_freshness: Result<(), WorkerExecutorError>,
    pub check_health: bool,
    pub observe_failed: bool,
}

impl AcquisitionAdmission {
    pub fn for_mode(mode: Option<AgentMode>) -> Self {
        Self {
            mode,
            freshness_key: None,
            after_freshness: Ok(()),
            check_health: false,
            observe_failed: false,
        }
    }
}

#[derive(Clone, Debug)]
pub enum ConstructionError {
    RequestRejected(WorkerExecutorError),
    Failed(WorkerExecutorError),
}

impl ConstructionError {
    fn error(&self) -> &WorkerExecutorError {
        match self {
            Self::RequestRejected(error) | Self::Failed(error) => error,
        }
    }
}

impl From<WorkerExecutorError> for ConstructionError {
    fn from(error: WorkerExecutorError) -> Self {
        Self::Failed(error)
    }
}

impl From<ConstructionError> for WorkerExecutorError {
    fn from(error: ConstructionError) -> Self {
        match error {
            ConstructionError::RequestRejected(error) | ConstructionError::Failed(error) => error,
        }
    }
}

impl From<OplogError> for ConstructionError {
    fn from(error: OplogError) -> Self {
        Self::Failed(error.into())
    }
}

struct AcquisitionRetries {
    remaining: u32,
    frozen_failure: Option<(Uuid, ConstructionError)>,
}

impl AcquisitionRetries {
    fn new(max_attempts: u32) -> Self {
        Self {
            remaining: max_attempts.max(1),
            frozen_failure: None,
        }
    }

    fn begin_attempt(&mut self, context: &mut OpenContext) -> Result<(), ConstructionError> {
        if self.remaining == 0 {
            return Err(OplogError::Unavailable(
                "Oplog authority changed repeatedly during acquisition".into(),
            )
            .into());
        }
        self.remaining -= 1;
        *context = OpenContext::new(context.purpose);
        Ok(())
    }

    fn confirmed_failure(&mut self, attempt: &OplogReadAttempt) -> Option<ConstructionError> {
        if attempt.is_selected()
            && let Some((nonce, error)) = self.frozen_failure.take()
            && attempt
                .record()
                .is_some_and(|record| record.writer_nonce == nonce)
        {
            Some(error)
        } else {
            None
        }
    }

    async fn should_retry(
        &mut self,
        seal: Option<&Arc<SealService>>,
        attempt: Option<&Arc<OplogReadAttempt>>,
        id: &OwnedAgentId,
        error: Option<&ConstructionError>,
    ) -> Result<bool, WorkerExecutorError> {
        if error.is_some_and(|error| OplogReadAttempt::is_invalidated_error(error.error())) {
            if let Some(pin) = attempt.and_then(|attempt| attempt.reusable()) {
                pin.retire();
            }
            return Ok(true);
        }
        if let (Some(seal), Some(attempt)) = (seal, attempt) {
            if attempt.observation().first().is_none() {
                return Ok(false);
            }
            if !seal.validate_read_attempt(id, attempt).await? {
                if let Some(pin) = attempt.reusable() {
                    pin.retire();
                }
                return Ok(true);
            }
            if let Some(error @ ConstructionError::Failed(_)) = error
                && let Some(record) = attempt.record()
            {
                self.frozen_failure = Some((record.writer_nonce, error.clone()));
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CreateDecision {
    Created,
    Joined,
    IdempotentRetry,
    AlreadyExists,
    IdempotencyKeyConflict,
}

pub(super) struct CreateIdentity<'a> {
    pub request: &'a CreateRequest,
    pub canonical_key: Option<&'a str>,
    /// The canonical constructor parameter text. An agent without a key gets its ID from the
    /// request alone, so a retry with other parameters must not reach it.
    pub constructor_parameters: Option<&'a str>,
    pub env: &'a [(String, String)],
    pub config: &'a [AgentConfigEntryDto],
}

pub(super) fn decide_create(
    stored: Option<CreateIdentity<'_>>,
    incoming: CreateIdentity<'_>,
    exclusive: bool,
) -> CreateDecision {
    let Some(stored) = stored else {
        return CreateDecision::Created;
    };
    if !exclusive {
        return CreateDecision::Joined;
    }
    let Some(key) = incoming.request.idempotency_key.as_ref() else {
        return CreateDecision::AlreadyExists;
    };
    if stored.request.idempotency_key.as_ref() != Some(key) {
        return CreateDecision::AlreadyExists;
    }

    let env = |entries: &[(String, String)]| entries.iter().cloned().collect::<HashMap<_, _>>();
    let config = |entries: &[AgentConfigEntryDto]| {
        entries
            .iter()
            .map(|entry| (entry.path.clone(), entry.value.clone()))
            .collect::<HashMap<_, _>>()
    };
    if stored.request.kind == incoming.request.kind
        && stored.request.caller == incoming.request.caller
        && stored.canonical_key == incoming.canonical_key
        && stored.constructor_parameters == incoming.constructor_parameters
        && env(stored.env) == env(incoming.env)
        && config(stored.config) == config(incoming.config)
    {
        CreateDecision::IdempotentRetry
    } else {
        CreateDecision::IdempotencyKeyConflict
    }
}

pub struct ConstructedWorker<Ctx: WorkerCtx> {
    data: ResolvedWorkerData<Ctx>,
    reconstructed_ephemeral: bool,
    newly_created: bool,
}

impl<Ctx: WorkerCtx> Worker<Ctx> {
    pub async fn ensure_not_failed<T: HasAll<Ctx> + Send + Sync>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        status: &AgentStatusRecord,
    ) -> Result<(), WorkerExecutorError> {
        Self::ensure_not_failed_with_reader(deps, owned_agent_id, agent_mode, status, None).await
    }

    pub async fn ensure_not_failed_with_reader<T: HasAll<Ctx> + Send + Sync>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        status: &AgentStatusRecord,
        reader: Option<crate::services::oplog::OplogReadContext<'_>>,
    ) -> Result<(), WorkerExecutorError> {
        match &status.status {
            AgentStatus::Failed => {
                // An unreadable history gives its read error, not a prior failure.
                let error_and_retry_count = Ctx::get_last_error_and_retry_count(
                    deps,
                    owned_agent_id,
                    agent_mode,
                    status,
                    reader,
                )
                .await?;
                if let Some(last_error) = error_and_retry_count {
                    if status.last_error_kind == Some(OplogErrorKind::Recovery) {
                        Err(WorkerExecutorError::failed_to_resume_worker(
                            owned_agent_id.agent_id,
                            WorkerExecutorError::runtime(
                                last_error.error.to_string(&last_error.stderr),
                            ),
                        ))
                    } else {
                        Err(WorkerExecutorError::PreviousInvocationFailed {
                            error: last_error.error,
                            stderr: last_error.stderr,
                        })
                    }
                } else {
                    Err(WorkerExecutorError::runtime(
                        "Previous invocation failed, but failed to get error details",
                    ))
                }
            }
            AgentStatus::Exited => Err(WorkerExecutorError::PreviousInvocationExited),
            _ => Ok(()),
        }
    }
    pub async fn find_durable_stream_worker<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<
        Option<(Arc<Self>, Option<Arc<EphemeralResponseLease>>)>,
        DurableStreamRemoteError<WorkerExecutorError>,
    >
    where
        T: HasAll<Ctx> + Clone + Send + Sync + 'static,
    {
        loop {
            let worker = match Self::get_exact_existing_suspended(deps, owned_agent_id).await {
                Ok(worker) => worker,
                Err(WorkerExecutorError::AgentNotFound { .. }) => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            if worker.agent_mode() != AgentMode::Ephemeral {
                return Ok(Some((worker, None)));
            }
            match worker
                .durable_stream_producer
                .retain_response_or_wait_for_archive()
                .await
                .map_err(|error| {
                    DurableStreamRemoteError::from_producer(error, WorkerExecutorError::runtime)
                })? {
                Some(lease) => return Ok(Some((worker, Some(lease)))),
                None => continue,
            }
        }
    }
    /// Gets or creates a worker, but does not start it
    pub async fn get_or_create_suspended<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        worker_env: Option<Vec<(String, String)>>,
        worker_agent_config: Vec<AgentConfigEntryDto>,
        component_revision: Option<ComponentRevision>,
        parent: Option<AgentId>,
        invocation_context_stack: &InvocationContextStack,
        caller: Caller,
    ) -> Result<Arc<Self>, WorkerExecutorError>
    where
        T: HasAll<Ctx> + Clone + Send + Sync + 'static,
    {
        Self::get_or_create_suspended_with_freshness(
            deps,
            owned_agent_id,
            worker_env,
            worker_agent_config,
            component_revision,
            parent,
            invocation_context_stack,
            caller,
            InvocationFreshnessDisposition::MayExist,
            CreateIntent::Existing,
            None,
        )
        .await
    }
    pub async fn get_or_create_suspended_with_freshness<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        worker_env: Option<Vec<(String, String)>>,
        worker_agent_config: Vec<AgentConfigEntryDto>,
        component_revision: Option<ComponentRevision>,
        parent: Option<AgentId>,
        invocation_context_stack: &InvocationContextStack,
        caller: Caller,
        freshness_disposition: InvocationFreshnessDisposition,
        create_intent: CreateIntent,
        agent_mode: Option<AgentMode>,
    ) -> Result<Arc<Self>, WorkerExecutorError>
    where
        T: HasAll<Ctx> + Clone + Send + Sync + 'static,
    {
        deps.active_agents()
            .get_or_add_with_freshness(
                deps,
                owned_agent_id,
                worker_env,
                Ok(worker_agent_config),
                component_revision,
                parent,
                invocation_context_stack,
                Ok(caller),
                freshness_disposition,
                create_intent,
                Some(AcquisitionAdmission::for_mode(agent_mode)),
            )
            .await
    }
    /// Resolves an already-created owner. Unlike ordinary invocation ingress, this path cannot
    /// create or recreate an owner and is therefore suitable for authority carrying an expected
    /// owner fingerprint.
    pub async fn get_exact_existing_suspended<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<Arc<Self>, WorkerExecutorError>
    where
        T: HasAll<Ctx> + Clone + Send + Sync + 'static,
    {
        deps.active_agents()
            .get_existing(deps, owned_agent_id)
            .await
    }
    /// Pins an existing owner's response metadata without allowing owner creation. With an
    /// expected fingerprint, only that incarnation is pinned: a missing owner or another
    /// incarnation is `AgentNotFound`, and one that a deletion retires gets the deletion's answer.
    pub(crate) async fn get_exact_existing_suspended_for_response<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
    ) -> Result<(Arc<Self>, Option<Arc<EphemeralResponseLease>>), WorkerExecutorError>
    where
        T: HasAll<Ctx> + Clone + Send + Sync + 'static,
    {
        loop {
            let worker = deps
                .active_agents()
                .get_existing_with_fingerprint(deps, owned_agent_id, expected_fingerprint)
                .await?;
            // The deleting generation stays cached until its deletion ends, with its runtime
            // stopped, so it is refused here rather than by whichever step reads it next.
            if expected_fingerprint.is_some()
                && let Some(refusal) = worker.pinned_deletion_refusal().await
            {
                return Err(refusal);
            }
            if worker.agent_mode() != AgentMode::Ephemeral {
                return Ok((worker, None));
            }
            if let Some(lease) = worker
                .durable_stream_producer
                .retain_response_or_wait_for_archive()
                .await
                .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?
            {
                return Ok((worker, Some(lease)));
            }
        }
    }
    /// Pins response metadata before normal ephemeral archival, or joins archival and reloads.
    pub async fn get_or_create_suspended_for_response<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        worker_env: Option<Vec<(String, String)>>,
        worker_agent_config: Result<Vec<AgentConfigEntryDto>, WorkerExecutorError>,
        component_revision: Option<ComponentRevision>,
        parent: Option<AgentId>,
        invocation_context_stack: &InvocationContextStack,
        caller: Result<Caller, WorkerExecutorError>,
        mut freshness_disposition: InvocationFreshnessDisposition,
        create_intent: CreateIntent,
        admission: Option<AcquisitionAdmission>,
    ) -> Result<(Arc<Self>, Option<Arc<EphemeralResponseLease>>), WorkerExecutorError>
    where
        T: HasAll<Ctx> + Clone + Send + Sync + 'static,
    {
        loop {
            let worker = deps
                .active_agents()
                .get_or_add_with_freshness(
                    deps,
                    owned_agent_id,
                    worker_env.clone(),
                    worker_agent_config.clone(),
                    component_revision,
                    parent,
                    invocation_context_stack,
                    caller.clone(),
                    freshness_disposition,
                    create_intent.clone(),
                    admission.clone(),
                )
                .await?;
            if worker.agent_mode() != AgentMode::Ephemeral {
                return Ok((worker, None));
            }
            if let Some(lease) = worker
                .durable_stream_producer
                .retain_response_or_wait_for_archive()
                .await
                .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?
            {
                return Ok((worker, Some(lease)));
            }
            freshness_disposition = InvocationFreshnessDisposition::MayExist;
        }
    }
    /// Gets or creates a worker and makes sure it is running
    pub async fn get_or_create_running<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        worker_env: Option<Vec<(String, String)>>,
        worker_agent_config: Vec<AgentConfigEntryDto>,
        component_revision: Option<ComponentRevision>,
        parent: Option<AgentId>,
        invocation_context_stack: &InvocationContextStack,
        caller: Caller,
    ) -> Result<Arc<Self>, WorkerExecutorError>
    where
        T: HasAll<Ctx> + Send + Sync + Clone + 'static,
    {
        Self::get_or_create_running_with_freshness(
            deps,
            owned_agent_id,
            worker_env,
            worker_agent_config,
            component_revision,
            parent,
            invocation_context_stack,
            caller,
            InvocationFreshnessDisposition::MayExist,
        )
        .await
    }
    /// Loads and starts only the incarnation selected by assignment recovery.
    pub async fn get_existing_running_with_fingerprint<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: AgentFingerprint,
    ) -> Result<Arc<Self>, WorkerExecutorError>
    where
        T: HasAll<Ctx> + Send + Sync + Clone + 'static,
    {
        let worker = deps
            .active_agents()
            .get_existing_with_fingerprint(deps, owned_agent_id, Some(expected_fingerprint))
            .await?;

        let lifecycle = deps
            .oplog_service()
            .lock_lifecycle(&owned_agent_id.agent_id)
            .await;
        lifecycle.assert_agent(&owned_agent_id.agent_id);

        let current = deps
            .worker_service()
            .resolve_agent_identity(owned_agent_id)
            .await?;
        if current.is_none_or(|identity| identity.fingerprint != expected_fingerprint) {
            return Err(WorkerExecutorError::AgentNotFound {
                agent_id: owned_agent_id.agent_id,
            });
        }

        Self::start_if_needed(worker.clone()).await?;
        drop(lifecycle);
        Ok(worker)
    }
    pub async fn get_or_create_running_with_freshness<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        worker_env: Option<Vec<(String, String)>>,
        worker_agent_config: Vec<AgentConfigEntryDto>,
        component_revision: Option<ComponentRevision>,
        parent: Option<AgentId>,
        invocation_context_stack: &InvocationContextStack,
        caller: Caller,
        freshness_disposition: InvocationFreshnessDisposition,
    ) -> Result<Arc<Self>, WorkerExecutorError>
    where
        T: HasAll<Ctx> + Send + Sync + Clone + 'static,
    {
        let worker = Self::get_or_create_suspended_with_freshness(
            deps,
            owned_agent_id,
            worker_env,
            worker_agent_config,
            component_revision,
            parent,
            invocation_context_stack,
            caller,
            freshness_disposition,
            CreateIntent::Existing,
            None,
        )
        .await?;
        Self::start_if_needed(worker.clone()).await?;
        Ok(worker)
    }
    /// `new_owner` is the owner that the request creates when the agent is missing. A request
    /// without one reaches only an existing agent, so it cannot be KnownFresh.
    pub async fn validate_invocation_freshness<T: HasComponentService + HasWorkerService + Sync>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        idempotency_key: &IdempotencyKey,
        freshness_disposition: InvocationFreshnessDisposition,
        new_owner: Option<&NewOwner>,
    ) -> Result<(), WorkerExecutorError> {
        let metadata = if freshness_disposition == InvocationFreshnessDisposition::MayExist {
            deps.worker_service().get(owned_agent_id).await?
        } else {
            None
        };
        Self::validate_freshness_from_metadata(
            deps,
            owned_agent_id,
            idempotency_key,
            freshness_disposition,
            new_owner,
            metadata
                .as_ref()
                .map(|metadata| &metadata.initial_worker_metadata),
        )
        .await
    }

    pub async fn validate_freshness_from_metadata<T: HasComponentService + Sync>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        idempotency_key: &IdempotencyKey,
        freshness_disposition: InvocationFreshnessDisposition,
        new_owner: Option<&NewOwner>,
        metadata: Option<&AgentMetadata>,
    ) -> Result<(), WorkerExecutorError> {
        if freshness_disposition == InvocationFreshnessDisposition::MayExist
            && let Some(metadata) = metadata
        {
            if metadata.agent_type_name.is_none() {
                return Ok(());
            }
            if metadata.agent_mode == AgentMode::Ephemeral {
                crate::metrics::ephemeral::record_invocation_attempt(freshness_disposition);
            }
            return validate_resolved_invocation_identity(
                metadata.agent_mode,
                owned_agent_id.environment_id,
                &owned_agent_id.agent_id,
                metadata.canonical_key.is_some(),
                idempotency_key,
                freshness_disposition,
            );
        }
        let Some((owner, constructor)) =
            new_owner.and_then(|owner| owner.constructor.as_ref().map(|c| (owner, c)))
        else {
            if freshness_disposition == InvocationFreshnessDisposition::MayExist {
                return Ok(());
            }
            crate::metrics::ephemeral::record_known_fresh_validation_failure();
            return Err(WorkerExecutorError::invalid_request(
                "KnownFresh requires the constructor of the ephemeral agent",
            ));
        };
        let component = deps
            .component_service()
            .get_metadata(owner.component_id, None)
            .await?;
        let Some(agent_type) = component
            .metadata
            .find_agent_type_by_name_ref(&constructor.agent_type)
        else {
            if freshness_disposition == InvocationFreshnessDisposition::MayExist {
                return Ok(());
            }
            crate::metrics::ephemeral::record_known_fresh_validation_failure();
            return Err(WorkerExecutorError::invalid_request(
                "KnownFresh can only be used for an ephemeral agent invocation",
            ));
        };

        let agent_mode = agent_type.mode;

        if agent_mode == AgentMode::Ephemeral {
            crate::metrics::ephemeral::record_invocation_attempt(freshness_disposition);
        }
        let result = validate_resolved_invocation_identity(
            agent_mode,
            owned_agent_id.environment_id,
            &owned_agent_id.agent_id,
            owner.keyed,
            idempotency_key,
            freshness_disposition,
        );
        if freshness_disposition == InvocationFreshnessDisposition::KnownFresh && result.is_err() {
            crate::metrics::ephemeral::record_known_fresh_validation_failure();
        }
        result
    }
    pub async fn get_latest_metadata<T: HasAll<Ctx>>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<Option<AgentMetadata>, WorkerExecutorError> {
        Ok(
            Self::get_latest_metadata_with_authority(deps, owned_agent_id)
                .await?
                .map(|(metadata, _)| metadata),
        )
    }

    pub(crate) async fn get_latest_metadata_with_authority<T: HasAll<Ctx>>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<Option<(AgentMetadata, WorkerMetadataReadAuthority)>, WorkerExecutorError> {
        let _retired_lifecycle =
            if let Some(worker) = deps.active_agents().try_get(owned_agent_id).await {
                if worker
                    .deletion_stage_completed(WorkerDeletionStage::DurableStateRemoved)
                    .await
                {
                    return Ok(None);
                }
                if let Some(status) = worker.state_actor.observe_repaired_status().await? {
                    let mut metadata = worker.get_initial_worker_metadata();
                    metadata.last_known_status = status.as_ref().clone();
                    return Ok(Some((
                        metadata,
                        WorkerMetadataReadAuthority::Opened(worker.oplog()),
                    )));
                }

                // A failed deletion can leave a cached worker whose actors have already stopped.
                // Serialize with retirement/removal before reconstructing from persisted history.
                let lifecycle = deps
                    .oplog_service()
                    .lock_lifecycle(&owned_agent_id.agent_id)
                    .await;
                let oplog = worker.oplog();
                if !oplog.is_retired() {
                    return Err(WorkerExecutorError::runtime(
                        "Worker status actor is unavailable",
                    ));
                }
                // Close errors are retained by the deletion attempt. Completion still proves that
                // the writer has drained; metadata reconstruction reports its own storage errors.
                let _ = oplog.closed().await;
                Some(lifecycle)
            } else {
                None
            };
        let seal = deps
            .oplog_service()
            .seal_service()
            .filter(|seal| seal.enabled());
        for _ in 0..deps.config().indexed_storage_retry.max_attempts.max(1) {
            let receipt = crate::services::oplog::OplogReadReceipt::default();
            let Some(GetWorkerMetadataResult {
                mut initial_worker_metadata,
                last_known_status,
            }) = deps
                .worker_service()
                .get_with_authority(owned_agent_id, None, Some(&receipt))
                .await?
            else {
                return Ok(None);
            };
            let agent_mode = initial_worker_metadata.agent_mode;
            let status = if let Some(attempt) = receipt.attempt() {
                crate::worker::status::calculate_last_known_status_with_checkpoint_attempt(
                    deps,
                    owned_agent_id,
                    initial_worker_metadata.fingerprint,
                    agent_mode,
                    last_known_status,
                    attempt,
                )
                .await
            } else {
                calculate_last_known_status_with_checkpoint(
                    deps,
                    owned_agent_id,
                    initial_worker_metadata.fingerprint,
                    agent_mode,
                    last_known_status,
                )
                .await
            };
            // Dependent reads can invalidate an earlier metadata selection, including a read
            // that reports absence or fails against a frozen source that has since moved.
            if let (Some(seal), Some(attempt)) = (&seal, receipt.attempt())
                && !seal.validate_read_attempt(owned_agent_id, attempt).await?
            {
                continue;
            }
            let Some(last_known_status) = status.map_err(WorkerExecutorError::from)? else {
                return Ok(None);
            };
            initial_worker_metadata.last_known_status = last_known_status;
            return Ok(Some((
                initial_worker_metadata,
                WorkerMetadataReadAuthority::Automatic(receipt),
            )));
        }
        Err(WorkerExecutorError::OplogUnavailable {
            details: format!(
                "Oplog authority changed repeatedly while reading metadata for {owned_agent_id}"
            ),
        })
    }
    pub(crate) fn unresolved<T: HasAll<Ctx>>(
        deps: &T,
        card_interest_index: Arc<CardInterestIndex>,
        owned_agent_id: OwnedAgentId,
    ) -> Arc<Self> {
        Arc::new(Self {
            owned_agent_id,
            deps: All::from_other(deps),
            card_interest_index,
            instance: Arc::new(Mutex::new(WorkerLifecycle::unresolved())),
            unload_cleanup: StdMutex::new(None),
            resolved: OnceCell::new(),
            unpublished_create: AtomicBool::new(false),
        })
    }
    /// Joins final cleanup after the caller has fenced and stopped the runtime. Unlike the
    /// bounded unload notification, success proves the owned filesystem deletion was verified.
    /// Must be called without lifecycle, cache, or metadata locks held.
    pub async fn wait_for_unload_cleanup(&self) -> Result<(), WorkerExecutorError> {
        let instance = self.instance.lock().await;
        let cleanup = self.unload_cleanup.lock().unwrap().clone();
        let missing_cleanup_error = if instance.runtime_active() {
            Some(WorkerExecutorError::runtime(
                "worker runtime has not stopped before cleanup wait",
            ))
        } else {
            instance
                .cleanup_failure()
                .filter(|_| cleanup.is_none())
                .cloned()
        };
        drop(instance);
        if let Some(error) = missing_cleanup_error {
            return Err(error);
        }
        match cleanup {
            Some(cleanup) => cleanup.wait().await,
            None => Ok(()),
        }
    }
    pub async fn ensure_created(
        self: &Arc<Self>,
        worker_env: Option<Vec<(String, String)>>,
        worker_agent_config: Result<Vec<AgentConfigEntryDto>, WorkerExecutorError>,
        component_revision: Option<ComponentRevision>,
        parent: Option<AgentId>,
        invocation_context_stack: InvocationContextStack,
        caller: Result<Caller, WorkerExecutorError>,
        freshness_disposition: InvocationFreshnessDisposition,
        creation_mode: WorkerCreationMode,
        create_intent: CreateIntent,
        admission: Option<AcquisitionAdmission>,
    ) -> Result<(), WorkerExecutorError> {
        loop {
            let build = {
                let worker = self.clone();
                let create_intent = create_intent.clone();
                let worker_env = worker_env.clone();
                let worker_agent_config = worker_agent_config.clone();
                let invocation_context_stack = invocation_context_stack.clone();
                let caller = caller.clone();
                let admission = admission.clone();
                async move {
                    let start = std::time::Instant::now();
                    let mut lifecycle = worker
                        .deps
                        .oplog_service()
                        .lock_lifecycle(&worker.owned_agent_id.agent_id)
                        .await;
                    let mut context = OpenContext::default();
                    let freshness_disposition = if worker.unpublished_create.load(Ordering::Acquire)
                    {
                        // A failed attempt committed Create. Even a KnownFresh request must reload
                        // that incarnation rather than create another one.
                        InvocationFreshnessDisposition::MayExist
                    } else {
                        freshness_disposition
                    };
                    let mut retries =
                        AcquisitionRetries::new(worker.config().indexed_storage_retry.max_attempts);
                    let metadata = loop {
                        if let Err(error) = retries.begin_attempt(&mut context) {
                            break Err(error);
                        }
                        let metadata = Self::get_or_create_worker_metadata(
                            &worker.deps,
                            &mut lifecycle,
                            &mut context,
                            &worker.owned_agent_id,
                            component_revision,
                            worker_env.clone(),
                            worker_agent_config.clone(),
                            parent,
                            &caller,
                            &invocation_context_stack,
                            freshness_disposition,
                            creation_mode,
                            &create_intent,
                            admission.as_ref(),
                        )
                        .await;
                        if metadata.is_err()
                            && let Some(attempt) = &context.attempt
                            && let Some(claim) = attempt.take_claim().await
                            && let Some(seal) = worker.deps.oplog_service().seal_service()
                        {
                            seal.remove_inserted_claim(&worker.owned_agent_id, claim)
                                .await?;
                        }
                        if let Err(error) = &metadata
                            && OplogReadAttempt::is_invalidated_error(error.error())
                        {
                            continue;
                        }
                        break metadata;
                    };
                    worker
                        .finish_construction(start, metadata, OplogOpenPurpose::Activation)
                        .await
                }
                .boxed()
            };
            let (started, result) = self
                .initialize_with(build, OplogOpenPurpose::Activation)
                .await;
            let newly_created = match result {
                Err(
                    ConstructionError::RequestRejected(_)
                    | ConstructionError::Failed(WorkerExecutorError::AgentNotFound { .. }),
                ) if !started => continue,
                result => result.map_err(WorkerExecutorError::from)?,
            };
            if self.retired_for_seal() {
                return Err(self.retirement_error());
            }
            if !started && let Some(admission) = &admission {
                if let Some(key) = &admission.freshness_key {
                    Self::validate_freshness_from_metadata(
                        &self.deps,
                        &self.owned_agent_id,
                        key,
                        freshness_disposition,
                        create_intent.owner(),
                        Some(&self.initial_worker_metadata),
                    )
                    .await?;
                }
                admission.after_freshness.clone()?;
            }
            if self.initial_worker_metadata.owner_kind != creation_mode.owner_kind() {
                return Err(WorkerExecutorError::invalid_request(
                    "execution owner kind does not match the requested creation mode",
                ));
            }
            self.ensure_owns_key(create_intent.owner())?;
            if creation_mode == WorkerCreationMode::StandaloneTool
                && let Some(owner) = create_intent.owner()
                && (self.initial_worker_metadata.component_id != owner.component_id
                    || self
                        .initial_worker_metadata
                        .standalone_tool
                        .as_ref()
                        .zip(owner.standalone_tool.as_ref())
                        .is_none_or(|(accepted, requested)| {
                            accepted.tool_name != requested.tool_name
                                || accepted.command_path != requested.command_path
                                || accepted.invocation_id != requested.invocation_id
                        }))
            {
                return Err(WorkerExecutorError::CreateIdempotencyKeyConflict {
                    agent_id: self.agent_id(),
                });
            }
            if let Some(admission) = &admission
                && admission.check_health
                && !admission.observe_failed
                && self.agent_mode() != AgentMode::Ephemeral
                && self.pending_startup_attempt().is_none()
            {
                let status = self.try_get_last_known_status().await?;
                Self::ensure_not_failed_with_reader(
                    &self.deps,
                    &self.owned_agent_id,
                    self.agent_mode(),
                    &status,
                    Some(crate::services::oplog::OplogReadContext::Opened(
                        self.oplog.as_ref(),
                    )),
                )
                .await?;
            }
            let worker_agent_config = worker_agent_config.clone()?;
            let caller = caller.clone()?;
            // Construction success belongs to all waiters. Only the task's originating caller
            // may treat a newly written Create as its own, rather than an existing incarnation.
            let exclusive = matches!(
                create_intent,
                CreateIntent::Create {
                    exclusive: true,
                    ..
                }
            );
            if (started && newly_created) || !exclusive {
                return Ok(());
            }
            // Never hold this guard while joining construction: the constructing task needs it.
            let _lifecycle = self
                .deps
                .oplog_service()
                .lock_lifecycle(&self.owned_agent_id.agent_id)
                .await;
            owned_shard_epoch(&self.deps, &self.owned_agent_id.agent_id)?;
            if self.answers_as_deleted().await {
                // Deletion won admission. Retry after its cached generation has been removed
                // rather than returning a missing-agent result from an exclusive create.
                return Err(WorkerExecutorError::ShardingNotReady);
            }
            let incoming_request = create_intent.request(caller.clone(), &invocation_context_stack);
            let canonical_key = create_intent
                .owner()
                .and_then(|owner| owner.canonical_key(self.agent_mode()));
            let constructor_parameters = create_intent
                .owner()
                .and_then(|owner| owner.constructor.as_ref())
                .map(|constructor| constructor.canonical_parameters())
                .transpose()
                .map_err(WorkerExecutorError::invalid_request)?;
            let stored_config: Vec<_> = self
                .initial_worker_metadata
                .config
                .iter()
                .cloned()
                .map(AgentConfigEntryDto::from)
                .collect();
            let incoming_config = if exclusive
                && incoming_request.idempotency_key.is_some()
                && incoming_request.idempotency_key
                    == self.initial_worker_metadata.create_request.idempotency_key
            {
                worker_agent_config
                    .iter()
                    .map(|entry| {
                        let Some(stored) = self
                            .initial_worker_metadata
                            .config
                            .iter()
                            .find(|stored| stored.path == entry.path)
                        else {
                            return Ok(entry.clone());
                        };
                        // Use the original override's projected schema, never current defaults or
                        // deployment metadata. Decoding/rendering canonicalizes records and flags.
                        let conflict = || WorkerExecutorError::CreateIdempotencyKeyConflict {
                            agent_id: self.agent_id(),
                        };
                        let value = golem_schema::schema::render::from_untrusted_json_value(
                            stored.value.graph(),
                            stored.value.root_type(),
                            &entry.value.0,
                        )
                        .map_err(|_| conflict())?;
                        let value = golem_schema::schema::render::to_json_value(
                            stored.value.graph(),
                            stored.value.root_type(),
                            &value,
                        )
                        .map_err(|_| conflict())?;
                        Ok(AgentConfigEntryDto {
                            path: entry.path.clone(),
                            value: value.into(),
                        })
                    })
                    .collect::<Result<Vec<_>, WorkerExecutorError>>()?
            } else {
                worker_agent_config.clone()
            };
            let decision = decide_create(
                Some(CreateIdentity {
                    request: &self.initial_worker_metadata.create_request,
                    canonical_key: self.initial_worker_metadata.canonical_key.as_deref(),
                    constructor_parameters: self
                        .initial_worker_metadata
                        .constructor_parameters
                        .as_deref(),
                    env: &self.initial_worker_metadata.env,
                    config: &stored_config,
                }),
                CreateIdentity {
                    request: &incoming_request,
                    canonical_key: canonical_key.as_deref(),
                    constructor_parameters: constructor_parameters.as_deref(),
                    env: worker_env.as_deref().unwrap_or_default(),
                    config: &incoming_config,
                },
                exclusive,
            );
            return match decision {
                CreateDecision::Created
                | CreateDecision::Joined
                | CreateDecision::IdempotentRetry => Ok(()),
                CreateDecision::AlreadyExists => {
                    Err(WorkerExecutorError::worker_already_exists(self.agent_id()))
                }
                CreateDecision::IdempotencyKeyConflict => {
                    Err(WorkerExecutorError::CreateIdempotencyKeyConflict {
                        agent_id: self.agent_id(),
                    })
                }
            };
        }
    }
    /// A keyed request reaches the agent at the ID its key derives. Another key at that ID is a
    /// collision, and the request must not act on that agent.
    pub(crate) fn ensure_owns_key(
        &self,
        owner: Option<&NewOwner>,
    ) -> Result<(), WorkerExecutorError> {
        let Some(owner) = owner else {
            return Ok(());
        };
        owner.ensure_owns_key(
            self.agent_id(),
            self.agent_mode(),
            self.initial_worker_metadata.canonical_key.as_deref(),
        )
    }

    pub async fn ensure_existing_with_purpose(
        self: &Arc<Self>,
        expected_fingerprint: Option<AgentFingerprint>,
        purpose: OplogOpenPurpose,
    ) -> Result<(), ExistingWorkerAcquisitionError> {
        // Existing-only acquisition resolves identity, not execution readiness. Deletion
        // must still reach the retained cleanup owner after a failed unload.
        let archive = matches!(purpose, OplogOpenPurpose::Archive);
        loop {
            match ExistingWorkerReadiness::of(self) {
                ExistingWorkerReadiness::Ready => return Ok(()),
                ExistingWorkerReadiness::RetiredForSeal => {
                    return Err(ExistingWorkerAcquisitionError::RetiredForSeal);
                }
                ExistingWorkerReadiness::Unresolved => {}
            }
            let worker = self.clone();
            let build = async move {
                let start = std::time::Instant::now();
                let mut lifecycle = worker
                    .deps
                    .oplog_service()
                    .lock_lifecycle(&worker.owned_agent_id.agent_id)
                    .await;
                let mut context = OpenContext::new(purpose);
                // The epoch is read first, as in `get_or_create_worker_metadata`: a worker whose
                // shard has already left the assignment is refused without touching storage, and
                // the oplog opened below asserts the epoch this executor holds.
                let metadata =
                    match owned_shard_epoch(&worker.deps, &worker.owned_agent_id.agent_id) {
                        Ok(shard_epoch) => {
                            if archive
                                && let Some(seal) = worker.oplog_service().seal_service()
                                && !matches!(
                                    seal.state(&worker.owned_agent_id)
                                        .await
                                        .map_err(WorkerExecutorError::from)?,
                                    crate::services::oplog::seal::AgentSealState::Present
                                )
                            {
                                return Err(ConstructionError::RequestRejected(
                                    WorkerExecutorError::worker_not_found(
                                        worker.owned_agent_id.agent_id(),
                                    ),
                                ));
                            }
                            Self::get_existing_worker_metadata(
                                &worker.deps,
                                &mut lifecycle,
                                &mut context,
                                &worker.owned_agent_id,
                                expected_fingerprint,
                                shard_epoch,
                            )
                            .await
                        }
                        Err(error) => Err(error),
                    }
                    .and_then(|metadata| {
                        metadata.ok_or_else(|| {
                            WorkerExecutorError::worker_not_found(worker.owned_agent_id.agent_id())
                        })
                    });
                worker
                    .finish_construction(start, metadata.map_err(Into::into), purpose)
                    .await
            }
            .boxed();
            let (started, result) = self.initialize_with(build, purpose).await;
            match result {
                // A shared refusal answers the initiating caller's fingerprint and open purpose.
                // Followers retry with their own, so an archive miss cannot refuse activation.
                Err(
                    ConstructionError::RequestRejected(_)
                    | ConstructionError::Failed(WorkerExecutorError::AgentNotFound { .. }),
                ) if !started => continue,
                result => {
                    return result
                        .map(|_| ())
                        .map_err(|error| ExistingWorkerAcquisitionError::Executor(error.into()));
                }
            }
        }
    }
    /// Shared completion reports whether construction wrote Create. Only its initiating caller
    /// can use that provenance to admit a newly created agent; followers still see an existing one.
    pub async fn initialize_with(
        self: &Arc<Self>,
        build: BoxFuture<'static, Result<ConstructedWorker<Ctx>, ConstructionError>>,
        purpose: OplogOpenPurpose,
    ) -> (bool, Result<bool, ConstructionError>) {
        let (started, completion) = {
            let mut instance = self.instance.lock().await;
            match instance.transition() {
                LifecycleTransition::Unresolved(unresolved) => {
                    let (sender, receiver) = oneshot::channel();
                    let completion = async move {
                        receiver.await.unwrap_or_else(|_| {
                            Err(WorkerExecutorError::runtime(
                                "Worker initialization task ended without a result",
                            )
                            .into())
                        })
                    }
                    .boxed()
                    .shared();
                    let initializing = unresolved.begin_initialization(completion.clone());
                    let worker = self.clone();
                    let invocation_loops = self.active_agents().invocation_loops();
                    let construction = async move {
                        let result = crate::worker::invocation::with_invocation_stack(build).await;
                        let mut instance = worker.instance.lock().await;
                        let published = match instance.transition() {
                            LifecycleTransition::Initializing(initializing) => match result {
                                Ok(ConstructedWorker {
                                    data,
                                    reconstructed_ephemeral,
                                    newly_created,
                                }) => {
                                    worker.unpublished_create.store(false, Ordering::Release);
                                    if reconstructed_ephemeral {
                                        initializing
                                            .complete_inactive(inactive_ephemeral_agent_error());
                                    } else {
                                        initializing.complete_initialization();
                                    }
                                    // Publish immutable data last: cache readers use this cell as
                                    // their lock-free initialization-completion boundary.
                                    worker.resolved.set(data).map(|()| newly_created).map_err(
                                        |_| {
                                            WorkerExecutorError::runtime("Worker initialized twice")
                                                .into()
                                        },
                                    )
                                }
                                Err(error) => {
                                    initializing.construction_failed();
                                    Err(error)
                                }
                            },
                            _ => Err(WorkerExecutorError::runtime(
                                "Worker initialization no longer owns its lifecycle phase",
                            )
                            .into()),
                        };
                        if published.is_ok() && purpose != OplogOpenPurpose::Delete {
                            Self::start_durable_stream_attachment_reconciler(&worker);
                        }
                        drop(instance);
                        let resolved = published.is_ok();
                        let _ = sender.send(published);
                        if resolved && purpose != OplogOpenPurpose::Delete {
                            worker.retire_if_shard_left_during_construction().await;
                            if !worker.owner_retirement_requested.is_cancelled() {
                                worker.register_pending_invocation_wakes().await;
                                worker.schedule_finished_invocation_retention().await;
                            }
                        }
                    };
                    if !invocation_loops.spawn_construction(construction) {
                        initializing.construction_failed();
                        return (
                            false,
                            Err(WorkerExecutorError::runtime(
                                "Worker initialization rejected because its executor is stopping",
                            )
                            .into()),
                        );
                    }
                    (true, completion)
                }
                LifecycleTransition::Initializing(initializing) => {
                    (false, initializing.completion())
                }
                LifecycleTransition::CleanupFailed(error) => {
                    return (false, Err(error.clone().into()));
                }
                _ if self.resolved.get().is_some() => return (false, Ok(false)),
                _ => {
                    return (
                        false,
                        Err(WorkerExecutorError::runtime(
                            "Worker initialization entered an invalid lifecycle state",
                        )
                        .into()),
                    );
                }
            }
        };
        (started, completion.await)
    }
    /// The sweep a delivery runs selects from the resolved agents, so one still being built when
    /// the shard left is not in it: it read the assignment before the revoke, opened its oplog at
    /// the epoch it was granted, and would stay here, unfenced, until the new owner claims the
    /// oplog. This is the sweep's late half for that agent, run once it is published - after the
    /// instance guard is released, because retiring takes it.
    pub(in crate::worker) async fn retire_if_shard_left_during_construction(self: &Arc<Self>) {
        let assignment = self.shard_service().try_get_current_assignment();
        if retired_by_assignment(
            assignment.as_ref(),
            &self.owned_agent_id.agent_id,
            self.oplog().shard_epoch(),
        ) {
            info!("The agent's shard left this executor while the agent was being created");
            let _ = self
                .interrupt_and_retire(InterruptKind::ShardLost, RetirementReason::ShardNotAssigned)
                .await;
        }
    }
    pub async fn finish_construction(
        self: &Arc<Self>,
        start: std::time::Instant,
        metadata: Result<GetOrCreateWorkerResult, ConstructionError>,
        purpose: OplogOpenPurpose,
    ) -> Result<ConstructedWorker<Ctx>, ConstructionError> {
        let mut metadata = match metadata {
            Ok(result) => result,
            Err(err) => {
                crate::metrics::wasm::record_create_worker_failure(err.error());
                return Err(err);
            }
        };
        metadata.oplog = Ctx::wrap_oplog(
            self.owned_agent_id.clone(),
            metadata.oplog,
            self.deps.extra_deps(),
        );
        let newly_created = metadata.newly_created;
        let construction_oplog = metadata.oplog.clone();
        let (worker, reconstructed_ephemeral) =
            match self.prepare_worker_data(metadata, purpose).await {
                Ok(prepared) => prepared,
                Err(error) => {
                    // The caller retains the cold lifecycle guard until all attempt-owned actors,
                    // transfers and monitors have exited. Persisted data belongs to the next retry.
                    let error = match construction_oplog.stop_and_wait().await {
                        Ok(()) => error,
                        Err(cleanup_error) => WorkerExecutorError::runtime(format!(
                            "{error}; failed to stop construction work: {cleanup_error}"
                        )),
                    };
                    crate::metrics::wasm::record_create_worker_failure(&error);
                    return Err(error.into());
                }
            };
        crate::metrics::wasm::record_create_worker(start.elapsed());

        Ok(ConstructedWorker {
            data: worker,
            reconstructed_ephemeral,
            newly_created,
        })
    }
    async fn prepare_worker_data(
        self: &Arc<Self>,
        metadata: GetOrCreateWorkerResult,
        purpose: OplogOpenPurpose,
    ) -> Result<(ResolvedWorkerData<Ctx>, bool), WorkerExecutorError> {
        let owned_agent_id = self.owned_agent_id.clone();
        let GetOrCreateWorkerResult {
            initial_worker_metadata,
            current_status,
            initial_moved_snapshot_rejections,
            mut persisted_status,
            execution_status,
            owner_context,
            snapshot_policy,
            oplog,
            initial_component,
            reconstructed_ephemeral,
            newly_created,
        } = metadata;
        let mut acquisition_deps = self.deps.clone();
        let frozen_oplog = crate::services::oplog::downcast_oplog::<
            crate::services::oplog::sealed_reader::SealedOplog,
        >(&oplog);
        if let Some(frozen) = &frozen_oplog {
            let service = acquisition_deps
                .worker_service()
                .with_stream_session_index(frozen.stream_session_index())?;
            acquisition_deps = acquisition_deps.with_worker_service(service);
        }
        let deps = &acquisition_deps;
        // An unpublished local creation has never admitted a guest invocation. Retrying that
        // same creation is not reconstruction of a previously running ephemeral agent.
        let reconstructed_ephemeral =
            reconstructed_ephemeral && !self.unpublished_create.load(Ordering::Acquire);
        // A reconstructed ephemeral agent that never began executing may still run the work it
        // accepted; nothing of it has run yet, so this is its first execution, not a restart.
        let never_started_admission = reconstructed_ephemeral
            .then(|| {
                never_started_ephemeral_admission(
                    &current_status.load(),
                    (initial_worker_metadata.owner_kind != OwnerKind::EphemeralExternalTool)
                        .then(|| InvocationId::constructor(initial_worker_metadata.fingerprint))
                        .as_ref(),
                )
            })
            .flatten();
        let reconstructed_ephemeral = reconstructed_ephemeral && never_started_admission.is_none();
        if newly_created {
            self.unpublished_create.store(true, Ordering::Release);
            let initial_status = current_status.load_full().as_ref().clone();
            deps.worker_service()
                .update_cached_status(
                    &owned_agent_id,
                    initial_worker_metadata.fingerprint,
                    None,
                    initial_status.clone(),
                )
                .await?;
            persisted_status = Some(initial_status);
        } else {
            let reconstructed_status = current_status.load_full();
            if persisted_status.is_none() && frozen_oplog.is_none() {
                deps.shard_service()
                    .check_worker(&owned_agent_id.agent_id)?;
                deps.worker_service()
                    .update_cached_status(
                        &owned_agent_id,
                        initial_worker_metadata.fingerprint,
                        None,
                        reconstructed_status.as_ref().clone(),
                    )
                    .await?;
                persisted_status = Some(reconstructed_status.as_ref().clone());
            } else {
                deps.worker_service()
                    .set_assignment_tracking(
                        &owned_agent_id,
                        initial_worker_metadata.fingerprint,
                        reconstructed_status.as_ref(),
                    )
                    .await
                    .map_err(WorkerExecutorError::runtime)?;
            }
        }

        let current_status_snapshot = current_status.load_full();
        let metrics_status = Arc::new(WorkerStatusMetric::new(
            current_status_snapshot.reported_status(),
        ));
        let last_oplog_idx = current_status_snapshot.oplog_idx;
        drop(current_status_snapshot);

        // Invocations already pending when this worker is loaded were enqueued by
        // an earlier request, possibly in an earlier process, so there is no
        // in-process originator to relate them to. They start with no origin rather
        // than being attributed to whichever request happened to trigger the load,
        // which is neither their true origin nor a span that outlives them.
        let queue = Arc::new(RwLock::new(resident_queue::ResidentQueue::default()));
        let external_invocation_origins = Arc::new(RwLock::new(HashMap::new()));

        let hydrated_invocation_results =
            Arc::new(RwLock::new(HydratedInvocationResultCache::new(
                deps.config().invocation_results.hydrated_cache_capacity,
            )));

        let instance = self.instance.clone();

        // Fetch the account's resource entry and register it with the
        // concurrent-agents semaphore. This must happen before WaitingWorker
        // can acquire a concurrent-agent permit so that the real plan limit
        // is enforced from the very first agent startup for this account.
        // Registration is idempotent — subsequent calls for the same account
        // on the same executor are instant (OnceCell cache hit in ResourceLimitsGrpc).
        let owner_account_id = initial_worker_metadata.created_by;
        let resource_entry = deps
            .resource_limits()
            .initialize_account(owner_account_id)
            .await?;
        let registered_concurrent_account = deps
            .active_agents()
            .register_account_concurrency(owner_account_id, resource_entry.clone())
            .await;

        let read_only_cache_cfg = &deps.config().read_only_cache;
        let read_only_cache = golem_common::cache::Cache::new(
            Some(read_only_cache_cfg.cache_capacity),
            golem_common::cache::FullCacheEvictionMode::LeastRecentlyUsed(1),
            golem_common::cache::BackgroundEvictionMode::OlderThan {
                ttl: read_only_cache_cfg.max_entry_age,
                period: read_only_cache_cfg.cache_eviction_interval,
            },
            "worker_read_only_cache",
        );

        let current_component = Arc::new(arc_swap::ArcSwap::from(initial_component.clone()));

        let last_known_status_detached = Arc::new(AtomicBool::new(false));
        let lost_shard = tokio::sync::watch::Sender::new(None);
        let status_flusher = status_flusher::AgentStatusFlusher::new(
            owned_agent_id.clone(),
            initial_worker_metadata.fingerprint,
            initial_worker_metadata.agent_mode == AgentMode::Ephemeral,
            deps.config().agent_status_flush.enabled,
            deps.worker_service(),
            deps.active_agents().status_flush_queue(),
            persisted_status,
            current_status.clone(),
            last_known_status_detached.clone(),
            lost_shard.subscribe(),
        );

        let status_checkpointer = status_checkpointer::StatusCheckpointer::new(
            owned_agent_id.clone(),
            initial_worker_metadata.fingerprint,
            initial_worker_metadata.agent_mode == AgentMode::Ephemeral,
            deps.config().agent_status_checkpoint.enabled,
            deps.config().agent_status_checkpoint.min_oplog_delta,
            deps.worker_service(),
            lost_shard.subscribe(),
        );

        let all_deps = All::from_other(deps);
        // Start stale so a newly restored store must reconcile status/oplog
        // authority before it can use lock-free host-call authorization.
        let published_authority_generation = Arc::new(AtomicU64::new(1));

        let state_actor = Arc::new(state_actor::WorkerStateActor::new(
            all_deps.clone(),
            owned_agent_id.clone(),
            initial_worker_metadata.fingerprint,
            initial_worker_metadata.agent_mode,
            initial_worker_metadata.created_by,
            initial_worker_metadata
                .standalone_tool
                .as_ref()
                .map(|tool| tool.invocation_id),
            oplog.clone(),
            current_status.clone(),
            last_known_status_detached.clone(),
            metrics_status.clone(),
            status_flusher.clone(),
            published_authority_generation.clone(),
            instance.clone(),
        ));
        let card_event_boundary_lock = Arc::new(Mutex::new(()));
        let runtime_append_tasks = Arc::new(StdMutex::new(Arc::default()));
        let owner_execution = Arc::new(OwnerExecution::new(
            owned_agent_id.clone(),
            oplog.clone(),
            state_actor.owner_commit_controller(),
            card_event_boundary_lock.clone(),
            runtime_append_tasks.clone(),
            self.card_interest_index.clone(),
        ));
        let owner_runtime_resources = Arc::new(OwnerRuntimeResources::new(
            Arc::clone(&resource_entry),
            execution_status.clone(),
        ));
        deps.active_agents()
            .invocation_loops()
            .register_owner_oplog(oplog.clone());

        let worker = ResolvedWorkerData {
            deps: all_deps,
            parsed_agent_id: owner_context.agent().cloned(),
            owner_context,
            tasks: oplog
                .task_owner()
                .cloned()
                .unwrap_or_default()
                .for_worker(self.clone()),
            oplog,
            worker_event_service: Arc::new(WorkerEventServiceDefault::new(
                deps.config().limits.event_broadcast_capacity,
                deps.config().limits.event_history_size,
            )),
            queue,
            external_invocation_origins,
            hydrated_invocation_results,
            ephemeral_invocation: StdMutex::new(if reconstructed_ephemeral {
                EphemeralInvocationState::Accepted(None)
            } else {
                match never_started_admission {
                    Some(Some(key)) => EphemeralInvocationState::Accepted(Some(key)),
                    _ => EphemeralInvocationState::Available,
                }
            }),
            cache_retirement_in_progress: AtomicBool::new(false),
            startup_attempt: StartupAttemptTracker::default(),
            linear_memory_grant: StdMutex::new(None),
            interrupt_signal: Arc::default(),
            interrupt_establishment_tail: StdMutex::new(InterruptEstablishment::ready()),
            release_scope: StdMutex::default(),
            monthly_window: StdMutex::new(None),
            monthly_stop: StdMutex::new(None),
            runtime_append_tasks,
            infrastructure_recovery_retry_config: deps.config().retry.clone(),
            infrastructure_recovery_attempt: AtomicU32::new(0),
            execution_status,
            initial_worker_metadata,
            resource_entry,
            registered_concurrent_account,
            last_known_status: current_status,
            metrics_status,
            card_event_boundary_lock,
            stream_session_creation_lock: Arc::new(Mutex::new(())),
            published_authority_generation,
            oom_retry_config: deps.config().memory.oom_retry_config.clone(),
            snapshot_policy,
            state_actor,
            owner_execution,
            owner_runtime_resources,
            last_known_status_detached,
            settlement_commit_deferred: AtomicBool::new(false),
            status_flusher,
            status_checkpointer,
            last_resume_request: Mutex::new(Timestamp::now_utc()),
            snapshot_exclusions: StdMutex::new(SnapshotExclusions::default()),
            initial_moved_snapshot_rejections: StdMutex::new(initial_moved_snapshot_rejections),
            startup_linear_memory_bytes: AtomicU64::new(0),
            memory_growth: StdMutex::new(Arc::new(PendingMemoryGrowth::default())),
            memory_accounting: residency::MemoryAccounting::default(),
            memory_limit_interrupt_queued: AtomicBool::new(false),
            current_component,
            read_only_cache,
            read_only_cache_epoch: Arc::new(AtomicU64::new(0)),
            read_only_misses: Arc::default(),
            external_reads: Arc::default(),
            durable_stream_producer: Arc::default(),
            export_fork_receipt: tokio::sync::OnceCell::new(),
            owner_retirement: Arc::new(std::sync::OnceLock::new()),
            owner_cleanup: Mutex::new(OwnerCleanupState::PreRemoval),
            owner_retirement_requested: CancellationToken::new(),
            lost_shard,
            durable_stream_attachment_reconciler: DurableStreamAttachmentReconciler::new(
                deps.shutdown_token(),
            ),
            durable_topology_recovery: Arc::new(
                Mutex::new(DurableTopologyRecoveryCache::default()),
            ),
        };
        // The provisional data is private until every local fallible step has completed.
        if let Some(forwarding_oplog) = downcast_oplog::<ForwardingOplog>(&worker.oplog) {
            forwarding_oplog
                .set_worker_event_service(worker.worker_event_service.clone())
                .await;
        }
        assert!(last_oplog_idx >= OplogIndex::INITIAL);

        // A crash may leave only Create. The initialization runs with the identity of the request
        // that created the agent, whichever request loads it now. The initialization reservation
        // excludes ordinary invocation admission; the status actor still performs the persisted
        // dedupe.
        if let Some(agent_id) = worker.owner_context.agent()
            && last_oplog_idx <= OplogIndex::from_u64(2)
            && !reconstructed_ephemeral
        {
            let create_request = &worker.initial_worker_metadata.create_request;
            let invocation_context = create_request.invocation_context();
            let caller = create_request.caller.clone();
            let idempotency_key =
                InvocationId::constructor(worker.initial_worker_metadata.fingerprint);
            let (_, entry) = self
                .pending_invocation_entry(
                    &worker.oplog,
                    AgentInvocation::AgentInitialization {
                        idempotency_key,
                        input: agent_id.parameters.value().clone(),
                        invocation_context,
                        caller,
                    },
                    None,
                )
                .await?;
            let status = worker.state_actor.status().await;
            // A write refusal aborts construction. If the constructor was stored but cannot be
            // observed, abort construction with the read error as well. The next load reconstructs
            // from the oplog rather than publishing this worker with a detached status.
            if let InvocationAppendOutcome::Appended(StoredAppend::Unreported(unreadable)) = worker
                .state_actor
                .append_invocation_if_version(
                    entry,
                    None,
                    idempotency_key,
                    status.invocation_results.change_generation(),
                    status.invocation_results.revert_generation(),
                    self.instance.clone().lock_owned().await,
                )
                .await?
            {
                return Err(unreadable.into());
            }
        }
        if purpose != OplogOpenPurpose::Delete
            && worker.last_known_status.load().has_durable_stream_history
            && !self
                .durable_stream_producer_for(&worker)
                .await?
                .deletion_started()
                .await
        {
            let _ = self
                .reconcile_durable_stream_attachments_for(&worker)
                .await?;
        }
        Ok((worker, reconstructed_ephemeral))
    }
    /// `shard_epoch` is the epoch the opened oplog asserts, read by the caller with
    /// [`owned_shard_epoch`] before anything touches storage. See
    /// [`Self::get_or_create_worker_metadata`].
    pub async fn get_existing_worker_metadata<
        T: HasWorkerService + HasComponentService + HasOplogService + HasConfig + Sync,
    >(
        this: &T,
        lifecycle: &mut OplogLifecycleGuard,
        context: &mut OpenContext,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
        shard_epoch: Option<ShardEpoch>,
    ) -> Result<Option<GetOrCreateWorkerResult>, WorkerExecutorError> {
        let seal = this
            .oplog_service()
            .seal_service()
            .filter(|seal| seal.enabled());
        let mut retries = AcquisitionRetries::new(this.config().indexed_storage_retry.max_attempts);
        loop {
            retries.begin_attempt(context)?;
            if let Some(seal) = &seal {
                let attempt = seal.begin_read_attempt(owned_agent_id, None).await?;
                context.attempt = Some(Arc::new(attempt));
            }
            let attempt = context.attempt.clone();
            let mut confirmed_frozen_failure = false;
            let result = async {
                let metadata = match &attempt {
                    Some(attempt) => {
                        this.worker_service()
                            .get_with_attempt(owned_agent_id, Some(attempt))
                            .await
                    }
                    None => this.worker_service().get(owned_agent_id).await,
                };
                if let Some(attempt) = &attempt
                    && let Some(error) = retries.confirmed_failure(attempt)
                {
                    confirmed_frozen_failure = true;
                    return Err(WorkerExecutorError::from(error));
                }
                let metadata = metadata?;
                let Some(metadata) = metadata else {
                    return Ok(None);
                };
                if expected_fingerprint.is_some_and(|expected| {
                    metadata.initial_worker_metadata.fingerprint != expected
                }) {
                    return Ok(None);
                }
                Self::hydrate_existing_worker_metadata(
                    this,
                    lifecycle,
                    context,
                    owned_agent_id,
                    metadata,
                    None,
                    shard_epoch,
                )
                .await
                .map(Some)
            }
            .await;
            if confirmed_frozen_failure {
                return result;
            }
            let failure = result
                .as_ref()
                .err()
                .cloned()
                .map(ConstructionError::Failed);
            if !matches!(result, Ok(Some(_)))
                && retries
                    .should_retry(
                        seal.as_ref(),
                        attempt.as_ref(),
                        owned_agent_id,
                        failure.as_ref(),
                    )
                    .await?
            {
                continue;
            }
            return result;
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn hydrate_existing_worker_metadata<
        T: HasWorkerService + HasComponentService + HasOplogService + HasConfig + Sync,
    >(
        this: &T,
        lifecycle: &mut OplogLifecycleGuard,
        context: &mut OpenContext,
        owned_agent_id: &OwnedAgentId,
        metadata: GetWorkerMetadataResult,
        folded_status: Option<AgentStatusRecord>,
        shard_epoch: Option<ShardEpoch>,
    ) -> Result<GetOrCreateWorkerResult, WorkerExecutorError> {
        let GetWorkerMetadataResult {
            initial_worker_metadata,
            last_known_status,
        } = metadata;
        if initial_worker_metadata.owner_kind == OwnerKind::OplogProcessor
            && (initial_worker_metadata.agent_mode != AgentMode::Durable
                || initial_worker_metadata.agent_type_name.is_some()
                || initial_worker_metadata.canonical_key.is_some())
        {
            return Err(WorkerExecutorError::invalid_request(
                "oplog processor metadata must be durable and have no agent type or key",
            ));
        }
        let component_id = initial_worker_metadata.component_id;
        let persisted_status = last_known_status.clone();
        let agent_mode = initial_worker_metadata.agent_mode;
        let baseline = folded_status.or(last_known_status);
        let current_status = if let Some(attempt) = &context.attempt {
            crate::worker::status::calculate_last_known_status_with_checkpoint_attempt(
                this,
                owned_agent_id,
                initial_worker_metadata.fingerprint,
                agent_mode,
                baseline,
                attempt,
            )
            .await
        } else {
            calculate_last_known_status_with_checkpoint(
                this,
                owned_agent_id,
                initial_worker_metadata.fingerprint,
                agent_mode,
                baseline,
            )
            .await
        }
        .map_err(WorkerExecutorError::from)?
        .ok_or_else(|| WorkerExecutorError::worker_not_found(owned_agent_id.agent_id()))?;
        let initial_moved_snapshot_rejections = if let Some(attempt) = &context.attempt
            && let Some(seal) = this.oplog_service().seal_service()
        {
            Some(
                seal.moved_rejections_for_attempt(
                    owned_agent_id,
                    initial_worker_metadata.fingerprint,
                    attempt,
                )
                .await?,
            )
        } else {
            None
        };

        // Reconstruction is pinned to the revision and mode recorded by the Create entry.
        let initial_component = this
            .component_service()
            .get_metadata(
                component_id,
                Some(initial_worker_metadata.last_known_status.component_revision),
            )
            .await?;
        let current_status = Arc::new(arc_swap::ArcSwap::from_pointee(current_status));
        let owner_context = match initial_worker_metadata.owner_kind {
            OwnerKind::ComponentAgent => {
                let agent = initial_worker_metadata
                    .parse_agent_id(&initial_component.metadata)
                    .map_err(WorkerExecutorError::invalid_request)?;
                ResolvedOwnerContext::Agent(Box::new(agent))
            }
            kind => ResolvedOwnerContext::from_authoritative_kind(
                kind,
                &owned_agent_id.agent_id,
                None,
                &initial_component.metadata,
            )
            .map_err(WorkerExecutorError::invalid_request)?,
        };
        if initial_worker_metadata.owner_kind == OwnerKind::EphemeralExternalTool
            && initial_worker_metadata.agent_mode == AgentMode::Durable
        {
            return Err(WorkerExecutorError::invalid_request(
                "An external tool owner cannot use durable mode",
            ));
        }
        if initial_worker_metadata.owner_kind == OwnerKind::StandaloneTool {
            let invocation = initial_worker_metadata
                .standalone_tool
                .as_ref()
                .ok_or_else(|| {
                    WorkerExecutorError::invalid_request(
                        "standalone tool owner has no invocation identity",
                    )
                })?;
            let tool_type_id = owned_agent_id.agent_id.type_id().ok_or_else(|| {
                WorkerExecutorError::invalid_request("standalone tool owner has a reserved tag")
            })?;
            if agent_mode != AgentMode::Durable
                || owned_agent_id.agent_id
                    != AgentId::standalone_tool_invocation(
                        owned_agent_id.environment_id,
                        tool_type_id,
                        invocation.invocation_id,
                    )
            {
                return Err(WorkerExecutorError::invalid_request(
                    "invalid standalone tool owner identity or mode",
                ));
            }
        }
        let ResolvedAgentProperties {
            snapshot_policy, ..
        } = resolve_agent_properties(
            this,
            &owner_context,
            initial_worker_metadata.owner_kind,
            &initial_component.metadata,
        );
        let execution_status = Arc::new(std::sync::RwLock::new(ExecutionStatus::Suspended {
            agent_mode,
            timestamp: Timestamp::now_utc(),
        }));
        if let Some(attempt) = &context.attempt
            && let Some(seal) = this.oplog_service().seal_service()
            && !seal.validate_read_attempt(owned_agent_id, attempt).await?
        {
            return Err(crate::services::oplog::OplogReadAttempt::invalidated());
        }
        let oplog = this
            .oplog_service()
            .open(
                lifecycle,
                context,
                owned_agent_id,
                agent_mode,
                None,
                initial_worker_metadata.clone(),
                read_only_lock::arc_swap::ReadOnlyView::new(current_status.clone()),
                read_only_lock::std::ReadOnlyLock::new(execution_status.clone()),
                shard_epoch,
            )
            .await?;

        Ok(GetOrCreateWorkerResult {
            initial_worker_metadata,
            current_status,
            initial_moved_snapshot_rejections,
            persisted_status,
            execution_status,
            owner_context,
            snapshot_policy,
            oplog,
            initial_component: Arc::new(initial_component),
            reconstructed_ephemeral: agent_mode == AgentMode::Ephemeral,
            newly_created: false,
        })
    }
    async fn read_acquisition_metadata<T: HasAll<Ctx> + Send + Sync>(
        this: &T,
        lifecycle: &mut OplogLifecycleGuard,
        context: &mut OpenContext,
        owned_agent_id: &OwnedAgentId,
        freshness: InvocationFreshnessDisposition,
        create_intent: &CreateIntent,
        admission: Option<&AcquisitionAdmission>,
        shard_epoch: Option<ShardEpoch>,
        before_hydration: Result<(), WorkerExecutorError>,
    ) -> Result<Option<GetOrCreateWorkerResult>, ConstructionError> {
        let seal = this
            .oplog_service()
            .seal_service()
            .filter(|seal| seal.enabled());
        let creation_mode = if create_intent.owner().is_some() {
            Some(
                admission
                    .and_then(|admission| admission.mode)
                    .ok_or_else(|| {
                        WorkerExecutorError::invalid_request(
                            "A creating acquisition requires its agent mode",
                        )
                    })?,
            )
        } else {
            None
        };
        let mut retries = AcquisitionRetries::new(this.config().indexed_storage_retry.max_attempts);
        let mut force_claim = false;
        loop {
            retries.begin_attempt(context)?;
            if freshness != InvocationFreshnessDisposition::KnownFresh
                && let Some(seal) = &seal
            {
                let attempt = if let (Some(mode), Some(epoch)) = (creation_mode, shard_epoch) {
                    use crate::services::oplog::AcquisitionReadOwnership;
                    let pin = if force_claim {
                        None
                    } else {
                        this.oplog_service()
                            .pin_reusable(lifecycle, &owned_agent_id.agent_id, epoch)
                            .await
                    };
                    let ownership = match pin {
                        Some(pin) => AcquisitionReadOwnership::Reusable(pin),
                        None => AcquisitionReadOwnership::Claimed(
                            seal.claim_for_acquisition(owned_agent_id, mode, epoch)
                                .await?,
                        ),
                    };
                    seal.begin_creation_read_attempt(owned_agent_id, mode, ownership)
                        .await
                } else {
                    seal.begin_read_attempt(
                        owned_agent_id,
                        admission.and_then(|admission| admission.mode),
                    )
                    .await
                }
                .map_err(WorkerExecutorError::from)?;
                context.attempt = Some(Arc::new(attempt));
            }
            let attempt = context.attempt.clone();
            let mut confirmed_frozen_failure = false;
            let result = async {
                if let Some(attempt) = &attempt
                    && !attempt.validate_reusable(lifecycle).await
                {
                    return Err(crate::services::oplog::OplogReadAttempt::invalidated().into());
                }
                let metadata = if freshness == InvocationFreshnessDisposition::KnownFresh {
                    Ok(None)
                } else if let Some(attempt) = &attempt {
                    this.worker_service().get_with_attempt(owned_agent_id, Some(attempt)).await
                } else {
                    this.worker_service().get(owned_agent_id).await
                };
                if let Some(attempt) = &attempt
                    && !attempt.validate_reusable(lifecycle).await
                {
                    return Err(crate::services::oplog::OplogReadAttempt::invalidated().into());
                }
                if let Some(attempt) = &attempt
                    && let Some(error) = retries.confirmed_failure(attempt)
                {
                    confirmed_frozen_failure = true;
                    return Err(error);
                }
                let metadata = metadata?;
                let mut folded_status = None;
                if let Some(admission) = admission {
                    if let Some(key) = &admission.freshness_key {
                        Self::validate_freshness_from_metadata(
                            this,
                            owned_agent_id,
                            key,
                            freshness,
                            create_intent.owner(),
                            metadata.as_ref().map(|metadata| &metadata.initial_worker_metadata),
                        )
                        .await
                        .map_err(ConstructionError::RequestRejected)?;
                    }
                    admission.after_freshness.clone().map_err(ConstructionError::RequestRejected)?;
                    if let Some(metadata) = &metadata {
                        let initial = &metadata.initial_worker_metadata;
                        if let Some(owner) = create_intent.owner() {
                            owner.ensure_owns_key(
                                owned_agent_id.agent_id,
                                initial.agent_mode,
                                initial.canonical_key.as_deref(),
                            ).map_err(ConstructionError::RequestRejected)?;
                        }
                        if admission.check_health && initial.agent_mode != AgentMode::Ephemeral {
                            let status = if let Some(attempt) = &attempt {
                                crate::worker::status::calculate_last_known_status_with_checkpoint_attempt(
                                    this, owned_agent_id, initial.fingerprint, initial.agent_mode,
                                    metadata.last_known_status.clone(), attempt,
                                ).await
                            } else {
                                calculate_last_known_status_with_checkpoint(
                                    this, owned_agent_id, initial.fingerprint, initial.agent_mode,
                                    metadata.last_known_status.clone(),
                                ).await
                            }.map_err(WorkerExecutorError::from)?;
                            if let Some(status) = status {
                                let health = Self::ensure_not_failed_with_reader(
                                    this, owned_agent_id, initial.agent_mode, &status,
                                    attempt.as_deref().map(crate::services::oplog::OplogReadContext::Attempt),
                                ).await;
                                if attempt.as_ref().is_some_and(|attempt| attempt.frozen_read_failed()) {
                                    health.map_err(ConstructionError::Failed)?;
                                } else {
                                match health {
                                    Err(WorkerExecutorError::PreviousInvocationFailed { .. } | WorkerExecutorError::PreviousInvocationExited)
                                        if admission.observe_failed => {}
                                    health => health.map_err(ConstructionError::RequestRejected)?,
                                }
                                }
                                folded_status = Some(status);
                            }
                        }
                    }
                }
                before_hydration.clone().map_err(ConstructionError::RequestRejected)?;
                if let (Some(seal), Some(attempt)) = (&seal, &attempt)
                    && !seal.validate_read_attempt(owned_agent_id, attempt).await.map_err(WorkerExecutorError::from)?
                {
                    return Err(crate::services::oplog::OplogReadAttempt::invalidated().into());
                }
                match metadata {
                    Some(metadata) => Self::hydrate_existing_worker_metadata(
                        this, lifecycle, context, owned_agent_id, metadata, folded_status, shard_epoch,
                    ).await.map(Some).map_err(ConstructionError::from),
                    None => Ok(None),
                }
            }.await;
            let result = if let Some(attempt) = &attempt
                && !attempt.validate_reusable(lifecycle).await
            {
                confirmed_frozen_failure = false;
                Err(crate::services::oplog::OplogReadAttempt::invalidated().into())
            } else {
                result
            };
            if attempt
                .as_ref()
                .is_some_and(|attempt| attempt.reusable().is_some())
                && result.is_err()
            {
                force_claim = true;
            }
            if confirmed_frozen_failure {
                if let (Some(seal), Some(attempt)) = (&seal, &attempt)
                    && let Some(claim) = attempt.take_claim().await
                {
                    seal.remove_inserted_claim(owned_agent_id, claim).await?;
                }
                return result;
            }
            if result.is_err()
                && let (Some(seal), Some(attempt)) = (&seal, &attempt)
                && let Some(claim) = attempt.take_claim().await
            {
                seal.remove_inserted_claim(owned_agent_id, claim).await?;
            }
            if result.is_err()
                && retries
                    .should_retry(
                        seal.as_ref(),
                        attempt.as_ref(),
                        owned_agent_id,
                        result.as_ref().err(),
                    )
                    .await?
            {
                continue;
            }
            return result;
        }
    }

    async fn get_or_create_worker_metadata<T: HasAll<Ctx> + Send + Sync>(
        this: &T,
        lifecycle: &mut OplogLifecycleGuard,
        context: &mut OpenContext,
        owned_agent_id: &OwnedAgentId,
        component_revision: Option<ComponentRevision>,
        worker_env: Option<Vec<(String, String)>>,
        worker_agent_config: Result<Vec<AgentConfigEntryDto>, WorkerExecutorError>,
        parent: Option<AgentId>,
        caller: &Result<Caller, WorkerExecutorError>,
        invocation_context: &InvocationContextStack,
        freshness_disposition: InvocationFreshnessDisposition,
        creation_mode: WorkerCreationMode,
        create_intent: &CreateIntent,
        admission: Option<&AcquisitionAdmission>,
    ) -> Result<GetOrCreateWorkerResult, ConstructionError> {
        // Captured once, here, and cached for the life of the oplog. One live oplog is one
        // ownership generation. Re-reading the epoch per write would only let a losing executor
        // talk itself back into ownership. A renewal never moves an epoch. A delivery that raises
        // the epoch of a shard this executor kept means the shard left and came back: the
        // assignment sweep gives the agent up and the open-oplog cache declines the old handle, so
        // the next open claims the new epoch. Read before anything else, so a worker whose shard
        // has already left the assignment is refused without touching storage.
        let shard_epoch = owned_shard_epoch(this, &owned_agent_id.agent_id)?;

        let owner_kind = creation_mode.owner_kind();

        // KnownFresh has already been validated against the ephemeral agent type, the agent ID
        // and the idempotency key at invocation ingress. All other paths retain the checked lookup.
        let existing = Self::read_acquisition_metadata(
            this,
            lifecycle,
            context,
            owned_agent_id,
            freshness_disposition,
            create_intent,
            admission,
            shard_epoch,
            worker_agent_config
                .as_ref()
                .map(|_| ())
                .map_err(Clone::clone)
                .and_then(|()| caller.as_ref().map(|_| ()).map_err(Clone::clone)),
        )
        .await?;
        let worker_agent_config =
            worker_agent_config.map_err(ConstructionError::RequestRejected)?;
        let caller = caller.clone().map_err(ConstructionError::RequestRejected)?;

        match existing {
            Some(existing) => {
                if existing.initial_worker_metadata.owner_kind != owner_kind {
                    return Err(WorkerExecutorError::invalid_request(
                        "execution owner kind does not match the requested creation mode",
                    )
                    .into());
                }
                Ok(existing)
            }
            None => {
                // A request that names an agent only by ID never creates it.
                let Some(new_owner) = create_intent.owner() else {
                    return Err(
                        WorkerExecutorError::worker_not_found(owned_agent_id.agent_id()).into(),
                    );
                };
                let component_id = new_owner.component_id;
                let component = this
                    .component_service()
                    .get_metadata(component_id, component_revision)
                    .await?;

                let owner_context = ResolvedOwnerContext::from_authoritative_kind(
                    owner_kind,
                    &owned_agent_id.agent_id,
                    new_owner.constructor.clone(),
                    &component.metadata,
                )
                .map_err(WorkerExecutorError::invalid_request)?;
                if let Some(constructor) = owner_context.agent() {
                    constructor
                        .validate_restrictions()
                        .map_err(WorkerExecutorError::invalid_request)?;
                }
                if component.environment_id != owned_agent_id.environment_id {
                    return Err(WorkerExecutorError::invalid_request(
                        "owner environment does not match the component environment",
                    )
                    .into());
                }
                if owner_kind == OwnerKind::ComponentAgent
                    && let CreateIntent::Invocation { invocation, .. } = create_intent
                {
                    let invocation = invocation.as_ref().ok_or_else(|| {
                        ConstructionError::RequestRejected(WorkerExecutorError::invalid_request(
                            "invocation-driven creation requires method input",
                        ))
                    })?;
                    crate::worker::invocation::validate_fresh_invocation(
                        invocation,
                        &component.metadata,
                        &owner_context,
                    )
                    .map_err(ConstructionError::RequestRejected)?;
                }
                let agent_id = owner_context.agent().cloned();

                let ResolvedAgentProperties {
                    agent_mode,
                    snapshot_policy,
                } = resolve_agent_properties(this, &owner_context, owner_kind, &component.metadata);

                let execution_status = ExecutionStatus::Suspended {
                    agent_mode,
                    timestamp: Timestamp::now_utc(),
                };

                {
                    // The actual checks are performed in the DurableWorkerCtx on secret access.
                    // This is just to fail early with a nicer error.
                    let agent_secrets = this
                        .environment_state_service()
                        .get_agent_secrets(component.environment_id)
                        .await?;
                    ensure_required_agent_secrets_are_configured(
                        &agent_secrets,
                        agent_id.as_ref(),
                        &component,
                    )?
                };

                let initial_agent_config = parse_worker_creation_agent_config(
                    worker_agent_config,
                    agent_id.as_ref(),
                    &component,
                )?;
                // Store only the per-worker env overrides. Agent-type defaults are applied
                // at runtime in get_environment
                let worker_env: Vec<(String, String)> = worker_env.unwrap_or_default();
                let created_at = Timestamp::now_utc().rounded();
                let instance_id = Uuid::now_v7();

                let active_plugins = if let Some(tool) = &new_owner.standalone_tool {
                    tool.activation
                        .processor_plugins()
                        .map(|plugin| plugin.installation_id)
                        .collect()
                } else {
                    component
                        .metadata
                        .owner_plugins(owner_kind, agent_id.as_ref().map(|agent| &agent.agent_type))
                        .unwrap_or_default()
                        .iter()
                        .map(|plugin| plugin.installation_id)
                        .collect()
                };
                // Note: Keep this in sync with the logic in crate::services::worker::WorkerService::get
                let initial_status = AgentStatusRecord {
                    component_revision: component.revision,
                    component_revision_for_replay: component.revision,
                    component_size: component.component_size,
                    total_linear_memory_size: component.metadata.initial_linear_memory_bytes(),
                    active_plugins,
                    invocation_results: this.config().invocation_results.membership(),
                    export_fork_admissions: golem_common::model::ExportForkAdmissions {
                        owner_fingerprint: Some(AgentFingerprint(instance_id)),
                        ..Default::default()
                    },
                    agent_mode,
                    ..Default::default()
                };

                // The agent belongs to the component's owning account, not the caller's, for
                // metric attribution and quota enforcement. Its environment is part of its ID
                // and was checked against the component above.

                let initial_worker_metadata = AgentMetadata {
                    agent_id: owned_agent_id.agent_id(),
                    component_id,
                    agent_type_name: agent_id.as_ref().map(|id| id.agent_type.clone()),
                    canonical_key: new_owner.canonical_key(agent_mode),
                    constructor_parameters: agent_id
                        .as_ref()
                        .map(ParsedAgentKey::canonical_parameters)
                        .transpose()
                        .map_err(WorkerExecutorError::invalid_request)?,
                    owner_kind,
                    env: worker_env,
                    config: initial_agent_config,
                    environment_id: component.environment_id,
                    created_by: component.account_id,
                    created_by_email: component.account_email.clone(),
                    created_at,
                    parent,
                    last_known_status: initial_status.clone(),
                    fingerprint: AgentFingerprint(instance_id),
                    agent_mode,
                    standalone_tool: new_owner.standalone_tool.clone(),
                    create_request: create_intent.request(
                        caller.clone(),
                        &invocation_context
                            .clone()
                            .limit_depth(this.config().limits.max_invocation_context_stack_depth),
                    ),
                };

                // Alternatively, we could just write the oplog entry and recompute the initial_worker_metadata from it.
                // both options are equivalent here, this is just cheaper.

                // Strip the schema graph from the typed config entries to get
                // the raw (untyped) form persisted in the Create oplog entry.
                let local_agent_config: Vec<golem_common::model::agent::UntypedAgentConfigEntry> =
                    initial_worker_metadata
                        .config
                        .iter()
                        .cloned()
                        .map(golem_common::model::agent::UntypedAgentConfigEntry::try_from)
                        .collect::<Result<_, _>>()
                        .map_err(|err: String| WorkerExecutorError::runtime(err))?;

                let initial_oplog_entry = OplogEntry::Create {
                    timestamp: created_at,
                    parameters: Box::new(golem_common::model::oplog::CreateParameters {
                        agent_id: initial_worker_metadata.agent_id,
                        component_id: initial_worker_metadata.component_id,
                        agent_type_name: initial_worker_metadata.agent_type_name.clone(),
                        canonical_key: initial_worker_metadata.canonical_key.clone(),
                        constructor_parameters: initial_worker_metadata
                            .constructor_parameters
                            .clone(),
                        owner_kind: initial_worker_metadata.owner_kind,
                        agent_mode: initial_worker_metadata.agent_mode,
                        component_revision: initial_worker_metadata
                            .last_known_status
                            .component_revision,
                        env: initial_worker_metadata.env.clone(),
                        environment_id: initial_worker_metadata.environment_id,
                        created_by: initial_worker_metadata.created_by,
                        parent: initial_worker_metadata.parent,
                        component_size: initial_worker_metadata.last_known_status.component_size,
                        initial_total_linear_memory_size: initial_worker_metadata
                            .last_known_status
                            .total_linear_memory_size,
                        initial_active_plugins: initial_worker_metadata
                            .last_known_status
                            .active_plugins
                            .clone(),
                        local_agent_config,
                        instance_id,
                        create_request: initial_worker_metadata.create_request.clone(),
                        standalone_tool: new_owner.standalone_tool.clone(),
                        never_live: false,
                    }),
                };

                let initial_status = Arc::new(arc_swap::ArcSwap::from_pointee(initial_status));
                let execution_status = Arc::new(std::sync::RwLock::new(execution_status));

                let oplog_service = this.oplog_service();
                let oplog = if freshness_disposition == InvocationFreshnessDisposition::KnownFresh {
                    oplog_service
                        .create_fresh(
                            lifecycle,
                            context,
                            owned_agent_id,
                            agent_mode,
                            initial_oplog_entry,
                            initial_worker_metadata.clone(),
                            read_only_lock::arc_swap::ReadOnlyView::new(initial_status.clone()),
                            read_only_lock::std::ReadOnlyLock::new(execution_status.clone()),
                            shard_epoch,
                        )
                        .await
                } else {
                    oplog_service
                        .create(
                            lifecycle,
                            context,
                            owned_agent_id,
                            agent_mode,
                            initial_oplog_entry,
                            initial_worker_metadata.clone(),
                            read_only_lock::arc_swap::ReadOnlyView::new(initial_status.clone()),
                            read_only_lock::std::ReadOnlyLock::new(execution_status.clone()),
                            shard_epoch,
                        )
                        .await
                }?;

                {
                    let mut status = initial_status.load_full().as_ref().clone();
                    status.oplog_idx = oplog.current_oplog_index().await;
                    status.state_oplog_idx = status.oplog_idx;
                    initial_status.store(Arc::new(status));
                }

                Ok(GetOrCreateWorkerResult {
                    initial_worker_metadata,
                    current_status: initial_status,
                    initial_moved_snapshot_rejections: Some(Default::default()),
                    persisted_status: None,
                    execution_status,
                    owner_context,
                    snapshot_policy,
                    oplog,
                    initial_component: Arc::new(component),
                    reconstructed_ephemeral: false,
                    newly_created: true,
                })
            }
        }
    }
}

pub(in crate::worker) fn resolve_agent_properties<T: HasConfig>(
    deps: &T,
    owner_context: &ResolvedOwnerContext,
    owner_kind: OwnerKind,
    metadata: &golem_common::model::component_metadata::ComponentMetadata,
) -> ResolvedAgentProperties {
    match owner_context {
        ResolvedOwnerContext::Agent(agent_id) => {
            let agent_type = metadata
                .find_agent_type_by_name_ref(&agent_id.agent_type)
                .expect("Resolved agent type must exist in component metadata");
            let configured_policy = resolve_snapshot_policy(
                &deps.config().oplog.default_snapshotting,
                Some(&agent_type.snapshotting),
            );
            ResolvedAgentProperties {
                agent_mode: agent_type.mode,
                snapshot_policy: snapshot_policy_of_mode(agent_type.mode, configured_policy),
            }
        }
        ResolvedOwnerContext::ComponentBaseline => ResolvedAgentProperties {
            agent_mode: if owner_kind == OwnerKind::StandaloneTool {
                AgentMode::Durable
            } else {
                AgentMode::Ephemeral
            },
            snapshot_policy: SnapshotPolicy::Disabled,
        },
        ResolvedOwnerContext::OplogProcessor => ResolvedAgentProperties {
            agent_mode: AgentMode::Durable,
            snapshot_policy: if metadata.has_save_snapshot() && metadata.has_load_snapshot() {
                deps.config().oplog.oplog_processor_snapshotting.clone()
            } else {
                deps.config().oplog.default_snapshotting.clone()
            },
        },
    }
}

/// The snapshot policy of an agent in `mode` whose configuration gives `configured`. An ephemeral
/// agent takes no snapshot: a start from a snapshot record skips the initialization that the
/// replay of an ephemeral agent needs, and that replay then fails.
pub(in crate::worker) fn snapshot_policy_of_mode(
    mode: AgentMode,
    configured: SnapshotPolicy,
) -> SnapshotPolicy {
    match mode {
        AgentMode::Durable => configured,
        AgentMode::Ephemeral => SnapshotPolicy::Disabled,
    }
}

pub(in crate::worker) fn resolve_snapshot_policy(
    default_config: &SnapshotPolicy,
    agent_snapshotting: Option<&Snapshotting>,
) -> SnapshotPolicy {
    match agent_snapshotting {
        None | Some(Snapshotting::Enabled(SnapshottingConfig::Default(_))) => {
            default_config.clone()
        }
        Some(Snapshotting::Disabled(_)) => SnapshotPolicy::Disabled,
        Some(Snapshotting::Enabled(SnapshottingConfig::Periodic(p))) => {
            let period = Duration::from_nanos(p.duration_nanos);
            if period.is_zero() {
                warn!("Agent snapshot periodic duration is zero, disabling");
                SnapshotPolicy::Disabled
            } else {
                SnapshotPolicy::Periodic { period }
            }
        }
        Some(Snapshotting::Enabled(SnapshottingConfig::EveryNInvocation(n))) => {
            if n.count == 0 {
                warn!("Agent snapshot every-n-invocation count is zero, disabling");
                SnapshotPolicy::Disabled
            } else {
                SnapshotPolicy::EveryNInvocation { count: n.count }
            }
        }
    }
}

pub fn merge_agent_env_with_default_env(
    agent_env: Option<Vec<(String, String)>>,
    default_agent_env: BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let mut seen_keys = HashSet::new();
    let mut result = Vec::new();

    if let Some(worker_env) = agent_env {
        for (key, value) in worker_env {
            seen_keys.insert(key.clone());
            result.push((key, value));
        }
    }

    for (key, value) in default_agent_env {
        // Prioritise per worker environment variables all the time
        if !seen_keys.contains(&key) {
            result.push((key, value));
        }
    }

    result
}

/// Restores first-execution admission for an ephemeral target created before its scheduled work
/// is due. Reconstructing that target must not consume its first execution or admit a different
/// method in place of its accepted work. An execution-begun marker or terminal status keeps the
/// target observation-only; the startup gate separately enforces the deadline.
///
/// The admission a reconstructed ephemeral agent may still run, when it never began executing:
/// `Some(Some(key))` for one scheduled method, `Some(None)` when no method was accepted yet.
/// `None` keeps the agent observation-only. An agent with a constructor
/// (`initialization_key`) is admitted only while its constructor reservation is still pending, or
/// when a crash left only `Create`, which acquisition repairs by appending the reservation. A
/// withdrawn reservation is not repaired: nothing could initialize the agent before the method
/// runs.
pub fn never_started_ephemeral_admission(
    status: &AgentStatusRecord,
    initialization_key: Option<&InvocationId>,
) -> Option<Option<InvocationId>> {
    let is_initialization = |pending: &golem_common::model::agent::PendingInvocationRef| {
        initialization_key.is_some_and(|key| pending.has_idempotency_key(key))
    };
    if status.ephemeral_execution_begun
        || matches!(
            status.status,
            AgentStatus::Failed | AgentStatus::Exited | AgentStatus::Interrupted
        )
        || (initialization_key.is_some()
            && status.oplog_idx > OplogIndex::from_u64(2)
            && !status.pending_invocations.iter().any(is_initialization))
    {
        return None;
    }
    let mut methods = status
        .pending_invocations
        .iter()
        .filter(|pending| !pending.is_manual_update() && !is_initialization(pending));
    match (methods.next(), methods.next()) {
        (None, _) => Some(None),
        (Some(pending), None) if pending.not_before.is_some() => {
            Some(pending.idempotency_key().cloned())
        }
        _ => None,
    }
}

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

use golem_common::model::agent::RpcWaiter;
use golem_common::model::{BackgroundFailure, InvocationId};

use crate::model::TrapType;
use crate::services::golem_config::GolemConfig;
use crate::services::resource_limits::{MonthlyResourceCapacityError, MonthlyResourceExhaustion};
use crate::workerctx::WorkerCtx;
use golem_common::model::InterruptKind;
use golem_common::model::OplogIndex;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::{AgentError, EphemeralCannotSuspendError};
use golem_service_base::error::worker_executor::WorkerExecutorError;

#[cfg(test)]
mod tests;

pub(super) fn monthly_failure<Ctx: WorkerCtx>(
    trap: &TrapType,
    mode: AgentMode,
    accepted: &Option<(InterruptKind, MonthlyResourceExhaustion)>,
    config: &GolemConfig,
    policy_unavailable: bool,
    retry_from: OplogIndex,
) -> Option<TrapType> {
    if mode == AgentMode::Ephemeral
        && policy_unavailable
        && matches!(trap, TrapType::Interrupt(InterruptKind::Suspend(_)))
    {
        return Some(TrapType::Error {
            error: AgentError::EphemeralCannotSuspend(EphemeralCannotSuspendError {
                reason: MonthlyResourceCapacityError::UNAVAILABLE_REASON.to_string(),
            }),
            retry_from,
            semantic_trap_retry_override: None,
            provenance: crate::model::FailureProvenance::Host,
        });
    }
    match trap {
        TrapType::Interrupt(kind) => {
            monthly_interrupt_error(*kind, mode, accepted, config).map(|error| {
                TrapType::from_worker_executor_error::<Ctx>(error, OplogIndex::INITIAL, mode)
            })
        }
        _ => None,
    }
}

pub(super) fn monthly_interrupt_error(
    kind: InterruptKind,
    mode: AgentMode,
    accepted: &Option<(InterruptKind, MonthlyResourceExhaustion)>,
    config: &GolemConfig,
) -> Option<WorkerExecutorError> {
    if mode != AgentMode::Ephemeral {
        return None;
    }
    accepted.as_ref().and_then(|(selected, exhaustion)| {
        (*selected == kind).then(|| {
            super::invocation_loop::monthly_resource_exhausted_invocation_error(config, *exhaustion)
        })
    })
}

/// The key of the initialization that the retained entries of `oplog` hold: the first
/// `PendingAgentInvocation` or `AgentInvocationStarted` entry of the agent initialization, up to
/// the last index of `status`. The walk reads from the retained start and skips the deleted
/// regions of `status`. `None` when the retained entries hold no initialization.
pub(crate) async fn find_initialization_key(
    oplog: &dyn crate::services::oplog::Oplog,
    status: &golem_common::model::AgentStatusRecord,
) -> Result<Option<InvocationId>, crate::services::oplog::UnreadableOplog> {
    use golem_common::model::InvocationRequestOperation;
    use golem_common::model::oplog::OplogEntry;

    let retention = oplog.retention();
    let mut first = OplogIndex::INITIAL;
    while let Some(chunk) = retention.chunk(first, status.oplog_idx, 256) {
        let entries = oplog.read_exact(chunk.start, chunk.count).await?;
        for (index, entry) in entries {
            if status.deleted_regions.is_in_deleted_region(index) {
                continue;
            }
            if let OplogEntry::PendingAgentInvocation {
                invocation_id,
                operation,
                ..
            }
            | OplogEntry::AgentInvocationStarted {
                invocation_id,
                operation,
                ..
            } = entry
                && *operation == InvocationRequestOperation::AgentInitialization
            {
                return Ok(Some(invocation_id));
            }
        }
        first = chunk.end();
    }
    Ok(None)
}

/// The key of the initialization below the retained start of `retention`, from the invocation
/// results of `status`. The oplog no longer keeps the entries of that initialization, but the
/// status keeps its result. `None` when the start is at index 1, or when the status has no
/// result of an initialization.
pub(crate) fn initialization_key_below_start(
    retention: crate::services::oplog::retention::OplogRetention,
    status: &golem_common::model::AgentStatusRecord,
) -> Option<InvocationId> {
    retention.create_read()?;
    status
        .invocation_results
        .iter()
        .find(|(_, position)| {
            position.operation == Some(golem_common::model::InvocationOperation::Constructor)
        })
        .map(|(key, _)| *key)
}

/// Whether the result `position` of the initialization proves, without a read of its terminal
/// entry, that the initialization finished: its terminal entry is below the retained start of
/// `retention`, the result is a completed invocation, and its operation is the constructor. A
/// read of a terminal entry below the start is expired, so the status answers for it. Every
/// other result is read from its terminal entry.
pub(crate) fn initialization_finished_below_start(
    retention: crate::services::oplog::retention::OplogRetention,
    position: Option<&golem_common::model::InvocationResultPosition>,
) -> bool {
    position.is_some_and(|position| {
        !retention.retains(position.terminal)
            && position.end == golem_common::model::InvocationEnd::Completed
            && position.operation == Some(golem_common::model::InvocationOperation::Constructor)
    })
}

use crate::worker::*;

/// The retries of a wake of an RPC waiter that failed. A wake that every attempt fails leaves the
/// registrations of its invocation in place, so the waiter is woken by its fallback timer or by the
/// next start of the target.
const WAKE_RETRY: golem_common::model::RetryConfig = golem_common::model::RetryConfig {
    max_attempts: 3,
    min_delay: std::time::Duration::from_millis(100),
    max_delay: std::time::Duration::from_secs(1),
    multiplier: 3.0,
    max_jitter_factor: Some(0.15),
};

impl<Ctx: WorkerCtx> Worker<Ctx> {
    /// Observes the reserved initialization without admitting another invocation.
    pub(crate) async fn await_initialization(self: Arc<Self>) -> Result<(), WorkerExecutorError> {
        let key = self.retained_initialization_key().await?;
        let mut subscription = self.events().subscribe();
        loop {
            if self.recorded_initialization_result(&key).await? {
                return Ok(());
            }
            Self::start_if_needed(self.clone()).await?;
            let notification = self.wait_for_invocation_result(&key, subscription).await;
            // An event can report an operational failure cached by fail_pending_invocations.
            // Only a recorded invocation terminal proves that the constructor failed.
            if self.recorded_initialization_result(&key).await? {
                return Ok(());
            }
            match notification {
                Ok(LookupResult::Complete(Err(error))) => return Err(error),
                Ok(LookupResult::Interrupted) => {
                    return Err(InterruptKind::Interrupt(Timestamp::now_utc()).into());
                }
                Err(error) => {
                    return Err(WorkerExecutorError::unknown(format!(
                        "Failed waiting for initialization: {error}"
                    )));
                }
                _ => subscription = self.events().subscribe(),
            }
        }
    }

    async fn retained_initialization_key(&self) -> Result<InvocationId, WorkerExecutorError> {
        let key = InvocationId::constructor(self.initial_worker_metadata.fingerprint);
        if self.initial_worker_metadata.create_request.kind != CreateRequestKind::Fork {
            return Ok(key);
        }
        // Forks retain invocation keys from their source. Find the initialization by its
        // operation, not by interpreting a caller-controlled idempotency-key prefix.
        let status = self.try_get_last_known_status().await?;
        if let Some(key) = find_initialization_key(self.oplog.as_ref(), &status).await? {
            return Ok(key);
        }
        // The initialization of a fork is in its retained entries, or it is below the retained
        // start, where the oplog no longer keeps it and the status names its key.
        let retention = self.oplog.retention();
        if let Some(key) = initialization_key_below_start(retention, &status) {
            return Ok(key);
        }
        retention.check_agent_from(&self.owned_agent_id.agent_id, OplogIndex::INITIAL)?;
        Err(self.missing_initialization())
    }

    fn missing_initialization(&self) -> WorkerExecutorError {
        WorkerExecutorError::invalid_request(format!(
            "Agent {} has no retained initialization invocation",
            self.agent_id()
        ))
    }

    // Warm invocation-cache errors can be synthetic. Committed completions retain their exact
    // terminal positions independently of payload eviction; other failures still resolve through
    // the result index before changing into AgentCreationFailed. The caller holds no task-scope
    // bind, so a deletion may already have stopped the state actor.
    async fn recorded_initialization_result(
        &self,
        key: &InvocationId,
    ) -> Result<bool, WorkerExecutorError> {
        let status = self.try_get_last_known_status().await?;
        let cached_index = {
            let cache = self.hydrated_invocation_results.read().await;
            cache
                .unprojected_completion_index(key, &status)
                .or_else(|| {
                    cache.get_valid(key, &status).and_then(|(result, index)| {
                        matches!(result.as_ref(), InvocationResult::Cached { result: Ok(_) })
                            .then_some(index)
                    })
                })
        };
        let position = if let Some(position) = status.invocation_results.position(key) {
            Some(position.clone())
        } else if cached_index.is_none()
            && !status.invocation_results.is_exact_complete()
            && status.invocation_results.might_contain(key)
        {
            self.resolve_old_invocation_result_index(&status, key)
                .await?
        } else {
            None
        };
        let index = cached_index.or(position.as_ref().map(|position| position.terminal));
        if let Some(index) = index {
            if initialization_finished_below_start(self.oplog.retention(), position.as_ref()) {
                return Ok(true);
            }
            return match self.oplog.read(index).await? {
                OplogEntry::AgentInvocationFinished {
                    invocation_id,
                    result: golem_common::model::oplog::FinishedResult::Payload(result),
                    ..
                } if &invocation_id == key => {
                    let output = self
                        .oplog
                        .download_payload_classified(result)
                        .await
                        .map_err(|error| {
                            self.invocation_payload_read_error(
                                "initialization result payload",
                                index,
                                error,
                            )
                        })?;
                    if matches!(output, AgentInvocationResult::AgentInitialization) {
                        Ok(true)
                    } else {
                        Err(WorkerExecutorError::oplog_failed(
                            self.agent_id(),
                            "Initialization key refers to a different invocation result",
                        ))
                    }
                }
                OplogEntry::Error {
                    kind: OplogErrorKind::Invocation,
                    invocation_id: Some(invocation_id),
                    error,
                    ..
                } if &invocation_id == key => {
                    if status.is_executing(key) && status.status == AgentStatus::Interrupted {
                        return Err(InterruptKind::Interrupt(Timestamp::now_utc()).into());
                    }
                    if status.is_executing(key)
                        && (status.status != AgentStatus::Failed
                            || status.last_error_kind == Some(OplogErrorKind::Recovery))
                        && status.status != AgentStatus::Exited
                    {
                        Ok(false)
                    } else {
                        let stderr = recover_stderr_logs(
                            self,
                            &self.owned_agent_id,
                            self.agent_mode(),
                            index,
                        )
                        .await;
                        Err(WorkerExecutorError::worker_creation_failed(
                            self.agent_id(),
                            error.to_string(&stderr),
                        ))
                    }
                }
                OplogEntry::Exited { .. } => Err(WorkerExecutorError::worker_creation_failed(
                    self.agent_id(),
                    "Constructor exited before initialization completed",
                )),
                OplogEntry::CancelPendingInvocation { .. } => {
                    Err(WorkerExecutorError::InvocationCancelled)
                }
                _ => Err(WorkerExecutorError::oplog_failed(
                    self.agent_id(),
                    "Initialization result index refers to a non-terminal entry",
                )),
            };
        }
        if status.is_executing(key) {
            if status.status == AgentStatus::Interrupted {
                return Err(InterruptKind::Interrupt(Timestamp::now_utc()).into());
            }
            return Ok(false);
        }
        if status
            .pending_invocations
            .iter()
            .any(|pending| pending.has_idempotency_key(key))
        {
            return Ok(false);
        }
        Err(self.missing_initialization())
    }

    pub(crate) async fn record_recovery_failure(&self, error: &WorkerExecutorError) {
        // A recovery that failed because the shard moved is recorded by nobody: the agent retires
        // here and is recovered by the shard's new owner. The caller stops the worker right after
        // this, and that stop is where the agent is dropped.
        if self.retired_for_lost_shard() || self.retire_if_shard_lost(error) {
            return;
        }

        // The history gives the retry point only when the error has none.
        let retry_from = match recovery_retry_from(error) {
            Some(retry_from) => retry_from,
            None => match self.previous_recovery_retry_from().await {
                Ok(Some(retry_from)) => retry_from,
                Ok(None) => self.oplog.current_oplog_index().await,
                // The history fails for good: the recovery failure is recorded at the current
                // index, as without a recorded failure.
                Err(unreadable) if !unreadable.error.is_transient() => {
                    self.oplog.current_oplog_index().await
                }
                // The retry point of the recorded failure is unknown for a time. An entry without
                // it would record a made-up retry point, so this failure adds no entry.
                Err(unreadable) => {
                    warn!(
                        agent_id = %self.owned_agent_id,
                        error = %unreadable,
                        "The last recovery failure does not read; the recovery failure adds no entry"
                    );
                    return;
                }
            },
        };
        let infrastructure_failure = is_infrastructure_recovery_error(error);
        let error = recovery_agent_error(error);
        let retry_policy_state = (!infrastructure_failure && error != AgentError::OutOfMemory)
            .then_some(RetryPolicyState::Terminal);
        // A refusal records the lost shard, which the caller's stop acts on.
        let _ = self
            .add_and_commit_oplog(OplogEntry::error(
                None,
                OplogErrorKind::Recovery,
                None,
                error,
                retry_from,
                retry_policy_state,
                None,
                None,
            ))
            .await;
    }
    /// The retry point of the last recorded failure, when that failure is a recovery failure.
    async fn previous_recovery_retry_from(
        &self,
    ) -> Result<Option<OplogIndex>, crate::services::oplog::UnreadableOplog> {
        let latest_status = self.get_last_known_status().await;
        if latest_status.last_error_kind != Some(OplogErrorKind::Recovery) {
            return Ok(None);
        }
        Ctx::get_last_error_and_retry_count(
            self.all(),
            &self.owned_agent_id,
            self.agent_mode(),
            &latest_status,
        )
        .await
        .map(|previous| previous.map(|error| error.retry_from))
    }
    pub(crate) async fn await_invocation_result(
        self: Arc<Self>,
        idempotency_key: InvocationId,
        result: ResultOrSubscription,
    ) -> Result<AgentInvocationOutput, WorkerExecutorError> {
        match result {
            ResultOrSubscription::Finished(Ok(output)) => Ok(output),
            ResultOrSubscription::Finished(Err(err)) => Err(err),
            ResultOrSubscription::Pending(subscription) => {
                // Cache miss / non-read-only path: ensure the wasmtime instance is
                // running so the queued invocation can be processed. The
                // `ResultOrSubscription::Finished` arm above short-circuits before
                // this, which is exactly what makes a read-only cache hit avoid
                // any agent loading.
                Worker::start_if_needed(self.clone()).await?;

                debug!("Waiting for idempotency key to complete",);

                // The caller's honest share of the work: the execution runs in the
                // worker's own trace, linked from here, and only its outcome comes
                // back. This span measures the waiting, which is what the request
                // actually spent its time on.

                let result = async {
                    self.wait_for_invocation_result(&idempotency_key, subscription)
                        .await
                }
                .instrument(span!(
                    Level::INFO,
                    "wait_for_invocation_result",
                    agent_id = %self.owned_agent_id.agent_id,
                    idempotency_key = %idempotency_key,
                ))
                .await;

                match result {
                    Ok(LookupResult::Complete(Ok(output))) => Ok(output),
                    Ok(LookupResult::Complete(Err(err))) => Err(err),
                    Ok(LookupResult::Interrupted) => {
                        Err(InterruptKind::Interrupt(Timestamp::now_utc()).into())
                    }
                    Ok(LookupResult::Pending) => Err(WorkerExecutorError::unknown(
                        "Unexpected pending result after invoke",
                    )),
                    Ok(LookupResult::New) => Err(WorkerExecutorError::unknown(
                        "Unexpected missing result after invoke",
                    )),
                    Err(recv_error) => Err(WorkerExecutorError::unknown(format!(
                        "Failed waiting for invocation result: {recv_error}"
                    ))),
                }
            }
        }
    }
    // should only be called from invocation loop
    pub async fn store_invocation_success(
        &self,
        key: &InvocationId,
        output: AgentInvocationOutput,
    ) {
        let cached = InvocationResult::Cached {
            result: Ok(output.clone()),
        };
        let status = self.last_known_status.load_full();
        let mut map = self.hydrated_invocation_results.write().await;
        map.release_projected_completions(&status, self.last_known_status_detached());
        map.insert_unprojected_completion(
            *key,
            cached,
            status.invocation_results.revert_generation(),
            output.oplog_index.unwrap_or(status.oplog_idx),
        );
        // `drop` before taking `origins`: `fail_pending_invocations` locks
        // origins -> hydrated_invocation_results, so holding `map` here would invert that
        // order and can deadlock. Not a scope tidy-up.
        drop(map);
        self.external_invocation_origins.write().await.remove(key);
        debug!("Stored invocation success for {key}");
        self.publish_completion(key, Ok(output));
    }
    pub(crate) async fn store_method_failure(
        &self,
        key: &InvocationId,
        error: AgentError,
        finished_index: OplogIndex,
    ) {
        let stderr = self.worker_event_service.get_invocation_errors(key);
        let cached = InvocationResult::Cached {
            result: Err(FailedInvocationResult::Method {
                error: error.clone(),
                stderr: stderr.clone(),
            }),
        };
        let status = self.last_known_status.load_full();
        let mut map = self.hydrated_invocation_results.write().await;
        map.release_projected_completions(&status, self.last_known_status_detached());
        map.insert_unprojected_completion(
            *key,
            cached,
            status.invocation_results.revert_generation(),
            finished_index,
        );
        drop(map);
        self.external_invocation_origins.write().await.remove(key);
        self.publish_completion(key, Err(method_failure_error(error, stderr)));
    }
    pub(in crate::worker) fn publish_completion(
        &self,
        key: &InvocationId,
        result: Result<AgentInvocationOutput, WorkerExecutorError>,
    ) {
        self.wake_rpc_waiters(*key);
        self.events().publish(Event::InvocationCompleted {
            agent_id: self.owned_agent_id.agent_id(),
            idempotency_key: *key,
            result: Box::new(result),
        });
    }
    /// Whether this owner accepts RPC waiters and wakes them. Durable agents and standalone
    /// tools do; a waiter on another owner polls.
    pub(crate) fn wakes_rpc_waiters(&self) -> bool {
        self.agent_mode() == AgentMode::Durable
            && matches!(
                self.get_initial_worker_metadata().owner_kind,
                golem_common::model::agent::OwnerKind::ComponentAgent
                    | golem_common::model::agent::OwnerKind::StandaloneTool
            )
    }

    /// Records that `waiter` waits on `key`, unless the status already holds it.
    pub(crate) async fn register_rpc_waiter(
        self: &Arc<Self>,
        key: InvocationId,
        waiter: RpcWaiter,
    ) -> Result<(), WorkerExecutorError> {
        let instance_guard = self.lock_non_stopping_worker_owned().await;
        instance_guard.ensure_not_deleting()?;
        if self.owner_retirement_requested.is_cancelled() || self.oplog.is_retired() {
            return Err(self.retirement_error());
        }
        let status = self.try_repaired_status().await?;
        if status
            .rpc_waiters
            .get(&key)
            .is_some_and(|waiters| waiters.contains(&waiter))
        {
            return Ok(());
        }
        self.state_actor
            .append_and_commit_attached(
                OplogEntry::RpcWaiterRegistered {
                    timestamp: Timestamp::now_utc(),
                    invocation_id: key,
                    waiter_agent_id: waiter.owned_agent_id.agent_id(),
                    waiter_environment_id: waiter.owned_agent_id.environment_id,
                    waiter_fingerprint: waiter.fingerprint,
                },
                self.clone(),
                instance_guard,
                None,
            )
            .await
    }

    /// Wakes, in the background, the waiters of every invocation that has a result. A start calls
    /// it, because the agent may have stopped between a result and the record of its wake.
    pub(crate) fn wake_rpc_waiters_of_results(&self) {
        let status = self.last_known_status.load_full();
        for key in status.rpc_waiters.keys() {
            self.wake_rpc_waiters(*key);
        }
    }

    /// Wakes, in the background, the agents that registered to wait on `key` once it has a
    /// result, then records the wake. A publish that is not a result, such as an
    /// interrupt or a lost shard, wakes nobody: the registrations stay for the result.
    fn wake_rpc_waiters(&self, key: InvocationId) {
        // A publish runs after the fold of its result, so the last known status already holds
        // every registration that came before the result.
        if !self.wakes_rpc_waiters()
            || !self.last_known_status.load().rpc_waiters.contains_key(&key)
        {
            return;
        }
        let owned_agent_id = self.owned_agent_id.clone();
        let fingerprint = self.get_initial_worker_metadata().fingerprint;
        let active_agents = self.active_agents().clone();
        let rpc = self.rpc();
        tokio::spawn(async move {
            let current_worker = || async {
                active_agents
                    .try_get(&owned_agent_id)
                    .await
                    .filter(|worker| {
                        worker.get_initial_worker_metadata().fingerprint == fingerprint
                    })
            };
            let Some(worker) = current_worker().await else {
                return;
            };
            // The status read is ordered after the fold of the published result.
            let waiters = match worker.try_repaired_status().await {
                Ok(status) => status.rpc_waiters.get(&key).cloned(),
                Err(error) => {
                    warn!(agent_id = %owned_agent_id, invocation_id = %key, error = %error, "Failed to read the RPC waiters of an invocation");
                    return;
                }
            };
            let Some(waiters) = waiters else {
                return;
            };
            match worker.try_lookup_invocation_result(&key).await {
                Ok(LookupResult::Complete(_)) => {}
                Ok(LookupResult::New | LookupResult::Pending | LookupResult::Interrupted) => {
                    return;
                }
                Err(error) => {
                    warn!(agent_id = %owned_agent_id, invocation_id = %key, error = %error, "Failed to read the result of an invocation with RPC waiters");
                    return;
                }
            }
            drop(worker);
            let mut all_woken = true;
            for waiter in &waiters {
                let mut attempts = 0;
                while let Err(error) = rpc.wake_waiter(waiter).await {
                    attempts += 1;
                    let Some(delay) = golem_common::retries::get_delay(&WAKE_RETRY, attempts)
                    else {
                        warn!(agent_id = %owned_agent_id, invocation_id = %key, waiter = %waiter.owned_agent_id, error = %error, "Failed to wake an RPC waiter");
                        all_woken = false;
                        break;
                    };
                    tokio::time::sleep(delay).await;
                }
            }
            if !all_woken {
                return;
            }
            let Some(worker) = current_worker().await else {
                return;
            };
            if let Err(error) = worker.record_rpc_waiters_woken(key).await {
                debug!(agent_id = %owned_agent_id, invocation_id = %key, error = %error, "Failed to record the wake of the RPC waiters of an invocation");
            }
        });
    }

    async fn record_rpc_waiters_woken(
        self: &Arc<Self>,
        key: InvocationId,
    ) -> Result<(), WorkerExecutorError> {
        let instance_guard = self.lock_non_stopping_worker_owned().await;
        instance_guard.ensure_not_deleting()?;
        if self.owner_retirement_requested.is_cancelled() || self.oplog.is_retired() {
            return Err(self.retirement_error());
        }
        if !self
            .try_repaired_status()
            .await?
            .rpc_waiters
            .contains_key(&key)
        {
            return Ok(());
        }
        self.state_actor
            .append_and_commit_attached(
                OplogEntry::RpcWaitersWoken {
                    timestamp: Timestamp::now_utc(),
                    invocation_id: key,
                },
                self.clone(),
                instance_guard,
                None,
            )
            .await
    }
    // Called by the invocation loop, or by the retiring owner after the loop has stopped.
    pub async fn store_invocation_failure(&self, key: &InvocationId, trap_type: &TrapType) {
        let status = self.last_known_status.load_full();
        // A rejection of an invocation that a user cancellation had already withdrawn: the
        // committed cancellation stays its result, and its waiters were told so.
        if trap_type.is_invocation_rejection()
            && self.has_committed_cancellation(&status, key).await
        {
            self.external_invocation_origins.write().await.remove(key);
            return;
        }
        let keys_to_fail = if trap_type.is_invocation_rejection() {
            invocation_keys_to_fail(&status, Some(key), false)
        } else {
            invocation_keys_failed_on_giving_up(&status, Some(key), false)
        };
        let (own, others): (Vec<_>, Vec<_>) =
            keys_to_fail.into_iter().partition(|failed| failed == key);
        self.fail_invocations(&status, own, trap_type).await;
        self.fail_invocations(&status, others, &stopped_invocation_trap(key, trap_type))
            .await;
    }

    /// Fails the pending and running invocations of a terminal agent failure, except
    /// `recorded`, the invocation that recorded its result before its background work failed.
    pub async fn store_queued_invocation_failures(
        &self,
        recorded: Option<&InvocationId>,
        trap_type: &TrapType,
    ) {
        // The result of `recorded` now carries the background failure. A warm entry of a key that
        // left the recent results cannot see that, so it goes.
        if let Some(recorded) = recorded {
            self.hydrated_invocation_results
                .write()
                .await
                .remove_value(recorded);
        }
        let status = self.last_known_status.load_full();
        let keys_to_fail = invocation_keys_failed_on_giving_up(&status, recorded, true);
        self.fail_invocations(&status, keys_to_fail, trap_type)
            .await;
    }

    async fn fail_invocations(
        &self,
        status: &AgentStatusRecord,
        keys_to_fail: Vec<InvocationId>,
        trap_type: &TrapType,
    ) {
        // A lost shard is not the invocation's outcome: the new owner resumes it. The waiters are
        // sent there, and nothing is cached that a later poller here would read as its result.
        if matches!(trap_type, TrapType::Interrupt(InterruptKind::ShardLost)) {
            for key in &keys_to_fail {
                self.publish_completion(key, Err(WorkerExecutorError::ShardingNotReady));
            }
            return;
        }
        let failures: Vec<_> = keys_to_fail
            .iter()
            .map(|key| (key, self.worker_event_service.get_invocation_errors(key)))
            .collect();
        let mut map = self.hydrated_invocation_results.write().await;
        // Co-pending fail-fast results exist only in this bounded warm cache. Once evicted, a
        // poller sees the same `Pending` state that reconstructing this status from the oplog does.
        for (key, stderr) in failures {
            let golem_error = trap_type.as_golem_error(&stderr);
            map.insert(
                *key,
                InvocationResult::Cached {
                    result: Err(FailedInvocationResult::Trap {
                        trap_type: trap_type.clone(),
                        stderr,
                    }),
                },
                status.invocation_results.revert_generation(),
                status.oplog_idx,
            );
            if let Some(golem_error) = golem_error {
                self.publish_completion(key, Err(golem_error));
            }
        }
        // See `store_invocation_success`: origins must not be taken while
        // `hydrated_invocation_results` is held.
        drop(map);
        let mut origins = self.external_invocation_origins.write().await;
        for key in &keys_to_fail {
            origins.remove(key);
        }
    }
    /// Whether the committed result of `key` is a cancellation, resolved like a lookup: from the
    /// recent results, else from the persisted result index.
    async fn has_committed_cancellation(
        &self,
        status: &AgentStatusRecord,
        key: &InvocationId,
    ) -> bool {
        let terminal = if let Some(position) = status.invocation_results.position(key) {
            Some(position.terminal)
        } else if status.invocation_results.is_exact_complete()
            || !status.invocation_results.might_contain(key)
        {
            None
        } else {
            self.resolve_old_invocation_result_index(status, key)
                .await
                .ok()
                .flatten()
                .map(|position| position.terminal)
        };
        match terminal {
            Some(terminal) => matches!(
                self.oplog.read(terminal).await,
                Ok(OplogEntry::CancelPendingInvocation { .. })
            ),
            None => false,
        }
    }
    pub(crate) async fn store_invocation_resuming(&self, key: &InvocationId) {
        let mut map = self.hydrated_invocation_results.write().await;
        map.remove(key);
    }
    pub(in crate::worker) async fn wait_for_invocation_result(
        &self,
        key: &InvocationId,
        mut subscription: EventsSubscription,
    ) -> Result<LookupResult, RecvError> {
        // A deadline, so how often the check runs is a property of the check
        // rather than of how often this loop happens to restart. Both `continue`
        // paths below re-enter it, and a sleep started fresh each time would
        // measure the interval from the last restart instead of running every
        // interval. A receiver that keeps falling
        // `invocation_result_broadcast_capacity` events behind restarts this
        // loop every 100ms, and with a fresh sleep each time the check would
        // never run at all.
        let mut next_ownership_check =
            tokio::time::Instant::now() + INVOCATION_OWNERSHIP_RECHECK_INTERVAL;

        loop {
            let lookup = match self.try_lookup_invocation_result(key).await {
                Ok(lookup) => lookup,
                Err(error) => break Ok(LookupResult::Complete(Err(error))),
            };
            match lookup {
                LookupResult::Interrupted => break Ok(LookupResult::Interrupted),
                LookupResult::New | LookupResult::Pending => {
                    let waiting = subscription.wait_for(|event| match event {
                        Event::InvocationCompleted {
                            agent_id,
                            idempotency_key,
                            result,
                        } if *agent_id == self.owned_agent_id.agent_id
                            && idempotency_key == key =>
                        {
                            Some(LookupResult::Complete(*result.clone()))
                        }
                        _ => None,
                    });

                    // The deadline is polled first, and `biased` makes that an
                    // order rather than a coin toss. A receiver that has fallen
                    // behind the bus is ready at once, with `Lagged`, and a
                    // select that polled it first would take that arm every
                    // time and never look at the timer. Under sustained lag
                    // that starves the ownership check for as long as the lag
                    // lasts, and a caller whose agent has moved is back to
                    // waiting out its own timeout. Polling the deadline first
                    // costs nothing while it is in the future, and when it is
                    // due, a result that arrived in the same instant is not
                    // lost: the check either re-enters the loop, whose lookup
                    // finds it, or reads it before rerouting.
                    let wait_result = tokio::select! {
                        biased;
                        () = tokio::time::sleep_until(next_ownership_check) => {
                            next_ownership_check = tokio::time::Instant::now()
                                + INVOCATION_OWNERSHIP_RECHECK_INTERVAL;

                            // An agent whose shard has moved is resumed by whoever owns
                            // it now, and its `InvocationCompleted` is published on that
                            // executor's bus. Nothing will ever arrive on ours, and the
                            // only other way out of this loop is the result turning up in
                            // this `Worker`'s own memory, which it never will either. So
                            // hand the caller the error that makes worker-service
                            // invalidate its routing table and retry against the new
                            // owner, rather than leave it to find out by timing out.
                            //
                            // Only `InvalidShardId` ends the wait. An executor whose
                            // shard assignment is not set yet fails this check too, with
                            // an `Unknown` from `sharding_not_ready_error`, and that one
                            // has to fall through and keep waiting: an assignment is on
                            // its way, and the agent may well still be ours.
                            if let Err(error @ WorkerExecutorError::InvalidShardId { .. }) =
                                self.shard_service().check_worker(&self.owned_agent_id.agent_id)
                            {
                                // The invocation can have finished while we were deciding
                                // that. `store_invocation_success` fills `invocation_results`
                                // before it publishes, so the result is already readable
                                // here, and a real result always beats a reroute.
                                match self.try_lookup_invocation_result(key).await {
                                    Ok(LookupResult::New | LookupResult::Pending) => {
                                        debug!("Agent is no longer owned by this executor, ending the wait for its invocation result");
                                        break Ok(LookupResult::Complete(Err(error)));
                                    }
                                    Ok(settled) => break Ok(settled),
                                    // The shard has moved, so the reroute error is the answer.
                                    Err(_) => break Ok(LookupResult::Complete(Err(error))),
                                }
                            }
                            continue;
                        }
                        result = waiting => result,
                    };
                    match wait_result {
                        Ok(result) => break Ok(result),
                        Err(RecvError::Lagged(_)) => {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                        Err(RecvError::Closed) => break Err(RecvError::Closed),
                    }
                }
                LookupResult::Complete(result) => break Ok(LookupResult::Complete(result)),
            }
        }
    }
    /// Finds the accepted caller payload. A pending request is read from its pending entry. A
    /// running or finished one is read from the request entry its status or result index holds,
    /// so a duplicate request reads one entry however long the invocation ran.
    pub(crate) async fn accepted_invocation_payload(
        &self,
        key: &InvocationId,
    ) -> Result<Option<AgentInvocationPayload>, WorkerExecutorError> {
        let status = self.state_actor.try_status().await?;
        if let Some(pending) = status
            .pending_invocations
            .iter()
            .find(|p| p.has_idempotency_key(key))
        {
            return Ok(Some(
                self.hydrate_pending_invocation(pending)
                    .await?
                    .invocation
                    .into_parts()
                    .1,
            ));
        }
        let recent = status.invocation_results.position(key);
        let position = match recent {
            Some(position) if position.request.is_some() => Some(position.clone()),
            // A withdrawal that was written again names no request: the request is in the
            // invocation's older position.
            _ if status.invocation_results.might_contain(key) => self
                .resolve_old_invocation_result_index(&status, key)
                .await?
                .filter(|older| older.request.is_some())
                .or_else(|| recent.cloned()),
            _ => recent.cloned(),
        };
        let request = match position {
            Some(position) => position.request,
            None => match status.running.get(key) {
                Some(running) if running.is_executing() => Some(running.request().index),
                _ => return Ok(None),
            },
        };
        let request = request.ok_or_else(|| {
            WorkerExecutorError::runtime("accepted invocation has no indexed request entry")
        })?;
        // The handle also sees an ephemeral writer's handed-off but not yet stored tail.
        let entries = self.oplog.read_exact(request, 1).await?;
        match entries.get(&request) {
            Some(
                OplogEntry::PendingAgentInvocation {
                    invocation_id,
                    operation,
                    payload,
                    ..
                }
                | OplogEntry::AgentInvocationStarted {
                    invocation_id,
                    operation,
                    payload,
                    ..
                },
            ) if invocation_id == key => self
                .oplog
                .download_request_classified(operation.as_ref().clone(), payload.clone())
                .await
                .map(Some)
                .map_err(|error| {
                    self.invocation_payload_read_error(
                        "accepted invocation request payload",
                        request,
                        error,
                    )
                    .into()
                }),
            _ => Err(WorkerExecutorError::runtime(
                "indexed request entry does not hold the accepted invocation",
            )),
        }
    }

    pub(in crate::worker) fn invocation_payload_read_error(
        &self,
        source: &'static str,
        index: OplogIndex,
        error: OplogPayloadDownloadError,
    ) -> UnreadableOplog {
        UnreadableOplog::of_payload(&self.agent_id(), source, index, error)
    }

    /// A read error does not establish whether the invocation completed. The lookup reads a
    /// status that is a fold of the oplog: when an earlier fold failed, it folds again first and
    /// gives the read error of that fold, not the result of the older publication.
    pub async fn lookup_invocation_result(
        &self,
        key: &InvocationId,
    ) -> Result<LookupResult, WorkerExecutorError> {
        let status = self.get_repaired_status().await?;
        self.lookup_invocation_result_in(status, key).await
    }

    /// [`Self::lookup_invocation_result`] for a caller that may hold a generation whose state
    /// actor or oplog a deletion has stopped: the status read and the read of a result that is
    /// not in memory fail instead of panicking, with the routing miss when the shard was lost.
    /// Callers may hold the instance lock, so unlike [`Self::try_get_last_known_status`] it does
    /// not ask whether a deletion retired the generation; a caller that wants the deletion's
    /// refusal maps the error itself.
    pub(crate) async fn try_lookup_invocation_result(
        &self,
        key: &InvocationId,
    ) -> Result<LookupResult, WorkerExecutorError> {
        let status = self.try_repaired_status().await?;
        match self.lookup_invocation_result_in(status, key).await {
            Err(_) if self.retired_for_lost_shard() => Err(self.retirement_error()),
            result => result,
        }
    }

    /// Reads the status repaired from the oplog. It fails when the state actor stopped, with the
    /// routing miss when the shard was lost.
    async fn try_repaired_status(&self) -> Result<Arc<AgentStatusRecord>, WorkerExecutorError> {
        match self.state_actor.observe_repaired_status().await {
            Ok(Some(status)) => Ok(status),
            Ok(None) if self.retired_for_lost_shard() => Err(self.retirement_error()),
            Ok(None) => Err(WorkerExecutorError::runtime("Worker status actor stopped")),
            Err(error) => Err(error),
        }
    }

    /// The lookup in a repaired status read from the state actor, which is ordered after a
    /// preceding completion fold; `last_known_status` can lag behind it.
    async fn lookup_invocation_result_in(
        &self,
        // Kept as an `Arc` rather than cloned out of. The record owns `invocation_results`,
        // which gains an entry per invocation, so deep-copying it to read one key made each
        // lookup cost more than the last.
        status: Arc<AgentStatusRecord>,
        key: &InvocationId,
    ) -> Result<LookupResult, WorkerExecutorError> {
        let cached = self
            .hydrated_invocation_results
            .read()
            .await
            .get_valid(key, &status)
            .map(|(result, oplog_idx)| (result.clone(), oplog_idx));
        // A retry marker is pending while its invocation runs and final once the agent gives up,
        // so only the status read with it says which. It is not cached: a lookup with an older or
        // a newer status would read it as the final failure of a running or finished invocation.
        let mut at_retry_marker = false;
        let maybe_result = if cached.is_some() {
            crate::metrics::workers::record_invocation_result_resolution("memory_exact");
            cached
        } else if let Some(position) = status.invocation_results.position(key) {
            crate::metrics::workers::record_invocation_result_resolution("memory_exact");
            // The invocation loop withdraws a queued duplicate of a key that already has a result.
            // When that result has left the recent results, the fold records the withdrawal
            // instead, so an older result in the index outranks it.
            let position = if position.end == InvocationEnd::Withdrawn
                && !status.invocation_results.is_exact_complete()
            {
                match self
                    .resolve_old_invocation_result_index(&status, key)
                    .await?
                {
                    Some(older) if older.end != InvocationEnd::Withdrawn => older,
                    _ => position.clone(),
                }
            } else {
                position.clone()
            };
            at_retry_marker = position.end == InvocationEnd::Retrying;
            Some(InvocationResult::lazy(&position))
        } else if status.invocation_results.is_exact_complete() {
            crate::metrics::workers::record_invocation_result_resolution("memory_exact_miss");
            None
        } else if !status.invocation_results.might_contain(key) {
            crate::metrics::workers::record_invocation_result_resolution("bloom_negative");
            None
        } else {
            // An oplog that does not read is not a miss: the key may well have a result there.
            self.resolve_old_invocation_result_index(&status, key)
                .await?
                .map(|position| {
                    at_retry_marker = position.end == InvocationEnd::Retrying;
                    InvocationResult::lazy(&position)
                })
        };
        // The persisted index may have advanced beyond this status. A newer retry marker
        // cannot prove a failure, and a known pending marker needs no error-history read.
        let pending_retry = at_retry_marker
            && maybe_result.as_ref().is_some_and(|(_, index)| {
                *index > status.oplog_idx || invocation_error_is_pending(&status, key)
            });
        let result = if pending_retry {
            LookupResult::Pending
        } else if let Some((mut result, result_oplog_idx)) = maybe_result {
            if matches!(result.as_ref(), InvocationResult::Lazy { .. }) {
                Arc::make_mut(&mut result)
                    .cache(
                        &self.owned_agent_id,
                        self.agent_mode(),
                        self.initial_worker_metadata.fingerprint,
                        self,
                    )
                    .await?;
            }
            if !at_retry_marker {
                self.hydrated_invocation_results.write().await.insert(
                    *key,
                    result.clone(),
                    status.invocation_results.revert_generation(),
                    result_oplog_idx,
                );
            }
            lookup_result_from_cached_result(&status, key, Arc::unwrap_or_clone(result))
        } else {
            let is_pending = status
                .pending_invocations
                .iter()
                .any(|entry| entry.has_idempotency_key(key));
            let is_current = status.is_executing(key);
            if is_pending || is_current {
                LookupResult::Pending
            } else {
                LookupResult::New
            }
        };
        // A terminal standalone owner cannot resume its accepted work. Its primary may
        // have failed before the invocation started, leaving only the owner's error.
        if result == LookupResult::Pending
            && self.standalone_invocation_id() == Some(*key)
            && let Err(error) = Self::ensure_not_failed(
                &self.deps,
                &self.owned_agent_id,
                self.agent_mode(),
                &status,
            )
            .await
        {
            // `ensure_not_failed` gives `RecoveryRequired` only for a read of the owner's error
            // history that failed for a time. That read is no outcome.
            if matches!(error, WorkerExecutorError::RecoveryRequired { .. }) {
                return Err(error);
            }
            return Ok(LookupResult::Complete(Err(error)));
        }
        Ok(result)
    }
    pub(in crate::worker) async fn resolve_old_invocation_result_index(
        &self,
        status: &AgentStatusRecord,
        key: &InvocationId,
    ) -> Result<Option<InvocationResultPosition>, WorkerExecutorError> {
        let worker_service = self.deps.worker_service();
        let lookup = worker_service
            .lookup_invocation_result_index(
                &self.owned_agent_id,
                self.initial_worker_metadata.fingerprint,
                status,
                key,
            )
            .await;
        match lookup {
            Ok(InvocationResultIndexLookup::Found(index)) => {
                crate::metrics::workers::record_invocation_result_resolution("physical_hit");
                return Ok(Some(index));
            }
            Ok(InvocationResultIndexLookup::DefinitiveMiss) => {
                crate::metrics::workers::record_invocation_result_resolution("physical_miss");
                return Ok(None);
            }
            Ok(InvocationResultIndexLookup::Incomplete) | Err(_) => {
                crate::metrics::workers::record_invocation_result_resolution("physical_incomplete");
            }
        }

        // An index that is still incomplete after catch-up is an error, never a miss: a miss
        // would run the invocation again.
        let detail = match worker_service
            .catch_up_invocation_result_index(
                &self.owned_agent_id,
                self.agent_mode(),
                self.initial_worker_metadata.fingerprint,
                status,
            )
            .await
        {
            Ok(()) => match worker_service
                .lookup_invocation_result_index(
                    &self.owned_agent_id,
                    self.initial_worker_metadata.fingerprint,
                    status,
                    key,
                )
                .await
            {
                Ok(InvocationResultIndexLookup::Found(index)) => {
                    crate::metrics::workers::record_invocation_result_resolution("physical_hit");
                    return Ok(Some(index));
                }
                Ok(InvocationResultIndexLookup::DefinitiveMiss) => {
                    crate::metrics::workers::record_invocation_result_resolution("physical_miss");
                    return Ok(None);
                }
                Ok(InvocationResultIndexLookup::Incomplete) => {
                    "the invocation result index is incomplete after catch-up".to_string()
                }
                Err(error) => error,
            },
            Err(
                error @ (WorkerExecutorError::OplogFailed { .. }
                | WorkerExecutorError::RecoveryRequired { .. }),
            ) => return Err(error),
            Err(error) => error.to_string(),
        };
        Err(invocation_result_index_unavailable(&self.agent_id(), detail).into())
    }
}

/// The error for a persisted result index that catch-up could not complete. It is transient: a
/// later catch-up can complete the index.
pub(in crate::worker) fn invocation_result_index_unavailable(
    agent_id: &AgentId,
    detail: String,
) -> UnreadableOplog {
    UnreadableOplog::new(
        agent_id,
        crate::services::oplog::OplogReadError::SourceUnavailable {
            source: crate::services::oplog::OplogReadSource::Other("invocation result index"),
            detail,
        },
    )
}

pub(in crate::worker) fn recovery_agent_error(error: &WorkerExecutorError) -> AgentError {
    match error {
        WorkerExecutorError::FailedToResumeAgent { reason, .. } => recovery_agent_error(reason),
        WorkerExecutorError::InvalidRequest { details }
        | WorkerExecutorError::ParamTypeMismatch { details }
        | WorkerExecutorError::ValueMismatch { details } => {
            AgentError::InvalidRequest(details.clone())
        }
        WorkerExecutorError::PermissionDenied { details } => {
            AgentError::PermissionDenied(details.clone())
        }
        WorkerExecutorError::ReentrantCall { details } => {
            AgentError::ReentrantCall(details.clone())
        }
        WorkerExecutorError::ReadOnlyViolation {
            method,
            host_function,
        } => AgentError::ReadOnlyViolation(ReadOnlyViolationError {
            method: method.clone(),
            host_function: host_function.clone(),
        }),
        WorkerExecutorError::InvocationFailed { error, .. }
        | WorkerExecutorError::PreviousInvocationFailed { error, .. } => error.clone(),
        WorkerExecutorError::UnexpectedOplogEntry { divergence } => {
            AgentError::InternalError(divergence.to_string())
        }
        WorkerExecutorError::ComponentParseFailed { .. } => {
            AgentError::InternalError(error.to_string())
        }
        WorkerExecutorError::Runtime { .. }
        | WorkerExecutorError::RecoveryRequired { .. }
        | WorkerExecutorError::Unknown { .. }
        | WorkerExecutorError::AgentCreationFailed { .. }
        | WorkerExecutorError::ComponentNotFound { .. }
        | WorkerExecutorError::ComponentDownloadFailed { .. }
        | WorkerExecutorError::ComponentServiceUnavailable { .. }
        | WorkerExecutorError::ComponentServiceRefused { .. }
        | WorkerExecutorError::GetCurrentVersionOfComponentFailed { .. }
        | WorkerExecutorError::FileSystemError { .. }
        | WorkerExecutorError::InvalidShardId { .. }
        | WorkerExecutorError::ShardingNotReady => AgentError::Unknown(error.to_string()),
        _ => AgentError::InternalError(error.to_string()),
    }
}

pub(in crate::worker) fn recovery_retry_from(error: &WorkerExecutorError) -> Option<OplogIndex> {
    match error {
        WorkerExecutorError::RecoveryRequired { retry_from, .. } => *retry_from,
        WorkerExecutorError::FailedToResumeAgent { reason, .. } => recovery_retry_from(reason),
        _ => None,
    }
}

pub(in crate::worker) fn is_infrastructure_recovery_error(error: &WorkerExecutorError) -> bool {
    match error {
        WorkerExecutorError::FailedToResumeAgent { reason, .. } => {
            is_infrastructure_recovery_error(reason)
        }
        WorkerExecutorError::Runtime { .. }
        | WorkerExecutorError::RecoveryRequired { .. }
        | WorkerExecutorError::Unknown { .. }
        | WorkerExecutorError::AgentCreationFailed { .. }
        | WorkerExecutorError::ComponentNotFound { .. }
        | WorkerExecutorError::ComponentDownloadFailed { .. }
        | WorkerExecutorError::ComponentServiceUnavailable { .. }
        | WorkerExecutorError::ComponentServiceRefused { .. }
        | WorkerExecutorError::GetCurrentVersionOfComponentFailed { .. }
        | WorkerExecutorError::FileSystemError { .. }
        | WorkerExecutorError::InvalidShardId { .. }
        | WorkerExecutorError::ShardingNotReady => true,
        _ => false,
    }
}

fn invocation_error_is_pending(status: &AgentStatusRecord, key: &InvocationId) -> bool {
    status.is_executing(key)
        && (status.status != AgentStatus::Failed
            || status.last_error_kind == Some(OplogErrorKind::Recovery))
        && status.status != AgentStatus::Exited
}

pub(in crate::worker) fn lookup_result_from_cached_result(
    status: &AgentStatusRecord,
    key: &InvocationId,
    result: InvocationResult,
) -> LookupResult {
    match result {
        InvocationResult::Cancelled => {
            LookupResult::Complete(Err(WorkerExecutorError::InvocationCancelled))
        }
        InvocationResult::Cached {
            result: Ok(values), ..
        } => LookupResult::Complete(Ok(values)),
        InvocationResult::Cached {
            result: Err(FailedInvocationResult::Method { error, stderr }),
        } => LookupResult::Complete(Err(method_failure_error(error, stderr))),
        InvocationResult::Cached {
            result:
                Err(FailedInvocationResult::Trap {
                    // Retry marker error entries are persisted before the invocation has
                    // actually finished. While the same idempotency key is still current
                    // and there is no terminal invocation outcome, report it as pending
                    // so lookup callers can observe the eventual result. A recovery
                    // failure makes the agent unavailable but does not finish this invocation.
                    trap_type: TrapType::Error { .. },
                    ..
                }),
        } if invocation_error_is_pending(status, key) => LookupResult::Pending,
        InvocationResult::Cached {
            result:
                Err(FailedInvocationResult::Trap {
                    trap_type: TrapType::Interrupt(InterruptKind::Interrupt(_)),
                    ..
                }),
            ..
        } => LookupResult::Interrupted,
        InvocationResult::Cached {
            result:
                Err(FailedInvocationResult::Trap {
                    trap_type: TrapType::Interrupt(_),
                    ..
                }),
            ..
        } => LookupResult::Pending,
        InvocationResult::Cached {
            result:
                Err(FailedInvocationResult::Trap {
                    trap_type:
                        TrapType::Error {
                            error: AgentError::PermissionDenied(details),
                            ..
                        },
                    ..
                }),
            ..
        } => LookupResult::Complete(Err(WorkerExecutorError::permission_denied(details))),
        InvocationResult::Cached {
            result:
                Err(FailedInvocationResult::Trap {
                    trap_type:
                        TrapType::Error {
                            error: AgentError::ReentrantCall(details),
                            ..
                        },
                    ..
                }),
            ..
        } => LookupResult::Complete(Err(WorkerExecutorError::ReentrantCall { details })),
        InvocationResult::Cached {
            result:
                Err(FailedInvocationResult::Trap {
                    trap_type:
                        TrapType::Error {
                            error: AgentError::InvalidRequest(details),
                            ..
                        },
                    ..
                }),
            ..
        } => LookupResult::Complete(Err(WorkerExecutorError::invalid_request(details))),
        InvocationResult::Cached {
            result:
                Err(FailedInvocationResult::Trap {
                    trap_type:
                        TrapType::Error {
                            error: AgentError::Cancelled,
                            ..
                        },
                    ..
                }),
            ..
        } => LookupResult::Complete(Err(WorkerExecutorError::InvocationCancelled)),
        InvocationResult::Cached {
            result:
                Err(FailedInvocationResult::Trap {
                    trap_type: TrapType::Error { error, .. },
                    stderr,
                }),
            ..
        } => LookupResult::Complete(Err(WorkerExecutorError::InvocationFailed { error, stderr })),
        InvocationResult::Cached {
            result:
                Err(FailedInvocationResult::Trap {
                    trap_type: TrapType::Exit,
                    ..
                }),
            ..
        } => LookupResult::Complete(Err(WorkerExecutorError::runtime("Process exited"))),
        InvocationResult::Lazy { .. } => {
            panic!("Unexpected lazy result after InvocationResult.cache")
        }
    }
}

impl HydratedInvocationResultCache {
    pub(in crate::worker) fn new(capacity: usize) -> Self {
        Self {
            values: HashMap::new(),
            insertion_order: VecDeque::new(),
            capacity,
            unprojected_completions: HashMap::new(),
        }
    }

    /// Whether `key` has a result on the branch of `status`, cached or committed but not yet
    /// folded into it.
    pub(in crate::worker) fn is_complete(
        &self,
        key: &InvocationId,
        status: &AgentStatusRecord,
    ) -> bool {
        self.get_valid(key, status).is_some()
            || self.unprojected_completion_index(key, status).is_some()
    }

    fn unprojected_completion_index(
        &self,
        key: &InvocationId,
        status: &AgentStatusRecord,
    ) -> Option<OplogIndex> {
        self.unprojected_completions
            .get(key)
            .and_then(|completion| {
                (completion.revert_generation == status.invocation_results.revert_generation()
                    && !status
                        .deleted_regions
                        .is_in_deleted_region(completion.oplog_idx))
                .then_some(completion.oplog_idx)
            })
    }

    pub(in crate::worker) fn insert_unprojected_completion(
        &mut self,
        key: InvocationId,
        value: impl Into<Arc<InvocationResult>>,
        revert_generation: u64,
        oplog_idx: OplogIndex,
    ) {
        self.unprojected_completions.insert(
            key,
            UnprojectedCompletion {
                revert_generation,
                oplog_idx,
            },
        );
        self.insert(key, value, revert_generation, oplog_idx);
    }

    /// Forgets the unprojected completions that an attached `status` has folded, or that belong to
    /// another oplog branch.
    pub(in crate::worker) fn release_projected_completions(
        &mut self,
        status: &AgentStatusRecord,
        detached: bool,
    ) {
        if detached {
            return;
        }
        self.unprojected_completions.retain(|_, completion| {
            completion.revert_generation == status.invocation_results.revert_generation()
                && completion.oplog_idx > status.oplog_idx
        });
    }

    pub(in crate::worker) fn get_valid(
        &self,
        key: &InvocationId,
        status: &AgentStatusRecord,
    ) -> Option<(&Arc<InvocationResult>, OplogIndex)> {
        self.values.get(key).and_then(|entry| {
            (entry.revert_generation == status.invocation_results.revert_generation()
                && !status.deleted_regions.is_in_deleted_region(entry.oplog_idx)
                && !background_failure_changed(entry, status.invocation_results.position(key)))
            .then_some((&entry.result, entry.oplog_idx))
        })
    }

    /// Forgets the warm result of `key`, keeping its unprojected completion.
    pub(in crate::worker) fn remove_value(&mut self, key: &InvocationId) {
        if self.values.remove(key).is_some() {
            self.insertion_order.retain(|entry| entry != key);
        }
    }

    #[cfg(test)]
    pub(in crate::worker) fn contains_key(&self, key: &InvocationId) -> bool {
        self.values.contains_key(key)
    }

    pub(in crate::worker) fn insert(
        &mut self,
        key: InvocationId,
        value: impl Into<Arc<InvocationResult>>,
        revert_generation: u64,
        oplog_idx: OplogIndex,
    ) {
        if !self.values.contains_key(&key) {
            self.insertion_order.push_back(key);
        }
        self.values.insert(
            key,
            HydratedInvocationResultCacheEntry {
                result: value.into(),
                revert_generation,
                oplog_idx,
            },
        );
        while self.values.len() > self.capacity {
            if let Some(oldest) = self.insertion_order.pop_front() {
                self.values.remove(&oldest);
            }
        }
    }

    pub(in crate::worker) fn remove(
        &mut self,
        key: &InvocationId,
    ) -> Option<HydratedInvocationResultCacheEntry> {
        self.unprojected_completions.remove(key);
        let result = self.values.remove(key);
        if result.is_some() {
            self.insertion_order.retain(|entry| entry != key);
        }
        result
    }

    pub(in crate::worker) fn clear(&mut self) {
        self.values.clear();
        self.insertion_order.clear();
        self.unprojected_completions.clear();
    }
}

/// The trap of an invocation that the failure `trap_type` of the invocation `key` stops. Only the
/// invocation that a cancel request reached ends cancelled; the others, such as methods queued
/// behind a cancelled constructor, fail.
fn stopped_invocation_trap(key: &InvocationId, trap_type: &TrapType) -> TrapType {
    let mut stopped = trap_type.clone();
    if let TrapType::Error { error, .. } = &mut stopped
        && *error == AgentError::Cancelled
    {
        *error = AgentError::InternalError(format!(
            "The agent failed because its invocation {key} was cancelled"
        ));
    }
    stopped
}

/// The error a waiter receives for a recorded method failure. A method that ended because of a
/// cancel request reads as cancelled.
fn method_failure_error(error: AgentError, stderr: String) -> WorkerExecutorError {
    match error {
        AgentError::Cancelled => WorkerExecutorError::InvocationCancelled,
        error => WorkerExecutorError::InvocationFailed { error, stderr },
    }
}

/// Whether the recent result of a key gained or lost a background failure after its warm entry
/// was cached. A warm result is cached at the last change of its position, so a give-up after it
/// lies above that index.
fn background_failure_changed(
    entry: &HydratedInvocationResultCacheEntry,
    position: Option<&InvocationResultPosition>,
) -> bool {
    let Some(position) = position else {
        return false;
    };
    let cached_failure = matches!(
        entry.result.as_ref(),
        InvocationResult::Cached { result: Ok(output) } if output.background_failure.is_some()
    );
    match position.end {
        InvocationEnd::BackgroundFailed { failure } => failure > entry.oplog_idx,
        _ => cached_failure,
    }
}

impl InvocationResult {
    /// The unread result at `position`, with the oplog index it is cached at: the last change of
    /// the position.
    fn lazy(position: &InvocationResultPosition) -> (Arc<Self>, OplogIndex) {
        let background_failure = match position.end {
            InvocationEnd::BackgroundFailed { failure } => Some(failure),
            _ => None,
        };
        (
            Arc::new(Self::Lazy {
                oplog_idx: position.terminal,
                background_failure,
            }),
            position.last_change(),
        )
    }

    pub async fn cache<T: HasOplog + HasOplogService + HasConfig + HasComponentService>(
        &mut self,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        agent_fingerprint: AgentFingerprint,
        services: &T,
    ) -> Result<(), UnreadableOplog> {
        if let Self::Lazy {
            oplog_idx,
            background_failure,
        } = self
        {
            let oplog_idx = *oplog_idx;
            let background_failure_idx = *background_failure;
            let entry = services.oplog().read(oplog_idx).await?;

            if matches!(entry, OplogEntry::CancelPendingInvocation { .. }) {
                *self = Self::Cancelled;
                return Ok(());
            }

            let result = match entry {
                OplogEntry::AgentInvocationFinished {
                    invocation_id,
                    result,
                    consumed_fuel,
                    component_revision,
                    ..
                } => {
                    let oplog = services.oplog();
                    let invocation_result: AgentInvocationResult = match result {
                        golem_common::model::oplog::FinishedResult::Payload(payload) => oplog
                            .download_payload_classified(payload)
                            .await
                            .map_err(|error| {
                                UnreadableOplog::of_payload(
                                    &owned_agent_id.agent_id,
                                    "invocation result payload",
                                    oplog_idx,
                                    error,
                                )
                            })?,
                        golem_common::model::oplog::FinishedResult::Returned(reference) => {
                            crate::services::oplog::resolve_finished_result(
                                &oplog,
                                oplog_idx,
                                invocation_id,
                                golem_common::model::oplog::FinishedResult::Returned(reference),
                            )
                            .await
                            .map_err(|error| {
                                crate::services::oplog::unreadable_invocation_result(
                                    &owned_agent_id.agent_id,
                                    oplog_idx,
                                    reference,
                                    error,
                                )
                            })?
                        }
                    };
                    let background_failure = match background_failure_idx {
                        Some(failure_idx) => Some(
                            read_background_failure(
                                services,
                                owned_agent_id,
                                agent_mode,
                                failure_idx,
                            )
                            .await?,
                        ),
                        None => None,
                    };
                    Ok(AgentInvocationOutput {
                        result: invocation_result,
                        consumed_fuel: Some(consumed_fuel as u64),
                        invocation_status: None,
                        component_revision: Some(component_revision),
                        agent_id: None,
                        idempotency_key: None,
                        // `oplog_idx` is the index of the matched
                        // `AgentInvocationFinished` entry. The fingerprint is
                        // the current worker's per-instance fingerprint: the
                        // oplog is owned by a single worker instance, so any
                        // `AgentInvocationFinished` we read from it was
                        // necessarily produced by that instance.
                        oplog_index: Some(oplog_idx),
                        agent_fingerprint: Some(agent_fingerprint),
                        background_failure,
                    })
                }
                OplogEntry::AgentInvocationFailed { error, .. } => {
                    let stderr =
                        recover_stderr_logs(services, owned_agent_id, agent_mode, oplog_idx).await;
                    Err(FailedInvocationResult::Method { error, stderr })
                }
                OplogEntry::Error {
                    error, retry_from, ..
                } => {
                    let stderr =
                        recover_stderr_logs(services, owned_agent_id, agent_mode, oplog_idx).await;
                    Err(FailedInvocationResult::Trap {
                        trap_type: TrapType::Error {
                            error,
                            retry_from,
                            semantic_trap_retry_override: None,
                            provenance: crate::model::FailureProvenance::Host,
                        },
                        stderr,
                    })
                }
                OplogEntry::Interrupted { .. } => Err(FailedInvocationResult::Trap {
                    trap_type: TrapType::Interrupt(InterruptKind::Interrupt(Timestamp::now_utc())),
                    stderr: "".to_string(),
                }),
                OplogEntry::Exited { .. } => Err(FailedInvocationResult::Trap {
                    trap_type: TrapType::Exit,
                    stderr: "".to_string(),
                }),
                _ => {
                    return Err(not_a_terminal(
                        owned_agent_id,
                        "invocation result index",
                        oplog_idx,
                    ));
                }
            };

            *self = Self::Cached { result }
        }
        Ok(())
    }
}

/// The background failure recorded at `failure_idx`: the give-up `Error` or `Exited` of a
/// [`InvocationEnd::BackgroundFailed`] result.
async fn read_background_failure<
    T: HasOplog + HasOplogService + HasConfig + HasComponentService,
>(
    services: &T,
    owned_agent_id: &OwnedAgentId,
    agent_mode: AgentMode,
    failure_idx: OplogIndex,
) -> Result<BackgroundFailure, UnreadableOplog> {
    match services.oplog().read(failure_idx).await? {
        OplogEntry::Error { error, .. } => {
            let stderr =
                recover_stderr_logs(services, owned_agent_id, agent_mode, failure_idx).await;
            Ok(BackgroundFailure::Trapped { error, stderr })
        }
        OplogEntry::Exited { .. } => Ok(BackgroundFailure::Exited),
        _ => Err(not_a_terminal(
            owned_agent_id,
            "background failure index",
            failure_idx,
        )),
    }
}

/// The read error for a persisted index of `source` that names a readable entry of another
/// kind. The index does not name the entry that it must name, so every read gives the same
/// error: the oplog of the agent is unreadable at `index`.
fn not_a_terminal(
    owned_agent_id: &OwnedAgentId,
    source: &'static str,
    index: OplogIndex,
) -> UnreadableOplog {
    UnreadableOplog::new(
        &owned_agent_id.agent_id,
        crate::services::oplog::OplogReadError::corruption(
            crate::services::oplog::OplogReadSource::Other(source),
            format!(
                "the entry at oplog index {index} is not the terminal entry that {source} names"
            ),
        ),
    )
}

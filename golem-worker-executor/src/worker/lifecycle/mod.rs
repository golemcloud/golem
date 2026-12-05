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

use golem_common::model::InvocationId;
use golem_common::model::caller::Caller;

use super::invocation_loop::{EphemeralStart, ephemeral_start_decision};
use super::{RetirementReason, Worker};
use crate::services::oplog::retention::OplogRetention;
use crate::services::{HasAll, HasOplogService, HasWorkerService};
use crate::workerctx::WorkerCtx;
use golem_common::model::AgentStatusRecord;
use golem_common::model::InterruptKind;
use golem_common::model::agent::{AgentMode, ParsedAgentKey};
use golem_common::model::agent::{ResolvedRevert, RevertWorkerTarget};
use golem_common::model::component::{ComponentRevision, PluginPriority};
use golem_common::model::oplog::{
    CancelInvocationControl, ControlAction, OplogEntry, OplogErrorKind, OplogIndex, ResumeControl,
};
use golem_common::model::{
    AgentFingerprint, AgentStatus, OwnedAgentId, PendingUpdateKind, Timestamp,
};
use golem_schema::Empty;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use tracing::{debug, info, warn};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateMode {
    Automatic,
    Manual,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InterruptDecision {
    Ignore,
    Interrupt,
    Restart,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ResumeDecision {
    Start,
    ForceStart,
    Reject,
    PreviousFailed,
    PreviousExited,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UpdateDecision {
    Ignore,
    Queue,
    QueueAndStart,
    QueueAndRestart,
}

/// A management control that the guard decides under the instance lock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ManagementControl {
    Interrupt { recover_immediately: bool },
    Resume { force: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ManagementDecision {
    Interrupt(InterruptDecision),
    Resume(ResumeDecision),
    /// The shell is retiring, claimed by a revert or a retirement. Record nothing on it, wait for
    /// the claim to end, and decide again on the shell that replaces it.
    Superseded,
}

/// Decides a management control on one shell. A lost shard comes first and is the routing miss
/// that sends the caller to the shard's new owner; a retiring shell is `Superseded`; otherwise
/// the status decides.
fn management_decision(
    control: ManagementControl,
    status: &AgentStatus,
    last_error_kind: Option<OplogErrorKind>,
    retiring: bool,
    lost_shard: bool,
) -> Result<ManagementDecision, WorkerExecutorError> {
    if lost_shard {
        return Err(WorkerExecutorError::ShardingNotReady);
    }
    if retiring {
        return Ok(ManagementDecision::Superseded);
    }
    Ok(match control {
        ManagementControl::Interrupt {
            recover_immediately,
        } => ManagementDecision::Interrupt(interrupt_decision(status, recover_immediately)),
        ManagementControl::Resume { force } => {
            ManagementDecision::Resume(resume_decision(status, last_error_kind, force))
        }
    })
}

fn interrupt_decision(status: &AgentStatus, recover_immediately: bool) -> InterruptDecision {
    match status {
        AgentStatus::Exited
        | AgentStatus::Idle
        | AgentStatus::Failed
        | AgentStatus::Interrupted
        | AgentStatus::Sandboxed => InterruptDecision::Ignore,
        AgentStatus::Running | AgentStatus::Suspended | AgentStatus::Retrying
            if recover_immediately =>
        {
            InterruptDecision::Restart
        }
        AgentStatus::Running | AgentStatus::Suspended | AgentStatus::Retrying => {
            InterruptDecision::Interrupt
        }
    }
}

fn resume_decision(
    status: &AgentStatus,
    last_error_kind: Option<OplogErrorKind>,
    force: bool,
) -> ResumeDecision {
    match status {
        AgentStatus::Failed if force && last_error_kind == Some(OplogErrorKind::Recovery) => {
            ResumeDecision::ForceStart
        }
        AgentStatus::Failed => ResumeDecision::PreviousFailed,
        AgentStatus::Exited => ResumeDecision::PreviousExited,
        AgentStatus::Sandboxed => ResumeDecision::Reject,
        AgentStatus::Suspended
        | AgentStatus::Interrupted
        | AgentStatus::Idle
        | AgentStatus::Retrying => ResumeDecision::Start,
        _ if force => ResumeDecision::ForceStart,
        _ => ResumeDecision::Reject,
    }
}

fn update_decision(status: &AgentStatus, mode: UpdateMode, disable_wakeup: bool) -> UpdateDecision {
    match mode {
        UpdateMode::Automatic => match status {
            AgentStatus::Exited | AgentStatus::Sandboxed => UpdateDecision::Ignore,
            AgentStatus::Interrupted
            | AgentStatus::Suspended
            | AgentStatus::Retrying
            | AgentStatus::Failed => {
                if disable_wakeup {
                    UpdateDecision::Queue
                } else {
                    UpdateDecision::QueueAndStart
                }
            }
            AgentStatus::Running | AgentStatus::Idle => UpdateDecision::QueueAndRestart,
        },
        UpdateMode::Manual => {
            if disable_wakeup {
                UpdateDecision::Queue
            } else {
                UpdateDecision::QueueAndStart
            }
        }
    }
}

/// The automatic update decision for a never-live agent. Its folded status says only where its
/// history stops; it runs no live work to interrupt. So every update queues and starts a replay,
/// except for an exited agent and with `disable_wakeup`.
fn never_live_update_decision(status: &AgentStatus, disable_wakeup: bool) -> UpdateDecision {
    match status {
        AgentStatus::Exited => UpdateDecision::Ignore,
        _ if disable_wakeup => UpdateDecision::Queue,
        _ => UpdateDecision::QueueAndStart,
    }
}

pub(super) fn has_duplicate_pending_update(
    status: &golem_common::model::AgentStatusRecord,
    target_revision: ComponentRevision,
) -> bool {
    status.pending_updates.iter().any(|update| {
        matches!(
            update.kind,
            PendingUpdateKind::Automatic | PendingUpdateKind::SnapshotAssistedAutomatic(_)
        ) && update.target_revision == target_revision
    })
}

impl<Ctx: WorkerCtx> Worker<Ctx> {
    pub(crate) async fn ensure_management_fingerprint(
        &self,
        expected_fingerprint: Option<AgentFingerprint>,
    ) -> Result<(), WorkerExecutorError> {
        let _instance = self.instance.lock().await;
        if expected_fingerprint
            .is_some_and(|expected| expected != self.get_initial_worker_metadata().fingerprint)
        {
            return Err(WorkerExecutorError::worker_not_found(
                self.owned_agent_id.agent_id(),
            ));
        }
        Ok(())
    }

    pub(super) async fn get_existing_suspended<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
    ) -> Result<std::sync::Arc<Self>, WorkerExecutorError>
    where
        T: HasAll<Ctx> + Send + Sync + Clone + 'static,
    {
        deps.active_agents()
            .get_existing(deps, owned_agent_id)
            .await
    }

    pub async fn delete<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: AgentFingerprint,
    ) -> Result<(), WorkerExecutorError>
    where
        T: HasAll<Ctx> + Send + Sync + Clone + 'static,
    {
        let mut worker = Self::get_existing_suspended(deps, owned_agent_id).await?;
        let fingerprint = worker.get_initial_worker_metadata().fingerprint;
        loop {
            if let Some(outcome) = worker.start_deletion(expected_fingerprint).await? {
                return outcome.handle().wait().await;
            }
            worker = match Self::get_existing_suspended(deps, owned_agent_id).await {
                Ok(worker) if worker.get_initial_worker_metadata().fingerprint == fingerprint => {
                    worker
                }
                Ok(_) | Err(WorkerExecutorError::AgentNotFound { .. }) => return Ok(()),
                Err(error) => return Err(error),
            };
        }
    }

    /// Interrupts the agent, or restarts it as after a crash with `recover_immediately`.
    ///
    /// The decision, the `Control` that records `requester`, and the claim of the effect happen
    /// in one hold of the instance lock, which a revert also holds when it claims the shell. A
    /// request that finds the shell retiring records nothing on it, waits for the claim that
    /// retired it, and is decided again on the shell that replaced it.
    pub async fn interrupt<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        recover_immediately: bool,
        expected_fingerprint: Option<AgentFingerprint>,
        requester: Caller,
    ) -> Result<(), WorkerExecutorError>
    where
        T: HasAll<Ctx> + Send + Sync + Clone + 'static,
    {
        let control = ManagementControl::Interrupt {
            recover_immediately,
        };
        let action = if recover_immediately {
            ControlAction::SimulateCrash(Empty {})
        } else {
            ControlAction::Interrupt(Empty {})
        };
        let mut worker = match Self::get_existing_suspended(deps, owned_agent_id).await {
            Ok(worker) => worker,
            Err(WorkerExecutorError::AgentNotFound { .. }) => return Ok(()),
            Err(error) => return Err(error),
        };
        loop {
            worker
                .ensure_management_fingerprint(expected_fingerprint)
                .await?;
            // A running deletion that already stopped the state actor answers as a missing agent.
            if let Err(error) = worker.try_get_latest_worker_metadata().await {
                return if worker.answers_as_deleted().await {
                    Ok(())
                } else {
                    Err(error)
                };
            }
            // A deletion that failed before it removed the durable state keeps the agent, and is
            // refused. A running deletion, or one past that stage, answers as a missing agent
            // below; a lost shard keeps the routing miss that the guard gives.
            if !worker.retired_for_lost_shard()
                && worker.deletion_owns_retirement().await
                && !worker.answers_as_deleted().await
            {
                return Err(WorkerExecutorError::invalid_request(
                    "Worker is being deleted",
                ));
            }

            let instance_guard = worker.lock_non_stopping_worker().await;
            let status = match worker.state_actor.try_status().await {
                Ok(status) => status,
                Err(error) => {
                    drop(instance_guard);
                    if worker.answers_as_deleted().await {
                        return Ok(());
                    }
                    return Err(worker.status_read_error(error).await);
                }
            };
            let decision = management_decision(
                control,
                &status.status,
                status.last_error_kind,
                worker.owner_retirement_requested.is_cancelled(),
                worker.retired_for_lost_shard(),
            )?;
            match decision {
                ManagementDecision::Superseded => {
                    drop(instance_guard);
                    worker = match worker.next_shell(deps, &action).await {
                        Ok(next) => next,
                        Err(WorkerExecutorError::AgentNotFound { .. }) => return Ok(()),
                        Err(error) => return Err(error),
                    };
                }
                ManagementDecision::Interrupt(InterruptDecision::Ignore) => {
                    match status.status {
                        AgentStatus::Exited => {
                            warn!("Attempted interrupting worker which already exited")
                        }
                        AgentStatus::Idle => warn!("Attempted interrupting worker which is idle"),
                        AgentStatus::Failed => {
                            warn!("Attempted interrupting worker which is failed")
                        }
                        AgentStatus::Interrupted => {
                            warn!("Attempted interrupting worker which is already interrupted")
                        }
                        AgentStatus::Sandboxed => {
                            warn!("Attempted interrupting a sandboxed worker")
                        }
                        _ => unreachable!(),
                    }
                    return Ok(());
                }
                ManagementDecision::Interrupt(InterruptDecision::Interrupt) => {
                    match status.status {
                        AgentStatus::Suspended => debug!("Marking suspended worker as interrupted"),
                        AgentStatus::Retrying => {
                            debug!("Marking worker scheduled to be retried as interrupted")
                        }
                        _ => {}
                    }
                    worker
                        .add_and_commit_oplog_internal(
                            &instance_guard,
                            OplogEntry::control(Box::new(requester), action.clone()),
                            None,
                        )
                        .await?;
                    // The claim: a revert that comes later finds the shell retiring.
                    let interrupt_kind = InterruptKind::Interrupt(Timestamp::now_utc());
                    worker.record_retirement(interrupt_kind, RetirementReason::Requested);
                    drop(instance_guard);
                    worker.after_control_claim(&action).await;
                    return worker
                        .interrupt_and_retire(interrupt_kind, RetirementReason::Requested)
                        .await;
                }
                ManagementDecision::Interrupt(InterruptDecision::Restart) => {
                    // As `queue_interrupt`: never wait for the interrupt state while holding the
                    // instance lock. A busy state is decided again from the start.
                    let Some(mut interrupts) = worker.interrupt_signal.try_lock() else {
                        drop(instance_guard);
                        tokio::task::yield_now().await;
                        continue;
                    };
                    // A pending terminal, or one this generation already claimed, refuses the
                    // restart. A refused request records nothing and has no effect.
                    if !interrupts.accepts(InterruptKind::Restart) {
                        warn!("Attempted simulating a crash of a worker that is already stopping");
                        return Ok(());
                    }
                    worker
                        .add_and_commit_oplog_internal(
                            &instance_guard,
                            OplogEntry::control(Box::new(requester), action.clone()),
                            None,
                        )
                        .await?;
                    let pending = register_interrupt_request(
                        &mut interrupts,
                        &worker.interrupt_establishment_tail,
                        InterruptKind::Restart,
                        false,
                        UnloadRequest::ordinary(UnloadReason::from_interrupt(
                            InterruptKind::Restart,
                        )),
                    );
                    let was_running = instance_guard.running_runtime().is_some();
                    drop(interrupts);
                    drop(instance_guard);
                    worker.after_control_claim(&action).await;
                    if let Some(pending) = pending
                        && let Some(mut await_interruption) = worker
                            .start_interrupt_establishment(pending, was_running)
                            .await
                            .expect("worker interruption establishment task failed")?
                    {
                        await_interruption.recv().await.unwrap();
                    }
                    return Ok(());
                }
                ManagementDecision::Resume(_) => unreachable!("an interrupt decides no resume"),
            }
        }
    }

    /// What a failed status read under the management guard answers, as
    /// [`Self::try_get_last_known_status`] answers it. Called after the guard is dropped.
    async fn status_read_error(&self, error: WorkerExecutorError) -> WorkerExecutorError {
        if self.retired_for_lost_shard() {
            self.retirement_error()
        } else if self.deletion_owns_retirement().await {
            WorkerExecutorError::invalid_request("Worker is being deleted")
        } else {
            error
        }
    }

    /// The shell that replaces this retiring one, once the claim that retired it has ended: the
    /// shared stop of a recorded retirement, then a revert's hold of `owner_cleanup`, which it
    /// keeps until it has removed the shell from `ActiveAgents`. When the cache still gives this
    /// shell, answers as a retired shell does.
    async fn next_shell<T>(
        self: &Arc<Self>,
        deps: &T,
        action: &ControlAction,
    ) -> Result<Arc<Self>, WorkerExecutorError>
    where
        T: HasAll<Ctx> + Send + Sync + Clone + 'static,
    {
        if let Some(hook) = Ctx::management_control_hook(&self.extra_deps()) {
            hook.superseded(&self.owned_agent_id, action).await;
        }
        if let Some(retirement) = self.owner_retirement.get() {
            let _ = self
                .interrupt_and_retire(retirement.kind, RetirementReason::Requested)
                .await;
        }
        drop(self.owner_cleanup.lock().await);
        let next = Self::get_existing_suspended(deps, &self.owned_agent_id).await?;
        if Arc::ptr_eq(&next, self) {
            return Err(self.retirement_error());
        }
        Ok(next)
    }

    async fn after_control_claim(&self, action: &ControlAction) {
        if let Some(hook) = Ctx::management_control_hook(&self.extra_deps()) {
            hook.after_control_claim(&self.owned_agent_id, action).await;
        }
    }

    /// Resumes the agent. Decided, recorded as a `Control` by `requester`, and started in one
    /// hold of the instance lock, as [`Self::interrupt`] is.
    pub async fn resume<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        force: bool,
        expected_fingerprint: Option<AgentFingerprint>,
        requester: Caller,
    ) -> Result<(), WorkerExecutorError>
    where
        T: HasAll<Ctx> + Send + Sync + Clone + 'static,
    {
        let action = ControlAction::Resume(ResumeControl { force });
        let mut worker = Self::get_existing_suspended(deps, owned_agent_id).await?;
        let (worker, status, decision) = loop {
            worker
                .ensure_management_fingerprint(expected_fingerprint)
                .await?;
            worker.ensure_component_agent_ingress("resume")?;
            *worker.last_resume_request.lock().await = Timestamp::now_utc();
            let instance_guard = worker.lock_non_stopping_worker().await;
            let status = match worker.state_actor.try_status().await {
                Ok(status) => status,
                Err(error) => {
                    drop(instance_guard);
                    return Err(worker.status_read_error(error).await);
                }
            };
            match management_decision(
                ManagementControl::Resume { force },
                &status.status,
                status.last_error_kind,
                worker.owner_retirement_requested.is_cancelled(),
                worker.retired_for_lost_shard(),
            )? {
                ManagementDecision::Superseded => {
                    drop(instance_guard);
                    worker = worker.next_shell(deps, &action).await?;
                }
                ManagementDecision::Resume(
                    decision @ (ResumeDecision::Start | ResumeDecision::ForceStart),
                ) => {
                    match decision {
                        ResumeDecision::Start => info!(
                            "Activating {:?} worker {owned_agent_id} due to explicit resume request",
                            status.status
                        ),
                        _ => info!(
                            "Force activating {:?} worker {owned_agent_id} due to explicit resume request",
                            status.status
                        ),
                    }
                    // A start that is refused whatever the agent's work records nothing: a
                    // reconstructed ephemeral agent is never started again, a shell whose
                    // cleanup failed is not started before the failure is repaired, and a
                    // never-live agent starts only for a pending update.
                    worker.ensure_may_start(&instance_guard)?;
                    if !status.may_start() {
                        return Err(WorkerExecutorError::AgentNeverLive {
                            agent_id: owned_agent_id.agent_id,
                        });
                    }
                    if let super::WorkerInstance::Inactive(error) = instance_guard.state() {
                        return Err(error.clone());
                    }
                    if let Some(error) = instance_guard.cleanup_failure() {
                        return Err(error.clone());
                    }
                    worker
                        .add_and_commit_oplog_internal(
                            &instance_guard,
                            OplogEntry::control(Box::new(requester), action.clone()),
                            None,
                        )
                        .await?;
                    Self::start_if_needed_locked(&worker, instance_guard, 0, None).await?;
                    worker.after_control_claim(&action).await;
                    return Ok(());
                }
                ManagementDecision::Resume(decision) => {
                    drop(instance_guard);
                    break (worker, status, decision);
                }
                ManagementDecision::Interrupt(_) => unreachable!("a resume decides no interrupt"),
            }
        };

        match decision {
            ResumeDecision::PreviousFailed => {
                // An unreadable history gives its read error, not a prior failure.
                let error_and_retry_count = Ctx::get_last_error_and_retry_count(
                    deps,
                    owned_agent_id,
                    worker.agent_mode(),
                    &status,
                )
                .await?;
                if let Some(last_error) = error_and_retry_count {
                    return if status.last_error_kind
                        == Some(golem_common::model::oplog::OplogErrorKind::Recovery)
                    {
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
                    };
                }
                Err(WorkerExecutorError::runtime(
                    "Previous invocation failed, but failed to get error details",
                ))
            }
            ResumeDecision::PreviousExited => Err(WorkerExecutorError::PreviousInvocationExited),
            ResumeDecision::Start | ResumeDecision::ForceStart => {
                unreachable!("a start is recorded and started under the guard")
            }
            ResumeDecision::Reject => Err(WorkerExecutorError::invalid_request(format!(
                "Worker {agent_id} is not suspended, interrupted, idle, or retrying",
                agent_id = owned_agent_id.agent_id
            ))),
        }
    }

    pub async fn update<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        mode: UpdateMode,
        target_revision: ComponentRevision,
        disable_wakeup: bool,
        caller: Caller,
        expected_fingerprint: Option<AgentFingerprint>,
    ) -> Result<OplogIndex, WorkerExecutorError>
    where
        T: HasAll<Ctx> + Send + Sync + Clone + 'static,
    {
        // The caller of the request is the requester of the update: every `PendingUpdate` of the
        // attempt records it.
        let requester = caller;
        let worker = Self::get_existing_suspended(deps, owned_agent_id).await?;
        worker
            .ensure_management_fingerprint(expected_fingerprint)
            .await?;
        let metadata = worker.try_get_latest_worker_metadata().await?;
        worker.ensure_component_agent_ingress("update")?;
        if worker.deletion_owns_retirement().await {
            return Err(WorkerExecutorError::invalid_request(
                "Worker is being deleted",
            ));
        }

        let never_live = metadata.last_known_status.never_live;
        // A never-live agent replays its history on its current revision too. A manual update is
        // refused as never-live: it runs the save hook as a live invocation of the current
        // instance, and a never-live agent runs no guest code live, also not a read-only hook.
        if never_live && mode == UpdateMode::Manual {
            return Err(WorkerExecutorError::AgentNeverLive {
                agent_id: owned_agent_id.agent_id,
            });
        }
        // A request that stored its update and then failed to read the status after it is
        // retried by its caller. The duplicate checks and the decision read a repaired status, so
        // the retry finds the stored update instead of a status that lags behind it.
        let status = worker.try_get_repaired_status().await?;
        if !never_live && status.component_revision == target_revision {
            return Err(WorkerExecutorError::invalid_request(
                "Worker is already at the target version",
            ));
        }

        if metadata.agent_mode == AgentMode::Ephemeral {
            return Err(WorkerExecutorError::invalid_request(
                "Ephemeral workers cannot be updated",
            ));
        }

        // A worker's durable agent mode selects its oplog namespace and cannot change across
        // component revisions. Unknown revisions are still queued so the update loop records the
        // canonical FailedUpdate entry. Automatic updates defer every target lookup until their
        // replay strategy has been durably selected at the queue head and validated.
        if mode != UpdateMode::Automatic
            && let Ok(target_component_metadata) = deps
                .component_service()
                .get_metadata(metadata.component_id, Some(target_revision))
                .await
            && let Some(agent_type_name) = &metadata.agent_type_name
            && let Some(target_agent_type) = target_component_metadata
                .metadata
                .find_agent_type_by_name_ref(agent_type_name)
            && let Some(constructor_parameters) = &metadata.constructor_parameters
            && ParsedAgentKey::parse_parameters(
                agent_type_name,
                constructor_parameters,
                target_agent_type,
            )
            .is_ok()
        {
            let persisted_mode = metadata.agent_mode;
            if target_agent_type.mode != persisted_mode {
                return Err(WorkerExecutorError::invalid_request(format!(
                    "Cannot update worker {} from {:?} to component revision {}: the agent type \
                     '{}' has mode {:?} in the target revision but the worker was created with \
                     mode {:?}. Changing an agent type's mode across revisions is not supported.",
                    owned_agent_id,
                    persisted_mode,
                    target_revision,
                    agent_type_name,
                    target_agent_type.mode,
                    persisted_mode,
                )));
            }
        }

        match mode {
            UpdateMode::Automatic => {
                if has_duplicate_pending_update(&status, target_revision) {
                    return Err(WorkerExecutorError::invalid_request(
                        "The same update is already in progress",
                    ));
                }
            }
            UpdateMode::Manual => {
                if status.pending_invocations.iter().any(|invocation| {
                    invocation.manual_update_target_revision == Some(target_revision)
                }) {
                    return Err(WorkerExecutorError::invalid_request(
                        "The same update is already in progress",
                    ));
                }
            }
        }

        let decision = if never_live {
            never_live_update_decision(&status.status, disable_wakeup)
        } else {
            update_decision(&status.status, mode, disable_wakeup)
        };
        match (mode, decision) {
            (UpdateMode::Automatic, UpdateDecision::Ignore) => Err(
                WorkerExecutorError::invalid_request("Cannot update an exited worker"),
            ),
            (UpdateMode::Automatic, decision) => {
                debug!("Enqueuing update");
                let update_attempt_index = worker
                    .enqueue_automatic_update(target_revision, requester)
                    .await?;

                match decision {
                    UpdateDecision::Queue => {
                        debug!("Skipping worker activation due to disable_wakeup flag")
                    }
                    UpdateDecision::QueueAndStart => {
                        debug!("Resuming initialization to perform the update");
                        Self::activate_admitted_update(worker, update_attempt_index).await?;
                    }
                    UpdateDecision::QueueAndRestart => {
                        debug!("Enqueued update for running worker");
                        worker.set_interrupting(InterruptKind::Restart).await?;
                        debug!("Interrupted running worker for update");
                    }
                    UpdateDecision::Ignore => unreachable!(),
                }
                Ok(update_attempt_index)
            }
            (UpdateMode::Manual, decision) => {
                let update_attempt_index = worker
                    .enqueue_manual_update(target_revision, requester)
                    .await?;

                match decision {
                    UpdateDecision::Queue => {
                        debug!("Skipping worker activation due to disable_wakeup flag")
                    }
                    UpdateDecision::QueueAndStart => {
                        Self::start_if_needed(worker).await?;
                    }
                    UpdateDecision::Ignore | UpdateDecision::QueueAndRestart => unreachable!(),
                }
                Ok(update_attempt_index)
            }
        }
    }

    pub async fn revert<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        target: RevertWorkerTarget,
        resolved_revert: Option<ResolvedRevert>,
        expected_fingerprint: Option<AgentFingerprint>,
        requester: Caller,
    ) -> Result<(), WorkerExecutorError>
    where
        T: HasAll<Ctx> + Send + Sync + Clone + 'static,
    {
        let worker = Self::get_existing_suspended(deps, owned_agent_id).await?;
        worker
            .ensure_management_fingerprint(expected_fingerprint)
            .await?;
        worker.ensure_component_agent_ingress("revert")?;
        worker
            .revert_internal(target, resolved_revert, requester)
            .await
    }

    pub async fn resolve_revert_last_invocations<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        number_of_invocations: u64,
    ) -> Result<ResolvedRevert, WorkerExecutorError>
    where
        T: HasWorkerService + HasOplogService,
    {
        let identity = deps
            .worker_service()
            .resolve_agent_identity(owned_agent_id)
            .await?
            .ok_or_else(|| WorkerExecutorError::worker_not_found(owned_agent_id.agent_id()))?;
        let agent_mode = identity.agent_mode;

        let oplog_service = deps.oplog_service();
        let last_index = oplog_service
            .get_last_index(owned_agent_id, agent_mode)
            .await?;
        let retention = oplog_service.retention(owned_agent_id, agent_mode).await?;
        let read = |index: OplogIndex| {
            let oplog_service = oplog_service.clone();
            async move {
                oplog_service
                    .read_exact(owned_agent_id, agent_mode, index, 1)
                    .await?
                    .remove(&index)
                    .ok_or_else(|| {
                        WorkerExecutorError::invalid_request(format!(
                            "Could not read oplog entry {index} while resolving revert"
                        ))
                    })
            }
        };
        cut_point::cut_before_last_invocations(read, retention, last_index, number_of_invocations)
            .await?
            .map(|last_oplog_index| ResolvedRevert { last_oplog_index })
            .ok_or_else(|| {
                WorkerExecutorError::invalid_request(format!(
                    "Could not find {number_of_invocations} invocations to revert"
                ))
            })
    }

    pub async fn activate_plugin<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        plugin_priority: PluginPriority,
        expected_fingerprint: Option<AgentFingerprint>,
        requester: Caller,
    ) -> Result<(), WorkerExecutorError>
    where
        T: HasAll<Ctx> + Send + Sync + Clone + 'static,
    {
        Self::set_plugin_activation(
            deps,
            owned_agent_id,
            plugin_priority,
            true,
            expected_fingerprint,
            requester,
        )
        .await
    }

    pub async fn deactivate_plugin<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        plugin_priority: PluginPriority,
        expected_fingerprint: Option<AgentFingerprint>,
        requester: Caller,
    ) -> Result<(), WorkerExecutorError>
    where
        T: HasAll<Ctx> + Send + Sync + Clone + 'static,
    {
        Self::set_plugin_activation(
            deps,
            owned_agent_id,
            plugin_priority,
            false,
            expected_fingerprint,
            requester,
        )
        .await
    }

    async fn set_plugin_activation<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        plugin_priority: PluginPriority,
        activate: bool,
        expected_fingerprint: Option<AgentFingerprint>,
        requester: Caller,
    ) -> Result<(), WorkerExecutorError>
    where
        T: HasAll<Ctx> + Send + Sync + Clone + 'static,
    {
        let worker = Self::get_existing_suspended(deps, owned_agent_id).await?;
        worker
            .ensure_management_fingerprint(expected_fingerprint)
            .await?;
        worker.ensure_component_agent_ingress("plugin change")?;
        let metadata = worker.try_get_latest_worker_metadata().await?;
        if worker.deletion_owns_retirement().await {
            return Err(WorkerExecutorError::invalid_request(
                "Worker is being deleted",
            ));
        }
        let component_metadata = deps
            .component_service()
            .get_metadata(
                metadata.component_id,
                Some(metadata.last_known_status.component_revision),
            )
            .await?;
        let installation_id = component_metadata
            .metadata
            .owner_plugins(metadata.owner_kind, metadata.agent_type_name.as_ref())
            .and_then(|plugins| {
                plugins
                    .iter()
                    .find(|installation| installation.priority == plugin_priority)
            })
            .map(|installation| installation.installation_id)
            .ok_or_else(|| {
                WorkerExecutorError::invalid_request(
                    "Plugin installation does not belong to this worker's component",
                )
            })?;

        let is_active = metadata
            .last_known_status
            .active_plugins
            .contains(&installation_id);
        if activate == is_active {
            if activate {
                warn!("Plugin is already activated");
            } else {
                warn!("Plugin is already deactivated");
            }
            return Ok(());
        }

        if activate {
            worker
                .activate_plugin_internal(installation_id, requester)
                .await
        } else {
            worker
                .deactivate_plugin_internal(installation_id, requester)
                .await
        }
    }
}

/// The error of a revert whose stream fork cut failed. A cut that the revert cannot make is an
/// invalid request. A cut that reads below the retained start fails as expired. Other stream
/// failures give a runtime error.
fn revert_cut_error(
    error: crate::durable_host::durable_stream::StreamStoreError,
) -> WorkerExecutorError {
    use crate::durable_host::durable_stream::StreamStoreError;
    match error {
        StreamStoreError::InvalidOffset(_) => {
            WorkerExecutorError::invalid_request(error.to_string())
        }
        StreamStoreError::Unreadable(unreadable)
            if matches!(
                unreadable.error,
                crate::services::oplog::OplogReadError::Expired { .. }
            ) =>
        {
            unreadable.into()
        }
        _ => WorkerExecutorError::runtime(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::{
        AgentStatusRecord, AssistedSelection, PendingUpdateRef, UsableAutomaticSnapshot,
    };
    use test_r::test;

    const STATUSES: [AgentStatus; 8] = [
        AgentStatus::Running,
        AgentStatus::Idle,
        AgentStatus::Suspended,
        AgentStatus::Interrupted,
        AgentStatus::Retrying,
        AgentStatus::Failed,
        AgentStatus::Exited,
        AgentStatus::Sandboxed,
    ];

    #[path = "retention/tests.rs"]
    mod retention;

    #[test]
    fn automatic_update_duplicates_are_kind_scoped() {
        let target_revision = ComponentRevision::new(3).unwrap();
        let mut status = AgentStatusRecord::default();
        status.pending_updates.push_back(PendingUpdateRef {
            timestamp: Timestamp::now_utc(),
            oplog_index: OplogIndex::from_u64(5),
            admission_index: OplogIndex::from_u64(5),
            target_revision,
            kind: PendingUpdateKind::Automatic,
        });

        assert!(has_duplicate_pending_update(&status, target_revision));

        status.pending_updates.push_back(PendingUpdateRef {
            timestamp: Timestamp::now_utc(),
            oplog_index: OplogIndex::from_u64(6),
            admission_index: OplogIndex::from_u64(6),
            target_revision,
            kind: PendingUpdateKind::SnapshotAssistedAutomatic(Box::new(AssistedSelection {
                source_revision_start_index: OplogIndex::INITIAL,
                snapshot: UsableAutomaticSnapshot {
                    index: OplogIndex::from_u64(4),
                    component_revision: ComponentRevision::new(2).unwrap(),
                    filesystem_snapshot: None,
                    bootstrap: None,
                },
            })),
        });
        assert!(has_duplicate_pending_update(&status, target_revision));
    }

    /// A lost shard is the routing miss for every control and status, also on a retiring shell;
    /// a retiring shell is superseded for every control and status, `Running` too; otherwise the
    /// status decides as the interrupt and resume policies do.
    #[test]
    fn management_decision_covers_every_control_status_and_claim() {
        use InterruptDecision as I;
        use ManagementDecision as M;
        use ResumeDecision as R;
        let controls = [
            ManagementControl::Interrupt {
                recover_immediately: false,
            },
            ManagementControl::Interrupt {
                recover_immediately: true,
            },
            ManagementControl::Resume { force: false },
            ManagementControl::Resume { force: true },
        ];
        // One row per status, in the order of `STATUSES`; one column per control, in the order
        // of `controls`. The last error is a recovery error, so a forced resume of a failed agent
        // starts it.
        let free: [[ManagementDecision; 4]; 8] = [
            [
                M::Interrupt(I::Interrupt),
                M::Interrupt(I::Restart),
                M::Resume(R::Reject),
                M::Resume(R::ForceStart),
            ],
            [
                M::Interrupt(I::Ignore),
                M::Interrupt(I::Ignore),
                M::Resume(R::Start),
                M::Resume(R::Start),
            ],
            [
                M::Interrupt(I::Interrupt),
                M::Interrupt(I::Restart),
                M::Resume(R::Start),
                M::Resume(R::Start),
            ],
            [
                M::Interrupt(I::Ignore),
                M::Interrupt(I::Ignore),
                M::Resume(R::Start),
                M::Resume(R::Start),
            ],
            [
                M::Interrupt(I::Interrupt),
                M::Interrupt(I::Restart),
                M::Resume(R::Start),
                M::Resume(R::Start),
            ],
            [
                M::Interrupt(I::Ignore),
                M::Interrupt(I::Ignore),
                M::Resume(R::PreviousFailed),
                M::Resume(R::ForceStart),
            ],
            [
                M::Interrupt(I::Ignore),
                M::Interrupt(I::Ignore),
                M::Resume(R::PreviousExited),
                M::Resume(R::PreviousExited),
            ],
            [
                M::Interrupt(I::Ignore),
                M::Interrupt(I::Ignore),
                M::Resume(R::Reject),
                M::Resume(R::Reject),
            ],
        ];
        for (status, row) in STATUSES.iter().zip(free) {
            for (control, expected) in controls.into_iter().zip(row) {
                let decide = |retiring, lost_shard| {
                    management_decision(
                        control,
                        status,
                        Some(OplogErrorKind::Recovery),
                        retiring,
                        lost_shard,
                    )
                };
                assert_eq!(
                    decide(false, false).ok(),
                    Some(expected),
                    "{status:?} {control:?}"
                );
                assert_eq!(
                    decide(true, false).ok(),
                    Some(M::Superseded),
                    "{status:?} {control:?}"
                );
                for retiring in [false, true] {
                    assert!(
                        matches!(
                            decide(retiring, true),
                            Err(WorkerExecutorError::ShardingNotReady)
                        ),
                        "{status:?} {control:?} retiring {retiring}"
                    );
                }
            }
        }
    }

    #[test]
    fn interrupt_policy_covers_every_status() {
        let expected = [
            InterruptDecision::Interrupt,
            InterruptDecision::Ignore,
            InterruptDecision::Interrupt,
            InterruptDecision::Ignore,
            InterruptDecision::Interrupt,
            InterruptDecision::Ignore,
            InterruptDecision::Ignore,
            InterruptDecision::Ignore,
        ];
        let expected_recovering = [
            InterruptDecision::Restart,
            InterruptDecision::Ignore,
            InterruptDecision::Restart,
            InterruptDecision::Ignore,
            InterruptDecision::Restart,
            InterruptDecision::Ignore,
            InterruptDecision::Ignore,
            InterruptDecision::Ignore,
        ];

        for ((status, expected), expected_recovering) in
            STATUSES.iter().zip(expected).zip(expected_recovering)
        {
            assert_eq!(interrupt_decision(status, false), expected);
            assert_eq!(interrupt_decision(status, true), expected_recovering);
        }
    }

    #[test]
    fn resume_policy_covers_every_status() {
        let expected = [
            ResumeDecision::Reject,
            ResumeDecision::Start,
            ResumeDecision::Start,
            ResumeDecision::Start,
            ResumeDecision::Start,
            ResumeDecision::PreviousFailed,
            ResumeDecision::PreviousExited,
            ResumeDecision::Reject,
        ];
        let expected_forced = [
            ResumeDecision::ForceStart,
            ResumeDecision::Start,
            ResumeDecision::Start,
            ResumeDecision::Start,
            ResumeDecision::Start,
            ResumeDecision::PreviousFailed,
            ResumeDecision::PreviousExited,
            ResumeDecision::Reject,
        ];

        for ((status, expected), expected_forced) in
            STATUSES.iter().zip(expected).zip(expected_forced)
        {
            assert_eq!(resume_decision(status, None, false), expected);
            assert_eq!(resume_decision(status, None, true), expected_forced);
        }

        assert_eq!(
            resume_decision(&AgentStatus::Failed, Some(OplogErrorKind::Recovery), true),
            ResumeDecision::ForceStart
        );
    }

    #[test]
    fn update_policy_covers_every_status_and_wakeup_mode() {
        let automatic = [
            UpdateDecision::QueueAndRestart,
            UpdateDecision::QueueAndRestart,
            UpdateDecision::QueueAndStart,
            UpdateDecision::QueueAndStart,
            UpdateDecision::QueueAndStart,
            UpdateDecision::QueueAndStart,
            UpdateDecision::Ignore,
            UpdateDecision::Ignore,
        ];
        let automatic_without_wakeup = [
            UpdateDecision::QueueAndRestart,
            UpdateDecision::QueueAndRestart,
            UpdateDecision::Queue,
            UpdateDecision::Queue,
            UpdateDecision::Queue,
            UpdateDecision::Queue,
            UpdateDecision::Ignore,
            UpdateDecision::Ignore,
        ];

        for ((status, expected), expected_without_wakeup) in
            STATUSES.iter().zip(automatic).zip(automatic_without_wakeup)
        {
            assert_eq!(
                update_decision(status, UpdateMode::Automatic, false),
                expected
            );
            assert_eq!(
                update_decision(status, UpdateMode::Automatic, true),
                expected_without_wakeup
            );
            assert_eq!(
                update_decision(status, UpdateMode::Manual, false),
                UpdateDecision::QueueAndStart
            );
            assert_eq!(
                update_decision(status, UpdateMode::Manual, true),
                UpdateDecision::Queue
            );
        }
    }
}

use crate::worker::*;

impl<Ctx: WorkerCtx> Worker<Ctx> {
    /// Starts the worker for the automatic update that the `PendingUpdate` at `admission_index`
    /// admitted. Unlike an ordinary start, the admitted update may already be applied: a
    /// never-live generation that was already running can apply it and stop before this start
    /// takes the instance lock. The start then finds no pending update and refuses with
    /// `AgentNeverLive`, and the activation succeeds when the outcome of exactly this admission
    /// is recorded.
    pub async fn activate_admitted_update(
        this: Arc<Self>,
        admission_index: OplogIndex,
    ) -> Result<(), WorkerExecutorError> {
        match Self::start_if_needed(this.clone()).await {
            Ok(_) => Ok(()),
            Err(error @ WorkerExecutorError::AgentNeverLive { .. }) => {
                if this.update_outcome_recorded(admission_index).await? {
                    Ok(())
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Whether the status records an outcome of the update that the `PendingUpdate` at
    /// `update_attempt_index` admitted. The read fails instead of panicking when a deletion
    /// retired the generation after the activation released the instance lock.
    async fn update_outcome_recorded(
        &self,
        update_attempt_index: OplogIndex,
    ) -> Result<bool, WorkerExecutorError> {
        let status = self.try_get_last_known_status().await?;
        let admitted = |update: &Option<PendingUpdateRef>| {
            update
                .as_ref()
                .is_some_and(|update| update.admission_index == update_attempt_index)
        };
        Ok(status
            .successful_updates
            .iter()
            .any(|outcome| admitted(&outcome.pending_update))
            || status
                .failed_updates
                .iter()
                .any(|outcome| admitted(&outcome.pending_update)))
    }

    /// Enqueue attempting an update.
    ///
    /// The update itself is not performed by the invocation queue's processing loop,
    /// it is going to affect how the worker is recovered next time.
    pub async fn enqueue_automatic_update(
        &self,
        target_revision: ComponentRevision,
        requester: Caller,
    ) -> Result<OplogIndex, WorkerExecutorError> {
        // Admission identity and execution strategy are separate. The first PendingUpdate only
        // admits the request; the invocation loop durably selects full or snapshot-assisted replay
        // when this request reaches the queue head.
        let instance_guard = self.lock_non_stopping_worker().await;
        instance_guard.ensure_not_deleting()?;
        let status = self.get_repaired_status().await?;
        if lifecycle::has_duplicate_pending_update(&status, target_revision) {
            return Err(WorkerExecutorError::invalid_request(
                "The same update is already in progress",
            ));
        }

        self.bump_read_only_cache_epoch();
        let entry = OplogEntry::pending_update(
            UpdateDescription::Automatic { target_revision },
            None,
            Box::new(requester),
        );
        let oplog_index = self
            .add_and_commit_oplog_internal(
                &instance_guard,
                entry,
                Some(WorkerCommand::WorkAvailable),
            )
            .await?;
        drop(instance_guard);
        Ok(oplog_index)
    }
    /// Writes the `PendingUpdate` of an update attempt that was admitted earlier. `requester` is
    /// the requester of that attempt's admission.
    pub(in crate::worker) async fn enqueue_update_for_attempt(
        &self,
        update_description: UpdateDescription,
        update_attempt_index: Option<OplogIndex>,
        requester: Caller,
    ) -> Result<OplogIndex, WorkerExecutorError> {
        // Bump + commit under the same worker lifecycle lock.
        let instance_guard = self.lock_non_stopping_worker().await;
        instance_guard.ensure_not_deleting()?;
        self.bump_read_only_cache_epoch();
        let entry = OplogEntry::pending_update(
            update_description.clone(),
            update_attempt_index,
            Box::new(requester),
        );
        let oplog_index = self
            .add_and_commit_oplog_internal(
                &instance_guard,
                entry,
                Some(WorkerCommand::WorkAvailable),
            )
            .await?;
        drop(instance_guard);
        Ok(oplog_index)
    }
    /// Enqueues a manual update.
    ///
    /// This enqueues a special function invocation that saves the component's state and
    /// triggers a restart immediately.
    pub async fn enqueue_manual_update(
        &self,
        target_revision: ComponentRevision,
        requester: Caller,
    ) -> Result<OplogIndex, WorkerExecutorError> {
        self.ensure_component_agent_ingress("manual update")?;
        self.enqueue_worker_invocation(AgentInvocation::ManualUpdate {
            target_revision,
            requester,
        })
        .await
    }
    /// Reads the `PendingUpdate` oplog entry referenced by `pending` and reconstructs the full
    /// update description, including any snapshot payload reference. The status record only keeps
    /// a lightweight reference, so callers that apply the update hydrate it on demand.
    pub(in crate::worker) async fn hydrate_pending_update(
        &self,
        pending: &PendingUpdateRef,
    ) -> Result<HydratedUpdate, WorkerExecutorError> {
        let entry = self.oplog.read(pending.oplog_index).await?;
        match entry {
            OplogEntry::PendingUpdate { description, .. } => Ok(HydratedUpdate {
                reference: pending.clone(),
                description,
            }),
            other => Err(WorkerExecutorError::unknown(format!(
                "Expected a PendingUpdate oplog entry at index {}, but found {other:?}",
                pending.oplog_index
            ))),
        }
    }
    /// The requester of the automatic update admitted at `admission_index`: the `requester` of
    /// the `PendingUpdate` there. The executor writes the strategy entry of that update with the
    /// same requester.
    pub(in crate::worker) async fn requester_of_admission(
        &self,
        admission_index: OplogIndex,
    ) -> Result<Caller, WorkerExecutorError> {
        match self.oplog.read(admission_index).await? {
            OplogEntry::PendingUpdate { requester, .. } => Ok(*requester),
            other => Err(WorkerExecutorError::unknown(format!(
                "Expected the PendingUpdate that admitted an update at index {admission_index}, \
                 but found {other:?}"
            ))),
        }
    }
    pub(crate) async fn persist_successful_update(
        self: &Arc<Self>,
        linear_memory: &LinearMemoryTracker,
        target_revision: ComponentRevision,
        new_component_size: u64,
        new_active_plugins: HashSet<PluginInstallationId>,
        snapshot_assisted_details: Option<SnapshotAssistedUpdateDetails>,
        bootstrap: Option<OplogRegion>,
    ) -> Result<(), WorkerExecutorError> {
        let wallet = self.owner_execution.wallet().await?;
        let boundary = Box::pin(wallet.lock_boundary());
        self.persist_successful_update_with_boundary(
            linear_memory,
            target_revision,
            new_component_size,
            new_active_plugins,
            snapshot_assisted_details,
            bootstrap,
            wallet,
            boundary,
        )
        .await
    }
    pub(crate) async fn persist_successful_update_with_boundary(
        self: &Arc<Self>,
        linear_memory: &LinearMemoryTracker,
        target_revision: ComponentRevision,
        new_component_size: u64,
        new_active_plugins: HashSet<PluginInstallationId>,
        snapshot_assisted_details: Option<SnapshotAssistedUpdateDetails>,
        bootstrap: Option<OplogRegion>,
        wallet: Arc<owner_wallet::OwnerWallet>,
        boundary: futures::future::BoxFuture<
            'static,
            Result<Arc<owner_wallet::CardEventBoundary>, WorkerExecutorError>,
        >,
    ) -> Result<(), WorkerExecutorError> {
        let done = {
            let mut growth = self.memory_growth.lock().unwrap();
            let entry = OplogEntry::successful_update(
                target_revision,
                new_component_size,
                Some(linear_memory.current_bytes()),
                new_active_plugins,
                snapshot_assisted_details,
                bootstrap,
            );
            *growth = Arc::new(PendingMemoryGrowth::default());
            self.state_actor
                .queue_ordered_oplog_entry(self.clone(), entry, wallet, boundary)
        };
        // A refusal is returned: an update the oplog does not record has not been applied.
        done.await.unwrap_or_else(|_| {
            panic!(
                "Worker state actor for {} dropped an ordered oplog entry",
                self.owned_agent_id
            )
        })
    }
    pub(in crate::worker) async fn activate_plugin_internal(
        &self,
        installation_id: PluginInstallationId,
        requester: Caller,
    ) -> Result<(), WorkerExecutorError> {
        let instance_guard = self.lock_non_stopping_worker().await;

        if instance_guard.ensure_not_deleting().is_err() {
            return Err(WorkerExecutorError::invalid_request(
                "Cannot activate plugin on a deleting worker",
            ));
        };

        // Plugin activation does not affect invocation results: do not bump
        // the read-only cache epoch.
        self.add_and_commit_oplog_internal(
            &instance_guard,
            OplogEntry::activate_plugin(installation_id, Box::new(requester)),
            Some(WorkerCommand::WorkAvailable),
        )
        .await?;

        drop(instance_guard);
        Ok(())
    }
    pub(in crate::worker) async fn deactivate_plugin_internal(
        &self,
        installation_id: PluginInstallationId,
        requester: Caller,
    ) -> Result<(), WorkerExecutorError> {
        let instance_guard = self.lock_non_stopping_worker().await;

        if instance_guard.ensure_not_deleting().is_err() {
            return Err(WorkerExecutorError::invalid_request(
                "Cannot deactivate plugin on a deleting worker",
            ));
        };

        // Plugin deactivation does not affect invocation results: do not bump
        // the read-only cache epoch.
        self.add_and_commit_oplog_internal(
            &instance_guard,
            OplogEntry::deactivate_plugin(installation_id, Box::new(requester)),
            Some(WorkerCommand::WorkAvailable),
        )
        .await?;

        drop(instance_guard);
        Ok(())
    }
    /// Reverts the worker to a previous state, selected by either the last oplog index to keep
    /// or the number of invocations to drop.
    ///
    /// The revert operations is implemented by inserting a special oplog entry that
    /// extends the worker's deleted oplog regions, skipping entries from the end of the oplog.
    pub(in crate::worker) async fn revert_internal(
        self: &Arc<Self>,
        target: RevertWorkerTarget,
        resolved_revert: Option<ResolvedRevert>,
        requester: Caller,
    ) -> Result<(), WorkerExecutorError> {
        self.ensure_component_agent_ingress("revert")?;
        match target {
            RevertWorkerTarget::RevertToOplogIndex(target) => {
                if resolved_revert.is_some() {
                    return Err(WorkerExecutorError::invalid_request(
                        "Resolved revert must only be supplied for a count-based revert",
                    ));
                }
                self.revert_to_last_oplog_index(target.last_oplog_index, None, requester)
                    .await
            }
            RevertWorkerTarget::RevertLastInvocations(target) => {
                let resolved_revert = resolved_revert.ok_or_else(|| {
                    WorkerExecutorError::invalid_request(
                        "Count-based revert requires a resolved cutoff",
                    )
                })?;
                self.revert_to_last_oplog_index(
                    resolved_revert.last_oplog_index,
                    Some(target.number_of_invocations),
                    requester,
                )
                .await
            }
        }
    }
    /// Records the start of an ephemeral agent's execution before any of its guest code runs.
    /// The committed `Restart` makes the agent fail-stop; scheduled cancellation takes the same
    /// instance mutex, so exactly one of them wins. Targets created for future work stay unloaded
    /// until that work is due. A loss after this commit never permits another execution, even if
    /// instantiation had not yet run guest code.
    pub async fn begin_ephemeral_execution(&self) -> Result<EphemeralStart, WorkerExecutorError> {
        let instance_guard = self.instance.lock().await;
        let status = self
            .state_actor
            .repaired_status()
            .await
            .map_err(|refusal| self.refused_by(refusal))?;
        let decision = ephemeral_start_decision(
            &status,
            &InvocationId::constructor(self.initial_worker_metadata.fingerprint),
            Timestamp::now_utc(),
        );
        if decision == EphemeralStart::Begin && !status.ephemeral_execution_begun {
            self.add_and_commit_oplog_internal(&instance_guard, OplogEntry::restart(), None)
                .await?;
        }
        Ok(decision)
    }

    /// Rechecks due work after a never-started ephemeral worker stopped as not runnable. A wake
    /// during the stop can join the stopping attempt without starting a new instance. Requesting
    /// a start after the stop prevents that race from stranding the first execution. This does not
    /// reconstruct an ephemeral instance that already executed guest code.
    pub async fn restart_if_ephemeral_start_became_runnable(self: &Arc<Self>) {
        let Ok(status) = self.state_actor.try_status().await else {
            return;
        };
        let decision = ephemeral_start_decision(
            &status,
            &InvocationId::constructor(self.initial_worker_metadata.fingerprint),
            Timestamp::now_utc(),
        );
        if decision == EphemeralStart::Begin {
            let worker = self.clone();
            self.tasks.spawn(async move {
                if let Err(error) = Worker::start_if_needed(worker).await {
                    warn!(%error, "Failed to start an ephemeral worker whose work became due while it stopped");
                }
            });
        }
    }
    /// Cancels an invocation that has not started. The decision is taken under the instance
    /// lock, so a start that wins the race is reported as `Running`, never as a cancel. Waiters
    /// of a withdrawn invocation are woken with `InvocationCancelled`.
    /// `requester` is who asked for the cancel; with one, a withdrawal is recorded as its
    /// `Control`. Internal cleanup passes none.
    pub async fn cancel_invocation(
        &self,
        idempotency_key: InvocationId,
        requester: Option<&Caller>,
    ) -> Result<CancelInvocationOutcome, WorkerExecutorError> {
        let instance_guard = self.lock_non_stopping_worker().await;

        if instance_guard.ensure_not_deleting().is_err() {
            return Err(WorkerExecutorError::invalid_request(
                "Cannot cancel invocation on a deleting worker",
            ));
        };

        let status = self.get_repaired_status().await?;
        if !status
            .pending_invocations
            .iter()
            .any(|pending| pending.has_idempotency_key(&idempotency_key))
        {
            return Ok(if status.is_executing(&idempotency_key) {
                CancelInvocationOutcome::Running
            } else {
                CancelInvocationOutcome::NotPending
            });
        }
        // An ephemeral target runs one invocation. Once its execution began, its constructor
        // runs for that invocation, so the invocation counts as started: withdrawing it would
        // leave the target with a constructor and no method.
        if self.agent_mode() == AgentMode::Ephemeral && status.ephemeral_execution_begun {
            return Ok(CancelInvocationOutcome::Running);
        }

        let withdrawn = self
            .withdraw_pending_invocation(&instance_guard, &status, idempotency_key, requester)
            .await?;

        drop(instance_guard);
        self.publish_cancelled(&withdrawn).await;
        Ok(CancelInvocationOutcome::Withdrawn)
    }

    /// Removes a queued entry whose invocation already has a result, without reporting a cancel:
    /// its waiters keep the existing result.
    pub(in crate::worker) async fn discard_pending_duplicate(
        &self,
        idempotency_key: InvocationId,
    ) -> Result<(), WorkerExecutorError> {
        let instance_guard = self.lock_non_stopping_worker().await;
        if instance_guard.ensure_not_deleting().is_err() {
            return Err(WorkerExecutorError::invalid_request(
                "Cannot cancel invocation on a deleting worker",
            ));
        };
        let status = self.get_repaired_status().await?;
        if status
            .pending_invocations
            .iter()
            .any(|pending| pending.has_idempotency_key(&idempotency_key))
        {
            self.withdraw_pending_invocation(&instance_guard, &status, idempotency_key, None)
                .await?;
        }
        Ok(())
    }

    /// Wakes the waiters of withdrawn invocations. A warm fail-fast result cached for a queued
    /// invocation is dropped first, so the committed cancellation is what later lookups read.
    async fn publish_cancelled(&self, withdrawn: &[InvocationId]) {
        {
            let mut hydrated = self.hydrated_invocation_results.write().await;
            for key in withdrawn {
                hydrated.remove(key);
            }
        }
        for key in withdrawn {
            self.publish_completion(key, Err(WorkerExecutorError::InvocationCancelled));
        }
    }

    /// Withdraws validated pending work while its instance is locked against starting. A scheduled
    /// method on a never-started ephemeral target also owns the constructor reservation. Returns
    /// the withdrawn keys, after their cancellation is committed.
    ///
    /// With a `requester`, the withdrawal is a cancel that someone asked for: its `Control` comes
    /// first, in the same commit as every cancellation the withdrawal causes, so no oplog prefix
    /// holds a cancellation without its requester.
    async fn withdraw_pending_invocation(
        &self,
        instance_guard: &tokio::sync::MutexGuard<'_, WorkerLifecycle>,
        status: &AgentStatusRecord,
        idempotency_key: InvocationId,
        requester: Option<&Caller>,
    ) -> Result<Vec<InvocationId>, WorkerExecutorError> {
        let initialization_key =
            InvocationId::constructor(self.initial_worker_metadata.fingerprint);
        let mut withdrawn = Vec::new();
        if let Some(requester) = requester {
            self.add_to_oplog(OplogEntry::control(
                Box::new(requester.clone()),
                ControlAction::CancelInvocation(CancelInvocationControl {
                    invocation_id: idempotency_key,
                }),
            ))
            .await?;
        }
        if self.agent_mode() == AgentMode::Ephemeral
            && !status.ephemeral_execution_begun
            && status.pending_invocations.iter().any(|pending| {
                pending.has_idempotency_key(&idempotency_key) && pending.not_before.is_some()
            })
            && status
                .pending_invocations
                .iter()
                .any(|pending| pending.has_idempotency_key(&initialization_key))
        {
            self.add_to_oplog(OplogEntry::cancel_pending_invocation(initialization_key))
                .await?;
            withdrawn.push(initialization_key);
        }
        self.add_and_commit_oplog_internal(
            instance_guard,
            OplogEntry::cancel_pending_invocation(idempotency_key),
            Some(WorkerCommand::WorkAvailable),
        )
        .await?;
        withdrawn.push(idempotency_key);
        Ok(withdrawn)
    }
    pub(in crate::worker) async fn revert_to_last_oplog_index(
        self: &Arc<Self>,
        last_oplog_index: OplogIndex,
        number_of_invocations: Option<u64>,
        requester: Caller,
    ) -> Result<(), WorkerExecutorError> {
        if last_oplog_index == OplogIndex::NONE {
            return Err(WorkerExecutorError::invalid_request(
                "Cannot revert a worker before the create oplog index".to_string(),
            ));
        }

        let worker = self.clone();
        tokio::spawn(async move {
            // The hold stops the deletes of the upload jobs of the agent until the revert ends, so
            // retention removes no name that the revert can make a baseline again.
            let revert_hold = worker.agent_filesystem_snapshots().begin_revert(
                &crate::filesystem_snapshot::AgentSnapshots::agent(
                    &worker.owned_agent_id,
                    worker.initial_worker_metadata.fingerprint,
                ),
            );
            let mut cleanup = worker.owner_cleanup.lock().await;
            if worker.deletion_owns_retirement().await {
                return Err(WorkerExecutorError::invalid_request(
                    "Cannot revert a deleting worker",
                ));
            }
            if *cleanup != OwnerCleanupState::PreRemoval || !worker.is_current_cached_owner().await
            {
                return Err(WorkerExecutorError::runtime("Worker owner is retiring"));
            }
            // The claim is made under the instance lock, which the management guard holds from
            // its decision to its own claim, so a control is wholly before or after this claim.
            {
                let _instance_guard = worker.lock_non_stopping_worker().await;
                if worker.owner_retirement_requested.is_cancelled() {
                    return Err(WorkerExecutorError::runtime("Worker owner is retiring"));
                }
                worker.owner_retirement_requested.cancel();
            }
            if let Some(hook) = Ctx::management_control_hook(&worker.extra_deps()) {
                hook.after_revert_claim(&worker.owned_agent_id).await;
            }
            worker.set_interrupting(InterruptKind::Restart).await?;
            worker.durable_stream_producer.fence();
            let forwarding = downcast_oplog::<ForwardingOplog>(&worker.oplog);
            let retirement = worker.retire_durable_stream_producer();
            worker
                .stop_internal(
                    crate::worker::StopOrigin::External,
                    None,
                    UnloadRequest::ordinary(UnloadReason::ExplicitStop),
                    FinalWorkerState::Unloaded {
                        startup_failure: None,
                    },
                    PendingLiveInvocationDisposition::Fail,
                )
                .await;
            match worker.lock_non_stopping_worker().await.state() {
                WorkerInstance::Unloaded { .. } | WorkerInstance::Inactive(_) => {}
                WorkerInstance::CleanupFailed(error) => return Err(error.clone()),
                _ => {
                    return Err(WorkerExecutorError::runtime(
                        "Cannot revert an active or deleting worker",
                    ));
                }
            }
            worker.durable_stream_attachment_reconciler.stop().await;
            retirement.await?;
            worker.state_actor.drain_lifecycle().await?;
            if let Some(forwarding) = &forwarding {
                forwarding.drain_forwarding().await;
            }
            worker.durable_stream_commit()(None).await;

            let instance_guard = worker.lock_non_stopping_worker().await;
            let result = worker
                .append_revert(last_oplog_index, number_of_invocations, requester)
                .await;
            drop(instance_guard);

            // Even rejected cuts retire this shell. A subsequent request reconstructs its
            // producer and status, while the open oplog generation remains reusable.
            worker.status_flusher.begin_delete().await;
            worker.status_checkpointer.begin_delete().await;
            worker.remove_from_active_agents().await;
            *cleanup = OwnerCleanupState::Retired;
            result.map(|reverted| revert_hold.delete_snapshots(reverted))
        })
        .await
        .map_err(|error| WorkerExecutorError::runtime(format!("Worker revert failed: {error}")))?
    }
    /// Called only after owner writers have drained, with the stopped instance locked. Gives the
    /// filesystem snapshot names that the committed revert made unused.
    ///
    /// A count-based revert (`number_of_invocations`) applies only while the stopped oplog still
    /// cuts the last `number_of_invocations` invocations at the authorized `last_oplog_index`.
    /// A later invocation changes the cut, and so does a revert that dropped one of the counted
    /// invocations, because the count skips dropped regions; the revert is then rejected as
    /// stale. Entries appended after the resolution that neither start nor drop an invocation keep
    /// the cut, such as the settlement of the last invocation; the revert then applies. When the
    /// last `Revert` of the stopped oplog already drops everything after `last_oplog_index` and no
    /// invocation started after it, a revert to the same cut already applied, such as an earlier
    /// dispatch of the same resolution (a repaired guest call or a retried request): it succeeds
    /// without writing, and returns the snapshot names that the applied revert made unused, in
    /// case that dispatch stopped before it deleted them.
    pub(in crate::worker) async fn append_revert(
        &self,
        last_oplog_index: OplogIndex,
        number_of_invocations: Option<u64>,
        requester: Caller,
    ) -> Result<Box<[FilesystemSnapshotName]>, WorkerExecutorError> {
        let requester = Box::new(requester);
        use crate::services::oplog::DurableStreamOplogRecord;

        let region_end = self.oplog.current_oplog_index().await;
        // The preflight folds the status after the revert from a default baseline, so it reads
        // the whole history from index 1. When the retained start is above 1, the read fails as
        // expired.
        let entries = self
            .oplog
            .read_exact(OplogIndex::INITIAL, region_end.as_u64())
            .await?;
        if let Some(number_of_invocations) = number_of_invocations {
            let applied_region = entries
                .values()
                .rev()
                .find_map(|entry| match entry {
                    OplogEntry::Revert { dropped_region, .. } => Some(
                        (dropped_region.start == last_oplog_index.next())
                            .then(|| dropped_region.clone()),
                    ),
                    OplogEntry::AgentInvocationStarted { .. } => Some(None),
                    _ => None,
                })
                .flatten();
            if let Some(applied_region) = applied_region {
                let last_known_status = self.get_last_known_status().await;
                return Ok(filesystem_snapshots::reverted_snapshot_names(
                    &entries,
                    &applied_region,
                    &last_known_status.deleted_regions,
                ));
            }
            let stopped_cut = cut_point::cut_before_last_invocations(
                |idx| {
                    std::future::ready(entries.get(&idx).cloned().ok_or_else(|| {
                        WorkerExecutorError::invalid_request(format!(
                            "Could not read oplog entry {idx} while checking the revert"
                        ))
                    }))
                },
                OplogRetention::FULL,
                region_end,
                number_of_invocations,
            )
            .await?;
            if stopped_cut != Some(last_oplog_index) {
                let stopped_cut = stopped_cut.map_or_else(
                    || format!("none ({number_of_invocations} invocations not found)"),
                    |cut| cut.to_string(),
                );
                return Err(WorkerExecutorError::invalid_request(format!(
                    "Stale count-based revert resolution: authorized cut {last_oplog_index}, cut of the stopped oplog {stopped_cut}"
                )));
            }
        }
        if last_oplog_index >= region_end {
            return Err(WorkerExecutorError::invalid_request(
                "Revert must retain an earlier oplog prefix",
            ));
        }
        let region_start = last_oplog_index.next();
        let last_known_status = self.get_last_known_status().await;
        let dropped_region = OplogRegion {
            start: region_start,
            end: region_end,
        };
        // The revision that the agent runs the entries after the revert with, as the status fold
        // gives it: the target of the last successful update that the retained history keeps, or
        // else the revision of the Create entry. A read of the oplog walks through the dropped
        // region and switches back to this revision at the revert.
        let restored_revision = filesystem_snapshots::revision_before(
            &last_known_status.successful_updates,
            region_start,
        )
        .or_else(|| {
            entries
                .get(&OplogIndex::INITIAL)
                .and_then(OplogEntry::specifies_component_revision)
        })
        .ok_or_else(|| WorkerExecutorError::runtime("The oplog has no Create entry"))?;

        {
            cut_point::validate_snapshot_update_boundaries(
                &entries,
                last_oplog_index,
                &last_known_status.deleted_regions,
            )
            .and_then(|()| {
                cut_point::validate_restore_point_ranges(
                    entries.iter().filter_map(|(index, entry)| {
                        cut_point::bootstrap_range_named_by(entry).map(|range| (*index, range))
                    }),
                    last_oplog_index,
                    &last_known_status.deleted_regions,
                )
            })
            .map_err(|error| {
                WorkerExecutorError::invalid_request(format!(
                    "Cannot revert worker to oplog index {last_oplog_index}: {error}"
                ))
            })?;

            let validation_regions = revert_validation_regions(&entries, &dropped_region);

            if validation_regions.is_in_deleted_region(last_oplog_index) {
                return Err(WorkerExecutorError::invalid_request(format!(
                    "Attempted to revert to a deleted region in oplog to index {last_oplog_index}"
                )));
            }

            if let Some(spanning) = cut_point::find_construct_spanning_cut_point(
                |idx| {
                    std::future::ready(Ok::<_, std::convert::Infallible>(
                        entries
                            .get(&idx)
                            .expect("read_exact must return every requested oplog entry")
                            .clone(),
                    ))
                },
                last_oplog_index,
                region_end,
                &validation_regions,
            )
            .await
            .unwrap_or_else(|never| match never {})
            {
                return Err(WorkerExecutorError::invalid_request(format!(
                    "Cannot revert worker to oplog index {last_oplog_index}: the cut point is inside {spanning}"
                )));
            }

            let reverted = filesystem_snapshots::reverted_snapshot_names(
                &entries,
                &dropped_region,
                &last_known_status.deleted_regions,
            );
            let mut prospective_entries = entries;
            prospective_entries.insert(
                region_end.next(),
                OplogEntry::revert(dropped_region.clone(), restored_revision, requester.clone()),
            );
            let prospective_deleted = crate::worker::status::deleted_regions(
                last_known_status.deleted_regions.clone(),
                &prospective_entries,
            );
            let retained_status = AgentStatusRecord {
                invocation_results: self.config().invocation_results.membership(),
                ..Default::default()
            };
            // The entries come from storage, where an external payload keeps no decoded value.
            crate::worker::status::hydrate_stream_session_payloads(
                self,
                &self.owned_agent_id,
                self.agent_mode(),
                &prospective_deleted,
                &mut prospective_entries,
            )
            .await?;
            crate::worker::status::hydrate_lookup_payloads(
                self,
                &self.owned_agent_id,
                self.agent_mode(),
                &retained_status,
                &prospective_deleted,
                &mut prospective_entries,
            )
            .await?;
            let retained_status = update_status_with_new_entries(
                self.agent_mode(),
                retained_status,
                prospective_entries,
                &self.config().retry,
            )
            .map_err(WorkerExecutorError::runtime)?
            .ok_or_else(|| {
                WorkerExecutorError::runtime(format!(
                    "Failed to reconstruct worker status at oplog index {last_oplog_index}"
                ))
            })?;

            let restored_component = self.preflight_revert_restoration(&retained_status).await?;

            let validated_oplog_index = self.oplog.current_oplog_index().await;
            if validated_oplog_index != region_end {
                return Err(WorkerExecutorError::invalid_request(format!(
                    "Oplog changed while validating revert: expected oplog index {region_end}, found {validated_oplog_index}"
                )));
            }

            // Revert changes observable state, invalidate cached results.
            self.bump_read_only_cache_epoch();

            let mut cancelled_by_cut = Vec::new();
            if last_known_status.has_durable_stream_history {
                let identity = (
                    &self.owned_agent_id,
                    self.initial_worker_metadata.fingerprint,
                );
                let cut = DurableStreamStore::prepare_fork_cut(
                    self.oplog.as_ref(),
                    identity,
                    identity,
                    region_end,
                    last_oplog_index,
                    None,
                    [0; 32],
                    true,
                )
                .await
                .map_err(revert_cut_error)?;
                let mut cut_cancelled = Vec::new();
                let mut entries = vec![
                    DurableStreamOplogRecord::InlineEntry(OplogEntry::revert(
                        dropped_region.clone(),
                        restored_revision,
                        requester,
                    )),
                    DurableStreamOplogRecord::Session(
                        None,
                        Box::new(StreamSessionRecord::ForkCut(cut)),
                    ),
                ];
                for pending in &last_known_status.pending_invocations {
                    if pending.oplog_index > last_oplog_index
                        && let Some(key) = &pending.idempotency_key
                        && self
                            .worker_service()
                            .lookup_durable_stream_session(
                                &self.owned_agent_id,
                                self.agent_mode(),
                                self.initial_worker_metadata.fingerprint,
                                &last_known_status,
                                key,
                            )
                            .await
                            .map_err(|error| {
                                error.into_worker_executor_error(WorkerExecutorError::runtime)
                            })?
                            .is_some_and(|session| session.prepared.is_some())
                    {
                        entries.push(DurableStreamOplogRecord::InlineEntry(
                            OplogEntry::cancel_pending_invocation(*key),
                        ));
                        cut_cancelled.push(*key);
                    }
                }
                self.oplog
                    .add_durable_stream_batch(Box::new(move |_| entries))
                    .await
                    .map_err(|error| self.retire_if_fenced(error))?;
                cancelled_by_cut = cut_cancelled;
            } else {
                // Through the fence-aware helper: a revert is a write like any other, and if the
                // shard has a new owner this must surface rather than be discarded.
                self.add_to_oplog(OplogEntry::revert(
                    dropped_region.clone(),
                    restored_revision,
                    requester,
                ))
                .await?;
            }
            // Below the commit threshold the add only buffers, so this commit is where a new
            // owner of the shard is found. A refused commit gives the error, and the caller then
            // deletes no filesystem snapshot of the dropped region.
            self.commit_oplog_and_update_state(CommitLevel::Always)
                .await?;
            self.hydrated_invocation_results.write().await.clear();
            self.current_component.store(Arc::new(restored_component));
            self.publish_cancelled(&cancelled_by_cut).await;
            Ok(reverted)
        }
    }
    pub(in crate::worker) async fn preflight_revert_restoration(
        &self,
        status: &AgentStatusRecord,
    ) -> Result<golem_service_base::model::component::Component, WorkerExecutorError> {
        let checked_head = revert_checked_head(status);
        let active_revision = checked_head
            .map(|update| update.target_revision)
            .unwrap_or(status.component_revision);
        let (_, active_component) = self
            .component_service()
            .get(&self.engine(), self.component_id(), active_revision)
            .await?;

        let selection = self.select_start(status).await?;
        let replay_revision = selection.replay_revision_without_unavailable;
        let replay_component = if active_component.revision == replay_revision {
            active_component.clone()
        } else {
            self.component_service()
                .get_metadata(self.component_id(), Some(replay_revision))
                .await?
        };

        if let Some(snapshot) = &status.authoritative_snapshot {
            self.preflight_snapshot_update_payload(snapshot.index)
                .await?;
        }
        // The record of a pending baseline, when the start uses it: its update is the checked
        // head, which the start does not fail before it restores the record.
        let pending_snapshot_index = match &selection.baseline {
            snapshot_selection::SelectedBaseline::ManualPending { head, .. } => {
                (checked_head == Some(head.as_ref())).then_some(head.oplog_index)
            }
            snapshot_selection::SelectedBaseline::AssistedPending { snapshot, head } => {
                (checked_head == Some(head.as_ref())).then_some(snapshot.index)
            }
            snapshot_selection::SelectedBaseline::Periodic(_)
            | snapshot_selection::SelectedBaseline::AssistedPromoted { .. }
            | snapshot_selection::SelectedBaseline::ManualPromoted { .. }
            | snapshot_selection::SelectedBaseline::InitialFiles => None,
        };
        if let Some(snapshot_index) = pending_snapshot_index
            && Some(snapshot_index)
                != status
                    .authoritative_snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.index)
        {
            self.preflight_snapshot_update_payload(snapshot_index)
                .await?;
        }

        let initial_files = self
            .parsed_agent_id
            .as_ref()
            .and_then(|agent_id| {
                replay_component
                    .metadata
                    .agent_type_provision_configs()
                    .get(&agent_id.agent_type)
            })
            .map(|config| config.files.clone())
            .unwrap_or_default();
        prepare_initial_files(
            self.file_loader(),
            self.owned_agent_id.environment_id,
            &initial_files,
        )
        .await
        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?;

        Ok(active_component)
    }
    pub(in crate::worker) async fn preflight_snapshot_update_payload(
        &self,
        snapshot_index: OplogIndex,
    ) -> Result<(), WorkerExecutorError> {
        match self.oplog.read(snapshot_index).await? {
            OplogEntry::PendingUpdate {
                description: UpdateDescription::SnapshotBased { payload, .. },
                ..
            } => {
                self.oplog
                    .download_payload(payload)
                    .await
                    .map_err(WorkerExecutorError::runtime)?;
            }
            OplogEntry::Snapshot { data, .. } => {
                self.oplog
                    .download_payload(data)
                    .await
                    .map_err(WorkerExecutorError::runtime)?;
            }
            _ => {
                return Err(WorkerExecutorError::runtime(format!(
                    "Expected snapshot payload at oplog index {snapshot_index}"
                )));
            }
        }
        Ok(())
    }
}

/// The pending update whose target and record a revert checks before it writes: the head that a
/// start of `status` instantiates, when its strategy is chosen. The start chooses the strategy of
/// an automatic update without a strategy entry, and handles each failure of its target or of
/// the record it selects, so a revert does not check them.
pub(in crate::worker) fn revert_checked_head(
    status: &AgentStatusRecord,
) -> Option<&PendingUpdateRef> {
    snapshot_selection::active_head(status).filter(|update| !is_unselected_automatic(update))
}

pub mod deletion;
pub mod retirement;
pub mod state;
pub mod stop;

/// What `Worker::cancel_invocation` decided under the instance lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelInvocationOutcome {
    /// The pending or scheduled invocation was withdrawn; its outcome is `cancelled`.
    Withdrawn,
    /// The invocation is running; cancelling it is not supported yet.
    Running,
    /// The invocation is neither pending nor running: it is finished or unknown.
    NotPending,
}

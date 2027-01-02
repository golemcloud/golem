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
use golem_common::model::{InvocationId, ManualUpdateDrain};

use super::Worker;
use super::invocation_loop::{EphemeralStart, ephemeral_start_decision};
use super::state_actor::{StoredAppend, cancel_unfinished_invocation};
use crate::services::oplog::retention::OplogRetention;
use crate::services::{HasAll, HasOplogService, HasWorkerService};
use crate::workerctx::WorkerCtx;
use golem_common::model::AgentStatusRecord;
use golem_common::model::InterruptKind;
use golem_common::model::agent::{AgentMode, ParsedAgentKey};
use golem_common::model::agent::{ResolvedRevert, RevertWorkerTarget};
use golem_common::model::component::{ComponentRevision, PluginPriority};
use golem_common::model::oplog::{AwaitedRpcRecord, OplogEntry, OplogErrorKind, OplogIndex};
use golem_common::model::{
    AgentFingerprint, AgentStatus, OwnedAgentId, PendingUpdateKind, Timestamp,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use tracing::{debug, info, warn};

pub struct RevertRead(());

/// How long the scheduled resume of a revert waits before it retries the start that the revert
/// runs at once.
const REVERT_START_RETRY_DELAY: jiff::SignedDuration = jiff::SignedDuration::from_secs(10);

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
    Refuse(UpdateRefusal),
    Queue,
    QueueAndStart,
    QueueAndRestart,
}

/// Whether `status` is `Idle` with due pending invocations. The status says `Idle` until the
/// invocation loop commits the `AgentInvocationStarted` of the invocation it took, and that
/// invocation stays among the pending invocations until then: `start_pending_invocation` rechecks
/// it and commits `Started` under the instance lock that a cancellation also takes. Both inputs
/// come from one status snapshot, because `Started` moves the status to `Running` and removes the
/// pending entry in the same fold. A pending manual update is not such an invocation: an interrupt
/// of an idle agent whose only due entry is a manual update stays ignored. Neither is the
/// `constructor_reservation`, the constructor of an ephemeral agent that never began executing:
/// it is due, but the agent starts only when one of its methods is due
/// (`ephemeral_start_decision`).
fn idle_with_due_invocations(
    status: &AgentStatusRecord,
    constructor_reservation: Option<&InvocationId>,
) -> bool {
    let now = Timestamp::now_utc();
    status.status == AgentStatus::Idle
        && status.pending_invocations.iter().any(|pending| {
            !pending.is_manual_update()
                && constructor_reservation.is_none_or(|key| !pending.has_idempotency_key(key))
                && pending.is_due(now)
        })
}

/// `has_work` is whether an `Idle` agent has due pending invocations, including one the
/// invocation loop has taken but not yet started.
fn interrupt_decision(
    status: &AgentStatus,
    has_work: bool,
    simulates_crash: bool,
) -> InterruptDecision {
    match status {
        AgentStatus::Idle if !has_work => InterruptDecision::Ignore,
        AgentStatus::Exited
        | AgentStatus::Failed
        | AgentStatus::Interrupted
        | AgentStatus::Sandboxed => InterruptDecision::Ignore,
        AgentStatus::Running
        | AgentStatus::Suspended
        | AgentStatus::Retrying
        | AgentStatus::Idle
            if simulates_crash =>
        {
            InterruptDecision::Restart
        }
        AgentStatus::Running
        | AgentStatus::Suspended
        | AgentStatus::Retrying
        | AgentStatus::Idle => InterruptDecision::Interrupt,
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

/// Why a worker's status refuses an update.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum UpdateRefusal {
    /// A manual update runs its save hook in the failed instance. An automatic update replays
    /// the history on the target instead, so only a manual update is refused.
    Failed,
    Exited,
    Sandboxed,
}

impl UpdateRefusal {
    /// The refusal of a manual update by `status`, or `None` when the status admits one.
    pub(super) fn of_manual_update(status: AgentStatus) -> Option<Self> {
        match status {
            AgentStatus::Failed => Some(Self::Failed),
            AgentStatus::Exited => Some(Self::Exited),
            AgentStatus::Running
            | AgentStatus::Idle
            | AgentStatus::Suspended
            | AgentStatus::Interrupted
            | AgentStatus::Retrying
            | AgentStatus::Sandboxed => None,
        }
    }

    pub(super) fn error(self) -> WorkerExecutorError {
        WorkerExecutorError::invalid_request(match self {
            Self::Failed => {
                "Cannot manually update a failed worker. Use revert or an automatic update to recover it"
            }
            Self::Exited => "Cannot update an exited worker",
            Self::Sandboxed => "Cannot update a sandboxed worker",
        })
    }
}

fn update_decision(status: &AgentStatus, mode: UpdateMode, disable_wakeup: bool) -> UpdateDecision {
    match mode {
        UpdateMode::Automatic => match status {
            AgentStatus::Exited => UpdateDecision::Refuse(UpdateRefusal::Exited),
            AgentStatus::Sandboxed => UpdateDecision::Refuse(UpdateRefusal::Sandboxed),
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
        UpdateMode::Manual => match UpdateRefusal::of_manual_update(*status) {
            Some(refusal) => UpdateDecision::Refuse(refusal),
            None if disable_wakeup => UpdateDecision::Queue,
            None => UpdateDecision::QueueAndStart,
        },
    }
}

/// The automatic update decision for a never-live agent. Its folded status says only where its
/// history stops; it runs no live work to interrupt. So every update queues and starts a replay,
/// except for an exited agent and with `disable_wakeup`.
fn never_live_update_decision(status: &AgentStatus, disable_wakeup: bool) -> UpdateDecision {
    match status {
        AgentStatus::Exited => UpdateDecision::Refuse(UpdateRefusal::Exited),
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
    /// Whether `status` of this agent is `Idle` with due pending invocations that an interrupt
    /// stops (`idle_with_due_invocations`).
    pub(in crate::worker) fn idle_with_due_invocations(&self, status: &AgentStatusRecord) -> bool {
        let constructor_reservation = (self.agent_mode() == AgentMode::Ephemeral
            && !status.ephemeral_execution_begun)
            .then(|| InvocationId::constructor(self.initial_worker_metadata.fingerprint));
        idle_with_due_invocations(status, constructor_reservation.as_ref())
    }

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

    /// Interrupts the agent as Golem's own work. Its `Interrupted` records only its time.
    pub async fn interrupt<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
    ) -> Result<(), WorkerExecutorError>
    where
        T: HasAll<Ctx> + Send + Sync + Clone + 'static,
    {
        Self::interrupt_or_crash(deps, owned_agent_id, expected_fingerprint, None).await
    }

    /// Simulates a crash of the agent, with `requester` as the requester of its
    /// `SimulatedCrash`.
    pub async fn request_simulated_crash<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
        requester: Caller,
    ) -> Result<(), WorkerExecutorError>
    where
        T: HasAll<Ctx> + Send + Sync + Clone + 'static,
    {
        Self::interrupt_or_crash(deps, owned_agent_id, expected_fingerprint, Some(requester)).await
    }

    /// Interrupts the agent, or simulates its crash when a `crash_requester` asks for one.
    async fn interrupt_or_crash<T>(
        deps: &T,
        owned_agent_id: &OwnedAgentId,
        expected_fingerprint: Option<AgentFingerprint>,
        crash_requester: Option<Caller>,
    ) -> Result<(), WorkerExecutorError>
    where
        T: HasAll<Ctx> + Send + Sync + Clone + 'static,
    {
        let worker = match Self::get_existing_suspended(deps, owned_agent_id).await {
            Ok(worker) => worker,
            Err(WorkerExecutorError::AgentNotFound { .. }) => return Ok(()),
            Err(error) => return Err(error),
        };
        worker
            .ensure_management_fingerprint(expected_fingerprint)
            .await?;
        // A running deletion that already stopped the state actor answers as a missing agent.
        let metadata = match worker.try_get_latest_worker_metadata().await {
            Err(_) if worker.answers_as_deleted().await => return Ok(()),
            metadata => metadata?,
        };
        // A deletion that failed before it removed the durable state keeps the agent, and is
        // refused. A running deletion, or one past that stage, answers as a missing agent below;
        // a lost shard keeps the routing miss that the read above or the retirement below gives.
        if !worker.retired_for_lost_shard()
            && worker.deletion_owns_retirement().await
            && !worker.answers_as_deleted().await
        {
            return Err(WorkerExecutorError::invalid_request(
                "Worker is being deleted",
            ));
        }

        // A start that replays the history of an idle agent without due invocations is not
        // such work and stays ignored.
        let decision = interrupt_decision(
            &metadata.last_known_status.status,
            worker.idle_with_due_invocations(&metadata.last_known_status),
            crash_requester.is_some(),
        );
        if decision == InterruptDecision::Ignore {
            match metadata.last_known_status.status {
                AgentStatus::Exited => warn!("Attempted interrupting worker which already exited"),
                AgentStatus::Idle => warn!("Attempted interrupting worker which is idle"),
                AgentStatus::Failed => warn!("Attempted interrupting worker which is failed"),
                AgentStatus::Interrupted => {
                    warn!("Attempted interrupting worker which is already interrupted")
                }
                AgentStatus::Sandboxed => warn!("Attempted interrupting a sandboxed worker"),
                _ => unreachable!(),
            }
            return Ok(());
        }

        if decision == InterruptDecision::Interrupt {
            match metadata.last_known_status.status {
                AgentStatus::Suspended => debug!("Marking suspended worker as interrupted"),
                AgentStatus::Idle => debug!("Interrupting idle worker with work in progress"),
                AgentStatus::Retrying => {
                    debug!("Marking worker scheduled to be retried as interrupted")
                }
                _ => {}
            }
        }

        let interrupt_kind = match decision {
            InterruptDecision::Interrupt => InterruptKind::Interrupt(Timestamp::now_utc()),
            InterruptDecision::Restart => InterruptKind::Restart,
            InterruptDecision::Ignore => unreachable!(),
        };
        match crash_requester {
            Some(requester) if decision == InterruptDecision::Restart => {
                if let Some(mut await_interruption) = worker.simulate_crash(requester).await? {
                    await_interruption.recv().await.unwrap();
                }
            }
            _ => {
                worker
                    .interrupt_and_drain_projections(interrupt_kind)
                    .await?;
            }
        }
        Ok(())
    }

    /// Simulates a crash by `requester` in a task of its own: a request that is dropped after
    /// the commit of its `SimulatedCrash` started still registers the `Restart`.
    pub(in crate::worker) async fn simulate_crash(
        self: &Arc<Self>,
        requester: Caller,
    ) -> Result<Option<tokio::sync::broadcast::Receiver<()>>, WorkerExecutorError> {
        let worker = self.clone();
        tokio::spawn(async move { worker.record_and_queue_crash(requester).await })
            .await
            .map_err(|error| {
                WorkerExecutorError::runtime(format!("Simulated crash failed: {error}"))
            })?
    }

    /// Registers the `Restart` of a simulated crash and records it as `SimulatedCrash` by
    /// `requester`, both under the instance lock and the interrupt lock, as `queue_interrupt`
    /// takes them. A `Restart` that the interrupt queue refuses is not recorded.
    ///
    /// A stored `SimulatedCrash` always gets its `Restart`. When the status after the commit does
    /// not read, the restart still goes ahead and the read error is returned after it.
    async fn record_and_queue_crash(
        self: &Arc<Self>,
        requester: Caller,
    ) -> Result<Option<tokio::sync::broadcast::Receiver<()>>, WorkerExecutorError> {
        let kind = InterruptKind::Restart;
        let (pending, was_running, stored) = loop {
            let lifecycle = self.instance.lock().await;
            if lifecycle.ensure_not_deleting().is_err() {
                return Ok(None);
            }
            let Some(mut interrupts) = self.interrupt_signal.try_lock() else {
                drop(lifecycle);
                tokio::task::yield_now().await;
                continue;
            };
            if !interrupts.accepts(kind) {
                warn!("Attempted simulating a crash of a worker that is already stopping");
                return Ok(None);
            }
            let stored = self
                .add_and_commit_stored(
                    &lifecycle,
                    OplogEntry::simulated_crash(Box::new(requester)),
                    None,
                )
                .await?;
            let pending = register_interrupt_request(
                &mut interrupts,
                &self.interrupt_establishment_tail,
                kind,
                false,
                UnloadRequest::ordinary(UnloadReason::from_interrupt(kind)),
            )
            .expect("the interrupt queue accepted the restart");
            break (pending, lifecycle.running_runtime().is_some(), stored);
        };
        let established = self
            .start_interrupt_establishment(pending, was_running)
            .await
            .expect("worker interruption establishment task failed");
        match stored {
            StoredAppend::Reported(_) => established,
            StoredAppend::Unreported(unreadable) => Err(unreadable.into()),
        }
    }

    /// Starts or wakes the agent for a management resume by `requester`. The start runs in its
    /// own task, so a request dropped once it is polled still finishes it: a stored `Resumed` or
    /// `ResumeRequested` always gets its effect, the publish of the resume and the start or wake.
    pub(in crate::worker) async fn start_for_resume(
        self: Arc<Self>,
        requester: Caller,
    ) -> Result<(), WorkerExecutorError> {
        tokio::spawn(Self::start_if_needed_by(self, 0, None, Some(requester)))
            .await
            .map_err(|error| WorkerExecutorError::runtime(format!("Resume failed: {error}")))?
            .map(|_| ())
    }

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
        let worker = Self::get_existing_suspended(deps, owned_agent_id).await?;
        worker
            .ensure_management_fingerprint(expected_fingerprint)
            .await?;
        let worker = worker.unretired_generation().await?;
        worker.ensure_component_agent_ingress("resume")?;
        let metadata = worker.try_get_latest_worker_metadata().await?;

        match resume_decision(
            &metadata.last_known_status.status,
            metadata.last_known_status.last_error_kind,
            force,
        ) {
            ResumeDecision::PreviousFailed => {
                // An unreadable history gives its read error, not a prior failure.
                let error_and_retry_count = Ctx::get_last_error_and_retry_count(
                    deps,
                    owned_agent_id,
                    metadata.agent_mode,
                    &metadata.last_known_status,
                )
                .await?;
                if let Some(last_error) = error_and_retry_count {
                    return if metadata.last_known_status.last_error_kind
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
            decision @ (ResumeDecision::Start | ResumeDecision::ForceStart) => {
                match decision {
                    ResumeDecision::Start => info!(
                        "Activating {:?} worker {owned_agent_id} due to explicit resume request",
                        metadata.last_known_status.status
                    ),
                    ResumeDecision::ForceStart => info!(
                        "Force activating {:?} worker {owned_agent_id} due to explicit resume request",
                        metadata.last_known_status.status
                    ),
                    _ => unreachable!(),
                }
                worker.start_for_resume(requester).await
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
        drain: UpdateDrain,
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

        // No target revision can make a refused source run an update, so the refusal does not
        // wait for the target's metadata. A source that fails after this decision is refused by
        // the admission's recheck in the state actor.
        let decision = if never_live {
            never_live_update_decision(&status.status, disable_wakeup)
        } else {
            update_decision(&status.status, mode, disable_wakeup)
        };
        if let UpdateDecision::Refuse(refusal) = decision {
            return Err(refusal.error());
        }

        // A worker's durable agent mode selects its oplog namespace and cannot change across
        // component revisions. Unknown revisions are still queued so the update loop records the
        // canonical FailedUpdate entry. Automatic updates defer every target lookup until their
        // replay strategy has been durably selected at the queue head and validated.
        if mode != UpdateMode::Automatic
            && let Ok(target_component_metadata) = deps
                .component_service()
                .get_metadata(worker.require_component_id()?, Some(target_revision))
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

        match (mode, decision) {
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
                        // The folded status of an agent that is not loaded can be `Idle`, and
                        // then no invocation loop consumes the restart. Starting it does; the
                        // start of a loaded agent only wakes its loop.
                        if !disable_wakeup {
                            Self::activate_admitted_update(worker, update_attempt_index).await?;
                        }
                    }
                    UpdateDecision::Refuse(_) => unreachable!(),
                }
                Ok(update_attempt_index)
            }
            (UpdateMode::Manual, decision) => {
                let update_attempt_index = worker
                    .enqueue_manual_update(target_revision, requester, drain, disable_wakeup)
                    .await?;

                match decision {
                    UpdateDecision::Queue => {
                        debug!("Skipping worker activation due to disable_wakeup flag")
                    }
                    UpdateDecision::QueueAndStart => {
                        Self::start_if_needed(worker).await?;
                    }
                    UpdateDecision::Refuse(_) | UpdateDecision::QueueAndRestart => unreachable!(),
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

    /// Called by a revert after it retired this generation, when the status after the revert
    /// leaves work that only a start runs (`AgentStatusRecord::needs_start`). Only the invocation
    /// loop runs durable pending work, so the generation that replaces this one must start.
    ///
    /// A `ScheduledAction::StartPendingWork` of this incarnation is committed first. It retries
    /// the start when the start request fails, for example when the successor cannot be loaded,
    /// when a later revert retires the successor before it starts, or when the executor stops
    /// before the start. The start itself runs in the background, so the revert does not wait for
    /// a cold load. Both starts check `needs_start` again under the startup instance lock
    /// (`Worker::start_for_pending_work`), so neither resumes an agent that was interrupted
    /// meanwhile. The task cancels the scheduled start once its start request is decided.
    async fn start_after_revert(self: &Arc<Self>) {
        let scheduler = self.deps.scheduler_service();
        let retry = scheduler
            .schedule(
                jiff::Timestamp::now() + REVERT_START_RETRY_DELAY,
                golem_common::model::ScheduledAction::StartPendingWork {
                    owned_agent_id: self.owned_agent_id.clone(),
                    target_worker_fingerprint: self.initial_worker_metadata.fingerprint,
                },
            )
            .await;
        let retired = self.clone();
        let start = async move {
            let mut successor = None;
            let started = async {
                let worker = retired.clone().unretired_generation().await?;
                successor = Some(worker.clone());
                Self::start_for_pending_work(worker).await
            }
            .await;
            let Err(error) = started else {
                scheduler.cancel(retry).await;
                return;
            };
            // A deletion or a lost shard decides the start instead. A later revert that retired
            // the successor may have rejected its cut without a start of its own, so the
            // scheduled start stays to start the generation after it.
            let decided_elsewhere = match &successor {
                _ if matches!(error, WorkerExecutorError::AgentNotFound { .. }) => true,
                Some(worker) => {
                    worker.retired_for_lost_shard() || worker.deletion_owns_retirement().await
                }
                None => retired.retired_for_lost_shard(),
            };
            if decided_elsewhere {
                debug!(%error, "A later lifecycle change decides the start after the revert");
                scheduler.cancel(retry).await;
            } else if successor
                .as_ref()
                .is_some_and(|worker| worker.owner_retirement_requested.is_cancelled())
            {
                debug!(%error, "The successor retired before the start after the revert; the scheduled start retries it");
            } else {
                warn!(%error, "Failed to start a reverted worker; the scheduled start retries it");
            }
        };
        // Executor shutdown cancels and joins the start before it stops the state actors that
        // the start reads. A start that the shutdown cancels or refuses leaves the scheduled
        // start to the executor that holds the shard next.
        if !self
            .active_agents()
            .invocation_loops()
            .spawn_background(start)
        {
            debug!("The executor is shutting down; the scheduled start starts the reverted worker");
        }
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
                    .read_exact(&RevertRead(()).into(), owned_agent_id, agent_mode, index, 1)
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
                worker.require_component_id()?,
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

    #[test]
    fn a_manual_update_or_a_constructor_reservation_alone_is_not_work_for_an_idle_interrupt() {
        use golem_common::model::PendingInvocationRef;
        use golem_common::model::oplog::OplogIndex;

        let now = Timestamp::now_utc();
        let later = Timestamp::from(now.to_millis() + 3_600_000);
        let pending =
            |key: Option<InvocationId>, not_before: Option<Timestamp>| PendingInvocationRef {
                timestamp: now,
                not_before,
                oplog_index: OplogIndex::INITIAL,
                manual_update_target_revision: key.is_none().then_some(ComponentRevision::INITIAL),
                idempotency_key: key,
                operation: None,
                ancestors_here: Default::default(),
                caller_waits: true,
                creation_record: None,
                drain_deadline: None,
            };
        let mut status = AgentStatusRecord {
            status: AgentStatus::Idle,
            pending_invocations: vec![pending(None, None)].into(),
            ..AgentStatusRecord::default()
        };
        assert!(!idle_with_due_invocations(&status, None));
        status
            .pending_invocations
            .push(pending(Some(uuid::Uuid::new_v4().into()), Some(later)));
        assert!(!idle_with_due_invocations(&status, None));

        // A due constructor reservation is work, unless it is the reservation of an ephemeral
        // agent that never began executing.
        let constructor: InvocationId = uuid::Uuid::new_v4().into();
        status
            .pending_invocations
            .push(pending(Some(constructor), None));
        assert!(idle_with_due_invocations(&status, None));
        assert!(!idle_with_due_invocations(&status, Some(&constructor)));

        status
            .pending_invocations
            .push(pending(Some(uuid::Uuid::new_v4().into()), None));
        assert!(idle_with_due_invocations(&status, Some(&constructor)));
        status.status = AgentStatus::Running;
        assert!(!idle_with_due_invocations(&status, None));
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
            assert_eq!(interrupt_decision(status, false, false), expected);
            assert_eq!(interrupt_decision(status, false, true), expected_recovering);
        }

        // Work in progress changes only the decision for an idle status.
        for status in STATUSES {
            let (expected, expected_recovering) = if status == AgentStatus::Idle {
                (InterruptDecision::Interrupt, InterruptDecision::Restart)
            } else {
                (
                    interrupt_decision(&status, false, false),
                    interrupt_decision(&status, false, true),
                )
            };
            assert_eq!(interrupt_decision(&status, true, false), expected);
            assert_eq!(interrupt_decision(&status, true, true), expected_recovering);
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
            UpdateDecision::Refuse(UpdateRefusal::Exited),
            UpdateDecision::Refuse(UpdateRefusal::Sandboxed),
        ];
        let automatic_without_wakeup = [
            UpdateDecision::QueueAndRestart,
            UpdateDecision::QueueAndRestart,
            UpdateDecision::Queue,
            UpdateDecision::Queue,
            UpdateDecision::Queue,
            UpdateDecision::Queue,
            UpdateDecision::Refuse(UpdateRefusal::Exited),
            UpdateDecision::Refuse(UpdateRefusal::Sandboxed),
        ];
        let manual = [
            UpdateDecision::QueueAndStart,
            UpdateDecision::QueueAndStart,
            UpdateDecision::QueueAndStart,
            UpdateDecision::QueueAndStart,
            UpdateDecision::QueueAndStart,
            UpdateDecision::Refuse(UpdateRefusal::Failed),
            UpdateDecision::Refuse(UpdateRefusal::Exited),
            UpdateDecision::QueueAndStart,
        ];
        let manual_without_wakeup = [
            UpdateDecision::Queue,
            UpdateDecision::Queue,
            UpdateDecision::Queue,
            UpdateDecision::Queue,
            UpdateDecision::Queue,
            UpdateDecision::Refuse(UpdateRefusal::Failed),
            UpdateDecision::Refuse(UpdateRefusal::Exited),
            UpdateDecision::Queue,
        ];

        for (i, status) in STATUSES.iter().enumerate() {
            assert_eq!(
                update_decision(status, UpdateMode::Automatic, false),
                automatic[i]
            );
            assert_eq!(
                update_decision(status, UpdateMode::Automatic, true),
                automatic_without_wakeup[i]
            );
            assert_eq!(
                update_decision(status, UpdateMode::Manual, false),
                manual[i]
            );
            assert_eq!(
                update_decision(status, UpdateMode::Manual, true),
                manual_without_wakeup[i]
            );
        }
    }
}

use crate::worker::*;

/// How a manual update waits for the agent to become idle. An automatic update does not wait.
#[derive(Clone, Copy, Debug)]
pub struct UpdateDrain {
    /// The update fails when the agent is not idle within this time.
    pub timeout: Duration,
    /// Request the cancellation of all running invocations and their background work.
    pub cancel_in_flight: bool,
}

/// What the resident agent knows about the drains of its manual updates. `drained` changes under
/// the instance lock.
#[derive(Debug, Default)]
pub(in crate::worker) struct UpdateDrains {
    /// The admission index of the manual update that found the agent idle last. Its drain is over,
    /// so its timeout no longer applies.
    drained: Option<OplogIndex>,
    /// The update whose timeout must still start the agent for the invocations it held.
    wake_owed: Option<InvocationId>,
    activity: AgentActivity,
}

/// Whether the agent does work that a manual update waits for, as the invocation loop sees it.
/// It includes work after the end of its invocation, which the agent's status does not show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum AgentActivity {
    /// The agent did no work since this process holds it.
    #[default]
    Quiet,
    Busy,
    IdleSince(Timestamp),
}

impl AgentActivity {
    fn instance_starts(&mut self, invocations_running: bool) {
        if invocations_running {
            *self = Self::Busy;
        } else if *self == Self::Busy {
            // The work ended with the earlier instance.
            *self = Self::Quiet;
        }
    }

    fn ended(&mut self, now: Timestamp) {
        if *self == Self::Busy {
            *self = Self::IdleSince(now);
        }
    }
}

fn drain_deadline(timeout_nanos: u64) -> Timestamp {
    Timestamp::from(Timestamp::now_utc().to_millis() + timeout_nanos.div_ceil(1_000_000))
}

impl Default for UpdateDrain {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(60),
            cancel_in_flight: false,
        }
    }
}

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
    /// Enqueues a manual update, and gives the index of its admission.
    ///
    /// This enqueues a special function invocation that saves the component's state and
    /// triggers a restart immediately. From its acceptance no other invocation starts, and it
    /// runs once the agent is idle. When the agent is not idle within the timeout of `drain`, the
    /// update fails ([`Self::expire_update_drain`]).
    ///
    /// With `disable_wakeup`, the drain of an agent that does not run starts when the agent runs
    /// next ([`Self::follow_update_drain`]): neither its timeout nor its cancel requests wake the
    /// agent.
    ///
    /// The instance lock is held from before the expiry of the drain is scheduled until the
    /// admission is committed. The expiry takes the same lock, so one that is delivered at once
    /// finds the admission. A failed acceptance leaves the schedule in place: the error can follow
    /// a stored update, and the expiry of an update that was not stored changes nothing.
    pub async fn enqueue_manual_update(
        self: &Arc<Self>,
        target_revision: ComponentRevision,
        requester: Caller,
        drain: UpdateDrain,
        disable_wakeup: bool,
    ) -> Result<OplogIndex, WorkerExecutorError> {
        self.ensure_component_agent_ingress("manual update")?;
        let instance_guard = self.lock_non_stopping_worker_owned().await;
        if instance_guard.ensure_not_deleting().is_err() {
            return Err(WorkerExecutorError::invalid_request(
                "Cannot enqueue invocation to a deleting worker",
            ));
        }
        if self.owner_retirement_requested.is_cancelled() {
            return Err(self.retirement_error());
        }
        if let Some(error) = instance_guard.startup_failure().cloned() {
            drop(instance_guard);
            let status = self.try_get_repaired_status().await?;
            return Err(UpdateRefusal::of_manual_update(status.status)
                .map_or(error, |refusal| refusal.error()));
        }
        if self.never_live() {
            return Err(WorkerExecutorError::AgentNeverLive {
                agent_id: self.owned_agent_id.agent_id,
            });
        }

        let update = InvocationId::new();
        let timeout_nanos = u64::try_from(drain.timeout.as_nanos()).unwrap_or(u64::MAX);
        let starts_now = !disable_wakeup
            || matches!(
                instance_guard.state(),
                super::WorkerInstance::WaitingForPermit(_) | super::WorkerInstance::Running(_)
            );
        let deadline = starts_now.then(|| drain_deadline(timeout_nanos));
        let (_, entry) = self
            .pending_invocation_entry(
                &self.oplog,
                AgentInvocation::ManualUpdate {
                    idempotency_key: update,
                    target_revision,
                    requester,
                    drain: ManualUpdateDrain {
                        timeout_nanos,
                        cancel_in_flight: drain.cancel_in_flight,
                        deadline,
                    },
                },
                None,
                true,
            )
            .await?;
        if let Some(deadline) = deadline {
            self.schedule_drain_expiry(update, deadline, timeout_nanos)
                .await;
        }
        // The update has no key to look up after a failed report, so the stored entry is reported
        // as stored, and the loop is woken for it.
        let index = match self
            .state_actor
            .append_manual_update(entry, instance_guard)
            .await
            .inspect_err(|error| {
                self.retire_if_shard_lost(error);
            })? {
            StoredAppend::Reported(index) => index,
            StoredAppend::Unreported(error) => return Err(error.into()),
        };
        if starts_now && drain.cancel_in_flight {
            self.cancel_invocations_started_before(index).await;
        }
        Ok(index)
    }

    async fn schedule_drain_expiry(
        &self,
        update: InvocationId,
        deadline: Timestamp,
        drain_timeout_nanos: u64,
    ) {
        self.deps
            .scheduler_service()
            .schedule(
                jiff::Timestamp::from_millisecond(deadline.to_millis() as i64)
                    .unwrap_or(jiff::Timestamp::MAX),
                golem_common::model::ScheduledAction::ExpireUpdateDrain {
                    owned_agent_id: self.owned_agent_id.clone(),
                    target_worker_fingerprint: self.initial_worker_metadata.fingerprint,
                    update,
                    deadline,
                    drain_timeout_nanos,
                },
            )
            .await;
    }

    /// Requests the cancellation of the invocations that the manual update admitted at
    /// `admission_index` waits for: every one that started before the admission and still runs,
    /// or whose background work runs. An invocation that started after it runs because the drain
    /// ended. Code that ignores its request goes on.
    ///
    /// The update is accepted already, so a request that fails is logged and stops neither the
    /// other requests nor the update.
    pub(in crate::worker) async fn cancel_invocations_started_before(
        self: &Arc<Self>,
        admission_index: OplogIndex,
    ) {
        let agent_id = self.owned_agent_id.agent_id;
        let status = match self.try_get_repaired_status().await {
            Ok(status) => status,
            Err(error) => {
                warn!(%agent_id, %error, "Failed to find the invocations that a manual update cancels");
                return;
            }
        };
        for running in status.running.iter().filter(|running| {
            running.request().index < admission_index
                && !status
                    .cancel_requests
                    .contains_key(&(*running.key()).into())
        }) {
            let invocation_id = *running.key();
            if let Err(error) = self.cancel_invocation(invocation_id, None).await {
                warn!(%agent_id, %invocation_id, %error, "Failed to request the cancel of an invocation for a manual update");
            }
        }
    }

    /// Called by the invocation loop before each start of the agent's instance. A pending manual
    /// update that was accepted without waking the agent starts its drain now, and the cancel
    /// requests of a drain that an earlier stop lost are sent.
    pub(in crate::worker) async fn instance_starts(self: &Arc<Self>) {
        let status = self.get_last_known_status().await;
        self.update_drains
            .lock()
            .unwrap()
            .activity
            .instance_starts(!status.running.is_empty());
        self.follow_update_drains(status);
    }

    /// Called by the invocation loop before it reports a start as successful, when replay handed
    /// over work that still runs. The agent's status does not show work that outlived its
    /// invocation, so an expiry that came during the replay found the agent idle and did nothing:
    /// an update whose deadline passed fails now.
    pub(in crate::worker) async fn recovered_work_runs(self: &Arc<Self>) {
        self.mark_busy();
        self.follow_update_drains(self.get_last_known_status().await);
    }

    /// Runs [`Self::follow_update_drain`] for each manual update that is pending in `status`, and
    /// again for the ones that failed, for example because a payload could not be read. This runs
    /// beside the loop: it takes the instance lock, and a stop holds that lock until the loop
    /// ended.
    fn follow_update_drains(self: &Arc<Self>, status: Arc<AgentStatusRecord>) {
        let mut updates: Vec<_> = status
            .pending_invocations
            .iter()
            .filter(|pending| pending.is_manual_update())
            .map(|pending| pending.oplog_index)
            .collect();
        if updates.is_empty() {
            return;
        }
        let worker = self.clone();
        self.tasks.spawn(async move {
            for attempt in 0.. {
                let mut failed = Vec::new();
                for admission_index in updates {
                    if let Err(error) = worker.follow_update_drain(admission_index).await {
                        warn!(
                            agent_id = %worker.owned_agent_id.agent_id,
                            %admission_index,
                            %error,
                            "Failed to follow the drain of a manual update"
                        );
                        failed.push(admission_index);
                    }
                }
                if failed.is_empty() {
                    return;
                }
                updates = failed;
                tokio::select! {
                    () = worker.owner_retirement_requested.cancelled() => return,
                    () = tokio::time::sleep(worker.infrastructure_recovery_delay(attempt)) => {}
                }
            }
        });
    }

    /// Brings the drain of the manual update admitted at `admission_index` up to date, while the
    /// agent runs: starts a drain that did not start with the admission, fails an update whose
    /// deadline passed while the agent was busy, and sends the cancel requests. It does nothing
    /// for an update that is no longer pending, or when the agent stopped: its next start follows
    /// the drain again.
    async fn follow_update_drain(
        self: &Arc<Self>,
        admission_index: OplogIndex,
    ) -> Result<(), WorkerExecutorError> {
        let instance_guard = self.lock_non_stopping_worker().await;
        if !matches!(instance_guard.state(), super::WorkerInstance::Running(_))
            || self.owner_retirement_requested.is_cancelled()
        {
            return Ok(());
        }
        let status = self.try_get_repaired_status().await?;
        let Some(pending) = status
            .pending_invocations
            .iter()
            .find(|pending| pending.oplog_index == admission_index)
        else {
            return Ok(());
        };
        if self.update_drains.lock().unwrap().drained == Some(admission_index) {
            return Ok(());
        }
        let AgentInvocation::ManualUpdate {
            idempotency_key,
            target_revision,
            drain,
            ..
        } = self
            .hydrate_pending_invocation(pending, &status)
            .await?
            .invocation
        else {
            return Ok(());
        };
        let deadline = match drain.deadline.or(pending.drain_deadline) {
            Some(deadline) => deadline,
            None => {
                let deadline = drain_deadline(drain.timeout_nanos);
                // Like an admission, the entry is committed after its expiry is scheduled, so a
                // stored deadline always has an expiry.
                self.schedule_drain_expiry(idempotency_key, deadline, drain.timeout_nanos)
                    .await;
                self.add_and_commit_oplog_internal(
                    &instance_guard,
                    OplogEntry::update_drain_started(admission_index, deadline),
                    None,
                )
                .await?;
                deadline
            }
        };
        if self.drain_timed_out(deadline, &status, &instance_guard) {
            return self
                .fail_drained_out_update(
                    &instance_guard,
                    admission_index,
                    target_revision,
                    drain.timeout_nanos,
                )
                .await;
        }
        drop(instance_guard);
        if drain.cancel_in_flight {
            self.cancel_invocations_started_before(admission_index)
                .await;
        }
        Ok(())
    }

    /// Ends the drain of the manual update admitted at `admission_index`: the agent is idle, so
    /// the invocation loop starts the update. Gives `false` when the update must not start: its
    /// drain timed out, which this records when the scheduled expiry is late.
    pub(in crate::worker) async fn end_update_drain(
        &self,
        admission_index: OplogIndex,
        target_revision: ComponentRevision,
        drain: &ManualUpdateDrain,
    ) -> Result<bool, WorkerExecutorError> {
        // Taken like in `end_reentrant_pending_invocations`: the running loop must not wait for a
        // stopping instance to join this loop.
        let instance_guard = self.instance.lock().await;
        let status = self.try_get_repaired_status().await?;
        let Some(pending) = status
            .pending_invocations
            .iter()
            .find(|pending| pending.oplog_index == admission_index)
        else {
            return Ok(false);
        };
        if let Some(deadline) = drain.deadline.or(pending.drain_deadline)
            && self.drain_timed_out(deadline, &status, &instance_guard)
        {
            self.fail_drained_out_update(
                &instance_guard,
                admission_index,
                target_revision,
                drain.timeout_nanos,
            )
            .await?;
            return Ok(false);
        }
        self.update_drains.lock().unwrap().drained = Some(admission_index);
        Ok(true)
    }

    /// Fails the manual update that the request `update` asked for with `update-drain-timeout`
    /// when the agent was still busy at `deadline`. The agent keeps its revision, and its pending
    /// invocations start again. An update that found the agent idle goes on, and so does the
    /// update of an idle agent whose loop did not start it yet.
    ///
    /// An unloaded agent does not show whether it is idle, because its status does not hold work
    /// that outlived its invocation. Its start does: replay hands such work to the loop, which
    /// fails the update ([`Self::recovered_work_runs`]), or the loop finds the agent idle and
    /// applies the update. The expiry therefore starts the agent.
    ///
    /// An expiry with another deadline than the stored one belongs to a start of the drain that
    /// was not stored, and does nothing.
    pub(crate) async fn expire_update_drain(
        self: &Arc<Self>,
        update: InvocationId,
        deadline: Timestamp,
        drain_timeout: Duration,
    ) -> Result<(), WorkerExecutorError> {
        let instance_guard = self.lock_non_stopping_worker().await;
        if instance_guard.ensure_not_deleting().is_err() {
            return Ok(());
        }
        if self.owner_retirement_requested.is_cancelled() {
            return Err(self.retirement_error());
        }
        let status = self.try_get_repaired_status().await?;
        let pending = status.pending_invocations.iter().find_map(|pending| {
            let target_revision = pending.manual_update_target_revision?;
            let request = status.history.requests.get(&pending.oplog_index)?;
            (request.invocation_id == update).then_some((pending, target_revision))
        });
        if let Some((pending, target_revision)) = pending {
            let admission_index = pending.oplog_index;
            if pending
                .drain_deadline
                .is_some_and(|stored| stored != deadline)
            {
                return Ok(());
            }
            if self.update_drains.lock().unwrap().drained == Some(admission_index) {
                return Ok(());
            }
            if self.busy_after(deadline, &status, &instance_guard) {
                self.update_drains.lock().unwrap().wake_owed = Some(update);
                self.fail_drained_out_update(
                    &instance_guard,
                    admission_index,
                    target_revision,
                    drain_timeout.as_nanos() as u64,
                )
                .await?;
            }
        } else if self.update_drains.lock().unwrap().wake_owed != Some(update) {
            // The update ended another way, or was never stored: nothing waits for this expiry.
            return Ok(());
        }
        drop(instance_guard);
        // The agent can have suspended meanwhile, with the update or the invocations that the drain
        // held still pending. A failed start is redelivered; after a crash, the recovery of the
        // shard starts the agent for its pending work.
        Worker::start_for_pending_work(self.clone()).await?;
        self.update_drains.lock().unwrap().wake_owed = None;
        Ok(())
    }

    /// Whether `deadline` passed while the agent was busy.
    fn drain_timed_out(
        &self,
        deadline: Timestamp,
        status: &AgentStatusRecord,
        lifecycle: &super::WorkerLifecycle,
    ) -> bool {
        deadline < Timestamp::now_utc() && self.busy_after(deadline, status, lifecycle)
    }

    /// Whether the agent was busy after `deadline`, which passed: it still is, or it became idle
    /// later than that. An agent that only waits for its start to finish, and a resident one that
    /// runs nothing, are not busy.
    fn busy_after(
        &self,
        deadline: Timestamp,
        status: &AgentStatusRecord,
        lifecycle: &super::WorkerLifecycle,
    ) -> bool {
        // The constructor goes before the update.
        !status.running.is_empty()
            || status.pending_invocations.iter().any(|pending| {
                pending.operation == Some(golem_common::model::InvocationOperation::Constructor)
            })
            || match self.update_drains.lock().unwrap().activity {
                AgentActivity::Quiet => false,
                // Work that no invocation of the status owns ends with the instance.
                AgentActivity::Busy => {
                    matches!(lifecycle.state(), super::WorkerInstance::Running(_))
                }
                AgentActivity::IdleSince(since) => since.to_millis() > deadline.to_millis(),
            }
    }

    async fn fail_drained_out_update(
        &self,
        lifecycle: &super::WorkerLifecycle,
        admission_index: OplogIndex,
        target_revision: ComponentRevision,
        drain_timeout_nanos: u64,
    ) -> Result<(), WorkerExecutorError> {
        warn!(agent_id = %self.owned_agent_id.agent_id, %target_revision, "The drain of a manual update timed out");
        self.add_and_commit_oplog_internal(
            lifecycle,
            super::start_outcome::failed_admission_of(
                target_revision,
                admission_index,
                format!(
                    "update-drain-timeout: the agent did not become idle for the update within {:?}",
                    Duration::from_nanos(drain_timeout_nanos)
                ),
                golem_common::model::oplog::UpdateFailureClass::DrainTimeout,
            ),
            Some(WorkerCommand::WorkAvailable),
        )
        .await?;
        Ok(())
    }

    /// Called when the agent starts work that keeps it from being idle.
    pub(in crate::worker) fn mark_busy(&self) {
        self.update_drains.lock().unwrap().activity = AgentActivity::Busy;
    }

    /// Called by the invocation loop when none of the agent's work runs any more.
    pub(in crate::worker) fn mark_idle(&self) {
        self.update_drains
            .lock()
            .unwrap()
            .activity
            .ended(Timestamp::now_utc());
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
    pub async fn cancel_awaited_rpc(
        self: &Arc<Self>,
        evidence: crate::services::rpc::awaited_rpc::VerifiedDroppedRpc,
    ) -> Result<golem_common::model::oplog::DroppedRpcCancelDisposition, WorkerExecutorError> {
        use golem_common::model::oplog::DroppedRpcCancelDisposition;
        let worker = self.clone();
        self.tasks
            .finish_on_drop(tokio::spawn(async move {
                let key = evidence.binding.invocation_id();
                let guard = worker.lock_non_stopping_worker_owned().await;
                guard.ensure_not_deleting().map_err(|_| {
                    WorkerExecutorError::invalid_request(
                        "Cannot cancel an awaited RPC on a deleting worker",
                    )
                })?;
                // Nothing starts a retired generation, so it could not deliver the request. The
                // source keeps its intent and sends it again to the next generation.
                if worker.owner_retirement_requested.is_cancelled() {
                    return Err(worker.retirement_error());
                }
                let (disposition, withdrawn) = worker
                    .state_actor
                    .cancel_awaited_rpc(evidence, guard)
                    .await?;
                match disposition {
                    DroppedRpcCancelDisposition::Requested => {
                        worker.cancel_requests.request(key.into());
                        let status = worker.get_repaired_status().await?;
                        worker
                            .cancel_requests
                            .retain(|key| status.cancel_requests.contains_key(key));
                        worker.resume_for_cancel_delivery(&status);
                    }
                    DroppedRpcCancelDisposition::Withdrawn => {
                        worker.publish_cancelled(&withdrawn).await
                    }
                    DroppedRpcCancelDisposition::Fenced
                    | DroppedRpcCancelDisposition::Finished
                    | DroppedRpcCancelDisposition::ObserverDetached
                    | DroppedRpcCancelDisposition::TargetGone => {}
                }
                Ok(disposition)
            }))
            .await
            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
    }

    /// [`Self::cancel_invocation`] on the generation that accepts work: when a revert or an
    /// interrupt retires this one, the generation that replaces it decides.
    pub async fn cancel_invocation_in_current_generation(
        self: &Arc<Self>,
        idempotency_key: InvocationId,
        requester: Option<&Caller>,
    ) -> Result<CancelInvocationOutcome, WorkerExecutorError> {
        let mut worker = self.clone();
        loop {
            worker = worker.unretired_generation().await?;
            let outcome = worker.cancel_invocation(idempotency_key, requester).await;
            // The generation can retire while the cancel waits for its instance lock.
            if outcome.is_ok()
                || !worker.owner_retirement_requested.is_cancelled()
                || worker.retired_for_lost_shard()
                || worker.deletion_owns_retirement().await
            {
                return outcome;
            }
        }
    }

    /// Withdraws an invocation that has not started, or records the cancel request of one that
    /// started and whose code can still react to it. The decision is taken under the instance
    /// lock, so a start that wins the race records a request instead of a withdrawal. Waiters of
    /// a withdrawn invocation are woken with `InvocationCancelled`.
    /// `requester` is who asked for the cancel; with one, each cancellation of the withdrawal
    /// names it. Internal cleanup passes none.
    ///
    /// The decision runs on a task the worker owns, so a caller that stops awaiting cannot leave
    /// a committed request or withdrawal without its publication and wakeup. A retired generation
    /// refuses: nothing starts it, so it could not deliver the request.
    pub async fn cancel_invocation(
        self: &Arc<Self>,
        idempotency_key: InvocationId,
        requester: Option<&Caller>,
    ) -> Result<CancelInvocationOutcome, WorkerExecutorError> {
        let worker = self.clone();
        let requester = requester.cloned();
        self.tasks
            .finish_on_drop(tokio::spawn(async move {
                worker
                    .decide_cancel(idempotency_key, requester.as_ref())
                    .await
            }))
            .await
            .map_err(|error| WorkerExecutorError::runtime(error.to_string()))?
    }

    async fn decide_cancel(
        self: &Arc<Self>,
        idempotency_key: InvocationId,
        requester: Option<&Caller>,
    ) -> Result<CancelInvocationOutcome, WorkerExecutorError> {
        let instance_guard = self.lock_non_stopping_worker().await;

        if instance_guard.ensure_not_deleting().is_err() {
            return Err(WorkerExecutorError::invalid_request(
                "Cannot cancel invocation on a deleting worker",
            ));
        };
        if self.owner_retirement_requested.is_cancelled() {
            return Err(self.retirement_error());
        }

        let status = self.get_repaired_status().await?;
        let pending = status
            .pending_invocations
            .iter()
            .any(|pending| pending.has_idempotency_key(&idempotency_key));
        // An ephemeral target runs one invocation. Once its execution began, its constructor
        // runs for that invocation, so the invocation counts as started: withdrawing it would
        // leave the target with a constructor and no method. An agent that exited or failed for
        // good runs no more code, so its failed invocation records no request.
        let started = (!super::invocations::runs_no_more(&status)
            && status
                .running
                .get(&idempotency_key)
                .is_some_and(|running| running.accepts_cancel_request()))
            || (pending
                && self.agent_mode() == AgentMode::Ephemeral
                && status.ephemeral_execution_begun);
        if started {
            return self
                .request_cancel(&instance_guard, &status, idempotency_key)
                .await;
        }
        if !pending {
            return Ok(CancelInvocationOutcome::NotPending);
        }

        let withdrawn = self
            .withdraw_pending_invocation(&instance_guard, &status, idempotency_key, requester)
            .await?;

        drop(instance_guard);
        self.publish_cancelled(&withdrawn).await;
        Ok(CancelInvocationOutcome::Withdrawn)
    }

    /// Records the cancel request of a started invocation while its instance is locked, so two
    /// requests cannot both find the invocation without one. A repeated request records nothing.
    ///
    /// The status can still show an invocation settling whose `AgentInvocationSettled` waits in
    /// the oplog buffer for the next start. That entry is committed before the request, so the
    /// request changes nothing, and the answer is `NotPending`. The answer is the same when the
    /// invocation's loop commits its end between this commit and the status read after it.
    async fn request_cancel(
        self: &Arc<Self>,
        instance_guard: &tokio::sync::MutexGuard<'_, WorkerLifecycle>,
        status: &AgentStatusRecord,
        idempotency_key: InvocationId,
    ) -> Result<CancelInvocationOutcome, WorkerExecutorError> {
        if status.cancel_requests.contains_key(&idempotency_key.into()) {
            // The request is committed. Publish it again: publication is idempotent and repairs
            // a request whose first publication did not happen.
            self.cancel_requests.request(idempotency_key.into());
            self.resume_for_cancel_delivery(status);
            return Ok(CancelInvocationOutcome::Requested);
        }
        // The index takes the agent before the request is stored, so a crash before the start
        // below does not hide the request from recovery. A failed write stores nothing.
        if super::state_actor::cancel_request_starts_tracking(status) {
            self.status_flusher
                .track_before_commit()
                .await
                .map_err(WorkerExecutorError::runtime)?;
        }
        self.add_and_commit_oplog_internal(
            instance_guard,
            OplogEntry::invocation_cancel_requested(idempotency_key, None),
            None,
        )
        .await?;
        // Only a committed request reaches the guest. The status read after the commit decides
        // which flags stay: the requests of invocations that settled since are dropped.
        self.cancel_requests.request(idempotency_key.into());
        let status = self.get_repaired_status().await?;
        self.cancel_requests
            .retain(|key| status.cancel_requests.contains_key(key));
        if !status.cancel_requests.contains_key(&idempotency_key.into()) {
            return Ok(CancelInvocationOutcome::NotPending);
        }
        self.resume_for_cancel_delivery(&status);
        Ok(CancelInvocationOutcome::Requested)
    }

    /// Resumes a suspended agent, so it can deliver a recorded cancel request. An agent that
    /// was interrupted, failed or waits for a retry is left alone: it delivers the request when
    /// it runs again. A running agent may be about to suspend, so its start is requested too:
    /// the start request also makes the loop ignore a suspension requested before it, including
    /// a resource-limit suspension, which then traps again at its retry.
    fn resume_for_cancel_delivery(self: &Arc<Self>, status: &AgentStatusRecord) {
        if status.never_live
            || !matches!(status.status, AgentStatus::Suspended | AgentStatus::Running)
        {
            return;
        }
        let worker = self.clone();
        self.tasks.spawn(async move {
            if let Err(error) = Worker::start_if_needed(worker).await {
                warn!(%error, "Failed to resume an agent to deliver a cancel request");
            }
        });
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

    /// Ends each due pending invocation of `keys` whose caller waits for it and whose call tree
    /// lists an invocation that occupies the agent, as the invocation loop found them waiting:
    /// records its cancellation
    /// with the `ReentrantCall` rejection and gives its waiters the `reentrant-call` error. Each
    /// key is checked again against a repaired status under the instance lock, so an entry that a
    /// cancel withdrew or the loop started meanwhile is left alone.
    pub(in crate::worker) async fn end_reentrant_pending_invocations(
        &self,
        keys: &[InvocationId],
    ) -> Result<(), WorkerExecutorError> {
        let ended = {
            // The running loop must not wait for a stopping instance to join this loop.
            let instance = self.instance.lock().await;
            if !matches!(instance.state(), super::WorkerInstance::Running(_))
                || self.owner_retirement_requested.is_cancelled()
            {
                return Ok(());
            }
            let status = self.get_repaired_status().await?;
            let now = Timestamp::now_utc();
            let resident = self.resident_work();
            let error = WorkerExecutorError::reentrant_call(&self.owned_agent_id.agent_id);
            let mut ended = Vec::new();
            for key in keys {
                let reentrant = status.pending_invocations.iter().any(|pending| {
                    pending.has_idempotency_key(key)
                        && pending.is_due(now)
                        && pending.caller_waits
                        && resident.occupied_by(&pending.ancestors_here, &status.running)
                });
                if !reentrant {
                    continue;
                }
                // The pair of a request that never started, as a rejection records it.
                self.add_to_oplog(OplogEntry::cancel_pending_invocation(*key, None, None))
                    .await?;
                self.add_and_commit_oplog_internal(
                    &instance,
                    OplogEntry::error(
                        None,
                        OplogErrorKind::Invocation,
                        Some(*key),
                        super::outcome::recovery_agent_error(&error),
                        OplogIndex::INITIAL,
                        None,
                        None,
                        None,
                    ),
                    Some(WorkerCommand::WorkAvailable),
                )
                .await?;
                ended.push(*key);
            }
            if ended.is_empty() {
                return Ok(());
            }
            (ended, error)
        };
        let (ended, error) = ended;
        {
            let mut hydrated = self.hydrated_invocation_results.write().await;
            for key in &ended {
                hydrated.remove(key);
            }
        }
        for key in &ended {
            self.publish_completion(key, Err(error.clone()));
        }
        Ok(())
    }

    /// Withdraws validated pending work while its instance is locked against starting. A scheduled
    /// method on a never-started ephemeral target also owns the constructor reservation. Returns
    /// the withdrawn keys, after their cancellation is committed.
    ///
    /// With a `requester`, the withdrawal is a cancel that someone asked for, and every
    /// cancellation it causes names that requester. Internal cleanup passes none.
    async fn withdraw_pending_invocation(
        &self,
        instance_guard: &tokio::sync::MutexGuard<'_, WorkerLifecycle>,
        status: &AgentStatusRecord,
        idempotency_key: InvocationId,
        requester: Option<&Caller>,
    ) -> Result<Vec<InvocationId>, WorkerExecutorError> {
        let initialization_key =
            InvocationId::constructor(self.initial_worker_metadata.fingerprint);
        let requester = requester.map(|requester| Box::new(requester.clone()));
        let mut withdrawn = Vec::new();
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
            self.add_to_oplog(OplogEntry::cancel_pending_invocation(
                initialization_key,
                requester.clone(),
                None,
            ))
            .await?;
            withdrawn.push(initialization_key);
        }
        self.add_and_commit_oplog_internal(
            instance_guard,
            OplogEntry::cancel_pending_invocation(idempotency_key, requester, None),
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
            if *cleanup != OwnerCleanupState::PreRemoval
                || !worker.is_current_cached_owner().await
                || worker.owner_retirement_requested.is_cancelled()
            {
                return Err(WorkerExecutorError::runtime("Worker owner is retiring"));
            }
            // A rejected cut restores execution only when this revert stopped it, or when it
            // refused the start that a recorded cancel request asked for. The instance lock
            // covers the cancel, so no start can begin between the check and the cancel.
            let instance_guard = worker.lock_non_stopping_worker().await;
            let stopped_execution = !matches!(
                instance_guard.state(),
                WorkerInstance::Unloaded { .. }
                    | WorkerInstance::Inactive(_)
                    | WorkerInstance::CleanupFailed(_)
            );
            worker.owner_retirement_requested.cancel();
            drop(instance_guard);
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
            // Producers that outlive the stopped Store, such as a memory reconciliation whose
            // caller was dropped with it, append through this fence. Join them before the
            // lifecycle drain, so the revert reads a tip that none of them extends afterwards.
            worker.runtime_append_tasks().seal_and_wait().await;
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
            let needs_start = worker.agent_mode() == AgentMode::Durable
                && match worker.state_actor.try_status().await {
                    Ok(status) => {
                        (result.is_ok()
                            || stopped_execution
                            || status.has_undelivered_cancel_request())
                            && status.needs_start(Timestamp::now_utc())
                    }
                    Err(error) => {
                        debug!(%error, "No status to decide the start after the revert");
                        false
                    }
                };

            // Even rejected cuts retire this shell. A subsequent request reconstructs its
            // producer and status, while the open oplog generation remains reusable.
            worker.status_flusher.begin_delete().await;
            worker.status_checkpointer.begin_delete().await;
            worker.remove_from_active_agents().await;
            *cleanup = OwnerCleanupState::Retired;
            let result = result.map(|reverted| revert_hold.delete_snapshots(reverted));
            drop(cleanup);
            if needs_start {
                worker.start_after_revert().await;
            }
            result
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
    /// invocation that was queued after it has started, a revert to the same cut already applied
    /// (an invocation that the revert left pending may have started since), such as an earlier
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
        use crate::services::oplog::{DurableStreamOplogRecord, OplogOps};

        let region_end = self.oplog.current_oplog_index().await;
        // The preflight folds the status after the revert from a default baseline, so it reads
        // the whole history from index 1. When the retained start is above 1, the read fails as
        // expired.
        let entries = self
            .oplog
            .read_exact(
                &RevertRead(()).into(),
                OplogIndex::INITIAL,
                region_end.as_u64(),
            )
            .await?;
        if let Some(number_of_invocations) = number_of_invocations {
            // An invocation that the revert left pending and that started after it is progress
            // of the applied revert, not a new request: only an invocation whose
            // `PendingAgentInvocation` follows the `Revert` makes the resolution stale.
            let mut started_after = std::collections::HashSet::new();
            let applied_region = entries
                .values()
                .rev()
                .find_map(|entry| match entry {
                    OplogEntry::Revert { dropped_region, .. } => Some(
                        (dropped_region.start == last_oplog_index.next())
                            .then(|| dropped_region.clone()),
                    ),
                    OplogEntry::AgentInvocationStarted { invocation_id, .. } => {
                        started_after.insert(*invocation_id);
                        None
                    }
                    OplogEntry::PendingAgentInvocation { invocation_id, .. }
                        if started_after.contains(invocation_id) =>
                    {
                        Some(None)
                    }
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
                finished_targets: self.config().invocation_results.finished_targets(),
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

            let mut cancelled_by_cut = Vec::new();
            let mut revert_entries = vec![DurableStreamOplogRecord::InlineEntry(
                OplogEntry::revert(dropped_region.clone(), restored_revision, requester),
            )];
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
                revert_entries.push(DurableStreamOplogRecord::Session(
                    None,
                    Box::new(StreamSessionRecord::ForkCut(cut)),
                ));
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
                        revert_entries.push(DurableStreamOplogRecord::InlineEntry(
                            OplogEntry::cancel_pending_invocation(*key, None, None),
                        ));
                        cancelled_by_cut.push(*key);
                    }
                }
            }
            // The source of a dropped call does not cancel it again once it has the answer, so the
            // revert keeps every answer it would remove, and cancels an invocation that it makes
            // pending or running again. The revert keeps an unstarted invocation pending, so it
            // also keeps the undropped reservation of one: without it, the target would refuse
            // the source's cancel or repeated dispatch as an unrelated invocation. Any other
            // undropped call reserves again before its next dispatch.
            for (id, reservation) in &last_known_status.awaited_rpc.reservations {
                let retained = retained_status.awaited_rpc.reservations.get(id);
                let keep = if reservation.disposition.is_some() {
                    retained.is_none_or(|retained| retained.disposition.is_none())
                } else {
                    retained.is_none()
                        && retained_status
                            .pending_invocations
                            .iter()
                            .any(|pending| pending.has_idempotency_key(id))
                };
                if !keep {
                    continue;
                }
                if reservation.disposition.is_some()
                    && let Some(cancellation) = cancel_unfinished_invocation(
                        &retained_status,
                        self.agent_mode(),
                        self.initial_worker_metadata.fingerprint,
                        *id,
                    )
                {
                    revert_entries.extend(
                        cancellation
                            .entries
                            .into_iter()
                            .map(DurableStreamOplogRecord::InlineEntry),
                    );
                    cancelled_by_cut.extend(cancellation.withdrawn);
                }
                let record = self
                    .oplog
                    .upload_payload_owned(AwaitedRpcRecord::CarriedReservation {
                        invocation_id: *id,
                        binding_digest: reservation.binding_digest,
                        disposition: reservation.disposition,
                    })
                    .await
                    .map_err(WorkerExecutorError::runtime)?;
                revert_entries.push(DurableStreamOplogRecord::InlineEntry(
                    OplogEntry::awaited_rpc(record),
                ));
            }
            self.state_actor
                .revert(
                    region_end,
                    revert_entries,
                    !retained_status.awaited_rpc.pending_cancellations.is_empty(),
                )
                .await?;
            self.bump_read_only_cache_epoch();
            self.hydrated_invocation_results.write().await.clear();
            self.current_component
                .store(restored_component.map(Arc::new));
            self.publish_cancelled(&cancelled_by_cut).await;
            Ok(reverted)
        }
    }
    pub(in crate::worker) async fn preflight_revert_restoration(
        &self,
        status: &AgentStatusRecord,
    ) -> Result<Option<golem_service_base::model::component::Component>, WorkerExecutorError> {
        let Some(component_id) = self.component_id() else {
            return Ok(None);
        };
        let checked_head = revert_checked_head(status);
        let active_revision = checked_head
            .map(|update| update.target_revision)
            .unwrap_or(status.component_revision);
        let (_, active_component) = self
            .component_service()
            .get(&self.engine(), component_id, active_revision)
            .await?;

        let selection = self.select_start(status);
        let replay_revision = selection.replay_revision_without_unavailable;
        let replay_component = if active_component.revision == replay_revision {
            active_component.clone()
        } else {
            self.component_service()
                .get_metadata(component_id, Some(replay_revision))
                .await?
        };

        if let Some(snapshot) = &status.authoritative_snapshot {
            self.preflight_snapshot_update_payload(status, snapshot.index)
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
            self.preflight_snapshot_update_payload(status, snapshot_index)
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

        Ok(Some(active_component))
    }
    pub fn update_record<'a>(
        &self,
        status: &'a AgentStatusRecord,
        index: OplogIndex,
    ) -> Result<&'a (UpdateDescription, Caller), WorkerExecutorError> {
        self.oplog
            .retention()
            .check_agent_from(&self.agent_id(), index)?;
        status
            .history
            .updates
            .get(&index)
            .map(Arc::as_ref)
            .ok_or_else(|| {
                WorkerExecutorError::oplog_failed(
                    self.agent_id(),
                    format!("Missing pending update at index {index}"),
                )
            })
    }

    async fn preflight_snapshot_update_payload(
        &self,
        status: &AgentStatusRecord,
        snapshot_index: OplogIndex,
    ) -> Result<(), WorkerExecutorError> {
        let (payload, _) = self
            .oplog
            .retained_snapshot(&self.agent_id(), status, snapshot_index)?
            .ok_or_else(|| {
                WorkerExecutorError::runtime(format!(
                    "Expected snapshot payload at oplog index {snapshot_index}"
                ))
            })?;
        self.oplog
            .download_payload(payload)
            .await
            .map_err(WorkerExecutorError::runtime)?;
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
    /// The invocation has started, and its code can still react to the request: it executes, or
    /// its background work runs. Its cancel request is recorded.
    Requested,
    /// The invocation is neither pending nor running, or no code of it runs again: it is
    /// finished, unknown, or its background work was given up.
    NotPending,
}

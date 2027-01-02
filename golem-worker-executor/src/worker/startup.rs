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

use crate::worker::*;

impl<Ctx: WorkerCtx> Worker<Ctx> {
    pub async fn start_if_needed(
        this: Arc<Worker<Ctx>>,
    ) -> Result<Option<Uuid>, WorkerExecutorError> {
        Self::start_if_needed_internal(this, 0, None).await
    }
    /// Starts an unloaded agent only when its status leaves work that only a start runs
    /// (`AgentStatusRecord::needs_start`). The rule is checked under the instance lock with the
    /// status that the start reads, so an interrupt that committed before it keeps the agent
    /// interrupted. A start that someone already waits for goes ahead. Gives `None` when the rule
    /// declines the start.
    pub async fn start_for_pending_work(
        this: Arc<Worker<Ctx>>,
    ) -> Result<Option<Uuid>, WorkerExecutorError> {
        Self::start_with(this, 0, None, None, true).await
    }
    pub(in crate::worker) async fn start_if_needed_internal(
        this: Arc<Worker<Ctx>>,
        oom_retry_count: u32,
        existing_start_attempt: Option<Uuid>,
    ) -> Result<Option<Uuid>, WorkerExecutorError> {
        Self::start_if_needed_by(this, oom_retry_count, existing_start_attempt, None).await
    }
    /// Starts the agent if it is not running. `requester` is who asked for the start with a
    /// management resume; the `Resumed` that a start of an interrupted invocation writes names
    /// it. Every other start or wake that a management resume asked for commits a
    /// `ResumeRequested` with the requester under the instance lock first. A start that no resume
    /// asked for passes none.
    ///
    /// The start takes its resume time before it waits for the instance lock, and publishes it to
    /// the suspension checks (`resumed_since`) only once it accepted the start and stored its
    /// record, still under the lock. A start that is refused, fails its record or is cancelled
    /// before then supersedes no suspension. A suspension that the loop decides in between goes
    /// ahead: its stop takes the instance lock after the publish, and the recheck after every stop
    /// for a suspension (`restart_if_resumed_since`) starts the agent again, or this start waits
    /// for that stop and starts the unloaded agent.
    pub(in crate::worker) async fn start_if_needed_by(
        this: Arc<Worker<Ctx>>,
        oom_retry_count: u32,
        existing_start_attempt: Option<Uuid>,
        requester: Option<Caller>,
    ) -> Result<Option<Uuid>, WorkerExecutorError> {
        Self::start_with(
            this,
            oom_retry_count,
            existing_start_attempt,
            requester,
            false,
        )
        .await
    }
    async fn start_with(
        this: Arc<Worker<Ctx>>,
        oom_retry_count: u32,
        existing_start_attempt: Option<Uuid>,
        requester: Option<Caller>,
        only_for_pending_work: bool,
    ) -> Result<Option<Uuid>, WorkerExecutorError> {
        let resumed_at = Timestamp::now_utc();
        let mut instance_guard = this.lock_non_stopping_worker().await;
        if let Some(error) = this.monthly_cleanup_failure() {
            return Err(error);
        }
        instance_guard.ensure_not_deleting()?;
        // A handle kept past a retired generation must not start it again: the start would take
        // permits, could append `Resumed` to an oplog the new owner now writes, and a failure in
        // it would publish, by agent id, to the waiters of the generation that replaced this one.
        if this.owner_retirement_requested.is_cancelled() {
            return Err(this.retirement_error());
        }
        // Terminal standalone owners retain results, not executable pending work. A failed
        // primary startup can leave its accepted entry pending in scheduler and recovery indexes.
        if let Some(invocation_id) = this.standalone_invocation_id()
            && retention::deadline(
                Some(invocation_id),
                this.state_actor.try_status().await?.as_ref(),
                this.config().standalone_tool_invocation_retention,
            )
            .is_some()
        {
            return Ok(None);
        }
        match instance_guard.transition() {
            LifecycleTransition::Inactive(error) => {
                crate::metrics::ephemeral::record_inactive_invocation_failure();
                Err(error.clone())
            }
            LifecycleTransition::Unloaded(unloaded) => {
                let start_attempt =
                    existing_start_attempt.or_else(|| this.startup_attempt.pending());
                if only_for_pending_work
                    && start_attempt.is_none()
                    && !this
                        .state_actor
                        .status()
                        .await
                        .needs_start(Timestamp::now_utc())
                {
                    return Ok(None);
                }
                if start_attempt.is_none() {
                    this.clear_unavailable_periodic();
                }
                let memory_requirement = match this.memory_requirement().await {
                    Ok(memory_requirement) => memory_requirement,
                    Err(error) => {
                        unloaded
                            .startup_failed(StartupFailure::new(this.agent_mode(), error.clone()));
                        this.fail_pending_invocations(error.clone()).await;
                        drop(instance_guard);
                        if let Some(start_attempt) = start_attempt {
                            this.complete_startup(start_attempt, Err(error.clone()));
                        }
                        return Err(error);
                    }
                };
                let status = this.state_actor.status().await;
                // A never-live agent starts only to replay its history for a pending update. Its
                // copied invocations stay pending, and nothing is written.
                if !status.may_start() {
                    let error = WorkerExecutorError::AgentNeverLive {
                        agent_id: this.owned_agent_id.agent_id,
                    };
                    if let Some(start_attempt) = start_attempt {
                        this.complete_startup(start_attempt, Err(error.clone()));
                    }
                    return Err(error);
                }
                // A never-live agent does not continue its interrupted invocation: it starts only to
                // write the outcome of its update. A management resume of it is still recorded.
                let resumes_interrupted = this.agent_mode() == AgentMode::Durable
                    && !status.never_live
                    && status.status == AgentStatus::Interrupted
                    && !status.running.is_empty();
                let entry = match requester {
                    _ if resumes_interrupted => Some(OplogEntry::resumed(requester.map(Box::new))),
                    Some(requester) => Some(OplogEntry::resume_requested(Box::new(requester))),
                    None => None,
                };
                let unreported = match entry {
                    Some(entry) => {
                        this.commit_resume_record(unloaded.lifecycle(), entry)
                            .await?
                    }
                    None => None,
                };
                this.publish_resume(resumed_at).await;
                let start_attempt = this.startup_attempt.begin(start_attempt);
                this.mark_as_loading(start_attempt);
                crate::metrics::workers::inc_worker_waiting_for_memory();
                unloaded.wait_for_permit(WaitingWorker::new(
                    this.clone(),
                    memory_requirement,
                    oom_retry_count,
                    start_attempt,
                ));
                unreported.map_or(Ok(Some(start_attempt)), Err)
            }
            LifecycleTransition::CleanupFailed(error) => Err(error.clone()),
            LifecycleTransition::WaitingForPermit(waiting) => {
                let start_attempt = waiting.start_attempt();
                let unreported = match requester {
                    Some(requester) => {
                        this.commit_resume_record(
                            &instance_guard,
                            OplogEntry::resume_requested(Box::new(requester)),
                        )
                        .await?
                    }
                    None => None,
                };
                this.publish_resume(resumed_at).await;
                unreported.map_or(Ok(Some(start_attempt)), Err)
            }
            LifecycleTransition::Running(running) => {
                let sender = running.sender.clone();
                // A start that already failed refuses the resume, so it is read before the record.
                let current = this.startup_attempt.current();
                let unreported = match (&current, requester) {
                    (Ok(_), Some(requester)) => {
                        this.commit_resume_record(
                            &instance_guard,
                            OplogEntry::resume_requested(Box::new(requester)),
                        )
                        .await?
                    }
                    _ => None,
                };
                if current.is_ok() {
                    this.publish_resume(resumed_at).await;
                }
                sender.send(WorkerCommand::WorkAvailable).unwrap();
                unreported.map_or(current, Err)
            }
            LifecycleTransition::Deleting => Err(WorkerExecutorError::invalid_request(
                "Worker is being deleted",
            )),
            LifecycleTransition::Unresolved(_) | LifecycleTransition::Initializing(_) => Err(
                WorkerExecutorError::runtime("Worker initialization has not completed"),
            ),
            LifecycleTransition::Stopping => {
                Err(WorkerExecutorError::runtime("Worker is stopping"))
            }
        }
    }
    /// Commits the `Resumed` or `ResumeRequested` of a resume. A record that the commit stored
    /// but whose status report failed is returned as `Ok(Some(error))`: the start still takes its
    /// effect, and returns the error after it, as a simulated crash does.
    async fn commit_resume_record(
        &self,
        lifecycle: &WorkerLifecycle,
        entry: OplogEntry,
    ) -> Result<Option<WorkerExecutorError>, WorkerExecutorError> {
        Ok(
            match self.add_and_commit_stored(lifecycle, entry, None).await? {
                super::state_actor::StoredAppend::Reported(_) => None,
                super::state_actor::StoredAppend::Unreported(unreadable) => {
                    Some(OplogError::Unreadable(unreadable).into())
                }
            },
        )
    }
    /// Whether a start of the agent after `requested_at` supersedes the suspension requested
    /// then, so that the agent goes on instead of stopping.
    pub(in crate::worker) async fn resumed_since(&self, requested_at: Timestamp) -> bool {
        requested_at < *self.last_resume_request.lock().await
    }
    /// Records that the running generation decided at `decided_at` to stop the agent for a
    /// failure. `decided_at` precedes the failure's entry, so a start that took its resume time
    /// after it saw the failure, or came after it. The earliest decision of a generation counts.
    pub(crate) fn record_failure_stop_decision(&self, decided_at: Timestamp) {
        self.failure_stop_decided_at
            .lock()
            .unwrap()
            .get_or_insert(decided_at);
    }
    /// Takes the time that `record_failure_stop_decision` recorded for the current generation.
    pub(in crate::worker) fn take_failure_stop_decision(&self) -> Option<Timestamp> {
        self.failure_stop_decided_at.lock().unwrap().take()
    }
    /// Publishes a start that took its resume time at `resumed_at` to `resumed_since`. A start
    /// that took a later time and published first keeps that time.
    pub(in crate::worker) async fn publish_resume(&self, resumed_at: Timestamp) {
        let mut last_resume_request = self.last_resume_request.lock().await;
        *last_resume_request = (*last_resume_request).max(resumed_at);
    }
    pub(in crate::worker) fn mark_as_loading(&self, start_attempt: Uuid) {
        self.startup_attempt.begin(Some(start_attempt));
        self.monthly_stop.lock().unwrap().take();
        *self.release_scope.lock().unwrap() = Default::default();
        let mut execution_status = self.execution_status.write().unwrap();
        *execution_status = ExecutionStatus::loading(execution_status.agent_mode());
    }
    pub(in crate::worker) fn publish_startup_result(
        &self,
        start_attempt: Uuid,
        result: Result<(), WorkerExecutorError>,
    ) {
        // A start of an agent retired for a lost shard is never a success, and however it failed,
        // its waiters are told to retry on the shard's new owner: a stop that reports "stopped
        // before startup completed", or the recovery error the lost shard caused, would hand them
        // a failure they surface instead of retrying.
        let result = if self.retired_for_lost_shard() {
            Err(WorkerExecutorError::ShardingNotReady)
        } else {
            result
        };
        if !self.startup_attempt.complete(start_attempt, &result) {
            return;
        }
        self.publish_completed_startup_result(start_attempt, result);
    }
    pub(in crate::worker) fn publish_completed_startup_result(
        &self,
        start_attempt: Uuid,
        result: Result<(), WorkerExecutorError>,
    ) {
        self.events().publish(Event::WorkerLoaded {
            agent_id: self.agent_id(),
            start_attempt,
            result,
        });
    }
    pub(crate) fn complete_startup(
        &self,
        start_attempt: Uuid,
        result: Result<(), WorkerExecutorError>,
    ) {
        self.publish_startup_result(start_attempt, result);
    }
    pub(crate) async fn complete_startup_success(&self, start_attempt: Uuid) -> bool {
        let instance_guard = self.instance.lock().await;
        let active_attempt = match instance_guard.state() {
            WorkerInstance::Running(running) => Some(running.start_attempt),
            _ => None,
        };
        let is_active = active_attempt == Some(start_attempt);
        let mut result = if self.owner_retirement_requested.is_cancelled() {
            Err(self.retirement_error())
        } else if is_active {
            Ok(())
        } else {
            Err(WorkerExecutorError::unknown(
                "Worker stopped before startup completed",
            ))
        };
        // The success marker is skipped for a retiring owner: for a lost shard its oplog belongs
        // to the new owner, which clears the recovery error itself when it starts the agent.
        if result.is_ok()
            && self.get_last_known_status().await.last_error_kind == Some(OplogErrorKind::Recovery)
        {
            // Refused, the start is not a success: the caller stops it.
            result = self
                .add_and_commit_oplog_internal(
                    &instance_guard,
                    OplogEntry::recovery_succeeded(),
                    None,
                )
                .await
                .map(|_| ())
                .map_err(WorkerExecutorError::from);
        }
        // Mapped after the awaits above, so a shard lost during them is what the waiters hear.
        if self.retired_for_lost_shard() {
            result = Err(WorkerExecutorError::ShardingNotReady);
        }

        let completed = match &result {
            Ok(()) => self
                .startup_attempt
                .complete_success_if_active(start_attempt, active_attempt),
            Err(_) => self.startup_attempt.complete(start_attempt, &result),
        };

        let started = result.is_ok();
        if completed {
            self.publish_completed_startup_result(start_attempt, result);
        }
        drop(instance_guard);
        started
    }
    pub(crate) fn pending_startup_attempt(&self) -> Option<Uuid> {
        self.startup_attempt.pending()
    }
    pub(in crate::worker) async fn start_waiting_worker(
        this: Arc<Worker<Ctx>>,
        memory_grant: MemoryGrant,
        component_charge: Option<WorkerComponentCharge>,
        concurrent_agent_permit: crate::services::active_agents::ConcurrentAgentPermit,
        oom_retry_count: u32,
        start_attempt: Uuid,
        worker_trace: WorkerTrace,
    ) {
        let mut instance_guard = this.instance.lock().await;
        if let LifecycleTransition::WaitingForPermit(waiting) = instance_guard.transition()
            && waiting.start_attempt() == start_attempt
        {
            this.interrupt_signal
                .reset_terminal_for_new_generation()
                .await;
            let running = RunningWorker::new(
                this.owned_agent_id.clone(),
                this.queue.clone(),
                this.clone(),
                memory_grant,
                component_charge,
                concurrent_agent_permit,
                oom_retry_count,
                &waiting,
                worker_trace,
            )
            .await;
            crate::metrics::workers::dec_worker_waiting_for_memory();
            match running {
                Ok(running) => {
                    crate::metrics::workers::inc_worker_memory_resident();
                    waiting.install_running(running);
                }
                Err(error) => {
                    this.complete_startup(start_attempt, Err(error.clone()));
                    waiting.startup_failed(StartupFailure::new(this.agent_mode(), error));
                }
            }
        } else {
            debug!("worker was not waiting for permit anymore, not starting");
            // The worker is not becoming resident: dropping `memory_grant`
            // here returns its reservation to the gate.
        }
    }
}

impl RunningWorker {
    pub async fn new<Ctx: WorkerCtx>(
        owned_agent_id: OwnedAgentId,
        queue: Arc<RwLock<resident_queue::ResidentQueue>>,
        parent: Arc<Worker<Ctx>>,
        memory_grant: MemoryGrant,
        component_charge: Option<WorkerComponentCharge>,
        concurrent_agent_permit: crate::services::active_agents::ConcurrentAgentPermit,
        oom_retry_count: u32,
        waiting: &WaitingPhase<'_>,
        worker_trace: WorkerTrace,
    ) -> Result<Self, WorkerExecutorError> {
        let start_attempt = waiting.start_attempt();
        let completion = tasks::TaskScope::default();
        completion
            .bind(&parent.tasks)
            .map_err(WorkerExecutorError::invalid_request)?;
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        sender.send(WorkerCommand::WorkAvailable).unwrap();

        let active_clone = queue.clone();
        let owned_agent_id_clone = owned_agent_id.clone();
        let waiting_for_command = Arc::new(AtomicBool::new(false));
        let waiting_for_command_clone = waiting_for_command.clone();
        let concurrent_agent_permit_held = Arc::new(AtomicBool::new(true));
        let concurrent_agent_permit_held_clone = Arc::clone(&concurrent_agent_permit_held);
        let filesystem_activity = Arc::new(StdMutex::new(None));
        let filesystem_activity_clone = Arc::clone(&filesystem_activity);
        let filesystem_snapshot_slot = filesystem_snapshots::SnapshotSlot::default();
        let filesystem_snapshot_slot_clone = filesystem_snapshot_slot.clone();
        let unload_request = Arc::new(StdMutex::new(None));
        let unload_request_clone = Arc::clone(&unload_request);
        let idle_since_millis = Arc::new(AtomicU64::new(0));
        let idle_since_millis_clone = Arc::clone(&idle_since_millis);
        let interrupts = parent.interrupt_signal.clone();
        let interrupts_clone = interrupts.clone();
        let memory_grant = Arc::new(StdMutex::new(memory_grant));
        let memory_grant_registration =
            LinearMemoryGrantRegistration::new(parent.clone(), memory_grant);

        let panic_parent = Arc::clone(&parent);
        let shutdown_parent = Arc::clone(&parent);
        let invocation_loops = parent.active_agents().invocation_loops();
        // Box before the panic and shutdown wrappers capture this future, so their layouts
        // do not embed the entire invocation loop state.
        let invocation_loop_task = Box::pin(async move {
            RunningWorker::invocation_loop(
                receiver,
                active_clone,
                owned_agent_id_clone,
                parent,
                waiting_for_command_clone,
                interrupts_clone,
                oom_retry_count,
                concurrent_agent_permit,
                concurrent_agent_permit_held_clone,
                filesystem_activity_clone,
                filesystem_snapshot_slot_clone,
                unload_request_clone,
                idle_since_millis_clone,
                start_attempt,
                worker_trace,
            )
            .await;
            drop((memory_grant_registration, component_charge));
        });
        let handle = invocation_loops.spawn(
            async move {
                // Join-only ownership: interruption must finish the loop's commits and unload,
                // not cancel its future. Release after both the loop and panic cleanup finish.
                let _completion = completion;
                run_invocation_loop_task(
                    invocation_loop_task,
                    move |error: WorkerExecutorError| async move {
                        panic_parent.complete_startup(start_attempt, Err(error.clone()));
                        panic_parent
                            .stop_internal(
                                StopOrigin::InvocationLoop,
                                Some(error.clone()),
                                UnloadRequest::ordinary(UnloadReason::Panic),
                                FinalWorkerState::CleanupFailed(error),
                                PendingLiveInvocationDisposition::Fail,
                            )
                            .await;
                    },
                )
                .await;
            },
            move || {
                let shutdown = shutdown_parent.durable_stream_producer.shutdown();
                Box::pin(async move {
                    let _ = shutdown.await;
                })
            },
        );

        Ok(RunningWorker {
            handle,
            sender,
            queue,
            waiting_for_command,
            concurrent_agent_permit_held,
            filesystem_activity,
            filesystem_snapshot_slot,
            unload_request,
            idle_since_millis,
            interrupts,
            start_attempt,
            owner_generation_started: false,
        })
    }
    pub fn stop(self, unload_request: UnloadRequest) -> JoinHandle<()> {
        *self.unload_request.lock().unwrap() = Some(unload_request);
        self.handle
    }
    pub(in crate::worker) async fn invocation_loop<Ctx: WorkerCtx>(
        receiver: UnboundedReceiver<WorkerCommand>,
        active: Arc<RwLock<resident_queue::ResidentQueue>>,
        owned_agent_id: OwnedAgentId,
        parent: Arc<Worker<Ctx>>, // parent must not be dropped until the invocation_loop is running
        waiting_for_command: Arc<AtomicBool>,
        interrupts: Arc<Interrupts>,
        oom_retry_count: u32,
        concurrent_agent_permit: crate::services::active_agents::ConcurrentAgentPermit,
        concurrent_agent_permit_held: Arc<AtomicBool>,
        filesystem_activity: Arc<StdMutex<Option<ResidentFilesystemActivity>>>,
        filesystem_snapshot_slot: filesystem_snapshots::SnapshotSlot,
        unload_request: Arc<StdMutex<Option<UnloadRequest>>>,
        idle_since_millis: Arc<AtomicU64>,
        start_attempt: Uuid,
        worker_trace: WorkerTrace,
    ) {
        let release_scope = parent.release_scope();
        let mut invocation_loop = InvocationLoop {
            receiver,
            active,
            owned_agent_id,
            parent,
            waiting_for_command,
            interrupts,
            oom_retry_count,
            permit_state: ConcurrentAgentPermitState::new(
                Some(concurrent_agent_permit.track_held(Arc::clone(&concurrent_agent_permit_held))),
                concurrent_agent_permit_held,
            )
            .with_release_scope(release_scope),
            filesystem_activity,
            filesystem_snapshot_slot,
            last_periodic_attempt: None,
            snapshot_given_up_at: 0,
            unload_request,
            idle_since_millis,
            start_attempt,
            worker_trace,
        };
        invocation_loop.run().await;
    }
}

impl StartupAttemptTracker {
    pub(in crate::worker) fn begin(&self, existing: Option<Uuid>) -> Uuid {
        let mut state = self.state.lock().unwrap();
        let attempt = existing.or(state.pending()).unwrap_or_else(Uuid::new_v4);
        *state = StartupAttemptState::Pending(attempt);
        attempt
    }

    pub(in crate::worker) fn pending(&self) -> Option<Uuid> {
        self.state.lock().unwrap().pending()
    }

    pub(in crate::worker) fn current(&self) -> Result<Option<Uuid>, WorkerExecutorError> {
        match &*self.state.lock().unwrap() {
            StartupAttemptState::Idle => Ok(None),
            StartupAttemptState::Pending(attempt) => Ok(Some(*attempt)),
            StartupAttemptState::Failed(error) => Err(error.clone()),
        }
    }

    pub(in crate::worker) fn complete(
        &self,
        attempt: Uuid,
        result: &Result<(), WorkerExecutorError>,
    ) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.pending() != Some(attempt) {
            return false;
        }
        *state = match result {
            Ok(()) => StartupAttemptState::Idle,
            Err(error) => StartupAttemptState::Failed(error.clone()),
        };
        true
    }

    pub(in crate::worker) fn complete_success_if_active(
        &self,
        attempt: Uuid,
        active_attempt: Option<Uuid>,
    ) -> bool {
        if active_attempt != Some(attempt) {
            return false;
        }
        self.complete(attempt, &Ok(()))
    }
}

impl StartupAttemptState {
    fn pending(&self) -> Option<Uuid> {
        match self {
            Self::Pending(attempt) => Some(*attempt),
            Self::Idle | Self::Failed(_) => None,
        }
    }
}

impl WaitingWorker {
    pub fn new<Ctx: WorkerCtx>(
        parent: Arc<Worker<Ctx>>,
        memory_requirement: u64,
        oom_retry_count: u32,
        start_attempt: Uuid,
    ) -> Self {
        let worker_trace = parent.trace(TraceOrigin::capture_current());

        let release_scope = parent.release_scope();
        // Executor shutdown cancels the start, as dropping the `WaitingWorker` does, and joins it
        // before it stops the state actors that the start reads.
        let invocation_loops = parent.active_agents().invocation_loops();
        let handle = invocation_loops.spawn_entity(async move {
            let agent_id = parent.owned_agent_id.agent_id();
            let registered_concurrent_account = parent.registered_concurrent_account.clone();

            // The start confirms the filesystem snapshot of its record before it takes any
            // permit, so a wait for an upload holds no slot and no memory.
            parent
                .confirm_filesystem_snapshot_before_start(start_attempt)
                .await;

            // Determine the component's compiled-module size before acquiring
            // the per-account concurrency slot (and before reserving memory),
            // so the worker's memory and its module are admitted together (the
            // module is reserved first, then the memory admission accounts for
            // it). The module is charged once per resident component and shared
            // by all its workers.
            //
            // Charges the pending-update target revision when one is queued
            // (matching what create_instance loads); only a non-existent
            // target falls back to the current revision, and transient
            // resolution failures are retried rather than wedging the worker
            // in WaitingForPermit or under-reserving against the old revision.
            //
            // This resolution is read-only and holds no permits, so it is done
            // before acquiring the concurrent-agent permit: its retry loop must
            // not hold one of the account's active-agent slots while the worker
            // is not yet running, otherwise a single worker whose target
            // metadata is transiently unavailable could block unrelated workers
            // of the same account from starting.
            // Not spanned: this retries on a 500ms delay and logs once per attempt,
            // so a span covering the whole call would accumulate two events a second
            // for as long as resolution keeps failing, and never close to export
            // them. The retry events stay in the logs, and how long the wait took
            // is recorded as a metric rather than a span.
            let phase_start = std::time::Instant::now();
            let requirement = parent.startup_component_charge_requirement().await;
            parent
                .startup_linear_memory_bytes
                .store(requirement.startup_linear_memory_bytes, Ordering::Release);
            let memory_requirement =
                memory_requirement.max(requirement.reserved_linear_memory_bytes);
            crate::metrics::workers::record_worker_admission_wait(
                AdmissionPhase::ResolveComponentCharge,
                phase_start.elapsed(),
            );

            let phase_start = std::time::Instant::now();
            let mut concurrent_agent_permit = registered_concurrent_account
                .acquire(agent_id)
                .instrument(related_span!(
                    worker_trace.startup_origin,
                    Level::INFO,
                    "acquire_concurrent_agent_slot",
                    %agent_id,
                    agent_type = %worker_trace.agent_type
                ))
                .await;
            concurrent_agent_permit.observe_release(&release_scope);
            crate::metrics::workers::record_worker_admission_wait(
                AdmissionPhase::ConcurrencySlot,
                phase_start.elapsed(),
            );

            // `memory_grant` and `component_charge` own their reservations
            // from here on: held as locals until the worker becomes resident
            // (when they move into the RunningWorker) or this task ends/aborts
            // (when dropping them returns the reservations to the gate). This
            // is what makes a start cancelled mid-flight — e.g. the worker
            // being deleted while still waiting for its remaining permits —
            // release rather than leak its grant and module charge.
            //
            // Admission is not gated while waiting for a per-account
            // concurrency slot above; otherwise one account could exhaust the
            // memory headroom with workers that are not allowed to run yet.
            let phase_start = std::time::Instant::now();
            // Not spanned, for the same reason as the charge resolution above:
            // `acquire_memory` retries on the same 500ms delay and logs once per
            // attempt. Its duration is recorded as a metric instead.
            // A host primary loads no module, so it takes no share of the component's module
            // charge; a zero-byte share would let a later Wasm owner of the component inherit
            // an empty charge.
            let (mut memory_grant, component_charge) =
                if let Some(component_id) = requirement.component_id {
                    let (grant, charge) = parent
                        .active_agents()
                        .acquire_with_component_charge(
                            memory_requirement,
                            component_id,
                            requirement.component_revision,
                            requirement.module_bytes,
                        )
                        .await;
                    (grant, Some(charge))
                } else {
                    (
                        parent
                            .active_agents()
                            .acquire_memory(memory_requirement)
                            .await,
                        None,
                    )
                };
            memory_grant.observe_release(&release_scope);
            crate::metrics::workers::record_worker_admission_wait(
                AdmissionPhase::Memory,
                phase_start.elapsed(),
            );
            debug!("Attempting to start worker after acquiring enough permits");
            Worker::start_waiting_worker(
                parent,
                memory_grant,
                component_charge,
                concurrent_agent_permit,
                oom_retry_count,
                start_attempt,
                worker_trace,
            )
            .await;
            // If we do not start the worker here we will drop the permits here, which will release them to the host.
        });

        WaitingWorker {
            handle,
            start_attempt,
        }
    }
}

impl Drop for WaitingWorker {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

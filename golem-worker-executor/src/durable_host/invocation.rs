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

use super::*;
use crate::durable_host::replay_state::{
    InvocationOverlap, ReplayedInvocationResult, TerminalRead,
};
use crate::services::oplog::OplogError;
use crate::worker::tool_result_contracts::ToolContractUse;
use golem_common::model::durable_stream::SessionFailure;
use golem_common::model::environment::EnvironmentId;
use golem_common::model::oplog::ToolResultContract;
use golem_common::schema::SchemaValue;

pub(super) fn stream_session_failure(
    trap_type: &TrapType,
    giving_up: bool,
    authoritative: bool,
) -> Option<SessionFailure> {
    match trap_type {
        TrapType::Interrupt(kind @ InterruptKind::Interrupt(_)) => {
            Some(SessionFailure::Interrupted(*kind))
        }
        TrapType::Exit | TrapType::Error { .. } if giving_up && authoritative => {
            Some(SessionFailure::Invocation)
        }
        _ => None,
    }
}

/// The invocations whose final outcome is a failure after which the executor gives up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GivenUp {
    /// None: a resume continues them.
    Nothing,
    /// Only the invocation that the failure rejects.
    Rejected,
    /// Every invocation that the failure of the agent stops.
    Stopped,
}

/// The invocations that the failure `trap_type`, after which the executor gives up, ends on an
/// agent of `mode`. A `rejection` fails only its own invocation. An interrupt only stops the Store
/// of a durable agent, but an ephemeral agent is never resumed, so there it ends the invocations.
pub(super) fn given_up(mode: AgentMode, trap_type: &TrapType, rejection: bool) -> GivenUp {
    match (mode, trap_type) {
        (AgentMode::Durable, TrapType::Interrupt(_)) => GivenUp::Nothing,
        _ if rejection => GivenUp::Rejected,
        (AgentMode::Ephemeral, TrapType::Interrupt(_))
        | (_, TrapType::Exit | TrapType::Error { .. }) => GivenUp::Stopped,
    }
}

struct TrapRetryPolicies {
    default: NamedRetryPolicy,
    agent_config: Vec<NamedRetryPolicy>,
    mutations: BTreeMap<String, Option<NamedRetryPolicy>>,
    environment: EnvironmentId,
    environment_state: Arc<dyn EnvironmentStateService>,
    properties: RetryProperties,
}

pub enum DeferredPrimaryCause {
    Trap(TrapType),
    Infrastructure(WorkerExecutorError),
}

/// An invocation obligation retained while its shared resident context is being disposed.
pub struct DeferredPrimaryFailure<Ctx: WorkerCtx> {
    settlement: InvocationFailureSettlement<Ctx>,
    policies: TrapRetryPolicies,
    retry_from: OplogIndex,
    name: String,
    cause: DeferredPrimaryCause,
    uses_streams: bool,
    startup: bool,
}

impl<Ctx: WorkerCtx> DeferredPrimaryFailure<Ctx> {
    pub fn mark_startup(&mut self) {
        self.startup = true;
    }

    pub fn select_interrupt(&mut self, kind: InterruptKind) -> bool {
        if matches!(
            self.cause,
            DeferredPrimaryCause::Infrastructure(
                WorkerExecutorError::OplogFailed { .. } | WorkerExecutorError::OplogFenced { .. }
            ) | DeferredPrimaryCause::Trap(TrapType::Interrupt(InterruptKind::ShardLost))
        ) {
            return false;
        }
        self.cause = DeferredPrimaryCause::Trap(TrapType::Interrupt(kind));
        true
    }

    pub async fn settle_after_disposal(self) -> Result<RetryDecision, WorkerExecutorError> {
        let worker = &self.settlement.worker;
        if worker.retired_for_lost_shard() {
            return Ok(RetryDecision::None);
        }
        let trap = match self.cause {
            DeferredPrimaryCause::Infrastructure(error) => {
                worker.retire_if_shard_lost(&error);
                return Err(error);
            }
            DeferredPrimaryCause::Trap(trap) => trap,
        };
        if let TrapType::Interrupt(kind) = trap
            && worker.retire_if_shard_lost(&WorkerExecutorError::Interrupted { kind })
        {
            return Ok(RetryDecision::None);
        }
        let terminal_trap = ephemeral_terminal_trap(worker.agent_mode(), &trap, self.retry_from);
        let trap = terminal_trap.unwrap_or(trap);
        if matches!(trap, TrapType::Interrupt(InterruptKind::Jump)) {
            return Ok(RetryDecision::Immediate);
        }
        let streaming_session = self
            .settlement
            .key
            .filter(|_| self.uses_streams)
            .map(|key| (key, format!("{trap:?}")));
        let outcome = self
            .settlement
            .evaluate(
                &self.name,
                &trap,
                self.retry_from,
                &self.policies,
                streaming_session
                    .as_ref()
                    .map(|(key, details)| (key, details.clone())),
                |_| async {},
            )
            .await;
        let (decision, rejected) = match outcome {
            InvocationFailureDecision::Retry(decision) => (decision, false),
            InvocationFailureDecision::Rejected => (RetryDecision::None, true),
            InvocationFailureDecision::Infrastructure(error) => return Err(error),
        };
        if worker.retired_for_lost_shard() {
            return Ok(RetryDecision::None);
        }
        if self.startup && decision == RetryDecision::None {
            match trap {
                TrapType::Exit => return Err(WorkerExecutorError::PreviousInvocationExited),
                TrapType::Error { error, .. } => {
                    return Err(WorkerExecutorError::PreviousInvocationFailed {
                        error,
                        stderr: match &self.settlement.key {
                            Some(key) => worker.event_service().get_invocation_errors(key),
                            None => worker.event_service().get_last_invocation_errors(),
                        },
                    });
                }
                TrapType::Interrupt(_) => {}
            }
        }
        Ok(if rejected {
            RetryDecision::Immediate
        } else {
            decision
        })
    }
}

impl TrapRetryPolicies {
    async fn resolve(&self) -> Vec<NamedRetryPolicy> {
        let environment_policies = self
            .environment_state
            .get_retry_policies(self.environment)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(error = %error, "Failed to fetch environment retry policies");
                vec![]
            });
        merge_named_retry_policy_tiers(
            self.default.clone(),
            self.agent_config.clone(),
            environment_policies,
            &self.mutations,
        )
    }
}

/// The invocation failure data that remains usable after its resident context is disposed.
pub struct InvocationFailureSettlement<Ctx: WorkerCtx> {
    worker: Arc<Worker<Ctx>>,
    oplog: Arc<dyn Oplog>,
    key: Option<golem_common::model::InvocationId>,
    after_result: bool,
    was_live: bool,
    emit_live: bool,
    entity_parent_start_index: Option<OplogIndex>,
    overlapping: Option<OverlappingFailure>,
}

impl<Ctx: WorkerCtx> InvocationFailureSettlement<Ctx> {
    async fn evaluate<F, Fut>(
        &self,
        full_function_name: &str,
        trap_type: &TrapType,
        retry_from: OplogIndex,
        policies: &TrapRetryPolicies,
        streaming_session: Option<(&golem_common::model::InvocationId, String)>,
        on_give_up: F,
    ) -> InvocationFailureDecision
    where
        F: FnOnce(GivenUp) -> Fut,
        Fut: std::future::Future<Output = ()> + Send,
    {
        if let TrapType::Interrupt(kind) = trap_type {
            self.worker.acknowledge_invocation_interrupt(*kind).await;
        }
        let monthly_trap = self.worker.monthly_failure(trap_type, retry_from);
        let trap_type = monthly_trap.as_ref().unwrap_or(trap_type);
        let suspend_trap = ephemeral_suspend_trap(self.worker.agent_mode(), trap_type, retry_from);
        let trap_type = suspend_trap.as_ref().unwrap_or(trap_type);
        let agent_trap = self
            .overlapping
            .as_ref()
            .and_then(|overlapping| overlapping.agent_trap(trap_type));
        let trap_type = agent_trap.as_ref().unwrap_or(trap_type);
        if let TrapType::Error { error, .. } = trap_type {
            match error {
                AgentError::EphemeralSleepTooLong(_) => {
                    record_non_suspending_failure("sleep-too-long")
                }
                AgentError::EphemeralFuelExhausted(_) => {
                    record_non_suspending_failure("fuel-exhausted")
                }
                AgentError::EphemeralCannotSuspend(_) => {
                    record_non_suspending_failure("cannot-suspend")
                }
                _ => {}
            }
        }
        if let Err(error) = self.worker.commit_deferred_settlement().await {
            return self
                .refused_terminal_entry(&error, trap_type, full_function_name)
                .await;
        }
        let latest_status = self.worker.get_last_known_status().await;
        let (decision, retry_policy_state) =
            DurableWorkerCtx::<Ctx>::get_recovery_decision_on_trap_with_semantic(
                policies,
                &latest_status.current_retry_state,
                trap_type,
                full_function_name,
            )
            .await;
        let terminal_decision =
            ephemeral_terminal_decision(self.worker.agent_mode(), decision.clone());
        let retry_policy_state = if terminal_decision != decision {
            Some(
                retry_policy_state
                    .unwrap_or(RetryPolicyState::Terminal)
                    .exhausted(),
            )
        } else {
            retry_policy_state
        };
        // Taken before `settle` makes the failure visible, so every start that saw the failure,
        // and may have found this generation still running, took its resume time after it.
        let decided_at = Timestamp::now_utc();
        let outcome = self
            .settle(
                full_function_name,
                trap_type,
                terminal_decision,
                retry_policy_state,
                streaming_session,
                on_give_up,
            )
            .await;
        if matches!(
            outcome,
            InvocationFailureDecision::Retry(RetryDecision::None)
        ) {
            self.worker.record_failure_stop_decision(decided_at);
        }
        outcome
    }

    async fn refused_terminal_entry(
        &self,
        error: &OplogError,
        trap_type: &TrapType,
        full_function_name: &str,
    ) -> InvocationFailureDecision {
        match terminal_entry_refusal(error) {
            TerminalEntryRefusal::RecoveryRequired(error) => {
                InvocationFailureDecision::Infrastructure(error)
            }
            TerminalEntryRefusal::OplogFailed(error) => {
                if let Some(key) = self.key.filter(|_| !self.after_result) {
                    self.worker.store_invocation_failure(&key, trap_type).await;
                    self.worker.event_service().emit_invocation_finished(
                        full_function_name,
                        &key,
                        self.was_live,
                    );
                }
                InvocationFailureDecision::Infrastructure(error)
            }
            TerminalEntryRefusal::Unpublished => {
                InvocationFailureDecision::Retry(RetryDecision::None)
            }
        }
    }

    async fn settle<F, Fut>(
        &self,
        full_function_name: &str,
        trap_type: &TrapType,
        decision: RetryDecision,
        retry_policy_state: Option<RetryPolicyState>,
        streaming_session: Option<(&golem_common::model::InvocationId, String)>,
        on_give_up: F,
    ) -> InvocationFailureDecision
    where
        F: FnOnce(GivenUp) -> Fut,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let retry_policy_state = drain_give_up_retry_state(
            self.after_result
                || self
                    .overlapping
                    .as_ref()
                    .is_some_and(|overlapping| overlapping.result_recorded),
            &decision,
            retry_policy_state,
        );
        let attribution = failure_attribution(self.key, trap_type, self.after_result);
        let FailureAttribution {
            failed_invocation,
            rejection,
        } = match &self.overlapping {
            Some(overlapping) => overlapping.attribute(attribution),
            None => attribution,
        };
        let entity_parent_start_index = self.entity_parent_start_index;
        // A rejected invocation keeps its error as the result even if it never started.
        let rejection_persisted = if let (
            Some(idempotency_key),
            TrapType::Error {
                error, retry_from, ..
            },
        ) = (&failed_invocation, trap_type)
            && rejection
        {
            let rejection_recorded = self
                .oplog
                .add_pair(
                    OplogEntry::cancel_pending_invocation(*idempotency_key, None, None),
                    Box::new({
                        let error = error.clone();
                        let retry_policy_state = retry_policy_state.clone();
                        let retry_from = *retry_from;
                        let invocation_id = *idempotency_key;
                        move |_| {
                            OplogEntry::error(
                                entity_parent_start_index,
                                OplogErrorKind::Invocation,
                                Some(invocation_id),
                                error,
                                retry_from,
                                retry_policy_state,
                                None,
                                None,
                            )
                        }
                    }),
                )
                .await;
            if let Err(error) = rejection_recorded {
                if let OplogError::Fenced(fence) = error {
                    self.worker
                        .refused_by(crate::services::oplog::OplogRefusal::Fenced(fence));
                    return InvocationFailureDecision::Retry(RetryDecision::None);
                }
                if matches!(error, OplogError::Payload(_) | OplogError::Maintenance(_)) {
                    panic!("oplog write: {error}");
                }
                return self
                    .refused_terminal_entry(&error, trap_type, full_function_name)
                    .await;
            }
            if let Err(error) = self
                .worker
                .commit_oplog_and_update_state(CommitLevel::Always)
                .await
            {
                return self
                    .refused_terminal_entry(&error, trap_type, full_function_name)
                    .await;
            }
            true
        } else {
            false
        };

        let oplog_entry = match trap_type {
            TrapType::Interrupt(InterruptKind::EntityCancellation) => {
                unreachable!("entity cancellation must settle at its invocation boundary")
            }
            TrapType::Interrupt(InterruptKind::Interrupt(_)) => Some(OplogEntry::interrupted()),
            TrapType::Interrupt(InterruptKind::Suspend(_)) => Some(OplogEntry::suspend()),
            TrapType::Interrupt(
                InterruptKind::Jump
                | InterruptKind::Restart
                | InterruptKind::ShardLost
                | InterruptKind::NeverLive,
            ) => None,
            TrapType::Exit => Some(OplogEntry::exited()),
            TrapType::Error { .. } if rejection_persisted => None,
            TrapType::Error { .. } if rejection => {
                failed_invocation.map(|key| OplogEntry::cancel_pending_invocation(key, None, None))
            }
            TrapType::Error {
                error, retry_from, ..
            } => Some(OplogEntry::error(
                entity_parent_start_index,
                OplogErrorKind::Invocation,
                failed_invocation,
                error.clone(),
                *retry_from,
                retry_policy_state,
                None,
                None,
            )),
        };
        if let Some(entry) = oplog_entry
            && let Err(error) = self.worker.add_and_commit_oplog(entry).await
        {
            return self
                .refused_terminal_entry(&error, trap_type, full_function_name)
                .await;
        }
        let latest_status = self.worker.get_last_known_status().await;
        let giving_up = rejection
            || matches!(
                latest_status.status,
                AgentStatus::Interrupted | AgentStatus::Exited
            )
            || decision == RetryDecision::None;
        if giving_up {
            on_give_up(given_up(self.worker.agent_mode(), trap_type, rejection)).await;
        }
        // Persist the session failure after trap conversion and before notifying observers.
        if let Some((key, details)) = streaming_session
            && let Some(cause) = stream_session_failure(trap_type, giving_up, self.emit_live)
        {
            let finished = match cause {
                SessionFailure::Interrupted(_) | SessionFailure::Protocol(_) => {
                    self.worker
                        .finish_durable_streaming_session(key, Err((cause, details)))
                        .await
                }
                SessionFailure::Invocation => {
                    self.worker
                        .fail_durable_streaming_session(key, details)
                        .await
                }
            };
            if let Err(error) = finished {
                self.worker.retire_if_shard_lost(&error);
                return InvocationFailureDecision::Infrastructure(error);
            }
        }
        if giving_up {
            if self.after_result {
                self.worker
                    .store_queued_invocation_failures(self.key.as_ref(), trap_type)
                    .await;
            } else if let Some(key) = self.key {
                self.worker.store_invocation_failure(&key, trap_type).await;
                self.worker.event_service().emit_invocation_finished(
                    full_function_name,
                    &key,
                    self.emit_live,
                );
            }
        }
        if rejection_persisted {
            InvocationFailureDecision::Rejected
        } else {
            InvocationFailureDecision::Retry(decision)
        }
    }
}

/// Reads the recorded terminal of the invocation the loop replays, inside the event loop, while
/// other work of the agent replays.
pub struct InvocationTerminalReader {
    replay_state: ReplayState,
    invocation_id: golem_common::model::InvocationId,
    runtime: Option<Arc<crate::worker::suspension::RuntimeStore>>,
    read: TerminalRead,
}

impl InvocationTerminalReader {
    /// The recorded terminal of the invocation, or `None` at the replay tail.
    ///
    /// The read runs cursor operations and oplog reads outside the Store's runtime. Only while
    /// it waits for cursor progress, which only the owner's runtime makes, can the agent be idle
    /// and the wait be reported as a divergence. Until it returns, the replay of the busy period does not
    /// reach its end, so the invocation receives a terminal the read consumed before replay
    /// hands it over.
    pub(crate) async fn read(
        &self,
    ) -> Result<Option<(OplogIndex, OplogEntry)>, WorkerExecutorError> {
        let _reading = self.replay_state.begin_terminal_read();
        let outside = self
            .runtime
            .as_ref()
            .map(|runtime| runtime.root_waits_outside());
        self.replay_state
            .get_oplog_entry_agent_invocation_terminal_in_open_anchor(
                &self.invocation_id,
                self.read,
                || outside.as_ref().map(|outside| outside.parked()),
            )
            .await
    }
}

/// Walks the cursor to the recorded `AgentInvocationSettled` of the invocation the loop
/// replays, which closes its open invocation anchor.
#[derive(Clone)]
pub(crate) struct SettlementWalk {
    replay_state: ReplayState,
    anchor: OplogIndex,
    invocation_id: golem_common::model::InvocationId,
    park: Arc<replay_state::WalkPark>,
}

impl SettlementWalk {
    #[cfg(test)]
    pub(crate) fn new(
        replay_state: ReplayState,
        anchor: OplogIndex,
        invocation_id: golem_common::model::InvocationId,
    ) -> Self {
        Self {
            replay_state,
            anchor,
            invocation_id,
            park: Default::default(),
        }
    }

    /// Where the invocation settles: at its recorded `AgentInvocationSettled`, or at the replay
    /// tail.
    pub(crate) async fn run(self) -> Result<replay_state::SettledAt, WorkerExecutorError> {
        self.replay_state
            .walk_to_settlement(self.anchor, &self.invocation_id, &self.park)
            .await
    }

    /// Whether the walk waits at an entry of other work of the agent. Only the agent's idle ends
    /// that wait when the work never consumes the entry.
    pub(crate) fn waits_for_other_work(&self) -> bool {
        self.park.index().is_some()
    }

    /// Whether the walk reads the cursor now, and may consume the entry at the head.
    pub(crate) fn looks(&self) -> bool {
        self.park.looks()
    }

    #[cfg(test)]
    pub(crate) fn waits_at(&self) -> Option<OplogIndex> {
        self.park.index()
    }

    /// Decides the walk after the agent was idle while it waited for other work: `None` when
    /// [`Self::run`] goes on.
    pub(crate) async fn close_at_idle(
        &self,
    ) -> Result<Option<replay_state::SettledAt>, WorkerExecutorError> {
        self.replay_state
            .close_anchor_at_idle(self.anchor, &self.invocation_id, &self.park)
            .await
    }
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    /// Opens the invocation anchor at `anchor` for the invocation `invocation_id` the loop
    /// replays, which records its result at the export's return and drains its background work
    /// after it. The anchor reads the invocation's return signal.
    pub(crate) async fn open_invocation_anchor(
        &mut self,
        anchor: OplogIndex,
        invocation_id: golem_common::model::InvocationId,
    ) -> Result<(), WorkerExecutorError> {
        let export_returned = self
            .attribution
            .export_returned(attribution::InvocationKey::Invocation(invocation_id));
        self.state
            .replay_state
            .open_invocation_anchor(anchor, export_returned)
            .await?;
        self.state.loop_invocation_state_mut().open_replay_anchor = Some(anchor);
        Ok(())
    }

    /// The reader of the recorded terminal of the invocation the loop replays, which lies where
    /// `read` says, when the Store replays. A terminal at the export's return needs an open
    /// invocation anchor of the invocation.
    pub fn invocation_terminal_reader(
        &self,
        read: TerminalRead,
    ) -> Option<InvocationTerminalReader> {
        if self.state.is_live()
            || (read == TerminalRead::AtReturn
                && self.state.invocation_state().open_replay_anchor.is_none())
        {
            return None;
        }
        Some(InvocationTerminalReader {
            replay_state: self.state.replay_state.clone(),
            invocation_id: self.state.get_current_idempotency_key()?,
            runtime: self.runtime_suspension.clone(),
            read,
        })
    }

    /// The cursor of the replay of this Store.
    pub(crate) fn replay_state(&self) -> ReplayState {
        self.state.replay_state.clone()
    }

    /// Keeps the terminal that replay consumed when the export of the invocation returned, for
    /// the result reader of the invocation.
    pub(crate) fn stash_replayed_invocation_terminal(
        &mut self,
        terminal: Result<(OplogIndex, OplogEntry), WorkerExecutorError>,
    ) {
        self.state.invocation_state_mut().replayed_terminal = Some(terminal);
    }

    /// Applies the authority cut-off of `invocation` once its export returned: its scope card
    /// stops bounding the calls it makes from then on, and stays installed, hidden, for the calls
    /// it made before. The Store's call hook applies it before every host call, and the
    /// invocation loop when the export call's future resolves. Returns whether the cut-off
    /// applies.
    pub(crate) fn apply_return_cut_off(&mut self, invocation: attribution::InvocationKey) -> bool {
        if invocation == attribution::InvocationKey::AgentLevel
            || !self.attribution.export_returned_is_marked(invocation)
        {
            return false;
        }
        if let Some(entry) = self.state.invocations.own_mut(Some(invocation))
            && entry.authority.reach_final_outcome()
        {
            self.rederive_agent_effective_surface_from_wallet();
        }
        true
    }

    /// Records that the loop's invocation reached its final outcome.
    fn reach_loop_final_outcome(&mut self) {
        if self
            .state
            .loop_invocation_state_mut()
            .authority
            .reach_final_outcome()
        {
            self.rederive_agent_effective_surface_from_wallet();
        }
    }

    /// Ends the invocations that a failure ended for good, and the guest call of the loop's
    /// invocation. An invocation that waits while another one fails the agent never gets a turn
    /// again, so its final outcome is recorded here.
    async fn on_failure_given_up(&mut self, given_up: GivenUp) {
        if given_up == GivenUp::Stopped && self.state.invocations.end_stopped_by_failure() {
            self.rederive_agent_effective_surface_from_wallet();
        }
        self.on_agent_invocation_finished(match given_up {
            GivenUp::Nothing => GuestCallEnd::Undecided,
            GivenUp::Rejected | GivenUp::Stopped => GuestCallEnd::FinalOutcome,
        })
        .await;
    }

    /// Called from the Store's call hook before every host call: applies the cut-off of
    /// `invocation`, the invocation the call is attributed to, and returns whether the call is
    /// made before that cut-off. Such a call keeps the invocation's scope card while its own host
    /// code continues after the cut-off.
    pub(crate) fn host_call_made_before_cut_off(
        &mut self,
        invocation: Option<attribution::InvocationKey>,
    ) -> bool {
        invocation.is_some_and(|invocation| {
            invocation != attribution::InvocationKey::AgentLevel
                && !self.apply_return_cut_off(invocation)
        })
    }

    /// Whether replay stashed the terminal of the invocation, or the failure of reading it, for
    /// the result reader of the invocation.
    pub(crate) fn has_replayed_invocation_terminal(&self) -> bool {
        self.state.invocation_state().replayed_terminal.is_some()
    }

    /// Takes the terminal that replay stashed for the result reader of the invocation.
    pub(crate) fn take_replayed_invocation_terminal(
        &mut self,
    ) -> Option<Result<(OplogIndex, OplogEntry), WorkerExecutorError>> {
        self.state.invocation_state_mut().replayed_terminal.take()
    }

    /// Fails when `result` of the loop's invocation differs from the terminal that replay stashed
    /// for it. The terminal stays stashed for the result reader.
    pub(crate) async fn check_replayed_invocation_terminal(
        &mut self,
        full_function_name: &str,
        result: &InvokeResult,
    ) -> Result<(), WorkerExecutorError> {
        let Some(terminal) = self.state.invocation_state().replayed_terminal.clone() else {
            return Ok(());
        };
        match result {
            InvokeResult::Succeeded { result, .. } => {
                let replayed = self
                    .state
                    .replay_state
                    .agent_invocation_finished(terminal?)
                    .await?;
                self.check_replayed_success(full_function_name, &replayed, result)
                    .await
            }
            InvokeResult::MethodFailed { error, .. } => {
                let anchor = self.invocation_anchor().ok_or_else(|| {
                    WorkerExecutorError::runtime("method failure has no invocation start")
                })?;
                ReplayState::agent_method_failure(
                    terminal?,
                    anchor,
                    error,
                    self.entity_parent_start_index(),
                )
                .map(|_| ())
            }
            _ => Ok(()),
        }
    }

    /// Fails when `result` of the loop's invocation differs from its recorded result `replayed`.
    async fn check_replayed_success(
        &mut self,
        full_function_name: &str,
        replayed: &ReplayedInvocationResult,
        result: &AgentInvocationResult,
    ) -> Result<(), WorkerExecutorError> {
        let finished_index = replayed.finished_index;
        if let Some(index) = replayed.returned_index {
            let invocation_id = self.state.get_current_idempotency_key().ok_or_else(|| {
                WorkerExecutorError::runtime(
                    "agent invocation finished without a current invocation",
                )
            })?;
            let worker = self.public_state.worker();
            let producer = worker.durable_stream_producer().await?;
            let session_key = producer.qualify_session(
                &golem_common::model::durable_stream::StreamRegistrationInvocation::Local(
                    invocation_id,
                ),
            );
            let status = worker
                .oplog()
                .raw_durable_stream_session_status(&session_key)
                .await;
            let expected = status
                .status
                .map_err(|error| error.into_worker_executor_error(WorkerExecutorError::runtime))?
                .and_then(|status| status.invocation_result);
            if expected != Some(index) {
                return Err(WorkerExecutorError::unexpected_oplog_entry(
                    finished_index,
                    format!("FinishedResult::Returned({expected:?})"),
                    format!("FinishedResult::Returned({index})"),
                ));
            }
        } else if !replayed.result.replay_equivalent(result) {
            return Err(WorkerExecutorError::unexpected_oplog_entry(
                finished_index,
                format!(
                    "{full_function_name} => {:?}",
                    replayed.result.redacted_debug()
                ),
                format!("{full_function_name} => {:?}", result.redacted_debug()),
            ));
        }
        Ok(())
    }

    /// Marks that the loop's invocation recorded its result at the export's return. A later
    /// failure of the invocation's background work is then an ordinary trap of the agent: it
    /// neither replaces nor publishes the recorded result.
    pub(crate) fn mark_result_recorded_at_return(&mut self) {
        self.state
            .loop_invocation_state_mut()
            .result_recorded_at_return = true;
    }

    /// Makes the open invocation `invocation` the one the invocation loop acts on: the loop
    /// focuses an invocation in flight before it records its result, drains its background work
    /// or ends its call. Returns whether the loop's entry holds the state of `invocation`: false
    /// when `invocation` closed and a newer invocation began.
    pub fn focus_invocation(&mut self, invocation: attribution::InvocationKey) -> bool {
        self.state.focus_invocation(invocation)
    }

    pub fn restore_invocation_focus(&mut self, invocation: attribution::InvocationKey) {
        self.state.invocations.restore_focus(invocation);
    }

    /// Makes the agent-level entry the one the invocation loop acts on, before replay begins an
    /// invocation while other invocations are in flight.
    pub fn focus_agent_level(&mut self) {
        self.state.focus_agent_level();
    }

    /// Marks whether the export call of the open invocation `invocation` is in flight. The
    /// beginning of another invocation keeps the entry of an invocation in flight open.
    pub fn set_invocation_in_flight(
        &mut self,
        invocation: attribution::InvocationKey,
        in_flight: bool,
    ) {
        self.state.set_invocation_in_flight(invocation, in_flight);
    }

    /// Reports the start of the loop's invocation to the read-only cache misses that callers
    /// watch: a read-only method (`reads_only`) with whether it starts alongside a writer in
    /// flight or background work of a settled invocation (task groups that outlived their
    /// invocation, or active agent-level store tasks); any other invocation as a writer, which
    /// every running miss then ran alongside. A serial agent starts an invocation only at idle
    /// (D8), where a task group that outlived its invocation waits on in-guest state, which is
    /// not background work, so only an agent that is not serial counts those task groups.
    pub async fn report_start_to_read_only_misses(&self, reads_only: bool) {
        let worker = self.public_state.worker();
        let misses = worker.read_only_misses();
        if !reads_only {
            misses.writer_started();
            return;
        }
        let key = self.invocation_key();
        if let Some(id) = key.invocation_id() {
            let overlapping = self.state.replay_state.invocation_overlap().await
                == InvocationOverlap::Overlapping;
            let invocations = &self.state.invocations;
            let overlapped = invocations.writer_open_besides(key)
                || (overlapping
                    && self
                        .state
                        .attribution
                        .has_task_group_of(|group| !invocations.is_open(group)))
                || self.state.tail_work.counts().agent_level() > 0;
            misses.started(&id, overlapped);
        }
    }

    /// Whether the loop's invocation recorded its result at the export's return.
    pub(crate) fn result_recorded_at_return(&self) -> bool {
        self.state.loop_invocation_state().result_recorded_at_return
    }

    /// The invocations in flight that a failure of the agent stops now, when more than one is.
    fn overlapping_failure(&self) -> Option<OverlappingFailure> {
        let stopped = self
            .state
            .invocations
            .stopped_by_failure()
            .collect::<Vec<_>>();
        if stopped.len() < 2 {
            return None;
        }
        let trapped = self
            .state
            .attribution
            .trapped()
            .filter(|trapped| stopped.iter().any(|(key, _)| key == trapped))
            .and_then(|trapped| trapped.invocation_id());
        let oldest_start = stopped
            .iter()
            .filter_map(|(_, entry)| entry.start_index)
            .min()?;
        Some(OverlappingFailure {
            trapped,
            oldest_start,
            result_recorded: stopped
                .iter()
                .any(|(_, entry)| entry.result_recorded_at_return),
        })
    }

    /// The walk of a replayed invocation of the loop to its recorded `AgentInvocationSettled`,
    /// which closes its invocation anchor; `None` when the invocation has no open anchor. The
    /// walk needs no Store, so it runs inside the event loop, where the work that recorded the
    /// entries before the settlement can still run.
    pub(crate) fn take_settlement_walk(&mut self) -> Option<SettlementWalk> {
        let invocation_id = self.state.get_current_idempotency_key()?;
        let anchor = self
            .state
            .loop_invocation_state_mut()
            .open_replay_anchor
            .take()?;
        Some(SettlementWalk {
            replay_state: self.state.replay_state.clone(),
            anchor,
            invocation_id,
            park: Arc::default(),
        })
    }

    pub fn stopped_settlement_failure(&self) -> Option<tool::operation::OwnerFailureWinner> {
        self.selected_tool_owner_failure().filter(|failure| {
            !matches!(
                failure,
                tool::operation::OwnerFailureWinner::Lifecycle(
                    InterruptKind::Interrupt(_)
                        | InterruptKind::Restart
                        | InterruptKind::Suspend(_)
                )
            )
        })
    }

    /// Whether settlement needs no dropped-call, replay or producer-disposal work. In a stopped
    /// Store these obligations must be left to reconstruction, never driven to establish proof.
    pub fn stopped_settlement_ready(&self) -> bool {
        self.state.is_live()
            && matches!(self.state.store_replay_state, StoreReplayState::Primary)
            && !self.has_open_custom_durability_state(self.invocation_key())
            && !self.state.replay_state.has_unclaimed_retained_starts()
            && self.state.dropped_call_event_backlog.is_empty()
            && self.state.dropped_call_events.1.is_empty()
            && self
                .producer_disposal_tasks
                .as_ref()
                .is_none_or(|tasks| tasks.is_idle())
            && self.state.invocation_state().streams().outputs_idle()
    }

    pub async fn stopped_invocation_calls_ended(&self) -> Result<bool, WorkerExecutorError> {
        let Some(anchor) = self.invocation_anchor() else {
            return Ok(false);
        };
        let Some(invocation) = self.state.get_current_idempotency_key() else {
            return Ok(false);
        };
        Ok(!self
            .state
            .replay_state
            .has_open_calls_of(anchor, invocation)
            .await?)
    }

    /// Ends an invocation whose result was recorded at the export's return, after its
    /// background work drained, with `consumed_fuel` the fuel of the drain. `walked` is where
    /// the [`SettlementWalk`] of a replayed invocation found its end.
    ///
    /// A recorded `AgentInvocationSettled` ends a replayed invocation. At the replay tail the
    /// Store switches to live and ends it as a live invocation does: the producers are
    /// disposed, the open custom durable scopes are checked, the retained `Start`s are
    /// released, and `AgentInvocationSettled` is appended and committed at the level of
    /// `AgentInvocationFinished`. A live invocation of a durable agent whose next work is a due
    /// queued invocation leaves the commit to the `AgentInvocationStarted` of that invocation
    /// ([`crate::worker::Worker::defer_settlement_commit`]).
    pub(crate) async fn on_agent_invocation_settled(
        &mut self,
        consumed_fuel: u64,
        walked: Option<replay_state::SettledAt>,
        stopped: bool,
    ) -> Result<(), WorkerExecutorError> {
        let invocation_id = self.state.get_current_idempotency_key().ok_or_else(|| {
            WorkerExecutorError::runtime("agent invocation settled without a current invocation")
        })?;
        self.state.loop_invocation_state_mut().replayed_terminal = None;
        let invocation = self.invocation_key();
        let mut live_from_start = true;
        if let Some(walked) = walked {
            live_from_start = false;
            match walked {
                replay_state::SettledAt::Recorded(_) => {
                    self.state.close_loop_invocation();
                    return self.close_custom_durability_state(invocation);
                }
                replay_state::SettledAt::ReplayTail => {
                    if !self.state.is_live() {
                        self.switch_to_live().await?;
                    }
                }
            }
        } else if !self.state.is_live() {
            return Err(WorkerExecutorError::runtime(
                "agent invocation settled in replay without an open invocation anchor",
            ));
        }

        tool::durability::finish_producer_disposals(self).await?;
        self.close_custom_durability_state(invocation)?;
        if matches!(self.state.store_replay_state, StoreReplayState::Primary) {
            self.state
                .replay_state
                .release_retained_starts_at_live_invocation_end(self.invocation_anchor())
                .await?;
        }
        if stopped {
            let kind = self.check_interrupt();
            if !self.is_interrupting()
                || self.stopped_settlement_failure().is_some()
                || !matches!(
                    kind,
                    Some(
                        InterruptKind::Interrupt(_)
                            | InterruptKind::Restart
                            | InterruptKind::Suspend(_)
                    )
                )
            {
                return Err(WorkerExecutorError::Interrupted {
                    kind: kind.unwrap_or(InterruptKind::Restart),
                });
            }
            if let Some(error) = self.schema_output_failure()? {
                return Err(error);
            }
        }
        // A marker reserved before this point precedes the settlement; none follows it.
        self.state
            .invocations
            .loop_entry_mut()
            .close_cancel_delivery();
        let worker = self.public_state.worker();
        // The background work can have stored tool results after the invocation's result was
        // recorded, and then changed what those tools read.
        if self.state.loop_invocation_state().call.strictness != InvocationStrictness::ReadOnly {
            worker.tool_results().mutation_finished();
        }
        worker
            .oplog()
            .add_agent_invocation_settled(invocation_id, consumed_fuel)
            .await
            .map_err(|error| match error.into_refusal() {
                Ok(refusal) => worker.refused_by(refusal),
                Err(error) => error,
            })?;
        self.state.close_loop_invocation();
        let commit_level = match worker.agent_mode() {
            AgentMode::Durable => CommitLevel::Always,
            AgentMode::Ephemeral => CommitLevel::Deferred,
        };
        if commit_level == CommitLevel::Always
            && live_from_start
            && matches!(self.state.store_replay_state, StoreReplayState::Primary)
            && worker.next_work_is_a_due_invocation()
        {
            worker.defer_settlement_commit();
            return Ok(());
        }
        worker
            .commit_oplog_before_status_update(commit_level)
            .await?;
        Ok(())
    }

    /// Fails when `invocation` still has an open custom durable invocation or ownership scope,
    /// after closing them.
    fn close_custom_durability_state(
        &mut self,
        invocation: attribution::InvocationKey,
    ) -> Result<(), WorkerExecutorError> {
        if self.has_open_custom_durability_state(invocation) {
            self.cleanup_custom_durability_state(invocation);
            return Err(WorkerExecutorError::runtime(
                "agent invocation returned while a custom durable invocation ownership scope was still open",
            ));
        }
        Ok(())
    }

    /// Settles a returned method error, including session work that must keep driving the Store.
    pub(crate) async fn on_agent_method_failure(
        store: &mut impl AsContextMut<Data = Ctx>,
        full_function_name: &str,
        error: AgentError,
        uses_streams: bool,
        recorded_at: ResultRecordedAt,
    ) -> Result<(), crate::worker::MethodFailureSettlementError> {
        use crate::worker::MethodFailureSettlementError;

        let mut store = store.as_context_mut();
        // A failure read from replay, also one that replay consumed at the export's return before
        // the Store switched to live, was settled by the run that recorded it.
        let replayed = store
            .data()
            .durable_ctx()
            .has_replayed_invocation_terminal();
        let recorded_error = store
            .data_mut()
            .record_agent_method_failure(full_function_name, error, recorded_at)
            .await
            .map_err(MethodFailureSettlementError::Invocation)?;
        if replayed || !store.data().durable_ctx().is_live() {
            return Ok(());
        }

        let worker = store.data().durable_ctx().public_state.worker();
        if uses_streams && recorded_at != ResultRecordedAt::ExportReturn {
            let key = store
                .data()
                .durable_ctx()
                .state
                .get_current_idempotency_key()
                .expect("a settled method failure has an invocation key");
            let session_worker = worker.clone();
            store
                .as_context_mut()
                .run_concurrent(async move |_accessor| {
                    session_worker
                        .fail_durable_streaming_session(&key, recorded_error.message().to_owned())
                        .await
                })
                .await
                .map_err(|error| {
                    MethodFailureSettlementError::Recovery(WorkerExecutorError::runtime(
                        error.to_string(),
                    ))
                })?
                .map_err(MethodFailureSettlementError::Recovery)?;
        }
        worker.reset_infrastructure_recovery_backoff();
        Ok(())
    }

    /// Whether `invocation` still has an open custom durable invocation or ownership scope. A
    /// record whose owner's entry is gone belongs to the invocation the loop runs, unless its
    /// owner's tasks still run ([`execution_state::Invocations::owner_key`]).
    fn has_open_custom_durability_state(&self, invocation: attribution::InvocationKey) -> bool {
        let invocations = &self.state.invocations;
        self.state
            .active_custom_invocations
            .values()
            .any(|active| invocations.owner_key(Some(active.owner)) == invocation)
            || self
                .state
                .custom_invocation_scopes
                .values()
                .any(|scope| invocations.owner_key(Some(scope.owner)) == invocation)
    }

    /// Closes the custom durable invocations and ownership scopes of `invocation`.
    fn cleanup_custom_durability_state(&mut self, invocation: attribution::InvocationKey) {
        let invocations = &self.state.invocations;
        let mut resources = Vec::new();
        self.state.custom_invocation_scopes.retain(|_, scope| {
            let owned = invocations.owner_key(Some(scope.owner)) == invocation;
            if owned {
                resources.push(scope.resource_rep);
            }
            !owned
        });
        self.state
            .active_custom_invocations
            .retain(|_, active| invocations.owner_key(Some(active.owner)) != invocation);
        for resource_rep in resources {
            let _ = self
                .table()
                .delete(Resource::<durability::LiveCustomDurableInvocation>::new_own(resource_rep));
        }
    }

    /// The retry of an error trap during a speculative replay: the fixed decision of the trap
    /// when it retries, as for an out-of-memory. Any other error, and a trap that is not an
    /// error, gives `None`.
    pub(crate) fn speculative_retry(trap_type: &TrapType) -> Option<RetryDecision> {
        match trap_type {
            TrapType::Error { .. } => Self::fixed_decision_for_trap_type(trap_type)
                .filter(|decision| *decision != RetryDecision::None),
            TrapType::Interrupt(_) | TrapType::Exit => None,
        }
    }

    /// The retry of a start whose load of an application snapshot ended with `result`: the fixed
    /// decision of an interrupt, and the retry of an error trap that every invocation retries, as
    /// [`Self::speculative_retry`] gives it. Any other result gives `None`.
    pub(crate) fn load_retry(result: &InvokeResult) -> Option<RetryDecision> {
        match result {
            InvokeResult::Interrupted { interrupt_kind, .. } => {
                Self::fixed_decision_for_trap_type(&TrapType::Interrupt(*interrupt_kind))
            }
            result => result
                .as_trap_type::<Ctx>()
                .as_ref()
                .and_then(Self::speculative_retry),
        }
    }

    /// Returns the deterministic, policy-independent recovery decision for a
    /// trap type — i.e. the cases where the answer does not depend on retry
    /// state or any retry policy. For trap-error variants whose decision is
    /// driven by named retry policies (`Unknown` and `TransientError`), this returns `None` and
    /// the caller falls through to policy-based resolution.
    pub(crate) fn fixed_decision_for_trap_type(trap_type: &TrapType) -> Option<RetryDecision> {
        match trap_type {
            TrapType::Interrupt(InterruptKind::EntityCancellation) => {
                unreachable!("entity cancellation must settle at its invocation boundary")
            }
            TrapType::Interrupt(InterruptKind::Interrupt(_)) => Some(RetryDecision::None),
            TrapType::Interrupt(InterruptKind::Suspend(ts)) => Some(RetryDecision::TryStop(*ts)),
            TrapType::Interrupt(InterruptKind::Restart) => Some(RetryDecision::Immediate),
            TrapType::Interrupt(InterruptKind::Jump) => Some(RetryDecision::Immediate),
            // Never retried here: a retry in place would reopen the oplog with the same stale
            // epoch. The worker service resumes the agent on the shard's owner.
            TrapType::Interrupt(InterruptKind::ShardLost) => Some(RetryDecision::None),
            TrapType::Interrupt(InterruptKind::NeverLive) => Some(RetryDecision::None),
            TrapType::Exit => Some(RetryDecision::None),
            TrapType::Error {
                error: AgentError::OutOfMemory,
                ..
            } => Some(RetryDecision::ReacquirePermits),
            TrapType::Error {
                error: AgentError::InvalidRequest(_),
                ..
            } => Some(RetryDecision::None),
            TrapType::Error {
                error: AgentError::PermissionDenied(_),
                ..
            } => Some(RetryDecision::None),
            TrapType::Error {
                error: AgentError::ReentrantCall(_),
                ..
            } => Some(RetryDecision::None),
            TrapType::Error {
                error: AgentError::StackOverflow,
                ..
            } => Some(RetryDecision::None),
            TrapType::Error {
                error: AgentError::ExceededMemoryLimit,
                ..
            } => Some(RetryDecision::None),
            TrapType::Error {
                error: AgentError::ExceededTableLimit,
                ..
            } => Some(RetryDecision::None),
            TrapType::Error {
                error: AgentError::AgentTerminatedByQuota(_),
                ..
            } => Some(RetryDecision::None),
            TrapType::Error {
                error:
                    AgentError::EphemeralSleepTooLong(_)
                    | AgentError::EphemeralFuelExhausted(_)
                    | AgentError::EphemeralCannotSuspend(_),
                ..
            } => Some(RetryDecision::None),
            TrapType::Error {
                error: AgentError::ReadOnlyViolation(_),
                ..
            } => Some(RetryDecision::None),
            TrapType::Error {
                error: AgentError::InternalError(_),
                ..
            } => Some(RetryDecision::None),
            TrapType::Error {
                error: AgentError::ExceededHttpCallLimit,
                ..
            } => Some(RetryDecision::None),
            TrapType::Error {
                error: AgentError::ExceededRpcCallLimit,
                ..
            } => Some(RetryDecision::None),
            TrapType::Error {
                error: AgentError::PermanentError(_),
                ..
            } => Some(RetryDecision::None),
            TrapType::Error {
                error: AgentError::DeterministicTrap(_) | AgentError::Cancelled,
                ..
            } => Some(RetryDecision::None),
            TrapType::Error {
                error: AgentError::Unknown(_) | AgentError::TransientError(_),
                ..
            } => None,
        }
    }

    fn semantic_trap_type_name(error: &AgentError) -> &'static str {
        match error {
            AgentError::OutOfMemory => "out-of-memory",
            AgentError::InvalidRequest(_) => "invalid-request",
            AgentError::StackOverflow => "stack-overflow",
            AgentError::ExceededMemoryLimit => "exceeded-memory-limit",
            AgentError::ExceededTableLimit => "exceeded-table-limit",
            AgentError::ExceededHttpCallLimit => "exceeded-http-call-limit",
            AgentError::ExceededRpcCallLimit => "exceeded-rpc-call-limit",
            AgentError::InternalError(_) => "internal-error",
            AgentError::DeterministicTrap(_) => "deterministic-trap",
            AgentError::PermanentError(_) => "permanent-error",
            AgentError::Unknown(_) => "unknown",
            AgentError::TransientError(_) => "transient-error",
            AgentError::AgentTerminatedByQuota(_) => "agent-terminated-by-quota",
            AgentError::EphemeralSleepTooLong(_) => "ephemeral-sleep-too-long",
            AgentError::EphemeralFuelExhausted(_) => "ephemeral-fuel-exhausted",
            AgentError::EphemeralCannotSuspend(_) => "ephemeral-cannot-suspend",
            AgentError::ReadOnlyViolation(_) => "read-only-violation",
            AgentError::PermissionDenied(_) => "permission-denied",
            AgentError::ReentrantCall(_) => "reentrant-call",
            AgentError::Cancelled => "cancelled",
        }
    }

    fn trap_retry_policies(&mut self) -> TrapRetryPolicies {
        let mut mutations = self.state.runtime_retry_policy_mutations.clone();
        overlay_retry_policy_scopes(
            &mut mutations,
            &self.state.invocation_state().trap_retry_scopes,
        );
        let mut properties = RetryProperties::default();
        self.state.enrich_retry_properties(&mut properties);
        TrapRetryPolicies {
            default: NamedRetryPolicy::default_from_config(&self.state.config.retry),
            agent_config: self.state.agent_config_retry_policies(),
            mutations,
            environment: self.state.owned_agent_id.environment_id,
            environment_state: self.state.environment_state_service.clone(),
            properties,
        }
    }

    async fn get_recovery_decision_on_trap_with_semantic(
        policies: &TrapRetryPolicies,
        retry_state_with_current_attempt: &HashMap<OplogIndex, RetryPolicyState>,
        trap_type: &TrapType,
        full_function_name: &str,
    ) -> (RetryDecision, Option<RetryPolicyState>) {
        // Cases whose decision does not depend on retry policy at all
        // (Interrupt, Exit, deterministic AgentError variants like
        // OutOfMemory, InvalidRequest, …). Returns `None` when policy
        // resolution is required.
        if let Some(decision) = Self::fixed_decision_for_trap_type(trap_type) {
            return (decision, None);
        }

        // Only Error variants whose decision is policy-driven reach this point
        // (Unknown and TransientError).
        let TrapType::Error {
            error,
            retry_from,
            semantic_trap_retry_override,
            ..
        } = trap_type
        else {
            // Should be unreachable: `fixed_decision_for_trap_type` returns
            // `Some(...)` for every non-Error trap variant. Treat as "give up"
            // defensively.
            return (RetryDecision::None, None);
        };

        // (B) — host-originated trap carrying an already-resolved verdict.
        // The host call resolved the named policy with full properties (e.g.
        // HTTP `status-code`) before escalating to trap+replay; honour that
        // exact verdict so the inline path and the trap path stay
        // semantically equivalent.
        if let Some(override_) = semantic_trap_retry_override {
            let decision = match &override_.verdict {
                crate::durable_host::durability::SemanticTrapRetryVerdict::Retry(delay) => {
                    debug!(
                        retry_policy = %override_.policy_name,
                        retry_path = "trap",
                        retry_policy_source = "host-override",
                        retry_decision = "retry",
                        delay_ms = delay.as_millis() as u64,
                        trap = ?trap_type,
                        "Semantic trap retry: delaying (override carried from host call)"
                    );
                    RetryDecision::Delayed(*delay)
                }
                crate::durable_host::durability::SemanticTrapRetryVerdict::GiveUp => {
                    debug!(
                        retry_policy = %override_.policy_name,
                        retry_path = "trap",
                        retry_policy_source = "host-override",
                        retry_decision = "give-up",
                        trap = ?trap_type,
                        "Semantic trap retry: exhausted (override carried from host call)"
                    );
                    RetryDecision::None
                }
            };
            return (decision, Some(override_.retry_policy_state.clone()));
        }

        // (A) — guest-originated trap, or host-originated trap whose
        // `try_trigger_retry` did not produce an override (e.g. eval-error
        // fallthrough). Build a `RetryContext::trap` and resolve through the
        // named retry policies. The synthesized default-from-config has
        // `Predicate::True` so resolution is guaranteed to find a match for
        // any properties this branch produces.
        let named_retry_policies = policies.resolve().await;

        let mut properties = RetryContext::trap(
            Self::semantic_trap_type_name(error),
            Some(full_function_name),
        );
        for (key, value) in policies.properties.iter() {
            properties.set(key.clone(), value.clone());
        }

        // Status-code-keyed user policies are deliberately skipped here (no
        // `status-code` is present in trap context). The synthesized default
        // policy then provides the fallback.
        let named_policy = match golem_common::model::NamedRetryPolicy::resolve(
            &named_retry_policies,
            &properties,
        ) {
            Ok(Some(named_policy)) => named_policy,
            Ok(None) => {
                warn!(
                    trap = ?trap_type,
                    "No named retry policy matched the trap context (including the synthesized default); giving up"
                );
                return (RetryDecision::None, None);
            }
            Err(error) => {
                warn!(
                    ?error,
                    trap = ?trap_type,
                    "Failed resolving semantic trap retry policy; giving up"
                );
                return (RetryDecision::None, None);
            }
        };

        let current_state = retry_state_with_current_attempt.get(retry_from).cloned();
        let total_attempts_with_current = current_state
            .as_ref()
            .map(|s| s.retry_count())
            .unwrap_or_default();
        let total_attempts_before_current = total_attempts_with_current.saturating_sub(1);

        match evaluate_named_policy_step_resetting_on_invalid_state(
            named_policy,
            &properties,
            current_state.as_ref(),
        ) {
            Ok((new_state, RetryVerdict::Retry(delay))) => {
                debug!(
                    retry_policy = %named_policy.name,
                    retry_path = "trap",
                    retry_policy_source = "worker-local",
                    retry_decision = "retry",
                    delay_ms = delay.as_millis() as u64,
                    attempt = total_attempts_before_current + 1,
                    trap = ?trap_type,
                    "Semantic trap retry: delaying"
                );
                (RetryDecision::Delayed(delay), Some(new_state))
            }
            Ok((new_state, RetryVerdict::GiveUp)) => {
                debug!(
                    retry_policy = %named_policy.name,
                    retry_path = "trap",
                    retry_policy_source = "worker-local",
                    retry_decision = "give-up",
                    attempt = total_attempts_before_current + 1,
                    trap = ?trap_type,
                    "Semantic trap retry: exhausted"
                );
                (RetryDecision::None, Some(new_state.exhausted()))
            }
            Ok((_new_state, RetryVerdict::Error(error))) => {
                warn!(
                    retry_policy = %named_policy.name,
                    ?error,
                    retry_path = "trap",
                    fallback_reason = "eval-error",
                    trap = ?trap_type,
                    "Semantic trap retry policy evaluation returned an error verdict; giving up"
                );
                (RetryDecision::None, None)
            }
            Err(error) => {
                warn!(
                    retry_policy = %named_policy.name,
                    ?error,
                    retry_path = "trap",
                    fallback_reason = "eval-error",
                    trap = ?trap_type,
                    "Failed evaluating semantic trap retry policy; giving up"
                );
                (RetryDecision::None, None)
            }
        }
    }

    /// Returns `Ok(())` if the host is in normal strictness mode, or if the host is in read-only
    /// strictness but the call site has not been restricted (this function is a no-op in normal
    /// mode).
    ///
    /// Returns `Err(GolemSpecificWasmTrap::WorkerReadOnlyViolation)` if the host is in read-only
    /// strictness mode. The error carries the agent method name and the host function name, so
    /// the trap can later be converted to a typed `AgentError::ReadOnlyViolation`.
    ///
    /// Call sites should invoke this at the very top of any host function that introduces a
    /// remote side effect (outgoing HTTP, RPC) before any durability machinery runs.
    pub fn check_read_only_allows(&self, host_function: &str) -> Result<(), GolemSpecificWasmTrap> {
        let (strictness, method) = self.invocation_strictness_and_method();
        if strictness == InvocationStrictness::ReadOnly {
            let method = method.cloned().unwrap_or_default();
            Err(GolemSpecificWasmTrap::WorkerReadOnlyViolation {
                method,
                host_function: host_function.to_string(),
            })
        } else {
            Ok(())
        }
    }

    /// Returns the strictness mode of the invocation the calling code is attributed to.
    pub fn invocation_strictness(&self) -> InvocationStrictness {
        self.invocation_strictness_and_method().0
    }

    /// The strictness of the invocation the calling code is attributed to, with the method that a
    /// read-only one runs.
    fn invocation_strictness_and_method(&self) -> (InvocationStrictness, Option<&String>) {
        let state = self.state.invocation_state();
        (
            state.call.strictness,
            state.call.read_only_method_name.as_ref(),
        )
    }

    /// Sets whether the operator authorizes the host calls of the invocation the loop runs, for
    /// the duration of an oplog-processor batch.
    pub(crate) fn authorize_loop_invocation_by_operator(&mut self, authorized: bool) {
        self.state
            .loop_invocation_state_mut()
            .authorize_by_operator(authorized);
    }

    pub(crate) fn set_loop_processor_config(
        &mut self,
        config: Vec<golem_common::model::agent::TypedAgentConfigEntry>,
    ) {
        self.state
            .loop_invocation_state_mut()
            .set_processor_config(config);
    }

    /// Whether the operator authorizes the host calls of the invocation the calling code is
    /// attributed to. The operator authorizes a batch only while it runs, so never the work of a
    /// closed invocation.
    pub(crate) fn operator_authorizes_current_invocation(&self) -> bool {
        self.state.invocation_state().operator_authorized()
    }

    /// Whether a completed invocation with `result` can change the state of the agent. Every
    /// result except an `AgentMethod` one does: initialization, manual update, snapshot load and
    /// save, oplog processing and external tools. An agent method does unless it is `read_only`.
    fn invocation_changes_state(
        &self,
        full_function_name: &str,
        result: &AgentInvocationResult,
    ) -> bool {
        match result {
            AgentInvocationResult::AgentMethod { .. } => self
                .public_state
                .worker()
                .agent_method_invalidates_read_only_cache(full_function_name),
            AgentInvocationResult::AgentInitialization
            | AgentInvocationResult::ManualUpdate
            | AgentInvocationResult::LoadSnapshot { .. }
            | AgentInvocationResult::SaveSnapshot { .. }
            | AgentInvocationResult::ProcessOplogEntries { .. }
            | AgentInvocationResult::ExternalTool { .. } => true,
        }
    }
}

impl<Ctx: WorkerCtx> InvocationManagement for DurableWorkerCtx<Ctx> {
    async fn set_current_idempotency_key(&mut self, key: golem_common::model::InvocationId) {
        if self.state.set_current_idempotency_key(key) {
            // The late work can have stored tool results and then changed what those tools read,
            // after the settlement of its invocation dropped the results.
            self.public_state
                .worker()
                .tool_results()
                .mutation_finished();
        }
        if matches!(
            self.state.store_replay_state,
            replay_to_live::StoreReplayState::Primary
        ) && self
            .state
            .invocations
            .loop_entry_mut()
            .cancel_delivery()
            .is_none()
        {
            let delivery = cancel_delivery::CancelDelivery::new(key.into(), self);
            self.state
                .invocations
                .loop_entry_mut()
                .set_cancel_delivery(delivery);
        }
    }

    async fn get_current_idempotency_key(&self) -> Option<golem_common::model::InvocationId> {
        self.state.get_current_idempotency_key()
    }

    async fn set_current_invocation_context(
        &mut self,
        invocation_context: InvocationContextStack,
    ) -> Result<(), WorkerExecutorError> {
        let invocation_context = invocation_context
            .limit_depth(self.state.config.limits.max_invocation_context_stack_depth);
        let (invocation_context, current_span_id) =
            InvocationContext::from_stack(invocation_context)
                .map_err(WorkerExecutorError::runtime)?;

        let state = self.state.loop_invocation_state_mut();
        state.invocation_context.switch_to(invocation_context);
        state.current_span_id = current_span_id;

        Ok(())
    }

    async fn get_current_invocation_context(&self) -> InvocationContextStack {
        self.state
            .invocation_state()
            .invocation_context
            .get_stack(&self.state.invocation_state().current_span_id)
            .unwrap()
            .limit_depth(self.state.config.limits.max_invocation_context_stack_depth)
    }

    fn is_live(&self) -> bool {
        self.state.is_live()
    }

    fn is_replay(&self) -> bool {
        self.state.is_replay()
    }
}

impl<Ctx: WorkerCtx> StatusManagement for DurableWorkerCtx<Ctx> {
    fn check_interrupt(&self) -> Option<InterruptKind> {
        {
            let execution_status = self.execution_status.read().unwrap();
            if let ExecutionStatus::Interrupting { interrupt_kind, .. } = &*execution_status {
                return Some(*interrupt_kind);
            }
        }
        if self
            .owner_execution
            .tool_operations()
            .interruptible_owner_failure()
            .is_some()
        {
            return Some(InterruptKind::Interrupt(Timestamp::now_utc()));
        }
        if self
            .entity_cancellation
            .as_ref()
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            return Some(InterruptKind::EntityCancellation);
        }
        // An exceeded invocation or tail-work deadline surfaces as a synthetic interrupt so work
        // traps at the next epoch check. The corresponding invocation boundary converts the
        // unwind into the appropriate timeout failure.
        if self
            .state
            .invocation_deadlines_exceeded
            .load(Ordering::Acquire)
            != 0
            || self
                .state
                .tail_work_deadline_exceeded
                .load(Ordering::Acquire)
        {
            return Some(InterruptKind::Interrupt(Timestamp::now_utc()));
        }
        None
    }

    fn set_suspended(&self) {
        let mut execution_status = self.execution_status.write().unwrap();
        let current_execution_status = execution_status.clone();
        match current_execution_status {
            ExecutionStatus::Running { agent_mode, .. } => {
                *execution_status = ExecutionStatus::Suspended {
                    agent_mode,
                    timestamp: Timestamp::now_utc(),
                };
            }
            ExecutionStatus::Suspended { .. } => {}
            ExecutionStatus::Interrupting {
                agent_mode,
                await_interruption,
                ..
            } => {
                *execution_status = ExecutionStatus::Suspended {
                    agent_mode,
                    timestamp: Timestamp::now_utc(),
                };
                await_interruption.send(()).ok();
            }
            ExecutionStatus::Loading { agent_mode, .. } => {
                *execution_status = ExecutionStatus::Suspended {
                    agent_mode,
                    timestamp: Timestamp::now_utc(),
                };
            }
        };
    }

    fn set_running(&self) {
        self.execution_status.write().unwrap().start_running();
    }
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    pub fn primary_retry_point(&self) -> OplogIndex {
        self.state.effective_retry_point()
    }

    pub fn defer_primary_failure(
        &mut self,
        name: String,
        cause: DeferredPrimaryCause,
        uses_streams: bool,
    ) -> DeferredPrimaryFailure<Ctx> {
        DeferredPrimaryFailure {
            settlement: self.invocation_failure_settlement(),
            policies: self.trap_retry_policies(),
            retry_from: self
                .invocation_anchor()
                .unwrap_or(self.state.effective_retry_point()),
            name,
            cause,
            uses_streams,
            startup: false,
        }
    }

    /// The failure to record for `error`, which the guest returned from the current invocation:
    /// a `cancelled` without a recorded cancel request is [`unrequested_cancel_failure`].
    pub fn returned_failure(&self, error: AgentError) -> AgentError {
        let requested = self.state.get_current_idempotency_key().is_some_and(|key| {
            self.public_state
                .worker()
                .cancel_requests()
                .is_requested(&key.into())
        });
        if error == AgentError::Cancelled && !requested {
            unrequested_cancel_failure()
        } else {
            error
        }
    }

    /// Closes the invocation the loop runs at its terminal when the terminal is not recorded at
    /// the export's return, as `on_agent_invocation_settled` does at `AgentInvocationSettled`: a
    /// parked store task then cannot resume under the finished invocation and record after its
    /// terminal, for example while a crash-interrupted invocation completes its durable Stream
    /// Session.
    fn close_loop_invocation_at_settled_terminal(&mut self, at_return: bool) {
        if !at_return {
            self.state.close_loop_invocation();
        }
    }

    fn invocation_failure_settlement(&self) -> InvocationFailureSettlement<Ctx> {
        InvocationFailureSettlement {
            worker: self.public_state.worker(),
            oplog: self.state.oplog.clone(),
            key: self.state.get_current_idempotency_key(),
            after_result: self.result_recorded_at_return(),
            was_live: self.is_live(),
            emit_live: self.is_live()
                || self
                    .state
                    .authoritative_replay_failure
                    .load(Ordering::Acquire),
            entity_parent_start_index: self.entity_parent_start_index(),
            overlapping: self.overlapping_failure(),
        }
    }
}

impl<Ctx: WorkerCtx> InvocationHooks for DurableWorkerCtx<Ctx> {
    async fn on_agent_invocation_started(
        &mut self,
        hydrated: crate::worker::HydratedInvocation,
        input: Option<&SchemaValue>,
    ) -> Result<bool, WorkerExecutorError> {
        let crate::worker::HydratedInvocation {
            invocation,
            operation,
            payload,
        } = hydrated;
        if !self.state.durability_is_suppressed() {
            let stack = self.get_current_invocation_context().await;

            let scope_card_id = invocation.scope_card().map(|card| card.scope_card_id);
            self.start_invocation_authority(&invocation).await?;

            if let Some(input) = input
                && !self.secret_holds_allowed_for_value(input).await?
            {
                self.clear_invocation_scope_card().await;
                return Err(WorkerExecutorError::permission_denied("permission denied"));
            }

            let selected_preparation = self
                .public_state
                .worker()
                .selected_method_preparation(&invocation, input, self.component_metadata())
                .await?;
            let (idempotency_key, _, _, ancestors) = invocation.into_parts();
            let _boundary = self.lock_synchronized_card_event_boundary().await?;
            let wallet = self.state.owner_wallet.snapshot();
            let start_index = self
                .public_state
                .worker()
                .start_pending_invocation(
                    idempotency_key,
                    operation,
                    payload,
                    stack,
                    InvocationWalletPin {
                        wallet_token: WalletVersionToken {
                            wallet_id_hash: wallet.wallet_id_hash,
                            generation: wallet.generation,
                        },
                        pinned_card_ids: wallet.cards.keys().copied().collect(),
                        scope_card_id,
                    },
                    ancestors,
                    selected_preparation,
                )
                .await?;
            let Some(start_index) = start_index else {
                return Ok(false);
            };
            self.state.set_loop_invocation_start_index(start_index);
        }
        Ok(true)
    }

    async fn on_agent_invocation_finished(&mut self, end: GuestCallEnd) {
        if end == GuestCallEnd::FinalOutcome {
            self.reach_loop_final_outcome();
        }
        self.clear_invocation_scope_card().await;
    }

    async fn on_invocation_failure(
        &mut self,
        full_function_name: &str,
        trap_type: &TrapType,
        streaming_session: Option<(&golem_common::model::InvocationId, String)>,
    ) -> InvocationFailureDecision {
        // Deliberately above the dropped-call drain: that drain appends `Cancelled` entries, and a
        // lost shard's oplog belongs to another executor now. Like a durable `Restart` or `Jump`, a
        // `ShardLost` trap records nothing - not the drain, not an entry, not a status change - and
        // the shard's new owner replays the invocation and records its outcome itself.
        if let TrapType::Interrupt(kind) = trap_type
            && self
                .public_state
                .worker()
                .retire_if_shard_lost(&WorkerExecutorError::Interrupted { kind: *kind })
        {
            return InvocationFailureDecision::Retry(RetryDecision::None);
        }

        let terminal_trap = ephemeral_terminal_trap(
            self.agent_mode(),
            trap_type,
            self.invocation_anchor()
                .unwrap_or(self.state.effective_retry_point()),
        );
        let trap_type = terminal_trap.as_ref().unwrap_or(trap_type);

        // A never-live agent writes nothing for the end of its replay: no drain, no entry, no
        // status change. The invocation loop stops it or runs its next update.
        if matches!(trap_type, TrapType::Interrupt(InterruptKind::NeverLive)) {
            return InvocationFailureDecision::Retry(RetryDecision::None);
        }

        // The abandoned runtime is torn down structurally by the owner loop. Do not perform the
        // ordinary semantic dropped-call close, which could await replay scopes or append
        // terminals into the suffix the accepted cut is about to erase.
        if matches!(trap_type, TrapType::Interrupt(InterruptKind::Jump)) {
            return InvocationFailureDecision::Retry(RetryDecision::Immediate);
        }

        if self.state.is_live()
            && !self.state.snapshotting_mode
            && let Err(err) = concurrent::drain_queued_dropped_call_events(self).await
        {
            error!(
                error = %err,
                "Failed to drain dropped durable calls before the invocation failure entry"
            );
            // A `Cancelled` refused by a fence latched during the drain gives the agent up, so
            // the stop that follows drops this generation instead of leaving it cached to be
            // restarted in place.
            if self.public_state.worker().retire_if_shard_lost(&err.source) {
                return InvocationFailureDecision::Retry(RetryDecision::None);
            }
            // A `Cancelled` the oplog refused: the agent recovers, or stops with the error.
            if matches!(
                err.source,
                WorkerExecutorError::RecoveryRequired { .. }
                    | WorkerExecutorError::OplogFailed { .. }
            ) {
                return InvocationFailureDecision::Infrastructure(err.source);
            }
            // Any other error leaves only the dropped call without a terminal, as a crash does.
            // The failure that ended the invocation is still recorded, so its callers get it.
        }

        let retry_from = self
            .invocation_anchor()
            .unwrap_or(self.state.effective_retry_point());
        let policies = self.trap_retry_policies();
        let settlement = self.invocation_failure_settlement();
        settlement
            .evaluate(
                full_function_name,
                trap_type,
                retry_from,
                &policies,
                streaming_session,
                |given_up| self.on_failure_given_up(given_up),
            )
            .await
    }

    async fn record_agent_method_failure(
        &mut self,
        full_function_name: &str,
        error: AgentError,
        recorded_at: ResultRecordedAt,
    ) -> Result<AgentError, WorkerExecutorError> {
        if self.state.durability_is_suppressed() {
            return Err(WorkerExecutorError::unexpected_oplog_entry(
                OplogIndex::NONE,
                "recorded agent method failure",
                "method failure while durability is suppressed",
            ));
        }
        // An invocation that records its result at the export's return checks its custom durable
        // scopes, disposes its producers and releases its retained `Start`s when its background
        // work drained (`on_agent_invocation_settled`).
        let at_return = recorded_at == ResultRecordedAt::ExportReturn;
        let invocation = self.invocation_key();
        if !at_return {
            self.close_custom_durability_state(invocation)?;
        }
        let anchor = self.invocation_anchor().ok_or_else(|| {
            WorkerExecutorError::runtime("method failure has no invocation start")
        })?;
        let key = self
            .state
            .get_current_idempotency_key()
            .ok_or_else(|| WorkerExecutorError::runtime("method failure has no idempotency key"))?;
        // As for a success, a terminal that replay consumed at the export's return is the
        // recorded failure even when background work switched the Store to live since.
        let replayed_terminal = self.take_replayed_invocation_terminal();
        let is_live = self.state.is_live();
        if !is_live || replayed_terminal.is_some() {
            if !is_live {
                concurrent::drain_queued_dropped_call_events(self)
                    .await
                    .map_err(|error| error.source)?;
            }
            let parent = self.entity_parent_start_index();
            let recorded = match replayed_terminal {
                Some(terminal) => Some(ReplayState::agent_method_failure(
                    terminal?, anchor, &error, parent,
                )?),
                None => {
                    self.state
                        .replay_state
                        .get_oplog_entry_agent_method_failure(&key, anchor, &error, parent)
                        .await?
                }
            };
            if let Some(finished_index) = recorded {
                if self
                    .public_state
                    .worker()
                    .agent_method_invalidates_read_only_cache(full_function_name)
                {
                    self.state.last_state_change = Some(finished_index);
                }
                self.close_loop_invocation_at_settled_terminal(at_return);
                return Ok(error);
            }
            // No terminal exists at the natural tail: complete this interrupted invocation live.
            self.switch_to_live().await?;
        }

        // Both a fresh invocation and an incomplete replay now follow the same live path.
        if !at_return {
            tool::durability::finish_producer_disposals(self).await?;
        }
        if !at_return && matches!(self.state.store_replay_state, StoreReplayState::Primary) {
            self.state
                .replay_state
                .release_retained_starts_at_live_invocation_end(self.invocation_anchor())
                .await?;
        }
        // A method ends cancelled only when a cancel request for its invocation was recorded.
        // The registry holds the key from the request's commit until the invocation ends, and the
        // guest can observe a request only after that commit. Replay accepts either form.
        let error = self.returned_failure(error);
        let worker = self.public_state.worker();
        let finished_index = worker
            .add_to_oplog(OplogEntry::agent_invocation_failed(
                self.entity_parent_start_index(),
                key,
                error.clone(),
                anchor,
                at_return,
            ))
            .await?;
        let commit_level = match worker.agent_mode() {
            AgentMode::Durable => CommitLevel::Always,
            AgentMode::Ephemeral => CommitLevel::Deferred,
        };
        worker
            .commit_oplog_before_status_update(commit_level)
            .await?;
        self.close_loop_invocation_at_settled_terminal(at_return);
        // Mutations preceding a returned error are retained. Invalidate before publishing
        // the failure so a following reader cannot reuse the pre-invocation state.
        if worker.agent_method_invalidates_read_only_cache(full_function_name) {
            worker.bump_read_only_cache_epoch();
            worker.tool_results().mutation_finished();
            self.state.last_state_change = Some(finished_index);
        }
        worker
            .store_method_failure(&key, error.clone(), finished_index)
            .await;
        self.public_state
            .event_service()
            .emit_invocation_finished(full_function_name, &key, true);
        Ok(error)
    }

    fn enter_read_only_mode(&mut self, method_name: String) {
        let state = self.state.loop_invocation_state_mut();
        if state.call.strictness == InvocationStrictness::ReadOnly {
            warn!(
                "enter_read_only_mode called while already in read-only mode (current method: {:?}, new method: {})",
                state.call.read_only_method_name, method_name
            );
        }
        state.call.strictness = InvocationStrictness::ReadOnly;
        state.call.read_only_method_name = Some(method_name);
    }

    fn exit_read_only_mode(&mut self) {
        let state = self.state.loop_invocation_state_mut();
        match state.call.strictness {
            InvocationStrictness::ReadOnly => {
                state.call.strictness = InvocationStrictness::Normal;
                state.call.read_only_method_name = None;
            }
            InvocationStrictness::Normal => {
                warn!(
                    "exit_read_only_mode called without a matching enter_read_only_mode; \
                     invocation strictness left as Normal"
                );
            }
        }
    }

    async fn on_agent_invocation_success(
        &mut self,
        full_function_name: &str,
        consumed_fuel: u64,
        output: &mut AgentInvocationOutput,
        recorded_at: ResultRecordedAt,
    ) -> Result<(), WorkerExecutorError> {
        // An invocation that records its result at the export's return disposes its producers,
        // checks its custom durable scopes and releases its retained `Start`s when its background
        // work drained (`on_agent_invocation_settled`).
        let at_return = recorded_at == ResultRecordedAt::ExportReturn;
        let mut is_live = self.state.is_live();
        if is_live && !self.state.snapshotting_mode && !at_return {
            tool::durability::finish_producer_disposals(self).await?;
        }
        let invocation = self.invocation_key();
        if !at_return {
            self.close_custom_durability_state(invocation)?;
        }

        let invocation_id = self.state.get_current_idempotency_key().ok_or_else(|| {
            WorkerExecutorError::runtime("agent invocation finished without a current invocation")
        })?;

        // A terminal that replay consumed at the export's return is this invocation's recorded
        // result even when the Store switched to live since: background work of the invocation
        // can continue live at the replay tail before the result is recorded.
        let replayed_terminal = self.take_replayed_invocation_terminal();
        if !is_live || replayed_terminal.is_some() {
            // Mirror the live-path drain: events enqueued from synchronous drops during replay
            // (e.g. cleanup for a p3 HTTP response dropped unconsumed) must settle
            // their durable operations before the
            // `AgentInvocationFinished` entry is read.
            if !is_live {
                concurrent::drain_queued_dropped_call_events(self)
                    .await
                    .map_err(|err| err.source)?;
            }

            let response = match replayed_terminal {
                Some(terminal) => Some(
                    self.state
                        .replay_state
                        .agent_invocation_finished(terminal?)
                        .await?,
                ),
                None => {
                    self.state
                        .replay_state
                        .get_oplog_entry_agent_invocation_finished(&invocation_id)
                        .await?
                }
            };
            if let Some(replayed) = response {
                self.check_replayed_success(full_function_name, &replayed, &output.result)
                    .await?;
                let finished_index = replayed.finished_index;
                let recorded_result = replayed.result;
                if self.invocation_changes_state(full_function_name, &recorded_result) {
                    self.state.last_state_change = Some(finished_index);
                }
                self.close_loop_invocation_at_settled_terminal(at_return);
                debug!("Function {full_function_name} finished");
                return Ok(());
            }

            // An incomplete historical invocation can finish after a non-primary entity repair
            // has moved the shared cursor into Settling. Complete the primary transition before
            // publishing this newly repaired invocation as a live success.
            self.switch_to_live().await?;
            is_live = true;
            if !at_return {
                tool::durability::finish_producer_disposals(self).await?;
            }
        }

        if is_live && !self.state.durability_is_suppressed() {
            if !at_return && matches!(self.state.store_replay_state, StoreReplayState::Primary) {
                self.state
                    .replay_state
                    .release_retained_starts_at_live_invocation_end(self.invocation_anchor())
                    .await?;
            }
            let component_revision = output.component_revision.ok_or_else(|| {
                WorkerExecutorError::runtime(
                    "component_revision missing in AgentInvocationOutput during replay",
                )
            })?;

            // Classify the just-completed invocation up front so we can
            // bump the read-only cache epoch on successful mutating
            // completion.
            let invalidates_read_only_cache =
                self.invocation_changes_state(full_function_name, &output.result);
            let drops_tool_results =
                invalidates_read_only_cache && !self.state.loop_invocation_state().reads_with_tool;

            // Only `AgentMethod` results need the method name persisted so the
            // public oplog renderer can resolve the correct output schema.
            let method_name = match &output.result {
                AgentInvocationResult::AgentMethod { .. } => Some(full_function_name.to_string()),
                _ => None,
            };

            let status = self.public_state.worker().get_repaired_status().await?;
            let returned = status
                .running
                .get(&invocation_id)
                .and_then(|running| running.returned());
            // Only a prepared, unfinished stream session has finishing work for the
            // maintenance loop once this invocation's result is committed.
            let finishes_stream_session = status
                .durable_stream_sessions
                .get(&invocation_id)
                .is_some_and(|session| session.prepared.is_some() && session.finished.is_none());
            let refused = |err: OplogError| match err.into_refusal() {
                Ok(refusal) => self.public_state.worker().refused_by(refusal),
                Err(err) => {
                    panic!("could not encode function result for {full_function_name}: {err}")
                }
            };
            let tool_contract = match output.result.tool_schema() {
                Some(schema) => {
                    let worker = self.public_state.worker();
                    let contract = ToolContractUse::new(
                        worker.tool_result_contracts().clone(),
                        ToolResultContract {
                            result: Some(schema.clone()),
                        },
                    );
                    Some(contract.record(&worker.oplog()).await.map_err(refused)?)
                }
                None => None,
            };
            let finished_index = self
                .public_state
                .worker()
                .oplog()
                .add_agent_invocation_finished(
                    invocation_id,
                    &output.result,
                    returned,
                    method_name,
                    consumed_fuel,
                    component_revision,
                    at_return,
                    tool_contract,
                )
                .await
                .map_err(refused)?;

            let commit_level = match self.public_state.worker().agent_mode() {
                AgentMode::Durable => CommitLevel::Always,
                AgentMode::Ephemeral => CommitLevel::Deferred,
            };
            self.public_state
                .worker()
                .commit_oplog_before_status_update(commit_level)
                .await?;
            if finishes_stream_session {
                self.public_state.worker().notify_stream_invocation_result();
            }
            self.close_loop_invocation_at_settled_terminal(at_return);
            // Before the result is published, so a caller that caches it sees the miss ended.
            self.public_state
                .worker()
                .read_only_misses()
                .ended(&invocation_id);

            // Bump the read-only cache epoch after the
            // `AgentInvocationFinished` entry is committed, but *before*
            // we publish `InvocationCompleted` to waiters via
            // `store_invocation_success`. Ordering matters: any client
            // that observes the completion event must also see an
            // invalidated cache, otherwise it could read a stale cached
            // result for the now-mutated state.
            if invalidates_read_only_cache {
                self.public_state.worker().bump_read_only_cache_epoch();
                self.state.last_state_change = Some(finished_index);
            }
            if drops_tool_results {
                self.public_state
                    .worker()
                    .tool_results()
                    .mutation_finished();
            }

            // Capture the agent's oplog index right after
            // `AgentInvocationFinished` was committed, together with the
            // worker's per-instance fingerprint, so the response carries
            // an unambiguous identification of the agent state it was
            // produced from.
            output.oplog_index = Some(finished_index);
            output.agent_fingerprint = Some(
                self.public_state
                    .worker()
                    .get_initial_worker_metadata()
                    .fingerprint,
            );

            if let Some(idempotency_key) = self.state.get_current_idempotency_key() {
                self.public_state
                    .worker()
                    .store_invocation_success(&idempotency_key, output.clone())
                    .await;

                self.public_state.event_service().emit_invocation_finished(
                    full_function_name,
                    &idempotency_key,
                    is_live,
                );
            }
        }
        debug!("Function {full_function_name} finished");

        Ok(())
    }

    async fn get_current_retry_point(&self) -> OplogIndex {
        self.state.effective_retry_point()
    }
}

impl<Ctx: WorkerCtx> InvocationContextManagement for DurableWorkerCtx<Ctx> {
    /// Ends the span for the calling invocation only: an invocation ends its inherited spans with
    /// it, and another invocation of the agent can own them.
    fn remove_span(&mut self, span_id: &SpanId) -> Result<(), WorkerExecutorError> {
        self.state.invocation_state_mut().end_span(span_id);
        Ok(())
    }

    fn clone_as_inherited_stack(&self, current_span_id: &SpanId) -> InvocationContextStack {
        let current = self
            .state
            .span(current_span_id)
            .expect("the span is open in the calling invocation or belongs to an open resource");
        self.state
            .invocation_state()
            .invocation_context
            .clone_as_inherited_stack(current)
            .limit_depth(self.state.config.limits.max_invocation_context_stack_depth)
    }
}

/// The failure the host records for an agent method or constructor that returned `cancelled`
/// while no cancel request for its invocation was recorded.
pub fn unrequested_cancel_failure() -> AgentError {
    AgentError::InternalError(
        "The agent returned `cancelled`, but no cancel request was recorded for the invocation"
            .to_string(),
    )
}

/// Whether `recorded` is the failure the host records when the guest returns `returned`.
pub fn records_returned_failure(recorded: &AgentError, returned: &AgentError) -> bool {
    recorded == returned
        || (*returned == AgentError::Cancelled && *recorded == unrequested_cancel_failure())
}

pub(crate) fn terminal_entry_refusal(
    error: &crate::services::oplog::OplogError,
) -> TerminalEntryRefusal {
    match error.agent_failure() {
        Some(error @ WorkerExecutorError::RecoveryRequired { .. }) => {
            TerminalEntryRefusal::RecoveryRequired(error)
        }
        Some(error) => TerminalEntryRefusal::OplogFailed(error),
        None => TerminalEntryRefusal::Unpublished,
    }
}

/// The invocations in flight that a failure of the agent stops, when more than one is in flight.
/// A trap stops every running invocation, and the retry policy applies to the agent: the
/// failure entry names the invocation whose code trapped when Wasmtime can tell, and none
/// otherwise.
struct OverlappingFailure {
    /// The invocation in flight whose code trapped the Store, when Wasmtime could tell.
    trapped: Option<golem_common::model::InvocationId>,
    /// The `AgentInvocationStarted` index of the oldest invocation in flight.
    oldest_start: OplogIndex,
    /// Whether an invocation in flight recorded its result at the export's return, so that a
    /// give-up fails its background work.
    result_recorded: bool,
}

impl OverlappingFailure {
    /// `trap_type` with the retry point of the agent's retries: the start of the oldest
    /// invocation in flight, which stays the same whichever invocation traps, so that the
    /// retries of the agent count against one retry state. `None` for a rejection, which fails
    /// only its own invocation, and for a failure that is not an error.
    fn agent_trap(&self, trap_type: &TrapType) -> Option<TrapType> {
        if trap_type.is_invocation_rejection() {
            return None;
        }
        let mut trap_type = trap_type.clone();
        match &mut trap_type {
            TrapType::Error { retry_from, .. } => *retry_from = self.oldest_start,
            _ => return None,
        }
        Some(trap_type)
    }

    /// Narrows `attribution` to the invocation whose code trapped. A rejection keeps its own
    /// invocation.
    fn attribute(&self, attribution: FailureAttribution) -> FailureAttribution {
        if attribution.rejection {
            return attribution;
        }
        FailureAttribution {
            failed_invocation: attribution
                .failed_invocation
                .filter(|failed| self.trapped == Some(*failed)),
            rejection: false,
        }
    }
}

/// To what an invocation failure is attributed.
#[derive(Debug, PartialEq)]
pub(in crate::durable_host) struct FailureAttribution {
    /// The invocation the failure entry names.
    pub failed_invocation: Option<golem_common::model::InvocationId>,
    /// Whether the failure rejects the invocation: it cancels it with `CancelPendingInvocation`
    /// and completes only its key.
    pub rejection: bool,
}

/// Attributes a failure of the invocation `current`. After the invocation recorded its result
/// (`after_result`), a failure of its background work names no invocation and rejects nothing:
/// it is an ordinary trap of the agent, which the retry policy handles.
pub(in crate::durable_host) fn failure_attribution(
    current: Option<golem_common::model::InvocationId>,
    trap_type: &TrapType,
    after_result: bool,
) -> FailureAttribution {
    FailureAttribution {
        failed_invocation: current.filter(|_| !after_result),
        rejection: trap_type.is_invocation_rejection() && !after_result,
    }
}

pub(in crate::durable_host) fn ephemeral_terminal_trap(
    mode: AgentMode,
    trap_type: &TrapType,
    retry_from: OplogIndex,
) -> Option<TrapType> {
    match (mode, trap_type) {
        (
            AgentMode::Ephemeral,
            TrapType::Interrupt(kind @ (InterruptKind::Jump | InterruptKind::Restart)),
        ) => Some(TrapType::Error {
            error: AgentError::InternalError(format!(
                "ephemeral agent cannot be restarted in process ({kind:?})"
            )),
            retry_from,
            semantic_trap_retry_override: None,
            provenance: crate::model::FailureProvenance::Lifecycle,
        }),
        _ => None,
    }
}

pub(crate) fn ephemeral_suspend_trap(
    mode: AgentMode,
    trap_type: &TrapType,
    retry_from: OplogIndex,
) -> Option<TrapType> {
    match (mode, trap_type) {
        (AgentMode::Ephemeral, TrapType::Interrupt(InterruptKind::Suspend(_))) => {
            Some(TrapType::Error {
                error: AgentError::EphemeralCannotSuspend(EphemeralCannotSuspendError {
                    reason: "suspended while an invocation was active".to_string(),
                }),
                retry_from,
                semantic_trap_retry_override: None,
                provenance: crate::model::FailureProvenance::Lifecycle,
            })
        }
        _ => None,
    }
}

/// The retry state recorded with the trap `Error` when the agent decided `decision`. A give-up
/// after the invocation recorded its result records an exhausted state, whatever the policy
/// evaluation gave: the status fold reads that `Error`, which names no invocation, as the
/// background failure of the settling invocation only when its state is exhausted.
pub(in crate::durable_host) fn drain_give_up_retry_state(
    after_result: bool,
    decision: &RetryDecision,
    retry_policy_state: Option<RetryPolicyState>,
) -> Option<RetryPolicyState> {
    match retry_policy_state {
        Some(state)
            if after_result && *decision == RetryDecision::None && !state.is_exhausted() =>
        {
            Some(state.exhausted())
        }
        None if after_result && *decision == RetryDecision::None => {
            Some(RetryPolicyState::Terminal)
        }
        state => state,
    }
}

pub(in crate::durable_host) fn ephemeral_terminal_decision(
    mode: AgentMode,
    decision: RetryDecision,
) -> RetryDecision {
    match (mode, decision) {
        (
            AgentMode::Ephemeral,
            RetryDecision::Immediate | RetryDecision::Delayed(_) | RetryDecision::ReacquirePermits,
        ) => RetryDecision::None,
        (_, decision) => decision,
    }
}

use super::*;
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::durability::DurabilityHost;
use crate::worker::MethodFailureSettlementError;
use crate::worker::invocation::{
    GuestCallSettlementError, InFlightInvocation, OverlappingStart, ReturnRecorded, ReturnRecorder,
    Stepped, Waited, is_fenced_or_recovery_failure, record_invocation_outcome,
    record_result_at_return, start_overlapping_invocation,
};
use golem_common::model::{InvocationId, InvocationOwner, OwnedInvocationId};
use std::future::Future;
use std::pin::Pin;
use wasmtime::{AsContextMut, StoreContextMut};

/// The outcome of recording a live result at the export's return.
enum LoopRecorded {
    /// An interrupt claimed the invocation's terminal before the result was recorded.
    Interrupted {
        consumed_fuel: u64,
        interrupt_kind: InterruptKind,
    },
    /// The recording of the result at the export's return, which may have failed.
    Recorded(ReturnRecorded),
    /// The result and settlement committed without driving the stopped Store.
    SettledBeforeStop,
}

/// Records a live result at the export's return, unless a pending interrupt claims the
/// invocation's terminal first.
struct LoopRecorder<Ctx: WorkerCtx> {
    parent: Arc<Worker<Ctx>>,
    uses_streams: bool,
    recovered: bool,
    outcome: Option<LoopRecorded>,
}

impl<Ctx: WorkerCtx> ReturnRecorder<Ctx> for LoopRecorder<Ctx> {
    fn uses_streams(&self) -> bool {
        self.uses_streams
    }

    fn supports_stopped_settlement(&self) -> bool {
        !self.recovered && self.outcome.as_ref().is_some_and(|outcome| {
            matches!(outcome, LoopRecorded::Recorded(recorded) if recorded.is_recorded())
        })
    }

    fn settled_before_stop(&mut self) {
        self.outcome = Some(LoopRecorded::SettledBeforeStop);
    }

    fn record<'a>(
        &'a mut self,
        store: &'a mut StoreContextMut<'_, Ctx>,
        display_name: &'a str,
        result: InvokeResult,
    ) -> Pin<Box<dyn Future<Output = (InvokeResult, bool)> + Send + 'a>> {
        Box::pin(async move {
            if let Some(interrupt) = self.parent.interrupt_signal.claim_pending_terminal().await {
                interrupt.establishment.wait().await;
                self.outcome = Some(LoopRecorded::Interrupted {
                    consumed_fuel: result.consumed_fuel(),
                    interrupt_kind: interrupt.kind,
                });
                return (result, false);
            }
            let (result, recorded) =
                record_result_at_return(store, display_name, result, self.uses_streams).await;
            let ok = recorded.as_ref().is_some_and(ReturnRecorded::is_recorded);
            // Sessions with inputs remain open until background readers drain. A session
            // carrying only a scalar result can complete immediately.
            if ok
                && self.uses_streams
                && matches!(recorded, Some(ReturnRecorded::Succeeded(_)))
                && let Some(idempotency_key) = store.data().get_current_idempotency_key().await
            {
                let completion = match self.parent.prepared_stream_session(&idempotency_key).await {
                    Ok(Some(prepared))
                        if prepared.stream_mappings.iter().any(|binding| {
                            binding.role.direction()
                                == golem_common::model::durable_stream::SessionStreamRole::Input
                        }) =>
                    {
                        Ok(())
                    }
                    Ok(_) => {
                        self.parent
                            .complete_durable_streaming_session(&idempotency_key)
                            .await
                    }
                    Err(error) => Err(error),
                };
                if let Err(error) = completion {
                    self.parent.retire_if_shard_lost(&error);
                    tracing::warn!(%error, "Failed to complete durable streaming session at return");
                }
            }
            self.outcome = recorded.map(LoopRecorded::Recorded);
            (result, ok)
        })
    }
}

pub(super) enum InvocationFailure {
    RejectedBeforeGuest(WorkerExecutorError),
    Execution(WorkerExecutorError),
}

/// Where the loop starts an agent invocation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StartIn {
    /// The serial path: the loop runs the invocation to its end before it selects other work.
    Serial,
    /// The busy period of an agent that is not serial. `others_in_flight` says whether other
    /// invocations of the busy period are in flight.
    BusyPeriod { others_in_flight: bool },
}

/// What the start of an agent invocation led to.
pub enum AgentStart<Ctx: WorkerCtx> {
    /// The loop handled the invocation to its outcome.
    Ended(CommandOutcome),
    /// The export of the invocation runs in the busy period of the agent.
    InFlight(BusyInvocation<Ctx>),
    /// The invocation runs alone (such as an oplog-processor batch), and other invocations of the busy
    /// period are in flight, so it waits for the end of the busy period. Nothing about it was
    /// recorded.
    WaitsForIdle,
}

/// An invocation in flight in the busy period of an agent that is not serial, with what the loop
/// keeps for its outcome handling.
pub struct BusyInvocation<Ctx: WorkerCtx> {
    in_flight: InFlightInvocation,
    display_name: String,
    idempotency_key: InvocationId,
    kind: AgentInvocationKind,
    recorder: LoopRecorder<Ctx>,
    /// The spans of the invocation's context, which the end of the invocation removes.
    span_ids: Vec<SpanId>,
    /// The tracing span of the invocation, which covers each of its steps.
    span: tracing::Span,
}

impl<Ctx: WorkerCtx> BusyInvocation<Ctx> {
    pub fn in_flight_mut(&mut self) -> &mut InFlightInvocation {
        &mut self.in_flight
    }

    pub fn key(&self) -> crate::durable_host::InvocationKey {
        crate::durable_host::InvocationKey::Invocation(self.idempotency_key)
    }

    /// The invocation that replay left in flight, continued as a live invocation of the busy
    /// period of `parent`.
    pub fn recovered(parent: Arc<Worker<Ctx>>, recovered: RecoveredInvocation) -> Self {
        let RecoveredInvocation {
            in_flight,
            display_name,
            idempotency_key,
            kind,
            uses_streams,
            recorded,
            span_ids,
            span,
        } = recovered;
        Self {
            in_flight,
            display_name,
            idempotency_key,
            kind,
            recorder: LoopRecorder {
                parent,
                uses_streams,
                recovered: true,
                outcome: recorded.map(LoopRecorded::Recorded),
            },
            span_ids,
            span,
        }
    }
}

/// An invocation of a durable agent that is not serial, which replay left in flight when it
/// reached the replay tail. The invocation loop takes it into its busy period
/// ([`BusyInvocation::recovered`]) and continues it as a live invocation, so new invocations
/// start while it waits.
pub struct RecoveredInvocation {
    in_flight: InFlightInvocation,
    display_name: String,
    idempotency_key: InvocationId,
    kind: AgentInvocationKind,
    uses_streams: bool,
    /// The recording of its result at the export's return, when its export returned in
    /// replay.
    recorded: Option<ReturnRecorded>,
    /// The spans of the invocation's context, which the end of the invocation removes.
    span_ids: Vec<SpanId>,
    span: tracing::Span,
}

impl RecoveredInvocation {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        in_flight: InFlightInvocation,
        display_name: String,
        idempotency_key: InvocationId,
        kind: AgentInvocationKind,
        uses_streams: bool,
        recorded: Option<ReturnRecorded>,
        span_ids: Vec<SpanId>,
        span: tracing::Span,
    ) -> Self {
        Self {
            in_flight,
            display_name,
            idempotency_key,
            kind,
            uses_streams,
            recorded,
            span_ids,
            span,
        }
    }
}

/// How an invocation of the busy period continued after a step.
pub enum BusyStep<Ctx: WorkerCtx> {
    /// It waits for its next phase.
    Waiting(BusyInvocation<Ctx>),
    /// The loop handled the invocation to its outcome.
    Ended(CommandOutcome),
}

/// How the invocation loop called an agent invocation.
enum Invoked {
    /// Admission declined to start the invocation.
    Declined,
    /// The invocation ended with this result.
    Ended(InvokeResult),
    /// The export of the invocation runs in the busy period of the agent; the spans of its
    /// context stay until it ends.
    InFlight {
        in_flight: InFlightInvocation,
        span_ids: Vec<SpanId>,
    },
}

impl<Ctx: WorkerCtx> InvocationLoop<Ctx> {
    pub(super) async fn record_retry_interrupt_failure(
        &self,
        store: &Mutex<PrimaryRuntime<Ctx>>,
        kind: InterruptKind,
    ) {
        // The invocation callback may have committed its outcome while this stop was being
        // established. Only an invocation still running or retrying needs another failure record.
        let status = self.parent.get_last_known_status().await;
        // An interrupt can stop an idle agent after this loop took a pending invocation but
        // before its `AgentInvocationStarted`. The invocation stays pending; the `Interrupted`
        // entry keeps it from running before a resume, and its waiters are told as for an
        // interrupt of a running agent.
        if matches!(kind, InterruptKind::Interrupt(_))
            && self.parent.idle_with_due_invocations(&status)
        {
            match self
                .parent
                .add_and_commit_oplog(OplogEntry::interrupted())
                .await
            {
                Ok(_) => {
                    self.parent
                        .store_queued_invocation_failures(None, &TrapType::Interrupt(kind))
                        .await
                }
                Err(error) => self.parent.terminal_write_failed(error).await,
            }
            return;
        }
        if !matches!(status.status, AgentStatus::Running | AgentStatus::Retrying) {
            return;
        }
        let mut runtime = store.lock().await;
        let Ok(mut ctx) = runtime.exclusive() else {
            return;
        };
        ctx.on_invocation_failure("interrupted during retry", &TrapType::Interrupt(kind), None)
            .await;
    }
}

impl<Ctx: WorkerCtx> Invocation<'_, Ctx> {
    /// Process an external queued worker invocation - this is either an exported function invocation
    /// or a manual update request (which involves invoking the exported save-snapshot functions, so
    /// it is a special case of the exported function invocation).
    pub(super) async fn external_invocation(
        &mut self,
        inner: HydratedInvocation,
        update_attempt_index: OplogIndex,
        start_in: StartIn,
    ) -> Result<AgentStart<Ctx>, WorkerExecutorError> {
        // Rechecked here as well as where the invocation was taken: hydrating it and waiting for
        // the store both leave room for the owner to start retiring in between.
        if self.parent.owner_retirement_requested.is_cancelled() {
            return Ok(AgentStart::Ended(CommandOutcome::BreakInnerLoop(
                RetryDecision::None,
            )));
        }
        let outcome = match inner.invocation {
            AgentInvocation::ManualUpdate {
                target_revision,
                requester,
                drain,
                ..
            } => AgentStart::Ended(
                match self
                    .parent
                    .owner_retirement_requested
                    .run_until_cancelled(self.parent.end_update_drain(
                        update_attempt_index,
                        target_revision,
                        &drain,
                    ))
                    .await
                {
                    None => CommandOutcome::BreakInnerLoop(RetryDecision::None),
                    // The drain timed out before the agent became idle.
                    Some(Ok(false)) => CommandOutcome::Continue,
                    Some(Ok(true)) => {
                        self.manual_update(target_revision, requester, update_attempt_index)
                            .await
                    }
                    Some(Err(error)) => return Err(error),
                },
            ),
            _ => {
                if let Some(idempotency_key) = inner.invocation.idempotency_key() {
                    let has_result = matches!(
                        self.parent
                            .lookup_invocation_result(idempotency_key)
                            .await?,
                        LookupResult::Complete(_) | LookupResult::Interrupted
                    );
                    if !has_result {
                        self.invoke_agent(inner, start_in).await
                    } else {
                        debug!(
                            "Skipping enqueued invocation with idempotency key {idempotency_key} as it already has a result"
                        );
                        // Retirement waits for this loop; stop awaiting an operation that may
                        // itself be waiting for retirement's stop to finish.
                        AgentStart::Ended(
                            match self
                                .parent
                                .owner_retirement_requested
                                .run_until_cancelled(
                                    self.parent.discard_pending_duplicate(*idempotency_key),
                                )
                                .await
                            {
                                Some(Ok(())) => CommandOutcome::Continue,
                                None => CommandOutcome::BreakInnerLoop(RetryDecision::None),
                                Some(Err(error)) if self.parent.retire_if_shard_lost(&error) => {
                                    CommandOutcome::BreakInnerLoop(RetryDecision::None)
                                }
                                Some(Err(error)) => {
                                    warn!(
                                        agent_id = %self.owned_agent_id.agent_id,
                                        %error,
                                        "Failed to remove completed invocation from the pending queue"
                                    );
                                    CommandOutcome::BreakInnerLoop(RetryDecision::Immediate)
                                }
                            },
                        )
                    }
                } else {
                    self.invoke_agent(inner, start_in).await
                }
            }
        };
        Ok(outcome)
    }

    /// Invokes an agent function on the worker
    pub(super) async fn invoke_agent(
        &mut self,
        invocation: HydratedInvocation,
        start_in: StartIn,
    ) -> AgentStart<Ctx> {
        let display_name = invocation.invocation.display_name();
        let invocation_context = invocation.invocation.invocation_context();
        let idempotency_key = invocation
            .invocation
            .idempotency_key()
            .cloned()
            .unwrap_or_else(|| InvocationId(Uuid::new_v4()));

        let start = match self.parent.public_invocation_id(idempotency_key) {
            Ok(invocation_id) => {
                let span = invocation_span(
                    &invocation_id,
                    &self.owned_agent_id.agent_id,
                    self.parent.agent_type_label(),
                    &display_name,
                );
                self.invoke_agent_inner(
                    invocation_context,
                    invocation_id,
                    invocation,
                    start_in,
                    span.clone(),
                )
                .instrument(span)
                .await
            }
            Err(error) => AgentStart::Ended(self.invocation_failure_recovery(&error)),
        };
        // The busy period suspends the execution status when its last invocation ends.
        if start_in == StartIn::Serial {
            self.store.with_data(|ctx| ctx.set_suspended());
        }
        start
    }

    /// Invokes an agent function on the worker
    ///
    /// The inner implementation of `invoke_agent` to be instrumented with a span.
    pub(super) async fn invoke_agent_inner(
        &mut self,
        invocation_context: InvocationContextStack,
        invocation_id: OwnedInvocationId,
        invocation: HydratedInvocation,
        start_in: StartIn,
        span: tracing::Span,
    ) -> AgentStart<Ctx> {
        let idempotency_key = invocation_id.id();
        let kind = invocation.invocation.kind();
        let display_name = invocation.invocation.display_name();
        let invocation_idempotency_key = idempotency_key;
        self.uses_streams = invocation_uses_streams(
            &invocation.invocation,
            or_return!(self.store.exclusive_ref(), |error| AgentStart::Ended(
                self.invocation_failure_recovery(&error)
            ))
            .component_metadata()
            .map(|component| &component.metadata),
            self.parent.parsed_agent_id.as_ref(),
        );
        if matches!(invocation.invocation, AgentInvocation::AgentMethod { .. }) {
            match self
                .parent
                .durable_stream_session_status(&idempotency_key)
                .await
            {
                Ok(Some(_)) => self.uses_streams = true,
                Ok(None) => {}
                Err(error) => return AgentStart::Ended(self.invocation_failure_recovery(&error)),
            }
        }
        let runs_alone = !matches!(
            invocation.invocation,
            AgentInvocation::AgentInitialization { .. }
                | AgentInvocation::AgentMethod { .. }
                | AgentInvocation::ExternalTool { .. }
        );
        if runs_alone
            && start_in
                == (StartIn::BusyPeriod {
                    others_in_flight: true,
                })
        {
            return AgentStart::WaitsForIdle;
        }
        let admission =
            monthly_resource_admission(&self.parent.resource_entry, self.parent.agent_mode());
        if admission != MonthlyResourceAdmission::Admit {
            or_return!(self.store.exclusive(), |error| AgentStart::Ended(
                self.invocation_failure_recovery(&error)
            ))
            .set_current_idempotency_key(idempotency_key)
            .await;
        }
        match admission {
            MonthlyResourceAdmission::Admit => {}
            MonthlyResourceAdmission::Unavailable => {
                return AgentStart::Ended(
                    self.agent_invocation_failed(
                        &display_name,
                        &invocation_idempotency_key,
                        Err(MonthlyResourceCapacityError::unavailable_error()),
                    )
                    .await,
                );
            }
            MonthlyResourceAdmission::Suspend => {
                return AgentStart::Ended(
                    self.agent_invocation_failed(
                        &display_name,
                        &invocation_idempotency_key,
                        Ok(InvokeResult::Interrupted {
                            consumed_fuel: 0,
                            interrupt_kind: InterruptKind::Suspend(Timestamp::now_utc()),
                        }),
                    )
                    .await,
                );
            }
            MonthlyResourceAdmission::FailInvocation(exhaustion) => {
                return AgentStart::Ended(
                    self.agent_invocation_failed(
                        &display_name,
                        &invocation_idempotency_key,
                        Err(monthly_resource_exhausted_invocation_error(
                            &self.parent.config(),
                            exhaustion,
                        )),
                    )
                    .await,
                );
            }
        }
        let mut recorder = LoopRecorder {
            parent: self.parent.clone(),
            uses_streams: self.uses_streams,
            recovered: false,
            outcome: None,
        };
        let result = self
            .invoke_agent_with_context(
                invocation_context,
                &invocation_id,
                invocation,
                &mut recorder,
                start_in,
            )
            .await;
        if !self.store.is_exclusive() {
            if self.store.deferred_failure_mut().is_some() {
                return AgentStart::Ended(CommandOutcome::BreakInnerLoop(RetryDecision::None));
            }
            let error = match result {
                Err(
                    InvocationFailure::Execution(error)
                    | InvocationFailure::RejectedBeforeGuest(error),
                ) => error,
                Ok(_) => WorkerExecutorError::runtime(
                    "native primary returned without reclaiming its invocation context",
                ),
            };
            self.parent.record_recovery_failure(&error).await;
            return AgentStart::Ended(self.invocation_failure_recovery(&error));
        }
        let result = match result {
            Ok(Invoked::Declined) => return AgentStart::Ended(CommandOutcome::Continue),
            Ok(Invoked::Ended(result)) => Ok(result),
            Ok(Invoked::InFlight {
                in_flight,
                span_ids,
            }) => {
                return AgentStart::InFlight(BusyInvocation {
                    in_flight,
                    display_name,
                    idempotency_key: invocation_idempotency_key,
                    kind,
                    recorder,
                    span_ids,
                    span,
                });
            }
            Err(InvocationFailure::RejectedBeforeGuest(error))
                if self.parent.agent_mode() == AgentMode::Durable
                    && or_return!(self.store.exclusive_ref(), |error| AgentStart::Ended(
                        self.invocation_failure_recovery(&error)
                    ))
                    .check_interrupt()
                    .is_none()
                    && or_return!(self.store.exclusive_ref(), |error| AgentStart::Ended(
                        self.invocation_failure_recovery(&error)
                    ))
                    .durable_ctx()
                    .selected_tool_owner_failure()
                    .is_none() =>
            {
                return AgentStart::Ended(
                    self.reject_pre_guest_invocation(
                        &display_name,
                        &invocation_idempotency_key,
                        error,
                    )
                    .await,
                );
            }
            Err(
                InvocationFailure::Execution(error) | InvocationFailure::RejectedBeforeGuest(error),
            ) => Err(error),
        };
        AgentStart::Ended(
            self.invocation_outcome(
                display_name,
                &invocation_idempotency_key,
                kind,
                recorder.outcome,
                result,
            )
            .await,
        )
    }

    /// Takes the invocation of the busy period to its next phase after what it waited for
    /// completed with `waited`, or after the run of the event loop that waited for it failed
    /// with the error in `waited`, and handles its outcome when its call ends.
    pub async fn busy_invocation_step(
        &mut self,
        busy: BusyInvocation<Ctx>,
        waited: Result<Waited, GuestCallSettlementError>,
    ) -> BusyStep<Ctx> {
        let BusyInvocation {
            in_flight,
            display_name,
            idempotency_key,
            kind,
            mut recorder,
            span_ids,
            span,
        } = busy;
        self.uses_streams = recorder.uses_streams;
        let stepped = match self.store.wasm_mut() {
            Ok((_, store)) => {
                in_flight
                    .step(&mut store.as_context_mut(), waited, &mut recorder)
                    .instrument(span.clone())
                    .await
            }
            Err(error) => Stepped::Ended(Err(error)),
        };
        match stepped {
            Stepped::Waiting(in_flight) => BusyStep::Waiting(BusyInvocation {
                in_flight,
                display_name,
                idempotency_key,
                kind,
                recorder,
                span_ids,
                span,
            }),
            Stepped::Ended(result) => BusyStep::Ended(
                self.busy_invocation_ended(
                    display_name,
                    idempotency_key,
                    kind,
                    recorder,
                    span_ids,
                    span,
                    result,
                )
                .await,
            ),
        }
    }

    /// Removes the context spans of an invocation of the busy period that ended with `result`,
    /// and handles its outcome.
    #[allow(clippy::too_many_arguments)]
    async fn busy_invocation_ended(
        &mut self,
        display_name: String,
        idempotency_key: InvocationId,
        kind: AgentInvocationKind,
        recorder: LoopRecorder<Ctx>,
        span_ids: Vec<SpanId>,
        span: tracing::Span,
        result: Result<InvokeResult, WorkerExecutorError>,
    ) -> CommandOutcome {
        record_invocation_outcome(true, &result);
        async {
            let result = match self.remove_spans(span_ids) {
                Ok(()) => result,
                Err(error) => Err(error),
            };
            self.invocation_outcome(
                display_name,
                &idempotency_key,
                kind,
                recorder.outcome,
                result,
            )
            .await
        }
        .instrument(span)
        .await
    }

    /// Classifies an unfinished sibling only after disposing Store-owned futures and locks.
    /// Its execution entry stays in flight so overlapping failure bookkeeping includes it.
    pub async fn stop_busy_invocation_without_driving(
        &mut self,
        invocation: BusyInvocation<Ctx>,
    ) -> CommandOutcome {
        self.uses_streams = invocation.recorder.uses_streams;
        or_return!(self.store.exclusive(), |error| self
            .invocation_failure_recovery(&error))
        .durable_ctx_mut()
        .focus_invocation(invocation.key());
        let interrupt_kind = or_return!(self.store.exclusive_ref(), |error| self
            .invocation_failure_recovery(&error))
        .check_interrupt();
        let result = match or_return!(self.store.exclusive_ref(), |error| self
            .invocation_failure_recovery(&error))
        .durable_ctx()
        .schema_output_failure()
        {
            _ if matches!(interrupt_kind, Some(InterruptKind::ShardLost)) => {
                Ok(InvokeResult::Interrupted {
                    consumed_fuel: 0,
                    interrupt_kind: InterruptKind::ShardLost,
                })
            }
            Ok(Some(error)) | Err(error) => Err(error),
            Ok(None) => match interrupt_kind {
                Some(interrupt_kind) => Ok(InvokeResult::Interrupted {
                    consumed_fuel: 0,
                    interrupt_kind,
                }),
                None => Err(WorkerExecutorError::recovery_required(
                    "stopped busy period lost its interrupt",
                )),
            },
        };
        or_return!(self.store.exclusive_ref(), |error| self
            .invocation_failure_recovery(&error))
        .durable_ctx()
        .begin_stream_runtime_teardown();
        self.store.dispose();
        or_return!(self.store.exclusive(), |error| self
            .invocation_failure_recovery(&error))
        .durable_ctx_mut()
        .dispose_trapped_guest_resources();
        let outcome = self
            .agent_invocation_failed(
                &invocation.display_name,
                &invocation.idempotency_key,
                result,
            )
            .await;
        match self.remove_spans(invocation.span_ids) {
            Ok(()) => outcome,
            Err(error) => self.invocation_failure_recovery(&error),
        }
    }

    /// Removes the resident context of the spans of an ended invocation. Invocation-owned spans
    /// are closed by `AgentInvocationFinished` in the oplog processor, so this records no
    /// transition.
    fn remove_spans(&mut self, span_ids: Vec<SpanId>) -> Result<(), WorkerExecutorError> {
        for span_id in span_ids {
            self.store.exclusive()?.remove_span(&span_id)?;
        }
        Ok(())
    }

    /// Handles the outcome of an agent invocation that ended with `result`; `recorded` says how
    /// the recording of its result at the export's return went.
    async fn invocation_outcome(
        &mut self,
        display_name: String,
        invocation_idempotency_key: &InvocationId,
        kind: AgentInvocationKind,
        recorded: Option<LoopRecorded>,
        result: Result<InvokeResult, WorkerExecutorError>,
    ) -> CommandOutcome {
        let invocation_idempotency_key = *invocation_idempotency_key;
        match (recorded, result) {
            (
                Some(LoopRecorded::SettledBeforeStop),
                Ok(InvokeResult::Succeeded { .. } | InvokeResult::MethodFailed { .. }),
            ) => {
                if self.parent.agent_mode() == AgentMode::Ephemeral
                    && kind == AgentInvocationKind::AgentInitialization
                {
                    // Construction already used the ephemeral Store. Preserve its result,
                    // but fail the pending method rather than reconstructing executable state.
                    let interrupt_kind = or_return!(self.store.exclusive_ref(), |error| self
                        .invocation_failure_recovery(&error))
                    .check_interrupt()
                    .expect("stopped settlement retains its lifecycle stop");
                    return self
                        .agent_invocation_failed(
                            &display_name,
                            &invocation_idempotency_key,
                            Ok(InvokeResult::Interrupted {
                                consumed_fuel: 0,
                                interrupt_kind,
                            }),
                        )
                        .await;
                }
                CommandOutcome::BreakAfterSettlement {
                    cleanup_ephemeral: should_cleanup_terminal_ephemeral_invocation(
                        self.parent.agent_mode(),
                        or_return!(self.store.exclusive_ref(), |error| self
                            .invocation_failure_recovery(&error))
                        .component_metadata()
                        .is_some_and(|component| component.metadata.is_agent()),
                        kind,
                    ),
                }
            }
            (
                Some(LoopRecorded::Interrupted {
                    consumed_fuel,
                    interrupt_kind,
                }),
                _,
            ) => {
                self.agent_invocation_failed(
                    &display_name,
                    &invocation_idempotency_key,
                    Ok(InvokeResult::Interrupted {
                        consumed_fuel,
                        interrupt_kind,
                    }),
                )
                .await
            }
            (
                Some(LoopRecorded::Recorded(ReturnRecorded::Succeeded(Ok(())))),
                Ok(InvokeResult::Succeeded { .. }),
            ) => {
                self.agent_invocation_recorded(
                    display_name,
                    &invocation_idempotency_key,
                    kind,
                    Ok(()),
                )
                .await
            }
            (
                Some(LoopRecorded::Recorded(ReturnRecorded::MethodFailed(Ok(())))),
                Ok(InvokeResult::MethodFailed { .. }),
            ) => {
                // The drain already finished the session for this recorded method failure.
                // Do not route it through the trap give-up path in on_invocation_failure.
                self.agent_method_failure_recorded(
                    &display_name,
                    &invocation_idempotency_key,
                    Ok(()),
                )
                .await
            }
            (Some(LoopRecorded::Recorded(ReturnRecorded::Succeeded(Err(error)))), _) => {
                self.agent_invocation_recorded(
                    display_name,
                    &invocation_idempotency_key,
                    kind,
                    Err(error),
                )
                .await
            }
            (Some(LoopRecorded::Recorded(ReturnRecorded::MethodFailed(Err(error)))), _) => {
                self.agent_method_failure_recorded(
                    &display_name,
                    &invocation_idempotency_key,
                    Err(error),
                )
                .await
            }
            // The result was recorded at the export's return, and the drain of the background
            // work failed.
            (Some(_), result) => {
                self.agent_invocation_failed(&display_name, &invocation_idempotency_key, result)
                    .await
            }
            (None, result) => {
                self.unrecorded_invocation_result(
                    display_name,
                    &invocation_idempotency_key,
                    kind,
                    result,
                )
                .await
            }
        }
    }

    /// Handles a result that was not recorded at the export's return: a streaming result, or a
    /// failure before the return.
    async fn unrecorded_invocation_result(
        &mut self,
        display_name: String,
        invocation_idempotency_key: &InvocationId,
        kind: AgentInvocationKind,
        result: Result<InvokeResult, WorkerExecutorError>,
    ) -> CommandOutcome {
        match result {
            Ok(InvokeResult::Succeeded {
                result: invocation_result,
                consumed_fuel,
            }) => {
                if let Some(interrupt) = self.parent.interrupt_signal.claim_pending_terminal().await
                {
                    interrupt.establishment.wait().await;
                    self.agent_invocation_failed(
                        &display_name,
                        invocation_idempotency_key,
                        Ok(InvokeResult::Interrupted {
                            consumed_fuel,
                            interrupt_kind: interrupt.kind,
                        }),
                    )
                    .await
                } else {
                    self.agent_invocation_finished(
                        display_name,
                        invocation_idempotency_key,
                        *invocation_result,
                        consumed_fuel,
                        kind,
                    )
                    .await
                }
            }
            Ok(InvokeResult::MethodFailed {
                consumed_fuel,
                error,
            }) => {
                if let Some(interrupt) = self.parent.interrupt_signal.claim_pending_terminal().await
                {
                    interrupt.establishment.wait().await;
                    return self
                        .agent_invocation_failed(
                            &display_name,
                            invocation_idempotency_key,
                            Ok(InvokeResult::Interrupted {
                                consumed_fuel,
                                interrupt_kind: interrupt.kind,
                            }),
                        )
                        .await;
                }
                let recorded = DurableWorkerCtx::<Ctx>::on_primary_method_failure(
                    self.store,
                    &display_name,
                    error,
                    self.uses_streams,
                    ResultRecordedAt::Settlement,
                )
                .await;
                self.agent_method_failure_recorded(
                    &display_name,
                    invocation_idempotency_key,
                    recorded,
                )
                .await
            }
            _ => {
                self.agent_invocation_failed(&display_name, invocation_idempotency_key, result)
                    .await
            }
        }
    }

    /// The logic handling a returned method error after its failure was recorded, or after the
    /// recording failed.
    async fn agent_method_failure_recorded(
        &mut self,
        display_name: &str,
        idempotency_key: &InvocationId,
        recorded: Result<(), MethodFailureSettlementError>,
    ) -> CommandOutcome {
        match recorded {
            Ok(()) => {}
            Err(MethodFailureSettlementError::Invocation(error)) => {
                return self
                    .agent_invocation_failed(display_name, idempotency_key, Err(error))
                    .await;
            }
            Err(MethodFailureSettlementError::Recovery(error)) => {
                self.parent.record_recovery_failure(&error).await;
                return self.invocation_failure_recovery(&error);
            }
        }
        match self.parent.agent_mode() {
            AgentMode::Durable => CommandOutcome::Continue,
            AgentMode::Ephemeral => {
                CommandOutcome::BreakInnerLoopAndArchiveEphemeralOplog(RetryDecision::None, None)
            }
        }
    }

    /// Sets the necessary contextual information on the worker and performs the actual
    /// invocation.
    async fn invoke_agent_with_context(
        &mut self,
        mut invocation_context: InvocationContextStack,
        invocation_id: &OwnedInvocationId,
        invocation: HydratedInvocation,
        recorder: &mut dyn ReturnRecorder<Ctx>,
        start_in: StartIn,
    ) -> Result<Invoked, InvocationFailure> {
        let idempotency_key = invocation_id.id();
        let (lowered, local_span_ids, inherited_span_ids) = async {
            self.store
                .exclusive()?
                .set_current_idempotency_key(idempotency_key)
                .await;

            Self::extend_invocation_context(
                &mut invocation_context,
                invocation_id,
                &invocation.invocation,
                &self.owned_agent_id.agent_id(),
                &self.parent.parsed_agent_id,
            );

            let (local_span_ids, inherited_span_ids) = invocation_context.span_ids();
            self.store
                .exclusive()?
                .set_current_invocation_context(invocation_context)
                .await?;

            if let Some(idempotency_key) = self
                .store
                .exclusive_ref()?
                .get_current_idempotency_key()
                .await
            {
                self.store
                    .exclusive_ref()?
                    .get_public_state()
                    .worker()
                    .store_invocation_resuming(&idempotency_key)
                    .await;
            }

            let execution_input = self
                .parent
                .rehydrate_durable_streaming_input(&invocation.invocation)
                .await?;
            let lowered = lower_invocation(
                invocation.invocation.clone(),
                self.store
                    .exclusive_ref()?
                    .component_metadata()
                    .map(|component| &component.metadata),
                &self.parent.owner_context,
                execution_input,
            );

            Ok::<_, WorkerExecutorError>((lowered, local_span_ids, inherited_span_ids))
        }
        .instrument(span!(Level::INFO, "prepare_invocation_context"))
        .await
        .map_err(InvocationFailure::Execution)?;

        let span_ids = local_span_ids
            .into_iter()
            .chain(inherited_span_ids)
            .collect::<Vec<_>>();
        let stream_session = self.uses_streams.then_some(&idempotency_key);
        let result = match (lowered, start_in) {
            (Ok(lowered), StartIn::Serial) => invoke_primary_live(
                lowered,
                self.store,
                invocation,
                stream_session,
                Some(recorder),
            )
            .await
            .map(|result| result.map_or(Invoked::Declined, Invoked::Ended))
            .map_err(InvocationFailure::Execution),
            (Ok(lowered), StartIn::BusyPeriod { .. }) => {
                let started = match self.store.wasm_mut() {
                    Ok((instance, store)) => {
                        start_overlapping_invocation(
                            lowered,
                            store,
                            instance,
                            invocation,
                            stream_session,
                            recorder,
                        )
                        .await
                    }
                    Err(error) => Err(error),
                };
                match started {
                    Ok(OverlappingStart::InFlight(in_flight)) => {
                        return Ok(Invoked::InFlight {
                            in_flight,
                            span_ids,
                        });
                    }
                    Ok(OverlappingStart::Declined) => Ok(Invoked::Declined),
                    Ok(OverlappingStart::Ended(Ok(result))) => Ok(Invoked::Ended(result)),
                    Ok(OverlappingStart::Ended(Err(error))) | Err(error) => {
                        Err(InvocationFailure::Execution(error))
                    }
                }
            }
            (Err(error @ WorkerExecutorError::InvalidRequest { .. }), _) => {
                Err(InvocationFailure::RejectedBeforeGuest(error))
            }
            (Err(error), _) => Err(InvocationFailure::Execution(error)),
        };
        if !self.store.is_exclusive() {
            return result;
        }
        self.remove_spans(span_ids)
            .map_err(InvocationFailure::Execution)?;
        result
    }

    async fn reject_pre_guest_invocation(
        &mut self,
        function: &str,
        id: &InvocationId,
        error: WorkerExecutorError,
    ) -> CommandOutcome {
        let details = error.to_string();
        let trap = TrapType::from_worker_executor_error::<Ctx>(
            error,
            OplogIndex::INITIAL,
            self.parent.agent_mode(),
        );
        match or_return!(self.store.exclusive(), |error| self
            .invocation_failure_recovery(&error))
        .on_invocation_failure(function, &trap, self.uses_streams.then_some((id, details)))
        .await
        {
            InvocationFailureDecision::Rejected => CommandOutcome::Continue,
            InvocationFailureDecision::Infrastructure(error) => {
                self.invocation_failure_recovery(&error)
            }
            InvocationFailureDecision::Retry(decision) => CommandOutcome::BreakInnerLoop(decision),
        }
    }

    /// The logic handling a successfully finished agent invocation
    ///
    /// Successful here means that the invocation function returned with
    /// `InvokeResult::Succeeded`. As the returned values get further processing,
    /// the whole invocation can still fail during that.
    pub(super) async fn agent_invocation_finished(
        &mut self,
        full_function_name: String,
        idempotency_key: &InvocationId,
        invocation_result: AgentInvocationResult,
        consumed_fuel: u64,
        kind: AgentInvocationKind,
    ) -> CommandOutcome {
        let component_revision = or_return!(self.store.exclusive_ref(), |error| self
            .invocation_failure_recovery(&error))
        .component_revision();
        let mut output = AgentInvocationOutput {
            result: invocation_result,
            consumed_fuel: Some(consumed_fuel),
            invocation_status: None,
            component_revision: Some(component_revision),
            agent_id: None,
            idempotency_key: None,
            oplog_index: None,
            agent_fingerprint: None,
            background_failure: None,
        };
        let recorded = or_return!(self.store.exclusive(), |error| self
            .invocation_failure_recovery(&error))
        .on_agent_invocation_success(
            &full_function_name,
            consumed_fuel,
            &mut output,
            ResultRecordedAt::Settlement,
        )
        .await;
        self.agent_invocation_recorded(full_function_name, idempotency_key, kind, recorded)
            .await
    }

    /// The logic handling a successful agent invocation after its result was recorded, or after
    /// the recording failed with `recorded`.
    pub(super) async fn agent_invocation_recorded(
        &mut self,
        full_function_name: String,
        idempotency_key: &InvocationId,
        kind: AgentInvocationKind,
        recorded: Result<(), WorkerExecutorError>,
    ) -> CommandOutcome {
        match recorded {
            Ok(()) => {
                if self.uses_streams {
                    let parent = self.parent.clone();
                    let idempotency_key = *idempotency_key;
                    let attribution = or_return!(self.store.exclusive_ref(), |error| self
                        .invocation_failure_recovery(&error))
                    .durable_ctx()
                    .attribution
                    .clone();
                    let invocation_key = or_return!(self.store.exclusive_ref(), |error| self
                        .invocation_failure_recovery(&error))
                    .durable_ctx()
                    .invocation_key();
                    // Host stream operations can retain session locks across a pending poll.
                    // Keep driving the Store while protocol-only completion acquires them.
                    let result = self
                        .store
                        .run_protocol(async move {
                            attribution
                                .scoped(
                                    Some(invocation_key),
                                    parent.complete_durable_streaming_session(&idempotency_key),
                                )
                                .await
                        })
                        .await;
                    if let Err(error) = result
                        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))
                        .and_then(|result| result)
                    {
                        tracing::error!(%error, "Failed to complete durable streaming session");
                        // An in-place retry would reopen the oplog at an epoch this executor no
                        // longer holds, so a lost shard gives the agent up instead.
                        if self.parent.retire_if_shard_lost(&error) {
                            or_return!(self.store.exclusive(), |error| self
                                .invocation_failure_recovery(&error))
                            .on_invocation_failure(
                                &full_function_name,
                                &TrapType::Interrupt(InterruptKind::ShardLost),
                                None,
                            )
                            .await;
                            return CommandOutcome::BreakInnerLoop(RetryDecision::None);
                        }
                        self.parent
                            .durable_stream_producer
                            .changed()
                            .notify_waiters();
                        return failed_agent_invocation_outcome(
                            self.parent.agent_mode(),
                            RetryDecision::Immediate,
                            None,
                        );
                    }
                }
                self.parent.reset_infrastructure_recovery_backoff();
                successful_agent_invocation_outcome(
                    self.parent.agent_mode(),
                    or_return!(self.store.exclusive_ref(), |error| self
                        .invocation_failure_recovery(&error))
                    .component_metadata()
                    .is_some_and(|component| component.metadata.is_agent()),
                    kind,
                )
            }
            Err(WorkerExecutorError::Interrupted { kind }) => {
                let decision = match or_return!(self.store.exclusive(), |error| self
                    .invocation_failure_recovery(&error))
                .on_invocation_failure(
                    &full_function_name,
                    &TrapType::Interrupt(kind),
                    self.uses_streams
                        .then_some((idempotency_key, kind.to_string())),
                )
                .await
                {
                    InvocationFailureDecision::Retry(decision) => decision,
                    InvocationFailureDecision::Rejected => RetryDecision::None,
                    InvocationFailureDecision::Infrastructure(error) => {
                        return self.invocation_failure_recovery(&error);
                    }
                };
                // A lost shard writes nothing more: a terminal streaming-session failure would end
                // an invocation the shard's new owner resumes.
                if matches!(kind, InterruptKind::ShardLost) {
                    return CommandOutcome::BreakInnerLoop(RetryDecision::None);
                }
                failed_agent_invocation_outcome(self.parent.agent_mode(), decision, None)
            }
            // Intercepted before the arm below, which would flatten it into an
            // `AgentError::InternalError` and append an `Error` entry to the very oplog that
            // just refused the write.
            Err(WorkerExecutorError::OplogFenced { .. }) => {
                or_return!(self.store.exclusive(), |error| self
                    .invocation_failure_recovery(&error))
                .on_invocation_failure(
                    &full_function_name,
                    &TrapType::Interrupt(InterruptKind::ShardLost),
                    None,
                )
                .await;
                CommandOutcome::BreakInnerLoop(RetryDecision::None)
            }
            // The oplog refused the end of the invocation: the agent recovers, or stops with the
            // error, instead of recording an `Error` entry in the oplog that refused it.
            Err(
                error @ (WorkerExecutorError::RecoveryRequired { .. }
                | WorkerExecutorError::OplogFailed { .. }),
            ) => {
                self.parent.record_recovery_failure(&error).await;
                self.invocation_failure_recovery(&error)
            }
            Err(
                error @ WorkerExecutorError::InvocationFailed {
                    error:
                        AgentError::EphemeralCannotSuspend(_) | AgentError::EphemeralFuelExhausted(_),
                    ..
                },
            ) => {
                self.agent_invocation_failed(&full_function_name, idempotency_key, Err(error))
                    .await
            }
            Err(error) => {
                // A refused commit is the `OplogFenced` arm above; this is the hook's own failure.
                let trap_type = TrapType::Error {
                    error: AgentError::InternalError(error.to_string()),
                    retry_from: OplogIndex::INITIAL,
                    semantic_trap_retry_override: None,
                    provenance: crate::model::FailureProvenance::Host,
                };
                if let InvocationFailureDecision::Infrastructure(error) =
                    or_return!(self.store.exclusive(), |error| self
                        .invocation_failure_recovery(&error))
                    .on_invocation_failure(
                        &full_function_name,
                        &trap_type,
                        self.uses_streams
                            .then_some((idempotency_key, error.to_string())),
                    )
                    .await
                {
                    return self.invocation_failure_recovery(&error);
                }
                failed_agent_invocation_outcome(
                    self.parent.agent_mode(),
                    RetryDecision::None,
                    Some(&error),
                )
            }
        }
    }

    /// What the loop does when the oplog storage did not answer while the failure of an invocation
    /// was recorded: the agent recovers after a delay, and the invocation stays pending.
    pub(super) fn invocation_failure_recovery(
        &self,
        error: &WorkerExecutorError,
    ) -> CommandOutcome {
        infrastructure_failure_outcome(self.parent.retired_for_lost_shard(), error, || {
            self.parent.next_infrastructure_recovery_delay()
        })
    }

    /// The logic handling an agent invocation that did not succeed.
    pub(super) async fn agent_invocation_failed(
        &mut self,
        full_function_name: &str,
        idempotency_key: &InvocationId,
        result: Result<InvokeResult, WorkerExecutorError>,
    ) -> CommandOutcome {
        let mut result = result;
        if !is_fenced_or_recovery_failure(&result)
            && let Ok(Some(error)) = or_return!(self.store.exclusive_ref(), |error| self
                .invocation_failure_recovery(&error))
            .durable_ctx()
            .schema_output_failure()
        {
            result = Err(error);
        }
        if let Ok(InvokeResult::Failed {
            error: error @ (AgentError::DeterministicTrap(_) | AgentError::StackOverflow),
            timed_out: false,
            semantic_trap_retry_override: None,
            ..
        }) = &result
            && or_return!(self.store.exclusive_ref(), |error| self
                .invocation_failure_recovery(&error))
            .durable_ctx()
            .selected_tool_owner_failure()
            .is_none()
            && or_return!(self.store.exclusive_ref(), |error| self
                .invocation_failure_recovery(&error))
            .check_interrupt()
            .is_none()
        {
            or_return!(self.store.exclusive(), |error| self
                .invocation_failure_recovery(&error))
            .durable_ctx_mut()
            .settle_schema_producers(Err(error.to_string("")));
            self.store.dispose();
            or_return!(self.store.exclusive(), |error| self
                .invocation_failure_recovery(&error))
            .durable_ctx_mut()
            .dispose_trapped_guest_resources();
            match or_return!(self.store.exclusive(), |error| self
                .invocation_failure_recovery(&error))
            .durable_ctx_mut()
            .schema_output_drain_monitor()
            {
                Ok(outputs) => {
                    let interrupt = or_return!(self.store.exclusive_ref(), |error| self
                        .invocation_failure_recovery(&error))
                    .durable_ctx()
                    .create_interrupt_signal();
                    if let Err(error) = outputs.drain_interruptibly(interrupt).await {
                        result = Err(error);
                    }
                }
                Err(error) => result = Err(error),
            }
        }
        or_return!(self.store.exclusive_ref(), |error| self
            .invocation_failure_recovery(&error))
        .durable_ctx()
        .begin_stream_runtime_teardown();
        let details = format!("{result:?}");
        let oplog_failure = result.as_ref().err().cloned();
        let owner_failure = or_return!(self.store.exclusive_ref(), |error| self
            .invocation_failure_recovery(&error))
        .durable_ctx()
        .selected_tool_owner_failure()
        .filter(|failure| {
            // An ordinary stop closes admission, but cannot authorize writes after a
            // later fence or turn failed settlement storage into a lifecycle outcome.
            !matches!(
                failure,
                OwnerFailureWinner::Lifecycle(
                    InterruptKind::Interrupt(_)
                        | InterruptKind::Restart
                        | InterruptKind::Suspend(_)
                )
            ) || !is_fenced_or_recovery_failure(&result)
        });
        debug!(
            owner_id = %self.parent.owned_agent_id(),
            owner_failure = ?owner_failure,
            "Classifying failed invocation after tool owner arbitration"
        );
        if let Some(error) = crate::durable_host::selected_recovery_error(
            owner_failure.as_ref(),
            self.parent.agent_mode(),
            &result,
        ) {
            self.parent.record_recovery_failure(error).await;
            return infrastructure_failure_outcome(
                self.parent.retired_for_lost_shard(),
                error,
                || self.parent.next_infrastructure_recovery_delay(),
            );
        }
        let trap_type = match owner_failure {
            Some(OwnerFailureWinner::Trap(trap)) => Some(trap),
            Some(OwnerFailureWinner::Lifecycle(kind)) => Some(TrapType::Interrupt(kind)),
            Some(OwnerFailureWinner::Infrastructure(error)) => {
                Some(TrapType::from_worker_executor_error::<Ctx>(
                    error,
                    OplogIndex::INITIAL,
                    self.parent.agent_mode(),
                ))
            }
            None => match result {
                Ok(invoke_result) => invoke_result.as_trap_type::<Ctx>(),
                Err(error) => Some(TrapType::from_worker_executor_error::<Ctx>(
                    error,
                    OplogIndex::INITIAL,
                    self.parent.agent_mode(),
                )),
            },
        };
        let shard_lost = matches!(
            trap_type,
            Some(TrapType::Interrupt(InterruptKind::ShardLost))
        );
        let (decision, rejection_persisted) = match trap_type {
            Some(trap_type) => match or_return!(self.store.exclusive(), |error| self
                .invocation_failure_recovery(&error))
            .on_invocation_failure(
                full_function_name,
                &trap_type,
                self.uses_streams.then_some((idempotency_key, details)),
            )
            .await
            {
                InvocationFailureDecision::Retry(decision) => (decision, false),
                InvocationFailureDecision::Rejected => (RetryDecision::None, true),
                InvocationFailureDecision::Infrastructure(error) => {
                    return self.invocation_failure_recovery(&error);
                }
            },
            None => (RetryDecision::None, false),
        };
        // A lost shard writes nothing more: a terminal streaming-session failure would end an
        // invocation the shard's new owner resumes.
        if shard_lost {
            return CommandOutcome::BreakInnerLoop(RetryDecision::None);
        }

        // Failure teardown closes this Store's stream runtime. Reconstruct only after the
        // rejection committed, so remaining queued work runs without retrying the rejected key.
        if rejection_persisted
            && self.parent.agent_mode() == AgentMode::Durable
            && !self.parent.retired_for_lost_shard()
        {
            return CommandOutcome::BreakInnerLoop(RetryDecision::Immediate);
        }

        failed_agent_invocation_outcome(self.parent.agent_mode(), decision, oplog_failure.as_ref())
    }
}

impl<Ctx: WorkerCtx> Invocation<'_, Ctx> {
    /// Extends the invocation context with a new span containing information about the invocation
    pub(super) fn extend_invocation_context(
        invocation_context: &mut InvocationContextStack,
        invocation_id: &OwnedInvocationId,
        invocation: &AgentInvocation,
        agent_id: &AgentId,
        parsed_agent_id: &Option<ParsedAgentKey>,
    ) {
        let invocation_span = invocation_context.spans.first().start_span(None);
        invocation_span.set_attribute(
            "name".to_string(),
            AttributeValue::String("invoke-exported-function".to_string()),
        );
        invocation_span.set_attribute(
            "idempotency_key".to_string(),
            AttributeValue::String(invocation_id.id().to_string()),
        );
        for (key, value) in invocation_reference(invocation_id) {
            invocation_span.set_attribute(key.to_string(), AttributeValue::String(value));
        }
        invocation_span.set_attribute(
            "function_name".to_string(),
            AttributeValue::String(invocation.display_name()),
        );
        invocation_span.set_attribute(
            "invocation_kind".to_string(),
            AttributeValue::String(format!("{:?}", invocation.kind())),
        );
        invocation_span.set_attribute(
            "agent_id".to_string(),
            AttributeValue::String(agent_id.to_string()),
        );
        if let Some(parsed_agent_id) = parsed_agent_id {
            invocation_span.set_attribute(
                "agent_type".to_string(),
                AttributeValue::String(parsed_agent_id.agent_type.to_string()),
            );
            invocation_span.set_attribute(
                "agent_parameters".to_string(),
                AttributeValue::String(
                    format_structural_typed(&parsed_agent_id.parameters)
                        .unwrap_or_else(|err| format!("Cannot render: {}", err)),
                ),
            )
        }
        invocation_context.push(invocation_span);
    }
}

/// The attributes that lead from a span of the invocation to `golem invocation`: the invocation's
/// public ID and the reference of its target, the agent or the tool of a standalone tool
/// invocation.
fn invocation_reference(invocation_id: &OwnedInvocationId) -> [(&'static str, String); 2] {
    let target = match invocation_id.owner() {
        InvocationOwner::Agent(agent_id) => ("golem.agent.id", agent_id.to_string()),
        InvocationOwner::Tool(tool_name) => ("golem.tool.name", tool_name.to_string()),
    };
    [("golem.invocation.id", invocation_id.to_string()), target]
}

/// The executor's tracing span of an invocation.
pub(super) fn invocation_span(
    invocation_id: &OwnedInvocationId,
    agent_id: &AgentId,
    agent_type: String,
    function: &str,
) -> tracing::Span {
    let span = span!(
        Level::INFO,
        "invocation",
        %agent_id,
        agent_type,
        idempotency_key = %invocation_id.id(),
        function,
        golem.invocation.id = tracing::field::Empty,
        golem.agent.id = tracing::field::Empty,
        golem.tool.name = tracing::field::Empty,
    );
    for (key, value) in invocation_reference(invocation_id) {
        span.record(key, value);
    }
    span
}

pub(super) fn should_terminally_interrupt_ephemeral(
    agent_mode: AgentMode,
    decision: Option<&RetryDecision>,
) -> bool {
    match decision {
        Some(
            RetryDecision::Immediate | RetryDecision::Delayed(_) | RetryDecision::ReacquirePermits,
        ) => agent_mode == AgentMode::Ephemeral,
        None | Some(RetryDecision::None | RetryDecision::TryStop(_)) => false,
    }
}

pub(super) fn successful_agent_invocation_outcome(
    agent_mode: AgentMode,
    is_agent_component: bool,
    kind: AgentInvocationKind,
) -> CommandOutcome {
    if should_cleanup_terminal_ephemeral_invocation(agent_mode, is_agent_component, kind) {
        CommandOutcome::BreakInnerLoopAndArchiveEphemeralOplog(RetryDecision::None, None)
    } else {
        CommandOutcome::Continue
    }
}

/// What the loop does after an invocation that did not succeed. A terminal ephemeral failure
/// archives the oplog; when the oplog of the agent failed (`oplog_failure`), the waiters get that
/// error with its cause.
pub(super) fn failed_agent_invocation_outcome(
    agent_mode: AgentMode,
    decision: RetryDecision,
    oplog_failure: Option<&WorkerExecutorError>,
) -> CommandOutcome {
    if agent_mode == AgentMode::Ephemeral && decision == RetryDecision::None {
        CommandOutcome::BreakInnerLoopAndArchiveEphemeralOplog(
            decision,
            oplog_failure
                .filter(|error| matches!(error, WorkerExecutorError::OplogFailed { .. }))
                .cloned(),
        )
    } else {
        CommandOutcome::BreakInnerLoop(decision)
    }
}

/// What the loop does after an infrastructure failure of an invocation. A lost shard stops the
/// agent: its waiters are sent to the new owner. An oplog that failed for good stops the agent too,
/// because a reconstruction would fail again, and the stop gives the waiters that error, with its
/// cause. Any other failure reconstructs the agent after `delay`.
pub(super) fn infrastructure_failure_outcome(
    retired_for_lost_shard: bool,
    error: &WorkerExecutorError,
    delay: impl FnOnce() -> Duration,
) -> CommandOutcome {
    if retired_for_lost_shard {
        CommandOutcome::BreakInnerLoop(RetryDecision::None)
    } else if matches!(error, WorkerExecutorError::OplogFailed { .. }) {
        CommandOutcome::BreakOuterLoop(Some(error.clone()))
    } else {
        CommandOutcome::BreakInnerLoopForRecovery {
            decision: RetryDecision::Delayed(delay()),
            error: error.clone(),
        }
    }
}

pub(super) fn is_recovery_required_error(error: &WorkerExecutorError) -> bool {
    match error {
        WorkerExecutorError::RecoveryRequired { .. } => true,
        WorkerExecutorError::FailedToResumeAgent { reason, .. } => {
            is_recovery_required_error(reason)
        }
        _ => false,
    }
}

pub(super) fn should_cleanup_terminal_ephemeral_invocation(
    agent_mode: AgentMode,
    is_agent_component: bool,
    kind: AgentInvocationKind,
) -> bool {
    agent_mode == AgentMode::Ephemeral
        && !(is_agent_component && kind == AgentInvocationKind::AgentInitialization)
}

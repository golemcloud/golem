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
use crate::durable_host::replay_state::InvocationOverlap;
use crate::worker::RecoveredInvocation;
use crate::worker::instance::PrimaryRuntime;
use crate::worker::invocation::{
    BusyStop, GuestCallSettlementError, InFlightInvocation, LoweredInvocation, ReturnRecorded,
    Stepped, Waited, invoke_primary_observed, record_invocation_outcome, record_result_at_return,
    run_busy_period, unconsumed_head,
};
use golem_common::model::agent::AgentInvocationKind;
use std::future::Future;
use std::pin::Pin;
use wasmtime::StoreContextMut;

/// Records a replayed result at the export's return: it consumes the recorded terminal, or at
/// the replay tail records the result live.
struct ReplayRecorder {
    uses_streams: bool,
    outcome: Option<ReturnRecorded>,
}

impl ReplayRecorder {
    /// Takes the failure to record the result, such as a result that differs from the recorded
    /// one.
    fn take_failure(&mut self) -> Option<WorkerExecutorError> {
        match self.outcome.take() {
            Some(
                ReturnRecorded::Succeeded(Err(error))
                | ReturnRecorded::MethodFailed(Err(
                    crate::worker::MethodFailureSettlementError::Invocation(error)
                    | crate::worker::MethodFailureSettlementError::Recovery(error),
                )),
            ) => Some(error),
            recorded => {
                self.outcome = recorded;
                None
            }
        }
    }
}

impl<Ctx: WorkerCtx> ReturnRecorder<Ctx> for ReplayRecorder {
    fn uses_streams(&self) -> bool {
        self.uses_streams
    }

    fn record<'a>(
        &'a mut self,
        store: &'a mut StoreContextMut<'_, Ctx>,
        display_name: &'a str,
        result: InvokeResult,
    ) -> Pin<Box<dyn Future<Output = (InvokeResult, bool)> + Send + 'a>> {
        Box::pin(async move {
            let (result, recorded) =
                record_result_at_return(store, display_name, result, self.uses_streams).await;
            let ok = recorded.as_ref().is_some_and(ReturnRecorded::is_recorded);
            self.outcome = recorded;
            (result, ok)
        })
    }
}

/// A replayed invocation that began, with what replay needs at its end.
struct BegunReplay<Ctx: WorkerCtx> {
    oplog_index: OplogIndex,
    idempotency_key: golem_common::model::InvocationId,
    full_function_name: String,
    kind: AgentInvocationKind,
    worker: Arc<Worker<Ctx>>,
    uses_streams: bool,
    recorded_local_failure: Option<OplogIndex>,
    /// The spans of its invocation context, which replay removes at its end.
    span_ids: Vec<SpanId>,
    recorder: ReplayRecorder,
    span: tracing::Span,
}

/// A replayed invocation in flight in the busy period of the agent.
struct ReplayInFlight<Ctx: WorkerCtx> {
    in_flight: InFlightInvocation,
    replay: BegunReplay<Ctx>,
    /// Whether the agent was live when the invocation began, for the invocation metrics.
    live_at_start: bool,
}

impl<Ctx: WorkerCtx> ReplayInFlight<Ctx> {
    /// The invocation, for the invocation loop to continue as a live invocation.
    fn into_recovered(self) -> RecoveredInvocation {
        let Self {
            in_flight,
            mut replay,
            ..
        } = self;
        RecoveredInvocation::new(
            in_flight,
            replay.full_function_name,
            replay.idempotency_key,
            replay.kind,
            replay.uses_streams,
            replay.recorder.outcome.take(),
            replay.span_ids,
            replay.span,
        )
    }
}

/// What replay does next in one turn of its loop.
enum ReplayNext {
    /// Begins the invocation of the consumed `AgentInvocationStarted`.
    Begin(Box<replay_state::AgentInvocationStartedEntry>),
    /// Takes the step of the invocation of the busy period at this index.
    Step(usize, Result<Waited, GuestCallSettlementError>),
}

/// How replay goes on after a replayed invocation ended.
enum ReplayedOutcome {
    /// It replays the next invocation.
    Next,
    /// It ends with this result.
    Stop(Result<Option<RetryDecision>, WorkerExecutorError>),
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    async fn try_load_primary_snapshot(store: &mut PrimaryRuntime<Ctx>) -> SnapshotRecoveryResult {
        match store {
            PrimaryRuntime::Wasm { instance, store } => {
                Self::try_load_snapshot(store, instance).await
            }
            PrimaryRuntime::Host(_) => SnapshotRecoveryResult::NotAttempted,
        }
    }

    async fn finalize_primary_snapshot_update(
        store: &mut PrimaryRuntime<Ctx>,
    ) -> Result<Option<RetryDecision>, WorkerExecutorError> {
        match store {
            PrimaryRuntime::Wasm { instance, store } => {
                Self::finalize_pending_snapshot_update(instance, store).await
            }
            PrimaryRuntime::Host(_) => Err(WorkerExecutorError::runtime(
                "native primary cannot load snapshots",
            )),
        }
    }

    async fn perform_primary_start_action(
        store: &mut PrimaryRuntime<Ctx>,
        action: start_outcome::StartAction,
    ) -> Result<Option<RetryDecision>, WorkerExecutorError> {
        match store {
            PrimaryRuntime::Wasm { store, .. } => Self::perform_start_action(store, action).await,
            PrimaryRuntime::Host(_) => Err(WorkerExecutorError::runtime(
                "native primary cannot apply component updates",
            )),
        }
    }

    fn primary_rejects_diverged_record(
        store: &mut PrimaryRuntime<Ctx>,
        error: &WorkerExecutorError,
    ) -> bool {
        match store {
            PrimaryRuntime::Wasm { store, .. } => Self::rejects_diverged_record(store, error),
            PrimaryRuntime::Host(_) => false,
        }
    }

    fn abandon_primary_snapshot(
        store: &mut PrimaryRuntime<Ctx>,
        error: &impl std::fmt::Display,
        emit: bool,
    ) -> RetryDecision {
        match store {
            PrimaryRuntime::Wasm { store, .. } => {
                Self::abandon_diverged_automatic_snapshot(store, error, emit)
            }
            PrimaryRuntime::Host(_) => RetryDecision::None,
        }
    }

    pub async fn on_primary_method_failure(
        store: &mut PrimaryRuntime<Ctx>,
        name: &str,
        error: golem_common::model::oplog::AgentError,
        streams: bool,
        recorded: ResultRecordedAt,
    ) -> Result<(), crate::worker::MethodFailureSettlementError> {
        match store {
            PrimaryRuntime::Wasm { store, .. } => {
                Self::on_agent_method_failure(store, name, error, streams, recorded).await
            }
            PrimaryRuntime::Host(_) => {
                Err(crate::worker::MethodFailureSettlementError::Invocation(
                    WorkerExecutorError::runtime(
                        "native primary cannot return an agent method failure",
                    ),
                ))
            }
        }
    }

    /// Replays the recorded invocations of the start. A failure says
    /// whether the replay after an application snapshot diverged from the oplog with a typed
    /// divergence while the start still replayed it.
    ///
    /// While the cursor replays in the overlapping mode, the invocations that record their
    /// result at the export's return replay in the busy period of the agent: replay starts each
    /// at its recorded `AgentInvocationStarted` and leaves its export running, and one run of
    /// the event loop drives every invocation in flight until one of them reaches its next
    /// phase, or the next recorded `AgentInvocationStarted` is at the cursor's head
    /// ([`run_busy_period`]). The entries between belong to the work that consumes them.
    pub(in crate::durable_host) async fn replay(
        store: &mut PrimaryRuntime<Ctx>,
        refresh_replay_target: bool,
    ) -> Result<PreparedInstance, ReplayFailure> {
        let mut diverged = false;
        let mut provenance = None;
        let result = async {
            let mut number_of_replayed_functions = 0;

            // A published cursor has already consumed its historical prefix. Snapshot loading
            // can append a memory baseline after publication; that live hint must not reopen
            // replay.
            if refresh_replay_target
                && !store
                    .as_context_mut()
                    .exclusive_ref()?
                    .durable_ctx()
                    .is_live()
            {
                let worker = store
                    .as_context_mut()
                    .exclusive_ref()?
                    .durable_ctx()
                    .public_state
                    .worker();
                // Repaired status covers committed history, not buffered appends. Publish the
                // snapshot-assisted update's full prefix before sampling both target and index.
                worker
                    .commit_oplog_and_update_state(CommitLevel::Always)
                    .await?;
                let status = worker.get_repaired_status().await?;
                let new_target = status.oplog_idx;
                store
                    .as_context_mut()
                    .exclusive_ref()?
                    .durable_ctx()
                    .state
                    .replay_state
                    .install_entity_replay_progress(&status, new_target)
                    .await?;

                store
                    .as_context_mut()
                    .exclusive_ref()?
                    .durable_ctx()
                    .state
                    .replay_state
                    .set_replay_target(new_target)
                    .await?;
            }

            let agent_mode = store.as_context_mut().exclusive_ref()?.agent_mode();
            let replay_state = store
                .as_context_mut()
                .exclusive_ref()?
                .durable_ctx()
                .state
                .replay_state
                .clone();
            let mut busy: Vec<ReplayInFlight<Ctx>> = Vec::new();

            let resume_result = loop {
                let cont = {
                    let context = store.as_context_mut();
                    let durable_ctx = context.exclusive_ref()?.durable_ctx();
                    durable_ctx.state.is_replay()
                        && should_replay_invocation(
                            agent_mode,
                            durable_ctx.owner_context(),
                            number_of_replayed_functions,
                        )
                };
                // On a durable agent, replay hands the invocations still in flight at the replay
                // tail over to the invocation loop, once no filesystem call holds a lease.
                let filesystem = store
                    .as_context_mut()
                    .exclusive_ref()?
                    .durable_ctx()
                    .filesystem_generation_handle();
                let hands_over = !cont
                    && !busy.is_empty()
                    && agent_mode == AgentMode::Durable
                    && store
                        .as_context_mut()
                        .exclusive_ref()?
                        .durable_ctx()
                        .is_live();
                if (!cont && busy.is_empty()) || (hands_over && !filesystem.has_calls()) {
                    store
                        .as_context_mut()
                        .exclusive()?
                        .durable_ctx_mut()
                        .process_pending_replay_events()
                        .await?;
                    // The live loop must not find that a replayed result differs from its
                    // record: then the snapshot that replay started from can no longer be
                    // rejected.
                    if let Some(error) = Self::diverged_result(store, &busy).await? {
                        break Err(error);
                    }
                    break Ok(PreparedInstance::Ready(
                        busy.drain(..).map(ReplayInFlight::into_recovered).collect(),
                    ));
                }

                let overlapping =
                    replay_state.invocation_overlap().await == InvocationOverlap::Overlapping;
                let next = if busy.is_empty() && !overlapping {
                    match replay_state
                        .get_oplog_entry_agent_invocation_started()
                        .await
                    {
                        Err(error) => break Err(error),
                        Ok(None) => {
                            store
                                .as_context_mut()
                                .exclusive()?
                                .durable_ctx_mut()
                                .switch_to_live()
                                .await?;
                            break Ok(PreparedInstance::Ready(Vec::new()));
                        }
                        Ok(Some(entry)) => ReplayNext::Begin(Box::new(entry)),
                    }
                } else {
                    let wake: Pin<
                        Box<dyn Future<Output = Result<bool, WorkerExecutorError>> + Send>,
                    > = if cont {
                        let replay_state = replay_state.clone();
                        // With other invocations in flight, the next one starts at the first
                        // guest block after its `AgentInvocationStarted` reached the head, as
                        // the live start waited for one before recording it.
                        let runtime = store
                            .as_context_mut()
                            .exclusive_ref()?
                            .durable_ctx()
                            .runtime_suspension
                            .clone();
                        let gate = runtime.clone().filter(|_| !busy.is_empty());
                        // With no invocation in flight, only work that settled invocations left
                        // can consume the entries before the next start. An application snapshot
                        // can miss that work.
                        let unconsumed = if busy.is_empty() {
                            Some(unconsumed_head(
                                store.as_context_mut().exclusive_ref()?.durable_ctx(),
                            ))
                        } else {
                            None
                        };
                        Box::pin(async move {
                            let at_head = {
                                let outside =
                                    runtime.as_ref().map(|runtime| runtime.root_waits_outside());
                                let started_at_head = replay_state
                                    .wait_for_agent_invocation_started_at_head(|| {
                                        outside.as_ref().map(|outside| outside.parked())
                                    });
                                match unconsumed {
                                    Some(unconsumed) => tokio::select! {
                                        biased;
                                        at_head = started_at_head => at_head?,
                                        divergence = unconsumed => return Err(divergence),
                                    },
                                    None => started_at_head.await?,
                                }
                            };
                            if at_head && let Some(runtime) = gate {
                                runtime.next_guest_block().await;
                            }
                            Ok(at_head)
                        })
                    } else if hands_over {
                        let drained = filesystem.calls_drained();
                        Box::pin(async move {
                            drained.await;
                            Ok(false)
                        })
                    } else {
                        Box::pin(std::future::pending())
                    };
                    let mut in_flight = busy
                        .iter_mut()
                        .map(|invocation| &mut invocation.in_flight)
                        .collect::<Vec<_>>();
                    let stop = match store {
                        PrimaryRuntime::Wasm { store, .. } => {
                            run_busy_period(&mut store.as_context_mut(), &mut in_flight, wake).await
                        }
                        PrimaryRuntime::Host(_) => {
                            break Err(WorkerExecutorError::runtime(
                                "native primary cannot replay a guest busy period",
                            ));
                        }
                    };
                    match stop {
                        Ok(BusyStop::Woken(Ok(true))) => {
                            match replay_state
                                .get_oplog_entry_agent_invocation_started()
                                .await
                            {
                                Ok(Some(entry)) => ReplayNext::Begin(Box::new(entry)),
                                Ok(None) => continue,
                                Err(error) => break Err(error),
                            }
                        }
                        Ok(BusyStop::Woken(Ok(false))) => {
                            if !store
                                .as_context_mut()
                                .exclusive_ref()?
                                .durable_ctx()
                                .is_live()
                            {
                                store
                                    .as_context_mut()
                                    .exclusive()?
                                    .durable_ctx_mut()
                                    .switch_to_live()
                                    .await?;
                            }
                            if busy.is_empty() {
                                break Ok(PreparedInstance::Ready(Vec::new()));
                            }
                            continue;
                        }
                        Ok(BusyStop::Woken(Err(error))) => break Err(error),
                        Ok(BusyStop::Waited(index, waited)) => ReplayNext::Step(index, Ok(waited)),
                        Ok(BusyStop::Drained(index)) => {
                            ReplayNext::Step(index, Ok(Waited::Drained))
                        }
                        // A failed run stops the invocation whose code trapped, as live.
                        Err(error) if !busy.is_empty() => {
                            let index = store
                                .as_context_mut()
                                .exclusive_ref()?
                                .durable_ctx()
                                .attribution
                                .trapped_among(busy.iter().map(|invocation| {
                                    InvocationKey::Invocation(invocation.replay.idempotency_key)
                                }));
                            ReplayNext::Step(index, Err(error))
                        }
                        Err(GuestCallSettlementError::Infrastructure(error)) => break Err(error),
                        Err(
                            GuestCallSettlementError::Trap(error)
                            | GuestCallSettlementError::Interrupted(error),
                        ) => break Err(WorkerExecutorError::runtime(format!("{error:#}"))),
                    }
                };

                let (replay, result) = match next {
                    ReplayNext::Step(index, waited) => {
                        let ReplayInFlight {
                            in_flight,
                            mut replay,
                            live_at_start,
                        } = busy.remove(index);
                        let span = replay.span.clone();
                        let stepped = match store {
                            PrimaryRuntime::Wasm { store, .. } => {
                                in_flight
                                    .step(&mut store.as_context_mut(), waited, &mut replay.recorder)
                                    .instrument(span)
                                    .await
                            }
                            PrimaryRuntime::Host(_) => {
                                break Err(WorkerExecutorError::runtime(
                                    "native primary cannot step a guest invocation",
                                ));
                            }
                        };
                        match stepped {
                            Stepped::Waiting(in_flight) => {
                                // The read of the recorded result can bring the cursor to the
                                // replay tail, where replay hands over what is in flight. A
                                // result that diverged from the record must fail the replay
                                // before that.
                                if let Some(error) = replay.recorder.take_failure() {
                                    break Err(error);
                                }
                                busy.insert(
                                    index,
                                    ReplayInFlight {
                                        in_flight,
                                        replay,
                                        live_at_start,
                                    },
                                );
                                continue;
                            }
                            Stepped::Ended(result) => {
                                record_invocation_outcome(live_at_start, &result);
                                (replay, result)
                            }
                        }
                    }
                    ReplayNext::Begin(entry) => {
                        let (mut replay, lowered) = match Self::begin_replayed_invocation(
                            store,
                            *entry,
                            agent_mode,
                            !busy.is_empty(),
                        )
                        .await
                        {
                            Ok(begun) => begun,
                            Err(error) => break Err(error),
                        };
                        let span = replay.span.clone();
                        let live_at_start = store
                            .as_context_mut()
                            .exclusive_ref()?
                            .durable_ctx()
                            .is_live();
                        let stream_session = replay.uses_streams.then_some(replay.idempotency_key);
                        // The read of the start can consume a `SuccessfulUpdate` that changes
                        // the mode, so the invocation runs in the mode after its start.
                        let overlapping = replay_state.invocation_overlap().await
                            == InvocationOverlap::Overlapping;
                        if overlapping && lowered.runs_in_busy_period(stream_session.as_ref()) {
                            let stepped = match store {
                                PrimaryRuntime::Wasm { instance, store } => {
                                    InFlightInvocation::start_replayed(
                                        lowered,
                                        &mut store.as_context_mut(),
                                        instance,
                                        replay.uses_streams,
                                    )
                                    .instrument(span)
                                    .await
                                }
                                PrimaryRuntime::Host(_) => {
                                    break Err(WorkerExecutorError::runtime(
                                        "native primary cannot start a guest invocation",
                                    ));
                                }
                            };
                            match stepped {
                                Stepped::Waiting(in_flight) => {
                                    busy.push(ReplayInFlight {
                                        in_flight,
                                        replay,
                                        live_at_start,
                                    });
                                    continue;
                                }
                                Stepped::Ended(result) => {
                                    record_invocation_outcome(live_at_start, &result);
                                    (replay, result)
                                }
                            }
                        } else {
                            let result = invoke_primary_observed(
                                lowered,
                                store,
                                stream_session.as_ref(),
                                Some(&mut replay.recorder),
                            )
                            .instrument(span)
                            .await;
                            if !store.is_exclusive() {
                                let failure = store.deferred_failure_mut().ok_or_else(|| {
                                    WorkerExecutorError::runtime(
                                        "shared primary has no invocation settlement",
                                    )
                                })?;
                                failure.mark_startup();
                                return Ok(PreparedInstance::Retry(RetryDecision::None));
                            }
                            (replay, result)
                        }
                    }
                };
                match Self::replayed_invocation_outcome(
                    store,
                    replay,
                    result,
                    &mut diverged,
                    &mut provenance,
                )
                .await
                {
                    ReplayedOutcome::Next => number_of_replayed_functions += 1,
                    ReplayedOutcome::Stop(result) => {
                        break result.map(PreparedInstance::from_decision);
                    }
                }
            };

            record_number_of_replayed_functions(number_of_replayed_functions);

            if matches!(resume_result, Ok(PreparedInstance::Ready(_))) {
                tool::durability::finish_producer_disposals(
                    store.as_context_mut().exclusive()?.durable_ctx_mut(),
                )
                .await?;
                store
                    .as_context_mut()
                    .exclusive()?
                    .durable_ctx_mut()
                    .state
                    .snapshot_replay_purpose = SnapshotReplayPurpose::None;
            }

            resume_result
        }
        .await;
        if !store.is_exclusive() {
            return result.map_err(|error| ReplayFailure {
                error,
                diverged,
                provenance,
            });
        }
        // The Store keeps running the invocations that replay hands over.
        if !matches!(&result, Ok(PreparedInstance::Ready(recovered)) if !recovered.is_empty()) {
            store.with_data(|ctx| ctx.set_suspended());
        }
        // Result validation can consume the final recorded entry before detecting a mismatch.
        // Its typed replay error identifies divergence, also when the cursor is live by then.
        if let Err(error @ WorkerExecutorError::UnexpectedOplogEntry { .. }) = &result
            && Self::primary_rejects_diverged_record(store, error)
        {
            return Ok(PreparedInstance::Retry(Self::abandon_primary_snapshot(
                store, error, true,
            )));
        }
        result.map_err(|error| ReplayFailure {
            error: Self::with_replay_start(store, error),
            diverged,
            provenance,
        })
    }

    /// Begins the replayed invocation of the consumed `AgentInvocationStarted` `entry`: checks
    /// the entry, installs the invocation's scope card, lowers the invocation, opens its replay
    /// anchor when it records its result at the export's return, and sets its idempotency key,
    /// context and start index. `others_in_flight` says whether other invocations of the busy
    /// period are in flight; their entries keep their own scope card and anchor.
    async fn begin_replayed_invocation(
        store: &mut PrimaryRuntime<Ctx>,
        entry: replay_state::AgentInvocationStartedEntry,
        agent_mode: AgentMode,
        others_in_flight: bool,
    ) -> Result<(BegunReplay<Ctx>, LoweredInvocation), WorkerExecutorError> {
        let replay_state::AgentInvocationStartedEntry {
            oplog_index,
            idempotency_key,
            invocation_payload,
            invocation_context,
            wallet_pin,
            ancestors,
        } = entry;
        let agent_invocation = AgentInvocation::from_parts(
            idempotency_key,
            invocation_payload,
            invocation_context.clone(),
            ancestors,
        );
        let kind = agent_invocation.kind();
        if agent_mode == AgentMode::Ephemeral
            && !matches!(
                agent_invocation,
                AgentInvocation::AgentInitialization { .. }
            )
        {
            return Err(WorkerExecutorError::unexpected_oplog_entry(
                oplog_index,
                format!("{:?}", agent_invocation.kind()),
                "AgentInitialization for ephemeral initialization replay",
            ));
        }
        let recorded_scope_card_id = wallet_pin.scope_card_id;
        let payload_scope_card_id = agent_invocation.scope_card().map(|card| card.scope_card_id);
        if payload_scope_card_id != recorded_scope_card_id {
            return Err(WorkerExecutorError::unexpected_oplog_entry(
                oplog_index,
                "matching invocation scope-card payload and wallet pin",
                format!(
                    "payload scope-card ID {payload_scope_card_id:?}, recorded scope-card ID {recorded_scope_card_id:?}"
                ),
            ));
        }

        if others_in_flight {
            store
                .as_context_mut()
                .exclusive()?
                .durable_ctx_mut()
                .focus_agent_level();
        }
        store
            .as_context_mut()
            .exclusive()?
            .durable_ctx_mut()
            .recover_invocation_authority(&agent_invocation);

        let preparation = async {
            store
                .as_context_mut()
                .exclusive()?
                .durable_ctx_mut()
                .process_pending_replay_events()
                .await?;

            let component_metadata = store
                .as_context_mut()
                .exclusive_ref()?
                .component_metadata()
                .map(|component| component.metadata.clone());
            let worker = store
                .as_context_mut()
                .exclusive_ref()?
                .get_public_state()
                .worker();
            let agent_id = store.as_context_mut().exclusive_ref()?.parsed_agent_id();
            let uses_streams = invocation_uses_streams(
                &agent_invocation,
                component_metadata.as_ref(),
                agent_id.as_ref(),
            ) || worker
                .prepared_stream_session(&idempotency_key)
                .await?
                .is_some();
            let execution_input = worker
                .rehydrate_durable_streaming_input(&agent_invocation)
                .await?;
            let lowered = lower_invocation(
                agent_invocation,
                component_metadata.as_ref(),
                store
                    .as_context_mut()
                    .exclusive_ref()?
                    .durable_ctx()
                    .owner_context(),
                execution_input,
            )?;
            Ok::<_, WorkerExecutorError>((worker, uses_streams, lowered))
        }
        .await;
        let (worker, uses_streams, lowered) = match preparation {
            Ok(preparation) => preparation,
            Err(error) => {
                store
                    .as_context_mut()
                    .exclusive()?
                    .durable_ctx_mut()
                    .clear_invocation_scope_card()
                    .await;
                return Err(error);
            }
        };
        let full_function_name = lowered.display_name.clone();
        let records_at_return = lowered.records_result_at_return();
        if records_at_return
            && let Err(error) = store
                .as_context_mut()
                .exclusive()?
                .durable_ctx_mut()
                .open_invocation_anchor(oplog_index, idempotency_key)
                .await
        {
            store
                .as_context_mut()
                .exclusive()?
                .durable_ctx_mut()
                .clear_invocation_scope_card()
                .await;
            return Err(error);
        }

        debug!(
            function = %full_function_name,
            oplog_index = %oplog_index,
            replay_target = %store
                .as_context_mut()
                .exclusive_ref()?
                .durable_ctx()
                .state
                .replay_state
                .replay_target(),
            "Replaying function"
        );
        let span = span!(
            Level::INFO,
            "replaying",
            function = full_function_name.as_str()
        );
        store
            .as_context_mut()
            .exclusive()?
            .set_current_idempotency_key(idempotency_key)
            .await;

        let (local_span_ids, inherited_span_ids) = invocation_context.span_ids();
        store
            .as_context_mut()
            .exclusive()?
            .set_current_invocation_context(invocation_context)
            .await?;
        store
            .as_context_mut()
            .exclusive()?
            .durable_ctx_mut()
            .state
            .set_loop_invocation_start_index(oplog_index);
        // An invocation retained only through its start has no recorded body. Publish live
        // before pure guest code or logging runs, without waiting for a durable host call to
        // observe the exhausted replay cursor.
        if store
            .as_context_mut()
            .exclusive_ref()?
            .durable_ctx()
            .state
            .replay_state
            .at_replay_tail()
            && let Err(error) = store
                .as_context_mut()
                .exclusive()?
                .durable_ctx_mut()
                .switch_to_live()
                .await
        {
            store
                .as_context_mut()
                .exclusive()?
                .durable_ctx_mut()
                .clear_invocation_scope_card()
                .await;
            return Err(error);
        }
        let recorded_local_failure = store
            .as_context_mut()
            .exclusive_ref()?
            .durable_ctx()
            .state
            .replay_state
            .recorded_local_failure_of_invocation(oplog_index);
        Ok((
            BegunReplay {
                oplog_index,
                idempotency_key,
                full_function_name,
                kind,
                worker,
                uses_streams,
                recorded_local_failure,
                span_ids: local_span_ids
                    .into_iter()
                    .chain(inherited_span_ids)
                    .collect(),
                recorder: ReplayRecorder {
                    uses_streams,
                    outcome: None,
                },
                span,
            },
            lowered,
        ))
    }

    /// The divergence of an invocation in `busy` whose result differs from the recorded terminal
    /// that replay consumed for it.
    async fn diverged_result(
        store: &mut PrimaryRuntime<Ctx>,
        busy: &[ReplayInFlight<Ctx>],
    ) -> Result<Option<WorkerExecutorError>, WorkerExecutorError> {
        for ReplayInFlight {
            in_flight, replay, ..
        } in busy
        {
            let Some(result) = in_flight.result_at_idle() else {
                continue;
            };
            let context = store.as_context_mut();
            let mut ctx = context.exclusive()?;
            let durable_ctx = ctx.durable_ctx_mut();
            durable_ctx.focus_invocation(InvocationKey::Invocation(replay.idempotency_key));
            if let Err(error) = durable_ctx
                .check_replayed_invocation_terminal(&replay.full_function_name, result)
                .await
            {
                return Ok(Some(error));
            }
        }
        Ok(None)
    }

    /// Handles the end of the replayed invocation `replay` with `invoke_result`: settles a
    /// result that was not recorded at the export's return, and decides what a failure means
    /// for the replay.
    async fn replayed_invocation_outcome(
        store: &mut PrimaryRuntime<Ctx>,
        mut replay: BegunReplay<Ctx>,
        invoke_result: Result<InvokeResult, WorkerExecutorError>,
        diverged: &mut bool,
        provenance: &mut Option<FailureProvenance>,
    ) -> ReplayedOutcome {
        // Invocation-owned spans are closed by AgentInvocationFinished in the oplog processor;
        // removing their resident context records no transition.
        for span_id in &replay.span_ids {
            if let Err(error) = or_return!(store.as_context_mut().exclusive(), |error| {
                ReplayedOutcome::Stop(Err(error))
            })
            .remove_span(span_id)
            {
                return ReplayedOutcome::Stop(Err(error));
            }
        }
        if let Some(error) = replay.recorder.take_failure() {
            return ReplayedOutcome::Stop(Err(error));
        }
        let recorded = replay.recorder.outcome.take();
        let BegunReplay {
            oplog_index,
            idempotency_key,
            full_function_name,
            worker,
            uses_streams,
            recorded_local_failure,
            ..
        } = &replay;
        let (oplog_index, idempotency_key, uses_streams) =
            (*oplog_index, *idempotency_key, *uses_streams);

        let recorded_success = match recorded {
            Some(ReturnRecorded::Succeeded(Ok(())))
                if matches!(invoke_result, Ok(InvokeResult::Succeeded { .. })) =>
            {
                Some(true)
            }
            Some(ReturnRecorded::MethodFailed(Ok(())))
                if matches!(invoke_result, Ok(InvokeResult::MethodFailed { .. })) =>
            {
                Some(false)
            }
            // The result was recorded at the export's return and the drain of the background
            // work failed: the failure is handled below.
            Some(_) => None,
            None => None,
        };
        match invoke_result {
            Ok(InvokeResult::MethodFailed { .. }) if recorded_success == Some(false) => {
                ReplayedOutcome::Next
            }
            Ok(InvokeResult::Succeeded {
                result: invocation_result,
                consumed_fuel,
            }) => {
                let component_revision =
                    or_return!(store.as_context_mut().exclusive_ref(), |error| {
                        ReplayedOutcome::Stop(Err(error))
                    })
                    .component_revision();
                let mut output = AgentInvocationOutput {
                    result: *invocation_result,
                    consumed_fuel: Some(consumed_fuel),
                    invocation_status: None,
                    component_revision: Some(component_revision),
                    agent_id: None,
                    idempotency_key: None,
                    oplog_index: None,
                    agent_fingerprint: None,
                    background_failure: None,
                };
                if recorded_success != Some(true)
                    && let Err(err) = or_return!(store.as_context_mut().exclusive(), |error| {
                        ReplayedOutcome::Stop(Err(error))
                    })
                    .on_agent_invocation_success(
                        full_function_name,
                        consumed_fuel,
                        &mut output,
                        ResultRecordedAt::Settlement,
                    )
                    .await
                {
                    return ReplayedOutcome::Stop(Err(err));
                }
                // An invocation that was interrupted by a crash reaches its end here, in live
                // mode, instead of in the invocation loop, so its durable Stream Session must be
                // finished here as well; otherwise resumed session clients never observe
                // completion.
                if uses_streams
                    && or_return!(store.as_context_mut().exclusive_ref(), |error| {
                        ReplayedOutcome::Stop(Err(error))
                    })
                    .durable_ctx()
                    .is_live()
                {
                    let worker = worker.clone();
                    let attribution = or_return!(store.as_context_mut().exclusive_ref(), |error| {
                        ReplayedOutcome::Stop(Err(error))
                    })
                    .durable_ctx()
                    .attribution
                    .clone();
                    let invocation_key =
                        or_return!(store.as_context_mut().exclusive_ref(), |error| {
                            ReplayedOutcome::Stop(Err(error))
                        })
                        .durable_ctx()
                        .invocation_key();
                    let result = store
                        .run_protocol(async move {
                            attribution
                                .scoped(
                                    Some(invocation_key),
                                    worker.complete_durable_streaming_session(&idempotency_key),
                                )
                                .await
                        })
                        .await;
                    if let Err(error) = result
                        .map_err(|error| WorkerExecutorError::runtime(error.to_string()))
                        .and_then(|result| result)
                    {
                        error!(%error, "Failed to complete durable streaming session");
                        return ReplayedOutcome::Stop(Err(error));
                    }
                }
                if or_return!(store.as_context_mut().exclusive_ref(), |error| {
                    ReplayedOutcome::Stop(Err(error))
                })
                .durable_ctx()
                .is_live()
                {
                    worker.reset_infrastructure_recovery_backoff();
                }
                ReplayedOutcome::Next
            }
            Ok(InvokeResult::MethodFailed { error, .. }) => {
                if let Err(
                    crate::worker::MethodFailureSettlementError::Invocation(error)
                    | crate::worker::MethodFailureSettlementError::Recovery(error),
                ) = Self::on_primary_method_failure(
                    store,
                    full_function_name,
                    error,
                    uses_streams,
                    ResultRecordedAt::Settlement,
                )
                .await
                {
                    return ReplayedOutcome::Stop(Err(error));
                }
                ReplayedOutcome::Next
            }
            Ok(ref result)
                if recorded_local_failure.is_some()
                    && (result.is_snapshot_replay_divergence()
                        || matches!(result, InvokeResult::Exited { .. })) =>
            {
                ReplayedOutcome::Stop(Err(WorkerExecutorError::unexpected_oplog_entry(
                    recorded_local_failure.unwrap_or(oplog_index),
                    "invocation-local method failure",
                    format!("{result:?}"),
                )))
            }
            _ => ReplayedOutcome::Stop(
                Self::replayed_invocation_failure(
                    store,
                    &replay,
                    invoke_result,
                    diverged,
                    provenance,
                )
                .await,
            ),
        }
    }

    /// Decides what the failure of the replayed invocation `replay` with `invoke_result` means
    /// for the replay: the retry decision of the start, or the error it fails with.
    async fn replayed_invocation_failure(
        store: &mut PrimaryRuntime<Ctx>,
        replay: &BegunReplay<Ctx>,
        invoke_result: Result<InvokeResult, WorkerExecutorError>,
        diverged: &mut bool,
        provenance: &mut Option<FailureProvenance>,
    ) -> Result<Option<RetryDecision>, WorkerExecutorError> {
        let BegunReplay {
            idempotency_key,
            full_function_name,
            worker,
            uses_streams,
            ..
        } = replay;
        // A refusal of a never-live agent ends the replay with its type, before any retry
        // decision: the start classifies it.
        if let Some(error) = never_live_refusal(&invoke_result) {
            return Err(error);
        }
        let owner_failure = store
            .as_context_mut()
            .exclusive_ref()?
            .durable_ctx()
            .selected_tool_owner_failure();
        if let Some(error) = selected_recovery_error(
            owner_failure.as_ref(),
            store.as_context_mut().exclusive_ref()?.agent_mode(),
            &invoke_result,
        ) {
            return Err(error.clone());
        }
        let details = format!("{invoke_result:?}");
        let snapshot_divergence = match &invoke_result {
            Ok(result) => result.is_snapshot_replay_divergence(),
            Err(WorkerExecutorError::UnexpectedOplogEntry { .. }) => true,
            Err(_) => false,
        };
        // The trap of an invocation that went on live is a new failure.
        let still_replays = !store
            .as_context_mut()
            .exclusive_ref()?
            .durable_ctx()
            .is_live();
        // A divergence at a recorded entry keeps its structure, so that the start records its
        // index and steps on the failed update.
        let divergence_error = match &invoke_result {
            Err(error @ WorkerExecutorError::UnexpectedOplogEntry { .. }) => Some(error.clone()),
            _ => None,
        };
        let trap_type = match invoke_result {
            Ok(invoke_result) => invoke_result.as_trap_type::<Ctx>(),
            Err(error) => {
                // A rejected periodic snapshot is reported with its own index, so only a
                // divergence that ends the replay names the snapshot that the replay started
                // from.
                let error = if snapshot_divergence
                    && still_replays
                    && Self::primary_rejects_diverged_record(store, &error)
                {
                    error
                } else {
                    Self::with_replay_start(store, error)
                };
                Some(TrapType::from_worker_executor_error::<Ctx>(
                    error,
                    OplogIndex::INITIAL,
                    store.as_context_mut().exclusive_ref()?.agent_mode(),
                ))
            }
        };
        let decision = match trap_type {
            // A recorded invocation that fails while its entries are still being replayed after
            // an automatic snapshot load most likely diverged from the recorded execution
            // because the guest state restored from the snapshot differs from the original one.
            // The recorded oplog is authoritative, so instead of committing the failure the
            // snapshot is rejected and the worker starts again without it, from an earlier
            // usable periodic record or from its authoritative baseline.
            Some(TrapType::Error { error, .. })
                if snapshot_divergence
                    && still_replays
                    && Self::primary_rejects_diverged_record(
                        store,
                        &WorkerExecutorError::runtime(error.message()),
                    ) =>
            {
                Some(Self::abandon_primary_snapshot(
                    store,
                    &error.message(),
                    true,
                ))
            }
            Some(trap_type)
                if store
                    .as_context_mut()
                    .exclusive_ref()?
                    .durable_ctx()
                    .state
                    .snapshot_replay_purpose
                    != SnapshotReplayPurpose::None
                    && !store
                        .as_context_mut()
                        .exclusive_ref()?
                        .durable_ctx()
                        .is_live()
                    && !store
                        .as_context_mut()
                        .exclusive_ref()?
                        .durable_ctx()
                        .state
                        .authoritative_replay_failure
                        .load(Ordering::Acquire) =>
            {
                // Speculative reconstruction failures, after a snapshot or in the replay for a
                // pending automatic update, must not append an authoritative invocation Error
                // for already recorded work: the start decides what the failure means. The
                // failure of the replay says whether it diverged.
                *diverged = snapshot_divergence;
                match trap_type {
                    // A trap that every invocation retries, such as an out-of-memory under the
                    // memory admission, keeps its retry: it says nothing about the replay.
                    TrapType::Error { .. }
                        if let Some(retry) = Self::speculative_retry(&trap_type) =>
                    {
                        Some(retry)
                    }
                    TrapType::Error {
                        error,
                        provenance: failed,
                        ..
                    } => {
                        *provenance = Some(failed);
                        return Err(match divergence_error {
                            Some(divergence) => divergence,
                            None => WorkerExecutorError::InvocationFailed {
                                error,
                                stderr: store
                                    .as_context_mut()
                                    .exclusive_ref()?
                                    .get_public_state()
                                    .event_service()
                                    .get_invocation_errors(idempotency_key),
                            },
                        });
                    }
                    TrapType::Interrupt(kind) => {
                        // `on_invocation_failure` is skipped on this path, so a lost shard is
                        // recorded here: its `None` decision alone would stop the agent as an
                        // ordinary one, left cached to restart in place.
                        worker.retire_if_shard_lost(&WorkerExecutorError::Interrupted { kind });
                        Self::fixed_decision_for_trap_type(&TrapType::Interrupt(kind))
                    }
                    TrapType::Exit => {
                        *provenance = Some(FailureProvenance::Lifecycle);
                        return Err(WorkerExecutorError::runtime(
                            "Process exited during a speculative replay",
                        ));
                    }
                }
            }
            Some(trap_type) => {
                let streaming_session = uses_streams.then_some((idempotency_key, details));
                let decision = match store
                    .as_context_mut()
                    .exclusive()?
                    .on_invocation_failure(full_function_name, &trap_type, streaming_session)
                    .await
                {
                    InvocationFailureDecision::Retry(decision) => decision,
                    InvocationFailureDecision::Rejected => RetryDecision::None,
                    // The start retries the replay when the storage answers again.
                    InvocationFailureDecision::Infrastructure(error) => {
                        return Err(error);
                    }
                };

                if decision == RetryDecision::None {
                    // Cannot retry so we need to fail
                    match trap_type {
                        TrapType::Interrupt(_interrupt_kind) => {
                            // In case of an interrupt, we return with RetryDecision::None as it
                            // is not an error.
                        }
                        TrapType::Exit => {
                            *provenance = Some(FailureProvenance::Lifecycle);
                            return Err(WorkerExecutorError::PreviousInvocationExited);
                        }
                        TrapType::Error {
                            error,
                            provenance: failed,
                            ..
                        } => {
                            *provenance = Some(failed);
                            let stderr = store
                                .as_context_mut()
                                .exclusive_ref()?
                                .get_public_state()
                                .event_service()
                                .get_invocation_errors(idempotency_key);
                            return Err(WorkerExecutorError::PreviousInvocationFailed {
                                error,
                                stderr,
                            });
                        }
                    }
                }

                Some(decision)
            }
            None => None,
        };

        Ok(decision)
    }

    /// Records where the recovery replay started on a divergence at a recorded entry that does
    /// not name its start yet: the loaded snapshot or a replay without a snapshot, each with the
    /// oplog indexes of the automatic snapshots that the starts of this incarnation rejected. The
    /// replay of an update keeps no start, because the new code, not a snapshot load, decides its
    /// divergence. A divergence without an oplog index is not a position of the replay and keeps
    /// no start.
    fn with_replay_start(
        store: &mut PrimaryRuntime<Ctx>,
        error: WorkerExecutorError,
    ) -> WorkerExecutorError {
        let Ok(ctx) = store.exclusive_ref() else {
            return error;
        };
        let state = &ctx.durable_ctx().state;
        let mut divergence = match error {
            WorkerExecutorError::UnexpectedOplogEntry { divergence }
                if divergence.oplog_index != OplogIndex::NONE
                    && !matches!(
                        state.snapshot_replay_purpose,
                        SnapshotReplayPurpose::AssistedUpdate
                            | SnapshotReplayPurpose::AutomaticUpdate
                    ) =>
            {
                divergence
            }
            error => return error,
        };
        if divergence.replay_start.is_none() {
            let mut rejected: Vec<OplogIndex> = ctx
                .get_public_state()
                .worker()
                .read_exclusions(
                    crate::worker::snapshot_selection::SnapshotExclusions::persisted_rejections,
                )
                .into_iter()
                .flatten()
                .collect();
            rejected.sort();
            divergence.replay_start = Some(match state.last_snapshot_index {
                Some(snapshot_index) => golem_common::model::oplog::ReplayStart::snapshot(
                    snapshot_index,
                    rejected,
                    state.loaded_parked_invocations,
                ),
                None => golem_common::model::oplog::ReplayStart::full_replay(rejected),
            });
        }
        WorkerExecutorError::UnexpectedOplogEntry { divergence }
    }

    /// Begins the bootstrap phase of the primary Store, before its core initializer runs.
    /// `cursor` is the bootstrap cursor that stands in place of the main cursor until
    /// [`Self::finish_bootstrap_phase`]; with `None` the initializer runs on the main cursor.
    /// Either way the phase observes the durable calls that the initializer appends or claims.
    pub(crate) async fn enter_bootstrap_phase(&mut self, cursor: Option<ReplayState>) {
        let main = cursor.map(|cursor| std::mem::replace(&mut self.state.replay_state, cursor));
        if main.is_none() {
            self.state.replay_state.set_initializer_running(true);
        }
        let replayed_before = self.state.replay_state.last_replayed_non_hint_index();
        let appended_before = self.state.oplog.last_added_non_hint_entry().await;
        self.state.bootstrap = Some(BootstrapPhase {
            main,
            first_start: None,
            replayed_before,
            appended_before,
        });
    }

    /// Ends the bootstrap phase: it restores the main cursor and records the bootstrap range of
    /// the durable calls that the initializer appended or claimed. A bootstrap cursor whose
    /// recorded block is not consumed fails with a divergence.
    pub(crate) async fn finish_bootstrap_phase(&mut self) -> Result<(), WorkerExecutorError> {
        let Some(phase) = self.state.bootstrap.take() else {
            return Ok(());
        };
        let consumed = match &phase.main {
            Some(_) => self.state.replay_state.ensure_bootstrap_consumed().await,
            None => Ok(()),
        };
        let replayed = self.state.replay_state.last_replayed_non_hint_index();
        let appended = self.state.oplog.last_added_non_hint_entry().await;
        match phase.main {
            Some(main) => self.state.replay_state = main,
            None => self.state.replay_state.set_initializer_running(false),
        }
        consumed?;
        let end = [
            (replayed > phase.replayed_before).then_some(replayed),
            appended.filter(|_| appended != phase.appended_before),
        ]
        .into_iter()
        .flatten()
        .max();
        self.state.bootstrap_range = phase.first_start.map(|start| OplogRegion {
            start,
            end: end.map_or(start, |end| end.max(start)),
        });
        Ok(())
    }

    /// The bootstrap range of this generation, which a `Snapshot` entry names.
    pub(crate) fn bootstrap_range(&self) -> Option<OplogRegion> {
        self.state.bootstrap_range.clone()
    }
}

impl<Ctx: WorkerCtx> ExternalOperations<Ctx> for DurableWorkerCtx<Ctx> {
    type ExtraDeps = Ctx::ExtraDeps;

    async fn get_last_error_and_retry_count<T: HasAll<Ctx> + Send + Sync>(
        this: &T,
        owned_agent_id: &OwnedAgentId,
        agent_mode: AgentMode,
        latest_worker_status: &AgentStatusRecord,
    ) -> Result<Option<LastError>, crate::services::oplog::UnreadableOplog> {
        last_error(this, owned_agent_id, agent_mode, latest_worker_status).await
    }

    async fn prepare_instance(
        agent_id: &AgentId,
        store: &mut PrimaryRuntime<Ctx>,
    ) -> Result<PreparedInstance, WorkerExecutorError> {
        debug!("Starting prepare_instance");
        let start = Instant::now();
        store.as_context_mut().exclusive()?.set_running();

        let prepare_result = if store.as_context_mut().exclusive_ref()?.agent_mode()
            == AgentMode::Ephemeral
        {
            // Ephemeral workers cannot be recovered

            // Only typed agent owners have an initialize call to replay.
            let replay_decision = Self::replay(store, false)
                .await
                .map_err(|failure| failure.error);
            record_resume_worker(start.elapsed());

            if matches!(replay_decision, Ok(PreparedInstance::Ready(_))) {
                // Moving to the end of the oplog
                store
                    .as_context_mut()
                    .exclusive()?
                    .durable_ctx_mut()
                    .switch_to_live()
                    .await?;
            }
            // The invocation loop committed this start's `Restart` before instantiation.
            replay_decision
        } else {
            let pending_update = store
                .as_context_mut()
                .exclusive()?
                .durable_ctx_mut()
                .state
                .pending_update
                .lock()
                .await
                .clone();

            if matches!(store, PrimaryRuntime::Host(_)) && pending_update.is_some() {
                return Err(WorkerExecutorError::runtime(
                    "native primary cannot prepare a component update",
                ));
            }
            match pending_update {
                Some(hydrated) => match &hydrated.description {
                    UpdateDescription::SnapshotBased { .. } => {
                        // If a snapshot based update is pending, no replay should be necessary
                        if !store
                            .as_context_mut()
                            .exclusive_ref()?
                            .durable_ctx()
                            .is_live()
                        {
                            return Err(WorkerExecutorError::runtime(
                                "snapshot-based pending update expected replay state to already be live",
                            ));
                        }

                        Self::finalize_primary_snapshot_update(store)
                            .await
                            .map(PreparedInstance::from_decision)
                    }
                    UpdateDescription::Automatic { .. }
                    | UpdateDescription::SnapshotAssistedAutomatic { .. } => {
                        let assisted = matches!(
                            hydrated.description,
                            UpdateDescription::SnapshotAssistedAutomatic { .. }
                        );
                        let attempt = async {
                            match Self::try_load_primary_snapshot(store).await {
                                SnapshotRecoveryResult::Success => {}
                                SnapshotRecoveryResult::NotAttempted if !assisted => {}
                                failure => return Err(AttemptFailure::Load(failure)),
                            }
                            // An automatic update succeeds at the end of the replay.
                            let result = Self::replay(store, assisted)
                                .await
                                .map_err(AttemptFailure::Replay)?;
                            record_resume_worker(start.elapsed());
                            Ok(result)
                        }
                        .await;

                        match attempt {
                            Ok(result) => Ok(result),
                            Err(mut failure) => {
                                // An entity body can end the replay of a never-live agent. Its
                                // stop then reaches this Store before the Store applied the end
                                // of the replay, which performs the update.
                                let stopped = matches!(
                                    &failure,
                                    AttemptFailure::Replay(ReplayFailure {
                                        error: WorkerExecutorError::Interrupted {
                                            kind: InterruptKind::NeverLive,
                                        },
                                        ..
                                    })
                                );
                                if stopped
                                    && let Err(error) = store
                                        .as_context_mut()
                                        .exclusive()?
                                        .durable_ctx_mut()
                                        .process_pending_replay_events()
                                        .await
                                {
                                    failure = AttemptFailure::Replay(ReplayFailure {
                                        error,
                                        diverged: false,
                                        provenance: None,
                                    });
                                }
                                // A failure before the update point fails the update or retries
                                // it, as the outcome table decides. A failure after the update
                                // point consumed the update: the update point performed the
                                // outcome of its own failure, and its error ends the start.
                                let pending = store
                                    .as_context_mut()
                                    .exclusive()?
                                    .durable_ctx_mut()
                                    .state
                                    .pending_update
                                    .lock()
                                    .await
                                    .take();
                                match pending {
                                    Some(pending) => {
                                        let action = {
                                            let raw = match &failure {
                                                AttemptFailure::Load(result) => {
                                                    start_outcome::RawStartError::Load(result)
                                                }
                                                AttemptFailure::Replay(ReplayFailure {
                                                    error,
                                                    ..
                                                }) if error.is_never_live_refusal() => {
                                                    start_outcome::RawStartError::NeverLiveRefused(
                                                        error,
                                                    )
                                                }
                                                AttemptFailure::Replay(ReplayFailure {
                                                    error,
                                                    diverged,
                                                    provenance,
                                                }) => start_outcome::RawStartError::Replay {
                                                    error,
                                                    diverged: *diverged,
                                                    provenance: *provenance,
                                                },
                                            };
                                            store
                                                .as_context_mut()
                                                .exclusive_ref()?
                                                .durable_ctx()
                                                .start_action(Some(&pending.reference), raw)
                                        };
                                        Self::perform_primary_start_action(store, action)
                                            .await
                                            .map(PreparedInstance::from_decision)
                                    }
                                    None => Err(failure.into_error()),
                                }
                            }
                        }
                    }
                },
                None => match Self::try_load_primary_snapshot(store).await {
                    SnapshotRecoveryResult::Success | SnapshotRecoveryResult::NotAttempted => {
                        let result = Self::replay(store, false)
                            .await
                            .map_err(|failure| failure.error);
                        record_resume_worker(start.elapsed());
                        result
                    }
                    failure => {
                        let action = store
                            .as_context_mut()
                            .exclusive_ref()?
                            .durable_ctx()
                            .start_action(None, start_outcome::RawStartError::Load(&failure));
                        Self::perform_primary_start_action(store, action)
                            .await
                            .map(PreparedInstance::from_decision)
                    }
                },
            }
        };
        if !store.is_exclusive()
            && (store.deferred_failure_mut().is_none()
                || !matches!(
                    &prepare_result,
                    Ok(PreparedInstance::Retry(RetryDecision::None))
                ))
        {
            return Err(WorkerExecutorError::runtime(
                "shared primary must abort preparation for invocation settlement",
            ));
        }
        match prepare_result {
            Ok(PreparedInstance::Ready(recovered)) => {
                store
                    .as_context_mut()
                    .exclusive_ref()?
                    .get_public_state()
                    .worker()
                    .settle_exclusions_after_prepare()
                    .await?;
                if recovered.is_empty() {
                    store.as_context_mut().exclusive()?.set_suspended();
                }
                Ok(PreparedInstance::Ready(recovered))
            }
            Ok(other) => Ok(other),
            Err(error) => Err(prepare_failure(agent_id, error)),
        }
    }

    async fn on_shard_assignment_changed<T: HasAll<Ctx> + Send + Sync + 'static>(
        this: &T,
    ) -> Result<(), anyhow::Error> {
        crate::services::worker::cancellation_recovery::start(this)?;
        this.oplog_processor_plugin()
            .on_shard_assignment_changed()
            .await?;
        let snapshots = this.agent_filesystem_snapshots();
        let on_stale = |agent: &OwnedAgentId, fingerprint| {
            // Only a durable agent has a member in the recovery index.
            snapshots.delete_all_snapshots(
                &crate::filesystem_snapshot::AgentSnapshots::agent(agent, fingerprint),
                AgentMode::Durable,
            )
        };
        let workers = this
            .worker_service()
            .get_running_workers_in_shards(&on_stale)
            .await?;

        debug!(workers = ?workers, "Recovering running workers");

        // Only a worker that is genuinely gone may be skipped; every other failure fails the
        // assignment. See `recovered_status` for the distinction and for what failing buys.
        for worker in workers {
            let owned_agent_id = worker.initial_worker_metadata.owned_agent_id();
            let agent_mode = worker.initial_worker_metadata.agent_mode;
            let Some(latest_worker_status) = recovered_status(
                &owned_agent_id,
                calculate_last_known_status_with_checkpoint(
                    this,
                    &owned_agent_id,
                    worker.initial_worker_metadata.fingerprint,
                    agent_mode,
                    worker.last_known_status,
                )
                .await,
            )?
            else {
                continue;
            };

            // TODO: there is probably a race here between assignment changing and a suspended worker getting woken up.
            let maintain_sessions = !latest_worker_status.never_live
                && (latest_worker_status.has_pending_stream_session_completion()
                    || !latest_worker_status
                        .pending_durable_stream_cancellations
                        .is_empty());
            let restart = should_restart_after_shard_assignment_change(&latest_worker_status)
                && !(maintain_sessions
                    && matches!(
                        latest_worker_status.status,
                        AgentStatus::Failed | AgentStatus::Exited
                    )
                    && latest_worker_status.pending_updates.is_empty());
            if restart || maintain_sessions {
                let expected_fingerprint = worker.initial_worker_metadata.fingerprint;
                let activation = if restart {
                    Worker::get_existing_running_with_fingerprint(
                        this,
                        &owned_agent_id,
                        expected_fingerprint,
                    )
                    .await
                } else {
                    // Acquisition starts protocol maintenance without reviving an interrupted,
                    // failed or exited guest.
                    this.active_agents()
                        .get_existing_with_fingerprint(
                            this,
                            &owned_agent_id,
                            Some(expected_fingerprint),
                        )
                        .await
                };
                match activation {
                    Ok(_) => {}
                    Err(error @ WorkerExecutorError::AgentNotFound { .. }) => {
                        if this
                            .worker_service()
                            .remove_if_stale(&owned_agent_id, expected_fingerprint, &on_stale)
                            .await?
                        {
                            continue;
                        }
                        return Err(anyhow!(
                            "failed to restart {owned_agent_id} during shard-assignment recovery: {error}"
                        ));
                    }
                    // A shard that left the assignment mid-recovery is skipped, not fatal.
                    Err(error) => recovered_restart(&owned_agent_id, Err::<(), _>(error))?,
                }
            }
        }

        Ok(())
    }
}

impl AttemptFailure {
    fn into_error(self) -> WorkerExecutorError {
        match self {
            Self::Load(
                SnapshotRecoveryResult::Failed(error, _)
                | SnapshotRecoveryResult::Unavailable(error, _)
                | SnapshotRecoveryResult::Lost(error)
                | SnapshotRecoveryResult::Refused(error),
            )
            | Self::Replay(ReplayFailure { error, .. }) => error,
            Self::Load(_) => WorkerExecutorError::runtime(
                "Snapshot-assisted automatic update did not attempt its required snapshot",
            ),
        }
    }
}

/// What shard-assignment recovery does with one worker's computed status: `Ok(Some)` to restart
/// it, `Ok(None)` to skip it, `Err` to fail the whole assignment.
///
/// The same distinction `enum_workers_at_key` draws for the scan itself:
///
/// - `Ok(None)` from the status computation means the oplog is gone - a delete that raced the
///   index read. There is nothing to resume, so that one agent is skipped.
/// - `Err` is not evidence the worker is gone. Logging it and moving on would acknowledge the
///   assignment with the worker still stopped, and nothing would try again until an external
///   invocation happened to arrive: a running agent stranded silently for as long as this
///   executor owns the shard. Failing the assignment hands the retry to the caller instead. The
///   shard manager retries a failed `assign_shards`, and at startup the process exits and the
///   restart policy retries. Recovery is idempotent - a worker restarted on an earlier attempt is
///   simply found running on the next - so re-running the whole scan is safe. The restart that
///   follows a computed status is treated the same way by the caller.
///
/// Every storage read on this path has already had the key-value retry budget, which is sized to
/// outlast an AWS failover, so what arrives here as `Err` is what outlived that budget. A worker
/// that can never be restarted therefore keeps this executor from serving its shards, loudly,
/// rather than being dropped from recovery quietly. That is the intended trade: the loud failure
/// is visible and gets acted on, the quiet one is not. It is also the shape the oplog layers
/// already have - a bounded storage retry, then a fatal failure - at a lower cost, since a failed
/// assignment is one RPC rather than a process exit.
///
/// An oplog that does not read (`StatusError::Unreadable`) for good, because its data is corrupt or
/// missing, is not that kind of failure: no retry of the assignment reads it, so failing the
/// assignment would stop every other agent forever. That one agent is skipped and logged, and its
/// oplog is left as it is. An oplog whose storage did not answer
/// ([`UnreadableOplog::is_transient`]) is that kind of failure: a retry can read it.
pub(in crate::durable_host) fn recovered_status(
    owned_agent_id: &OwnedAgentId,
    computed: Result<Option<AgentStatusRecord>, StatusError>,
) -> Result<Option<AgentStatusRecord>, anyhow::Error> {
    match computed {
        Ok(Some(status)) => Ok(Some(status)),
        Ok(None) => {
            error!(agent_id = %owned_agent_id, "Worker oplog disappeared during shard-assignment recovery; skipping agent");
            Ok(None)
        }
        // No retry reads the oplog, so failing the assignment would keep every other agent from
        // being resumed. The agent is left as it is, with its oplog, for an operator to inspect.
        Err(StatusError::Unreadable(error)) if !error.is_transient() => {
            log_unreadable_recovered_agent(owned_agent_id, &error);
            Ok(None)
        }
        Err(error) => Err(anyhow!(
            "failed to calculate the status of {owned_agent_id} during shard-assignment recovery, so it cannot be resumed: {error}"
        )),
    }
}

/// The outcome of restarting one recovered agent, drawing the same line as [`recovered_status`].
///
/// `ShardingNotReady` means the agent's shard left this executor's assignment while recovery was
/// running: a later delivery revoked it, and the worker was refused an epoch rather than opened
/// unfenced. `OplogFenced` means another executor claimed the agent's oplog at a newer epoch
/// before this one wrote to it. Either way the agent belongs to the shard's new owner, which
/// recovers it there. This is a skip, like an oplog that is gone. Failing the whole assignment for
/// it would stop every other agent in the scan from being resumed. An agent whose oplog does not
/// read (`OplogFailed`, for example from rebuilding its stream session index) is skipped too:
/// no retry of the assignment reads that oplog. Any other restart failure still fails the
/// assignment.
pub(in crate::durable_host) fn recovered_restart<W>(
    owned_agent_id: &OwnedAgentId,
    restarted: Result<W, WorkerExecutorError>,
) -> Result<(), anyhow::Error> {
    match restarted {
        Ok(_) => Ok(()),
        Err(WorkerExecutorError::ShardingNotReady | WorkerExecutorError::OplogFenced { .. }) => {
            debug!(agent_id = %owned_agent_id, "Worker's shard left the assignment during shard-assignment recovery; skipping agent");
            Ok(())
        }
        // As for a status that does not fold: no retry of the assignment reads the oplog.
        Err(error) if is_failed_oplog(&error) => {
            log_unreadable_recovered_agent(owned_agent_id, &error);
            Ok(())
        }
        Err(error) => Err(anyhow!(
            "failed to restart {owned_agent_id} during shard-assignment recovery: {error}"
        )),
    }
}

/// Logs an agent that shard-assignment recovery skips because its oplog does not read.
fn log_unreadable_recovered_agent(owned_agent_id: &OwnedAgentId, error: &dyn std::fmt::Display) {
    error!(agent_id = %owned_agent_id, error = %error, "Worker oplog is unreadable during shard-assignment recovery; skipping agent");
}

/// Whether `error` is an oplog that failed, also when a failed resume carries it.
fn is_failed_oplog(error: &WorkerExecutorError) -> bool {
    match error {
        WorkerExecutorError::OplogFailed { .. } => true,
        WorkerExecutorError::FailedToResumeAgent { reason, .. } => is_failed_oplog(reason),
        _ => false,
    }
}

pub(in crate::durable_host) fn should_restart_after_shard_assignment_change(
    status: &AgentStatusRecord,
) -> bool {
    // Assignment recovery also restarts an `Idle` agent without due work, which a revert leaves
    // unloaded.
    status.needs_start(golem_common::model::Timestamp::now_utc())
        || (!status.never_live && status.status == AgentStatus::Idle)
}

pub(in crate::durable_host) fn should_replay_invocation(
    mode: AgentMode,
    owner: &ResolvedOwnerContext,
    replayed_invocations: usize,
) -> bool {
    mode == AgentMode::Durable
        || (matches!(owner, ResolvedOwnerContext::Agent(_)) && replayed_invocations == 0)
}

/// The refusal of a never-live agent that ends a replayed invocation: a refused peer effect, or
/// the end of the replay where the invocation would continue live.
fn never_live_refusal(
    result: &Result<InvokeResult, WorkerExecutorError>,
) -> Option<WorkerExecutorError> {
    match result {
        Err(error) if error.is_never_live_refusal() => Some(error.clone()),
        Ok(InvokeResult::Interrupted {
            interrupt_kind: InterruptKind::NeverLive,
            ..
        }) => Some(WorkerExecutorError::Interrupted {
            kind: InterruptKind::NeverLive,
        }),
        _ => None,
    }
}

/// The infrastructure error that ends an invocation or a replay of a durable agent outside the
/// guest's failure handling: a reconstruction that is required, or an oplog that failed.
///
/// The winner of the tool-owner arbitration comes first. An infrastructure winner is that error;
/// a trap or a lifecycle winner keeps its own handling, so nothing is selected. Without a winner,
/// the error is the one of the invocation.
pub(crate) fn selected_recovery_error<'a>(
    owner_failure: Option<&'a crate::durable_host::tool::operation::OwnerFailureWinner>,
    agent_mode: AgentMode,
    result: &'a Result<InvokeResult, WorkerExecutorError>,
) -> Option<&'a WorkerExecutorError> {
    use crate::durable_host::tool::operation::OwnerFailureWinner;
    if agent_mode != AgentMode::Durable {
        return None;
    }
    let error = match owner_failure {
        Some(OwnerFailureWinner::Infrastructure(error)) => error,
        Some(OwnerFailureWinner::Trap(_) | OwnerFailureWinner::Lifecycle(_)) => return None,
        None => result.as_ref().err()?,
    };
    matches!(
        error,
        WorkerExecutorError::RecoveryRequired { .. } | WorkerExecutorError::OplogFailed { .. }
    )
    .then_some(error)
}

/// The error of a failed `prepare_instance`. A failure of the previous invocation and an
/// interrupt keep their form: the invocation loop handles an interrupt as an interrupted start and
/// records no recovery failure for it. Every other error is a failure to resume the agent.
pub(in crate::durable_host) fn prepare_failure(
    agent_id: &AgentId,
    error: WorkerExecutorError,
) -> WorkerExecutorError {
    match error {
        error @ (WorkerExecutorError::PreviousInvocationFailed { .. }
        | WorkerExecutorError::PreviousInvocationExited
        | WorkerExecutorError::Interrupted { .. }) => error,
        error => WorkerExecutorError::failed_to_resume_worker(*agent_id, error),
    }
}

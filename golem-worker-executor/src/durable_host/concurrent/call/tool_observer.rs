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
use crate::durable_host::tail_work::TailActivity;
use golem_common::model::oplog::host_functions::GolemToolAwaitInvokeResults;
use tokio::sync::oneshot;

type ObserverOutcome = DeferredCallReplayOutcome<GolemToolAwaitInvokeResults, Cancellable>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Disposal {
    GuestCancelled,
    Abandoned,
}

#[allow(clippy::large_enum_variant)]
enum ObserverHistory {
    Terminal(ReplayedPayload, Option<ReplayDeliveryDisposition>),
    Cancelled,
    Incomplete(ResolvingReplay<Cancellable>),
}

/// The receiver stays inside its Drop owner even while `wait` is suspended. Dropping an
/// unpolled wait and dropping a polled wait therefore have the same ownership transfer.
pub(crate) struct ToolObserverReplayWait {
    result: oneshot::Receiver<Result<ObserverOutcome, TerminalCallError>>,
    disposal: Option<oneshot::Sender<Disposal>>,
    teardown: TeardownProbe,
    tool_trap: Arc<AtomicBool>,
    context: DurableCallTrapContext,
}

impl ToolObserverReplayWait {
    pub(crate) async fn wait(mut self) -> Result<ObserverOutcome, TerminalCallError> {
        let result = (&mut self.result).await;
        self.disposal.take();
        result.unwrap_or_else(|_| {
            Err(TerminalCallError::new(
                WorkerExecutorError::runtime(
                    "owned tool observer replay task ended without a result",
                ),
                self.context,
            ))
        })
    }
}

impl Drop for ToolObserverReplayWait {
    fn drop(&mut self) {
        if let Some(disposal) = self.disposal.take() {
            let _ = disposal.send(disposal_reason(&self.teardown, &self.tool_trap));
        }
    }
}

fn disposal_reason(teardown: &TeardownProbe, tool_trap: &AtomicBool) -> Disposal {
    if std::thread::panicking() || teardown.is_tearing_down() || tool_trap.load(Ordering::Acquire) {
        Disposal::Abandoned
    } else {
        Disposal::GuestCancelled
    }
}

fn handoff_observer_outcome(
    outcome: Result<Option<ObserverOutcome>, WorkerExecutorError>,
    send: oneshot::Sender<Result<ObserverOutcome, TerminalCallError>>,
    context: DurableCallTrapContext,
) -> wasmtime::Result<()> {
    match outcome {
        Ok(Some(outcome)) => {
            // A rejected handoff drops the delivery token or the fully live session normally.
            let _ = send.send(Ok(outcome));
            Ok(())
        }
        Ok(None) => Ok(()),
        Err(source) => {
            let failure = TerminalCallError::new(source.clone(), context);
            let _ = send.send(Err(failure));
            // Channel acceptance does not acknowledge observation: the guest can discard a
            // buffered error. The Store must fail even when the receiver accepted this value.
            Err(TerminalCallError::new(source, context).into())
        }
    }
}

impl DurableCallSession<GolemToolAwaitInvokeResults, Cancellable> {
    async fn await_observer_disposal(
        &self,
        disposal: &mut oneshot::Receiver<Disposal>,
        activity: &TailActivity,
    ) -> bool {
        let reason = activity.park(disposal).await.unwrap_or(Disposal::Abandoned);
        reason == Disposal::GuestCancelled
            && disposal_reason(&self.teardown_probe(), &self.tool_trap_disposal)
                == Disposal::GuestCancelled
    }

    fn accept_observer_resolution(
        &mut self,
        pending: ResolvingReplay<Cancellable>,
        outcome: ResolutionOutcome,
    ) -> ObserverHistory {
        match classify_replay_resolution(outcome) {
            ReplayedResolution::Incomplete => ObserverHistory::Incomplete(pending),
            terminal => {
                self.state = pending.accept_terminal().into_session();
                match terminal {
                    ReplayedResolution::Delivered(payload, disposition) => {
                        ObserverHistory::Terminal(payload, Some(disposition))
                    }
                    ReplayedResolution::Undelivered(UndeliveredTerminal::CompletionDiscarded {
                        response,
                        ..
                    }) => ObserverHistory::Terminal(ReplayedPayload::Completed(response), None),
                    ReplayedResolution::Undelivered(
                        UndeliveredTerminal::CancelledWithoutPartial { .. },
                    ) => ObserverHistory::Cancelled,
                    ReplayedResolution::Incomplete => unreachable!(),
                }
            }
        }
    }

    /// Transfers the unique replay claim and all repair obligations to one attributed Store
    /// task before returning. Guest disposal never cancels historical outcome resolution.
    pub(crate) fn start_tool_observer_replay_owned<T, D, Ctx>(
        mut self,
        store: &Accessor<T, D>,
        get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
    ) -> Result<super::ToolObserverReplayWait, TerminalCallError>
    where
        T: 'static,
        D: HasData + ?Sized,
        Ctx: WorkerCtx,
    {
        let context = self.trap_context();
        if let Err(source) = self.ensure_accessor_terminal_supported("tool observer replay") {
            self.abandon_for_trap();
            return Err(TerminalCallError::new(source, context));
        }
        // Validate synchronously, before the session leaves the caller. The task alone takes
        // the claim; there is never a second handle or a second resolver registration.
        if self.is_live() || self.state.is_released() {
            self.abandon_for_trap();
            return Err(TerminalCallError::new(
                WorkerExecutorError::runtime(
                    "tool observer owned replay requires a replay session",
                ),
                context,
            ));
        }
        let teardown = self.teardown_probe();
        let tool_trap = self.tool_trap_disposal.clone();
        let (send, result) = oneshot::channel();
        let (dispose, disposal) = oneshot::channel();
        let (activity, captured) =
            crate::durable_host::attribution::with_import_access(store, |mut access| {
                let ctx = get_ctx(access.data_mut());
                (
                    ctx.tail_work_tracker().activity(),
                    ctx.attribution.capture(),
                )
            });
        store
            .spawn(async move |store| {
                captured
                    .run(async move {
                        let outcome = self
                            .resolve_tool_observer_owned(store, get_ctx, disposal, &activity)
                            .await;
                        handoff_observer_outcome(outcome, send, context)
                    })
                    .await
            })
            .map_err(|error| {
                TerminalCallError::new(WorkerExecutorError::runtime(error.to_string()), context)
            })?;
        Ok(ToolObserverReplayWait {
            result,
            disposal: Some(dispose),
            teardown,
            tool_trap,
            context,
        })
    }

    async fn resolve_tool_observer_owned<T, D, Ctx>(
        mut self,
        store: &Accessor<T, D>,
        get_ctx: fn(&mut T) -> &mut DurableWorkerCtx<Ctx>,
        mut disposal: oneshot::Receiver<Disposal>,
        activity: &TailActivity,
    ) -> Result<Option<ObserverOutcome>, WorkerExecutorError>
    where
        T: 'static,
        D: HasData + ?Sized,
        Ctx: WorkerCtx,
    {
        let mut access = AccessorContext::new(store, get_ctx);
        self.reproduce_refusal_for_claimed_start(&mut access)
            .await?;
        let (replay_state, oplog, recorder, hook) = store.with(|mut access| {
            let ctx = get_ctx(access.data_mut());
            (
                ctx.state.replay_state.clone(),
                ctx.state.oplog.clone(),
                ctx.state
                    .completion_marker_recorder()
                    .for_store(ctx.runtime_suspension.clone()),
                ctx.replay_admission_hook(),
            )
        });
        let (replay, pending) = self.take_replay_call()?.begin_resolution();
        if let Some(hook) = &hook {
            hook.before_replay_access_start(
                GolemToolAwaitInvokeResults::FQFN,
                ReplayAdmissionStage::BeforeToolObserverReplayResolution,
            )
            .await;
        }
        // Do not select on guest disposal here. Even a disposed guest must let the one
        // resolution future finish classifying historical terminal versus incomplete.
        let outcome = match replay_state
            .await_resolution_outcome_for_drop(replay, Some(activity))
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                self.state = pending.accept_terminal().into_session();
                return Err(error);
            }
        };
        let (payload, delivery) = match self.accept_observer_resolution(pending, outcome) {
            ObserverHistory::Terminal(payload, delivery) => (payload, delivery),
            ObserverHistory::Cancelled => {
                // No value may reach this guest. Keep the guest's wait armed while the
                // owning task passively waits for the deterministic guest drop.
                if self.await_observer_disposal(&mut disposal, activity).await {
                    access
                        .finish_scope(self.retry.function_type().clone())
                        .await?;
                }
                return Ok(None);
            }
            ObserverHistory::Incomplete(pending) => {
                let snapshot = self.dropped_call_snapshot(None);
                let readiness = async {
                    if let Some(hook) = &hook {
                        hook.before_replay_access_start(
                            GolemToolAwaitInvokeResults::FQFN,
                            ReplayAdmissionStage::BeforeToolObserverRepairReadiness,
                        )
                        .await;
                    }
                    self.prepare_incomplete_live_repair_at(&mut access, pending)
                        .await?;
                    publish_incomplete_replay_tail_at(
                        &mut access,
                        Some(SerializableToolAdmissionRefusal::AtRecordedOplogEntry {
                            index: self.start_idx.into(),
                        }),
                    )
                    .await?
                    .require_live()?;
                    if self.requires_agent_authority {
                        self.agent_auth_ctx = Some(access.agent_auth_ctx().await?);
                    }
                    let denied = self.recorded_denied_response(&mut access).await?;
                    if denied.is_none() {
                        self.wait_recorded_retry_backoff(store, get_ctx).await?;
                    }
                    Ok::<_, WorkerExecutorError>(denied)
                };
                let readiness_result = tokio::select! {
                    biased;
                    ready = readiness => ready.map(|denied| (None, denied)),
                    reason = &mut disposal => Ok((Some(reason.unwrap_or(Disposal::Abandoned)), None)),
                };
                let (cancelled, denied) = match readiness_result {
                    Ok(ready) => ready,
                    Err(error) => {
                        self.abandon_for_trap();
                        return Err(error);
                    }
                };
                if let Some(reason) = cancelled {
                    self.abandon_for_trap();
                    if reason == Disposal::GuestCancelled {
                        cancel::cancel_known_incomplete_access(
                            store,
                            get_ctx,
                            &replay_state,
                            activity,
                            snapshot,
                            Some((self.teardown_probe(), self.tool_trap_disposal.clone())),
                        )
                        .await?;
                    }
                    return Ok(None);
                }
                if let Some((response, span)) = denied {
                    // From here a terminal is selected. Guest disappearance cannot turn
                    // this fallible completion into a synthetic cancellation.
                    return self
                        .complete_deferred_drained(&mut access, response, span)
                        .await
                        .map(|(response, delivery)| {
                            Some(ObserverOutcome::Replayed(response, delivery))
                        })
                        .map_err(|error| error.source);
                }
                return Ok(Some(ObserverOutcome::Incomplete(self)));
            }
        };
        let response = completion_replay::decode_replayed_payload::<GolemToolAwaitInvokeResults>(
            &oplog,
            self.start_idx,
            payload,
            self.execution_scope.trap_retry_point(),
        )
        .await?;
        access
            .finish_scope(self.retry.function_type().clone())
            .await?;
        let delivery = match delivery {
            Some(disposition) => CompletionDelivery::replay_delivered(
                disposition,
                self.start_idx,
                recorder,
                self.trap_context(),
                self.cleanup_sink.clone(),
                self.teardown_probe(),
            ),
            None => CompletionDelivery::replay_discarded(),
        };
        Ok(Some(ObserverOutcome::Replayed(response, delivery)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_common::model::oplog::HostResponseGolemToolAwaitInvokeResults;
    use test_r::test;

    fn wait_pair() -> (
        ToolObserverReplayWait,
        oneshot::Sender<Result<ObserverOutcome, TerminalCallError>>,
        oneshot::Receiver<Disposal>,
    ) {
        let (send, result) = oneshot::channel();
        let (dispose, disposal) = oneshot::channel();
        (
            ToolObserverReplayWait {
                result,
                disposal: Some(dispose),
                teardown: TeardownProbe::never(),
                tool_trap: Arc::new(AtomicBool::new(false)),
                context: DurableCallTrapContext {
                    retry_from: OplogIndex::from_u64(17),
                },
            },
            send,
            disposal,
        )
    }

    fn session(
        state: SessionState<Cancellable>,
        sink: UnboundedSender<DropEvent>,
    ) -> DurableCallSession<GolemToolAwaitInvokeResults, Cancellable> {
        DurableCallSession {
            start_idx: OplogIndex::from_u64(17),
            state,
            cancellation_span_id: None,
            span_observer: None,
            host_internal_calls: true,
            execution_scope: CallExecutionScope {
                retry_from: OplogIndex::from_u64(13),
                durable_scope: None,
                observational_owner: None,
                entity_parent_start_index: None,
                invocation_id: None,
                logical_key_position: None,
                agent_invocation: None,
            },
            retry: InFunctionRetryController::new(
                DurableFunctionType::ReadLocal,
                DurableExecutionState {
                    is_live: false,
                    snapshotting_mode: false,
                    max_in_function_retry_delay: std::time::Duration::ZERO,
                    durable_wait: false,
                },
                GolemToolAwaitInvokeResults::FQFN,
            ),
            scope_replay_recovery: ScopeReplayRecovery::default().into(),
            executor_shutdown: tokio_util::sync::CancellationToken::new(),
            runtime_teardown: Arc::new(|| false),
            tool_trap_disposal: Arc::new(AtomicBool::new(false)),
            entity_admission: false,
            requires_agent_authority: false,
            agent_auth_ctx: None,
            drop_sink: Some(sink),
            cleanup_sink: None,
            _phantom: PhantomData,
        }
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn observer_disposal_covers_unpolled_and_polled_waits() {
        for stage in 0..3 {
            for cause in 0..4 {
                let (mut wait, send, disposal) = wait_pair();
                let shutdown = tokio_util::sync::CancellationToken::new();
                match cause {
                    1 => wait.teardown = TeardownProbe::new(shutdown.clone(), Arc::new(|| false)),
                    2 => wait.teardown = TeardownProbe::new(shutdown.clone(), Arc::new(|| true)),
                    3 => wait.tool_trap.store(true, Ordering::Release),
                    _ => {}
                }
                shutdown.cancel();
                if stage == 0 {
                    drop(wait);
                } else {
                    let mut future = Box::pin(wait.wait());
                    if stage == 2 {
                        assert!(futures::poll!(&mut future).is_pending());
                    }
                    drop(future);
                }
                assert_eq!(
                    disposal.await.unwrap(),
                    if cause == 0 {
                        Disposal::GuestCancelled
                    } else {
                        Disposal::Abandoned
                    }
                );
                assert!(send.is_closed());
            }
        }
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn observer_panic_abandons_instead_of_guest_cancellation() {
        let (wait, _send, disposal) = wait_pair();
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _wait = wait;
                panic!("injected observer unwind");
            }))
            .is_err()
        );
        assert_eq!(disposal.await.unwrap(), Disposal::Abandoned);
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn observer_terminal_classification_releases_only_historical_terminals() {
        let index = OplogIndex::from_u64(19);
        let terminal = [
            Resolution::Completed {
                end_idx: index,
                response: None,
                delivery_marker: None,
                forced_commit: false,
            },
            Resolution::Completed {
                end_idx: index,
                response: None,
                delivery_marker: Some(index.next()),
                forced_commit: false,
            },
            Resolution::CompletedButDiscarded {
                end_idx: index,
                marker_idx: index.next(),
                response: None,
            },
            Resolution::Cancelled {
                cancelled_idx: index,
                partial: None,
            },
            Resolution::Cancelled {
                cancelled_idx: index,
                partial: Some(OplogPayload::Inline(Box::new(
                    HostResponseGolemToolAwaitInvokeResults {}.into(),
                ))),
            },
        ];
        for (kind, terminal) in terminal.into_iter().enumerate() {
            let (sink, mut events) = tokio::sync::mpsc::unbounded_channel();
            let (_, receiver) = oneshot::channel();
            let mut call = session(
                SessionState::replaying(ReplayCallHandle::new(OplogIndex::from_u64(17), receiver)),
                sink,
            );
            let (_, pending) = call.take_replay_call().unwrap().begin_resolution();
            let history =
                call.accept_observer_resolution(pending, ResolutionOutcome::Resolved(terminal));
            match (kind, history) {
                (
                    0,
                    ObserverHistory::Terminal(_, Some(ReplayDeliveryDisposition::AtReplayTail)),
                )
                | (1, ObserverHistory::Terminal(_, Some(ReplayDeliveryDisposition::AtMarker(_))))
                | (2, ObserverHistory::Terminal(_, None))
                | (3, ObserverHistory::Cancelled)
                | (4, ObserverHistory::Terminal(_, Some(ReplayDeliveryDisposition::Immediate))) => {
                }
                _ => panic!("historical terminal selected the wrong observer policy"),
            }
            assert!(call.state.is_released());
            call.tool_trap_disposal.store(true, Ordering::Release);
            drop(call);
            assert!(
                events.try_recv().is_err(),
                "an accepted terminal must not synthesize cancellation"
            );
        }
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn observer_recorded_cancellation_waits_passively_and_rechecks_abandonment() {
        use crate::durable_host::tail_work::TailWorkTracker;

        for abandoned in [false, true] {
            let (wait, _send, mut disposal) = wait_pair();
            let (sink, mut events) = tokio::sync::mpsc::unbounded_channel();
            let (_, receiver) = oneshot::channel();
            let mut call = session(
                SessionState::replaying(ReplayCallHandle::new(OplogIndex::from_u64(17), receiver)),
                sink,
            );
            let (_, pending) = call.take_replay_call().unwrap().begin_resolution();
            assert!(matches!(
                call.accept_observer_resolution(
                    pending,
                    ResolutionOutcome::Resolved(Resolution::Cancelled {
                        cancelled_idx: OplogIndex::from_u64(19),
                        partial: None
                    },)
                ),
                ObserverHistory::Cancelled
            ));
            let tracker = TailWorkTracker::new();
            let activity = tracker.activity();
            let mut cleanup = Box::pin(call.await_observer_disposal(&mut disposal, &activity));
            assert!(futures::poll!(&mut cleanup).is_pending());
            assert_eq!(tracker.active_count(), 0);
            let mut guest = Box::pin(wait.wait());
            assert!(futures::poll!(&mut guest).is_pending());
            // Disposal was guest-initiated, but the task must recheck a later tool trap.
            drop(guest);
            call.tool_trap_disposal.store(abandoned, Ordering::Release);
            assert_eq!(cleanup.await, !abandoned);
            assert_eq!(tracker.active_count(), 1);
            drop(activity);
            assert_eq!(tracker.active_count(), 0);
            drop(call);
            assert!(events.try_recv().is_err());
        }
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn observer_incomplete_classification_retains_the_repair_obligation() {
        let (sink, mut events) = tokio::sync::mpsc::unbounded_channel();
        let (_, receiver) = oneshot::channel();
        let mut call = session(
            SessionState::replaying(ReplayCallHandle::new(OplogIndex::from_u64(17), receiver)),
            sink,
        );
        let (_, pending) = call.take_replay_call().unwrap().begin_resolution();
        let ObserverHistory::Incomplete(pending) =
            call.accept_observer_resolution(pending, ResolutionOutcome::Incomplete)
        else {
            panic!("an incomplete observer must retain its pending repair");
        };
        let counter = Arc::new(AtomicUsize::new(0));
        call.state = pending
            .begin_repair(LiveCallPermit::new(counter.clone()))
            .finish_readiness()
            .into_session();
        assert!(call.is_live());
        drop(call);
        let DropEvent::UnfinishedCancellable { call } = events.try_recv().unwrap() else {
            panic!("live repair must keep its normal cancellation ownership");
        };
        assert_eq!(call.trap_context.retry_from, OplogIndex::from_u64(13));
        assert_eq!(counter.load(Ordering::Acquire), 1);
        drop(call);
        assert_eq!(counter.load(Ordering::Acquire), 0);
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn observer_failed_live_handoff_preserves_normal_drop_semantics() {
        for buffered in [false, true] {
            let (wait, send, disposal) = wait_pair();
            let (sink, mut events) = tokio::sync::mpsc::unbounded_channel();
            let counter = Arc::new(AtomicUsize::new(0));
            let call = session(
                SessionState::executing(
                    CallRecording::Recorded {
                        request_upload: PendingUpload::already_durable(),
                    },
                    LiveCallPermit::new(counter.clone()),
                ),
                sink,
            );
            if buffered {
                assert!(send.send(Ok(ObserverOutcome::Incomplete(call))).is_ok());
                drop(wait);
            } else {
                drop(wait);
                drop(send.send(Ok(ObserverOutcome::Incomplete(call))));
            }
            assert_eq!(disposal.await.unwrap(), Disposal::GuestCancelled);
            let DropEvent::UnfinishedCancellable { call } = events.try_recv().unwrap() else {
                panic!("a failed live handoff must cancel the live observer");
            };
            assert_eq!(counter.load(Ordering::Acquire), 1);
            drop(call);
            assert_eq!(counter.load(Ordering::Acquire), 0);
            assert!(events.try_recv().is_err());
        }
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn observer_store_task_failure_survives_buffered_error_drop_and_closed_receiver() {
        use crate::durable_host::durability::find_durable_call_trap_context;

        for buffered in [true, false] {
            let mut config = wasmtime::Config::new();
            config.concurrency_support(true);
            let engine = wasmtime::Engine::new(&config).unwrap();
            let mut store = wasmtime::Store::new(&engine, ());
            let (wait, send, disposal) = wait_pair();
            let context = wait.context;
            let mut wait = Some(wait);
            if !buffered {
                drop(wait.take());
            }

            // Drain the real Store task even though the root has no result wait. The buffered
            // control keeps its waiter outside the root and never polls its result receiver.
            let result = store
                .run_concurrent_and_drain(async |accessor| -> wasmtime::Result<()> {
                    accessor.spawn(async move |_| {
                        handoff_observer_outcome(
                            Err(WorkerExecutorError::runtime(
                                "injected observer task failure",
                            )),
                            send,
                            context,
                        )
                    })?;
                    Ok(())
                })
                .await;

            if let Some(wait) = wait.take() {
                assert!(
                    !wait.result.is_empty(),
                    "the error must be buffered successfully before the guest discards it"
                );
                drop(wait);
            }
            assert_eq!(disposal.await.unwrap(), Disposal::GuestCancelled);

            let error: anyhow::Error = match result {
                Err(error) => error.into(),
                Ok(result) => {
                    result.unwrap();
                    panic!("the Store lost its observer failure (buffered={buffered})");
                }
            };
            assert_eq!(find_durable_call_trap_context(&error), Some(context));
            assert!(matches!(
                error.root_cause().downcast_ref::<WorkerExecutorError>(),
                Some(WorkerExecutorError::Runtime { details })
                    if details == "injected observer task failure"
            ));
        }
    }

    #[test]
    #[test_r::timeout("10s")]
    async fn observer_successful_handoff_and_failures_preserve_call_context() {
        let (wait, send, disposal) = wait_pair();
        assert!(
            send.send(Ok(ObserverOutcome::Replayed(
                HostResponseGolemToolAwaitInvokeResults {},
                CompletionDelivery::replay_discarded(),
            )))
            .is_ok()
        );
        let ObserverOutcome::Replayed(_, delivery) = wait.wait().await.unwrap() else {
            panic!("a buffered terminal must retain its delivery token");
        };
        assert!(delivery.is_replay_discarded());
        assert!(
            disposal.await.is_err(),
            "successful handoff is not a guest cancellation"
        );

        for explicit in [false, true] {
            let (wait, send, disposal) = wait_pair();
            if explicit {
                assert!(
                    send.send(Err(TerminalCallError::new(
                        WorkerExecutorError::runtime("injected owned failure"),
                        wait.context,
                    )))
                    .is_ok()
                );
            } else {
                drop(send);
            }
            let error = match wait.wait().await {
                Ok(_) => panic!("task failure must be explicit, not a parked cancellation"),
                Err(error) => error,
            };
            assert_eq!(error.context.retry_from, OplogIndex::from_u64(17));
            assert!(disposal.await.is_err());
        }
    }
}

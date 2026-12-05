use super::*;
use crate::api::support::DeletionStageHook;
use anyhow::Context as _;
use futures::FutureExt;
use golem_common::model::InterruptKind;
use golem_common::model::Timestamp;
use golem_common::model::oplog::{AgentError, OplogEntry};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::dsl::{AgentResult, GATE_TIMEOUT, spin_until, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::model::ExecutionStatus;
use golem_worker_executor::workerctx::default::Context as WorkerContext;
use golem_worker_executor_test_utils::assert_worker_error;
use pretty_assertions::assert_eq;
use test_r::test;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::oneshot;

const METHOD: &str = "tcp_collect_p3";
const CHUNK_FUNCTION: &str = "sockets::types::tcp-socket::receive-chunk";
/// A wait suspend grace longer than any test, so a guest wait never suspends on its own.
const UNBOUNDED_WAIT_SUSPEND_GRACE: Duration = Duration::from_secs(3600);
/// The maximum invocation duration when the deadline expires before the quota stop.
const SHORT_INVOCATION_DEADLINE: Duration = Duration::from_secs(5);
/// The maximum invocation duration when the deadline never expires during the test.
const UNBOUNDED_INVOCATION_DEADLINE: Duration = Duration::from_secs(3600);

#[test]
#[timeout("2m")]
async fn monthly_stop_keeps_typed_signal_and_one_pending_tcp_result_durable(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    monthly_stop_pending_tcp(last_unique_id, deps, host_api_tests, true).await
}

#[test]
#[timeout("2m")]
async fn monthly_stop_keeps_typed_signal_and_one_pending_tcp_result_ephemeral(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    monthly_stop_pending_tcp(last_unique_id, deps, host_api_tests, false).await
}

async fn monthly_stop_pending_tcp(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    durable: bool,
) -> anyhow::Result<()> {
    let quota = QuotaSetup::metering_only(Resource::Memory)
        .policy(available_quota_policy())
        .configure(|config| config.agent_sockets.enabled = true)
        .start(deps, last_unique_id)
        .await?;
    let QuotaHarness {
        context,
        registry,
        limits,
        executor,
        policy,
        ..
    } = &quota;
    let component = quota.store(host_api_tests).await?;
    let name = if durable {
        agent_key!("Networking", "cause-freeze")
    } else {
        agent_key!("EphemeralNetworking", "cause-freeze")
    };
    let key = IdempotencyKey::fresh();
    let id = if durable {
        executor
            .start_agent(&component.id, name.clone())
            .await?
            .agent_id
    } else {
        invocation_agent_id(
            executor,
            component.environment_id,
            &name,
            false,
            &key,
            METHOD,
        )
    };
    let owned = OwnedAgentId::new(context.default_environment_id, &id);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let (connected, connection) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        connected.send(()).unwrap();
        let mut byte = [0];
        assert!(matches!(socket.read(&mut byte).await, Ok(0) | Err(_)));
    });
    let invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &name, &key, METHOD, data_value!(port))
                .await
        }
    });
    connection.await?;
    let target = &owned;
    spin_until(GATE_TIMEOUT, "the open receive chunk", move || async move {
        let entries = executor.committed_oplog(target).await?;
        Ok(match entries.starts_of(CHUNK_FUNCTION).first() {
            Some(start) => {
                assert_eq!(entries.call(start.oplog_index).terminal_count(), 0);
                assert_eq!(
                    count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL),
                    (2, 1)
                );
                Ok(())
            }
            None => Err("no receive chunk yet".to_string()),
        })
    })
    .await?;
    let active = executor.production_active_agent(&owned).await.unwrap();
    let worker = active.primary();
    let mut raw = worker.raw_interrupt_for_test();
    let mut helper = worker.await_interrupt_for_test();
    let (failure_selected, release_failure) =
        executor.gate_next_invocation_outcome_append(&id).await;
    assert!(
        matches!(raw.try_recv(), Err(TryRecvError::Empty)),
        "interrupt appeared before capacity exhaustion"
    );
    assert!(helper.as_mut().now_or_never().is_none());
    let mut exhausted = policy.clone();
    exhausted.available_memory_gb_seconds = 0;
    registry.set_policy(exhausted);
    let refresh = tokio::spawn({
        let limits = limits.clone();
        async move { limits.run_batch_for_test().await }
    });
    let quota_stop = worker.await_interrupt_for_test().await;
    assert!(matches!(quota_stop, InterruptKind::Suspend(_)));
    // Request priority is tested on the actual queue. This native case retains the TCP
    // result and ordinary receipt behind real terminal-append backpressure.
    within(
        GATE_TIMEOUT,
        "the selected failure append",
        failure_selected,
    )
    .await??;
    let late = worker.await_interrupt_for_test();
    let mut receipt = published_interrupt_receipt(worker.as_ref()).await?;
    assert!(matches!(receipt.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(raw.recv().await?, quota_stop);
    assert_eq!(helper.await, quota_stop);
    assert_eq!(late.await, quota_stop);
    assert_eq!(worker.await_interrupt_for_test().await, quota_stop);
    assert_eq!(
        worker.selected_owner_failure_for_test().await,
        Some(ToolOwnerFailureMetadata::Lifecycle)
    );
    release_failure.send(false).unwrap();
    receipt.recv().await?;
    worker.join_accepted_stops_for_test().await?;
    server.await?;
    refresh.await?;
    if durable {
        executor
            .wait_for_status(&owned, AgentStatus::Suspended, GATE_TIMEOUT)
            .await?;
        assert!(!invocation.is_finished());
        registry.set_policy(policy.clone());
        limits.run_batch_for_test().await;
        executor.resume(&owned, false).await?;
        let result = invocation.await??.into_typed::<Result<String, String>>()?;
        assert_eq!(result, Err("ErrorCode::ConnectionBroken".to_string()));
        let oplog = executor.get_oplog(&owned, OplogIndex::INITIAL).await?;
        assert_eq!(
            count_agent_invocation_pair_since(&oplog, OplogIndex::INITIAL),
            (2, 2)
        );
    } else {
        let error = invocation
            .await?
            .expect_err("monthly exhaustion must fail ephemeral invocation");
        assert_worker_error!(
            error,
            WorkerExecutorError::InvocationFailed {
                error: AgentError::EphemeralCannotSuspend(cannot_suspend),
                ..
            } if cannot_suspend.reason == "monthly memory exhausted"
        );
        let history = raw_history(worker.as_ref()).await?;
        assert_eq!(
            history.count(|entry| matches!(
                entry,
                OplogEntry::Error {
                    error: AgentError::EphemeralCannotSuspend(_),
                    ..
                }
            )),
            1
        );
        assert_eq!(
            history.count(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. })),
            1,
            "only initialization may finish after monthly failure"
        );
    }
    assert!(matches!(
        receipt.try_recv(),
        Err(TryRecvError::Empty | TryRecvError::Closed)
    ));
    quota.shutdown();
    Ok(())
}

#[test]
#[timeout("2m")]
async fn quota_during_a_guest_wait_and_user_stop_after_selection_keep_one_result_guest_wait(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    guest_wait_or_selected_stop(last_unique_id, deps, agent_counters, false).await
}

#[test]
#[timeout("2m")]
async fn quota_during_a_guest_wait_and_user_stop_after_selection_keep_one_result_after_selection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    guest_wait_or_selected_stop(last_unique_id, deps, agent_counters, true).await
}

async fn guest_wait_or_selected_stop(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_counters: &PrecompiledComponent,
    after_selection: bool,
) -> anyhow::Result<()> {
    let quota = QuotaSetup::metering_only(Resource::Memory)
        .policy(available_quota_policy())
        // The quota stop must find the invocation in its promise wait, not suspended by it.
        .configure(|config| config.suspend.wait_suspend_grace = UNBOUNDED_WAIT_SUSPEND_GRACE)
        .start(deps, last_unique_id)
        .await?;
    let QuotaHarness {
        context,
        registry,
        limits,
        executor,
        policy,
        ..
    } = &quota;
    let component = quota.store(agent_counters).await?;
    let name = agent_key!("Counter", format!("outcome-cutoff-{after_selection}"));
    let id = executor.start_agent(&component.id, name.clone()).await?;
    wait_for_invocation_pair(executor, &id.agent_id, OplogIndex::INITIAL).await?;
    let worker = executor
        .production_active_agent(&id.clone())
        .await
        .unwrap()
        .primary();
    let owned = id.clone();
    let mut selected_write = if after_selection {
        Some(
            executor
                .gate_next_invocation_outcome_append(&id.agent_id)
                .await,
        )
    } else {
        None
    };
    let function = if after_selection {
        "increment"
    } else {
        "increment_after_promise"
    };
    let key = IdempotencyKey::fresh();
    let invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &name, &key, function, data_value!())
                .await
        }
    });
    let promise = if after_selection {
        (&mut selected_write.as_mut().unwrap().0).await?;
        None
    } else {
        Some(wait_for_promise_wait(executor, &id.agent_id).await?)
    };
    let mut raw = after_selection.then(|| worker.raw_interrupt_for_test());
    let receipt;
    let mut expected = None;
    let mut refresh = None;
    if after_selection {
        let kind = InterruptKind::Interrupt(Timestamp::now_utc());
        expected = Some(kind);
        let mut accepted_receipt = worker
            .set_interrupting(kind)
            .await?
            .context("late user stop has no receipt")?;
        within(
            GATE_TIMEOUT,
            "accepted stops",
            worker.join_accepted_stops_for_test(),
        )
        .await??;
        assert!(!invocation.is_finished());
        assert!(matches!(
            accepted_receipt.try_recv(),
            Err(TryRecvError::Empty)
        ));
        receipt = Some(accepted_receipt);
    } else {
        let mut fence = crate::entity_fence_waits::lifecycle_fence(&owned);
        let mut exhausted = policy.clone();
        exhausted.available_memory_gb_seconds = 0;
        registry.set_policy(exhausted);
        refresh = Some(tokio::spawn({
            let limits = limits.clone();
            async move { limits.run_batch_for_test().await }
        }));
        within(GATE_TIMEOUT, "the lifecycle fence", fence.entered()).await??;
        worker.join_accepted_stops_for_test().await?;
        assert_eq!(
            worker.selected_owner_failure_for_test().await,
            Some(ToolOwnerFailureMetadata::Lifecycle)
        );
        // The quota stop is internal and publishes no receipt.
        receipt = None;
    }
    if let Some(selected_write) = selected_write.take() {
        selected_write.1.send(false).unwrap();
    }
    if let Some(raw) = &mut raw {
        assert_eq!(Some(raw.recv().await?), expected);
    }
    if let Some(mut receipt) = receipt {
        receipt.recv().await?;
        assert!(matches!(
            receipt.try_recv(),
            Err(TryRecvError::Empty | TryRecvError::Closed)
        ));
    }
    if !after_selection {
        executor
            .wait_for_status(&id, AgentStatus::Suspended, GATE_TIMEOUT)
            .await?;
        assert!(!invocation.is_finished());
        worker.await_ready_to_process_commands().await?;
        worker.retained_cleanup_for_test().await?;
        assert!(!worker.is_loaded().await);
        refresh.take().unwrap().await?;
        let oplog = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
        assert_eq!(
            count_agent_invocation_pair_since(&oplog, OplogIndex::INITIAL),
            (2, 1)
        );
        registry.set_policy(policy.clone());
        limits.run_batch_for_test().await;
        executor.resume(&id, false).await?;
        if let Some(promise) = &promise {
            executor
                .complete_promise(&context.default_environment_id, promise, Vec::new())
                .await?;
        }
    } else {
        // The receipt reports the Store's acknowledgement after the selected outcome. The
        // generation records `Interrupted` only after it unloads, so a resume before that
        // finds a running worker and changes nothing.
        executor
            .wait_for_status(&id, AgentStatus::Interrupted, GATE_TIMEOUT)
            .await?;
        worker.await_ready_to_process_commands().await?;
        worker.retained_cleanup_for_test().await?;
        assert!(!worker.is_loaded().await);
    }
    let result = invocation.await??;
    assert_eq!(result.into_typed::<u32>()?, 1);
    worker.join_accepted_stops_for_test().await?;
    let oplog = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    assert_eq!(
        count_agent_invocation_pair_since(&oplog, OplogIndex::INITIAL),
        (2, 2)
    );
    let same_result = executor
        .invoke_and_await_agent_with_key(&component, &name, &key, function, data_value!())
        .await?;
    assert_eq!(same_result.into_typed::<u32>()?, 1);
    let again = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    assert_eq!(
        count_agent_invocation_pair_since(&again, OplogIndex::INITIAL),
        (2, 2)
    );
    executor.resume(&id, false).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &name, "increment", data_value!())
            .await?
            .into_typed::<u32>()?,
        2,
        "fresh work must continue from the single retained effect"
    );
    assert_eq!(
        count_agent_invocation_pair_since(
            &executor.get_oplog(&id, OplogIndex::INITIAL).await?,
            OplogIndex::INITIAL
        ),
        (3, 3)
    );
    quota.shutdown();
    Ok(())
}

#[test]
#[timeout("2m")]
async fn quota_stop_preserves_selected_independent_guest_failure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let quota = QuotaSetup::metering_only(Resource::Memory)
        .policy(available_quota_policy())
        .start(deps, last_unique_id)
        .await?;
    let QuotaHarness {
        registry,
        limits,
        executor,
        policy,
        ..
    } = &quota;
    let component = quota.store(agent_counters).await?;
    let name = agent_key!("FailingCounter", "monthly-selected-failure");
    let id = executor.start_agent(&component.id, name.clone()).await?;
    wait_for_invocation_pair(executor, &id.agent_id, OplogIndex::INITIAL).await?;
    let worker = executor
        .production_active_agent(&id.clone())
        .await
        .unwrap()
        .primary();
    let (at_outcome, release_outcome) = executor
        .gate_next_invocation_outcome_append(&id.agent_id)
        .await;
    let key = IdempotencyKey::fresh();
    let invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &name, &key, "add", data_value!(11u64))
                .await
        }
    });
    at_outcome.await?;
    let mut exhausted = policy.clone();
    exhausted.available_memory_gb_seconds = 0;
    registry.set_policy(exhausted);
    let refresh = tokio::spawn({
        let limits = limits.clone();
        async move { limits.run_batch_for_test().await }
    });
    let mut receipt = published_interrupt_receipt(worker.as_ref()).await?;
    assert!(matches!(receipt.try_recv(), Err(TryRecvError::Empty)));
    release_outcome.send(false).unwrap();
    let error = invocation
        .await?
        .expect_err("genuine guest trap must survive quota stop");
    assert_worker_error!(
        error,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::DeterministicTrap(_),
            ..
        },
        "the genuine guest trap, not the quota stop"
    );
    within(GATE_TIMEOUT, "the interrupt receipt", receipt.recv()).await??;
    worker.join_accepted_stops_for_test().await?;
    wait_unloaded(&worker, "the stopped worker unload").await?;
    worker.retained_cleanup_for_test().await?;
    refresh.await?;
    let history = raw_history(worker.as_ref()).await?;
    let errors = history.errors();
    assert!(
        matches!(errors.as_slice(), [AgentError::DeterministicTrap(_)]),
        "{errors:?}"
    );
    assert_eq!(
        history.count(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. })),
        1
    );
    assert_eq!(history.suspends(), 0);
    assert!(matches!(
        receipt.try_recv(),
        Err(TryRecvError::Empty | TryRecvError::Closed)
    ));
    quota.shutdown();
    Ok(())
}

macro_rules! deadline_selection_test {
    ($name:ident, $durable:literal, $timeout_first:literal, $success_first:literal) => {
        #[test]
        #[timeout("2m")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            deadline_selection(
                last_unique_id,
                deps,
                host_api_tests,
                $durable,
                $timeout_first,
                $success_first,
            )
            .await
        }
    };
}

deadline_selection_test!(
    durable_quota_stop_and_invocation_deadline_selection_quota_first,
    true,
    false,
    false
);
deadline_selection_test!(
    durable_quota_stop_and_invocation_deadline_selection_timeout_first,
    true,
    true,
    false
);
deadline_selection_test!(
    durable_quota_stop_and_invocation_deadline_selection_success_first,
    true,
    false,
    true
);
deadline_selection_test!(
    ephemeral_quota_stop_and_invocation_deadline_selection_quota_first,
    false,
    false,
    false
);
deadline_selection_test!(
    ephemeral_quota_stop_and_invocation_deadline_selection_timeout_first,
    false,
    true,
    false
);
deadline_selection_test!(
    ephemeral_quota_stop_and_invocation_deadline_selection_success_first,
    false,
    false,
    true
);

async fn deadline_selection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    durable: bool,
    timeout_first: bool,
    success_first: bool,
) -> anyhow::Result<()> {
    let mut case = DeadlineSelection::start(
        last_unique_id,
        deps,
        host_api_tests,
        durable,
        timeout_first,
        success_first,
    )
    .await?;
    let stopped = case.stop().await?;
    case.check_outcome(stopped).await
}

/// A pending TCP receive whose monthly quota stop races the invocation deadline or the
/// invocation's success, in one ordering.
struct DeadlineSelection {
    component: ComponentDto,
    name: ParsedAgentKey,
    key: IdempotencyKey,
    id: AgentId,
    owned: OwnedAgentId,
    port: u16,
    durable: bool,
    timeout_first: bool,
    success_first: bool,
    worker: Arc<Worker<WorkerContext>>,
    socket: TcpStream,
    _listener: TcpListener,
    invocation: JoinHandle<anyhow::Result<AgentResult>>,
    /// The last field, so the executor drops after the worker and the sockets.
    quota: QuotaHarness,
}

/// What the stopped worker left.
struct StoppedSelection {
    history: RawHistory,
    receipt: broadcast::Receiver<()>,
}

impl DeadlineSelection {
    /// Starts the executor and the invocation, and waits until its receive chunk is open.
    async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        host_api_tests: &PrecompiledComponent,
        durable: bool,
        timeout_first: bool,
        success_first: bool,
    ) -> anyhow::Result<Self> {
        let quota = QuotaSetup::metering_only(Resource::Memory)
            .policy(available_quota_policy())
            .configure(move |config| {
                config.agent_sockets.enabled = true;
                config.limits.max_invocation_duration = Some(if timeout_first {
                    SHORT_INVOCATION_DEADLINE
                } else {
                    UNBOUNDED_INVOCATION_DEADLINE
                });
                config.retry.max_attempts = 1;
            })
            .start(deps, last_unique_id)
            .await?;
        let executor = &quota.executor;
        let component = quota.store(host_api_tests).await?;
        let name = if durable {
            agent_key!("Networking", format!("deadline-cutoff-{timeout_first}"))
        } else {
            agent_key!(
                "EphemeralNetworking",
                format!("deadline-cutoff-{timeout_first}")
            )
        };
        let key = IdempotencyKey::fresh();
        let id = if durable {
            executor
                .start_agent(&component.id, name.clone())
                .await?
                .agent_id
        } else {
            invocation_agent_id(
                executor,
                component.environment_id,
                &name,
                false,
                &key,
                METHOD,
            )
        };
        let owned = OwnedAgentId::new(quota.context.default_environment_id, &id);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let invocation = tokio::spawn({
            let executor = executor.clone();
            let component = component.clone();
            let name = name.clone();
            let key = key.clone();
            async move {
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &name,
                        &key,
                        METHOD,
                        data_value!(port),
                    )
                    .await
            }
        });
        let (socket, _) = listener.accept().await?;
        let worker = executor
            .production_active_agent(&owned)
            .await
            .unwrap()
            .primary();
        let target = &owned;
        spin_until(GATE_TIMEOUT, "the open receive chunk", move || async move {
            let entries = executor.committed_oplog(target).await?;
            Ok(match entries.starts_of(CHUNK_FUNCTION).first() {
                Some(start) => {
                    assert_eq!(entries.call(start.oplog_index).terminal_count(), 0);
                    Ok(())
                }
                None => Err("no receive chunk yet".to_string()),
            })
        })
        .await?;
        Ok(Self {
            component,
            name,
            key,
            id,
            owned,
            port,
            durable,
            timeout_first,
            success_first,
            worker,
            socket,
            _listener: listener,
            invocation,
            quota,
        })
    }

    /// Lets the deadline or the success go first as the ordering says, exhausts the monthly
    /// memory, releases the selected outcome and waits until the stopped worker is cleaned up.
    async fn stop(&mut self) -> anyhow::Result<StoppedSelection> {
        let executor = &self.quota.executor;
        let worker = &self.worker;
        let committed_prefix = executor.stored_oplog(&self.id).await;
        let selected_first = self.timeout_first || self.success_first;
        let mut raw = worker.raw_interrupt_for_test();
        let (at_outcome, release_outcome) =
            executor.gate_next_invocation_outcome_append(&self.id).await;
        if self.timeout_first {
            let deadline_interrupt =
                within(GATE_TIMEOUT, "the deadline interrupt", raw.recv()).await??;
            assert!(
                matches!(deadline_interrupt, InterruptKind::Interrupt(_)),
                "configured deadline expiry must emit one Interrupt: {deadline_interrupt:?}"
            );
            assert!(matches!(raw.try_recv(), Err(TryRecvError::Empty)));
        }
        if self.success_first {
            self.socket.shutdown().await?;
        }
        let mut at_outcome = Some(at_outcome);
        if selected_first {
            at_outcome.take().unwrap().await?;
        }
        if self.timeout_first {
            assert!(matches!(
                &*worker
                    .owner_runtime_resources()
                    .execution_status()
                    .read()
                    .unwrap(),
                ExecutionStatus::Running { .. }
            ));
        }
        let mut exhausted = self.quota.policy.clone();
        exhausted.available_memory_gb_seconds = 0;
        self.quota.registry.set_policy(exhausted);
        let refresh = tokio::spawn({
            let limits = self.quota.limits.clone();
            async move { limits.run_batch_for_test().await }
        });
        let quota_stop = worker.await_interrupt_for_test().await;
        assert!(matches!(quota_stop, InterruptKind::Suspend(_)));
        let mut receipt = published_interrupt_receipt(worker.as_ref()).await?;
        if !selected_first {
            within(
                GATE_TIMEOUT,
                "the selected outcome append",
                at_outcome.take().unwrap(),
            )
            .await??;
        }
        assert!(matches!(receipt.try_recv(), Err(TryRecvError::Empty)));
        // The callback retains its actual append, not a separate writer receipt. Stop signalling
        // may overlap persistence, but invocation result notification still follows commit.
        if selected_first {
            within(
                GATE_TIMEOUT,
                "accepted stops",
                worker.join_accepted_stops_for_test(),
            )
            .await??;
            assert!(matches!(receipt.try_recv(), Err(TryRecvError::Empty)));
        }
        release_outcome.send(false).unwrap();
        within(GATE_TIMEOUT, "the interrupt receipt", receipt.recv()).await??;
        assert_eq!(raw.recv().await?, quota_stop);
        worker.join_accepted_stops_for_test().await?;
        refresh.await?;
        let mut byte = [0];
        assert!(matches!(
            within(
                GATE_TIMEOUT,
                "the socket close",
                self.socket.read(&mut byte)
            )
            .await?,
            Ok(0) | Err(_)
        ));
        wait_unloaded(worker, "the stopped worker unload").await?;
        worker.retained_cleanup_for_test().await?;
        let history = raw_history(worker.as_ref()).await?;
        let raw_after_stop = executor.stored_oplog(&self.id).await;
        assert!(raw_after_stop.len() >= committed_prefix.len());
        assert_eq!(
            &raw_after_stop[..committed_prefix.len()],
            committed_prefix.as_slice()
        );
        Ok(StoppedSelection { history, receipt })
    }

    /// Checks that the ordering's selected outcome is the recorded one.
    async fn check_outcome(&mut self, stopped: StoppedSelection) -> anyhow::Result<()> {
        let StoppedSelection {
            history,
            mut receipt,
        } = stopped;
        let executor = &self.quota.executor;
        let errors = history.errors();
        let suspends = history.suspends();
        assert_eq!(
            history.count(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. })),
            if self.success_first { 2 } else { 1 }
        );
        if self.success_first {
            // The success is recorded at the export's return, so the late stop lands in the
            // drain of the invocation's background work. A durable agent suspends; an ephemeral
            // agent cannot suspend, so the stop fails the agent. Neither failure names the
            // invocation or replaces its recorded result, and the drain does not settle.
            if self.durable {
                assert!(
                    errors.is_empty(),
                    "late monthly stop overwrote success: {errors:?}"
                );
            } else {
                assert!(
                    matches!(errors.as_slice(), [AgentError::EphemeralCannotSuspend(_)]),
                    "late monthly stop must fail only the ephemeral agent: {errors:?}"
                );
                assert_eq!(suspends, 0);
            }
            let entries = &history.entries;
            assert!(
                !entries.values().any(|entry| matches!(
                    entry,
                    OplogEntry::Error {
                        invocation_id: Some(_),
                        ..
                    }
                )),
                "a failure after the result names no invocation"
            );
            let method = entries
                .values()
                .filter_map(|entry| match entry {
                    OplogEntry::AgentInvocationStarted { invocation_id, .. } => Some(invocation_id),
                    _ => None,
                })
                .next_back()
                .expect("the method started");
            assert!(
                entries.values().any(|entry| matches!(
                    entry,
                    OplogEntry::AgentInvocationFinished { invocation_id, awaits_settlement: true, .. }
                        if invocation_id == method
                )),
                "the method's success is recorded at its export's return"
            );
            assert!(
                !entries.values().any(|entry| matches!(
                    entry,
                    OplogEntry::AgentInvocationSettled { invocation_id, .. } if invocation_id == method
                )),
                "the stopped drain does not settle"
            );
            let result = (&mut self.invocation)
                .await??
                .into_typed::<Result<String, String>>()?;
            assert_eq!(result, Ok(String::new()));
            let repeated = executor
                .invoke_and_await_agent_with_key(
                    &self.component,
                    &self.name,
                    &self.key,
                    METHOD,
                    data_value!(self.port),
                )
                .await?
                .into_typed::<Result<String, String>>()?;
            assert_eq!(repeated, result);
            let after = raw_history(self.worker.as_ref()).await?;
            assert_eq!(
                after.count(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. })),
                2
            );
        } else if self.timeout_first {
            assert!(
                matches!(errors.as_slice(), [AgentError::InternalError(message)]
                    if message == "invocation exceeded the configured maximum invocation duration of 5s"),
                "{errors:?}"
            );
            assert_eq!(suspends, 0);
            assert!((&mut self.invocation).await?.is_err());
        } else if self.durable {
            assert!(
                errors.is_empty(),
                "accepted monthly stop lost to deadline: {errors:?}"
            );
            assert_eq!(suspends, 1);
            assert!(!self.invocation.is_finished());
            self.quota.registry.set_policy(self.quota.policy.clone());
            self.quota.limits.run_batch_for_test().await;
            executor.resume(&self.owned, false).await?;
            let result = (&mut self.invocation)
                .await??
                .into_typed::<Result<String, String>>()?;
            assert_eq!(result, Err("ErrorCode::ConnectionBroken".to_string()));
        } else {
            assert!(
                matches!(errors.as_slice(), [AgentError::EphemeralCannotSuspend(_)]),
                "accepted monthly stop lost to deadline: {errors:?}"
            );
            assert_eq!(suspends, 0);
            assert!((&mut self.invocation).await?.is_err());
        }
        assert!(matches!(
            receipt.try_recv(),
            Err(TryRecvError::Empty | TryRecvError::Closed)
        ));
        self.quota.shutdown();
        Ok(())
    }
}

/// A simulated crash during the stop of a quota suspension finds the stop claimed. The interrupt
/// queue refuses its restart, so it writes no `Control`. The same request after the stop is
/// accepted and recorded.
#[test]
#[timeout("2m")]
async fn a_simulated_crash_that_a_quota_stop_refuses_writes_no_record(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::ControlAction;

    let policy = available_quota_policy();
    let registry = Arc::new(MutableResourceLimitsRegistry::new(policy.clone()));
    let shutdown = CancellationToken::new();
    let metering = ResourceUsageMeteringConfig {
        compute: false,
        memory: true,
        filesystem: false,
    };
    let limits = ResourceLimitsGrpc::new(
        registry.clone(),
        Duration::from_secs(3600),
        Duration::ZERO,
        metering,
        shutdown.clone(),
    );
    let context = TestContext::new(last_unique_id);
    // The test context, unlike the production one, runs the deletion hook that holds the stop.
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                config.resource_usage_metering = metering;
                // The quota stop must find the agent in its sleep, not suspended by it.
                config.suspend.suspend_after = Duration::from_secs(3600);
            })),
            resource_limits: Some(limits.clone()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent = agent_key!("Counter", "simulated-crash-during-quota-stop");
    let id = executor.start_agent(&component.id, agent.clone()).await?;
    let hook = Arc::new(DeletionStageHook::observing(id.clone()).with_cleanup_gate());
    executor.set_worker_deletion_hook(hook.clone());
    let _call = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &agent,
                    "sleep_and_increment",
                    data_value!(120_000u32),
                )
                .await
        }
    });
    executor
        .wait_for_status(&id, AgentStatus::Running, Duration::from_secs(20))
        .await?;

    // The quota stop claims its suspension and holds the claim while it unloads the agent.
    let mut exhausted = policy.clone();
    exhausted.available_memory_gb_seconds = 0;
    registry.set_policy(exhausted);
    let refresh = tokio::spawn({
        let limits = limits.clone();
        async move { limits.run_batch_for_test().await }
    });
    tokio::time::timeout(Duration::from_secs(20), hook.wait_until_cleanup_gated()).await??;
    tokio::time::timeout(
        Duration::from_secs(20),
        executor
            .as_requester(callers::user("https://idp.example", "alice"))
            .simulated_crash(&id),
    )
    .await
    .context("the simulated crash waits for no unload")??;
    hook.release_cleanup();
    executor
        .wait_for_status(&id, AgentStatus::Suspended, Duration::from_secs(20))
        .await?;
    refresh.await?;
    let controls = |oplog: Vec<OplogEntry>| {
        oplog
            .into_iter()
            .filter_map(|entry| match entry {
                OplogEntry::Control {
                    requester, action, ..
                } => Some((*requester, action)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        controls(executor.stored_oplog(&id.agent_id).await),
        vec![],
        "no record for a refused simulated crash"
    );

    registry.set_policy(policy);
    limits.run_batch_for_test().await;
    let bob = callers::user("https://idp.example", "bob");
    executor
        .as_requester(bob.clone())
        .simulated_crash(&id)
        .await?;
    let records = controls(executor.stored_oplog(&id.agent_id).await);
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].0, bob);
    assert!(matches!(records[0].1, ControlAction::SimulateCrash(_)));
    shutdown.cancel();
    Ok(())
}

/// A simulated crash while a quota suspension is pending, before the invocation loop claims it,
/// is refused by the interrupt queue and writes no `Control`.
#[test]
#[timeout("2m")]
async fn a_simulated_crash_that_a_pending_quota_stop_refuses_writes_no_record(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let policy = available_quota_policy();
    let registry = Arc::new(MutableResourceLimitsRegistry::new(policy.clone()));
    let shutdown = CancellationToken::new();
    let metering = ResourceUsageMeteringConfig {
        compute: false,
        memory: true,
        filesystem: false,
    };
    let limits = ResourceLimitsGrpc::new(
        registry.clone(),
        Duration::from_secs(3600),
        Duration::ZERO,
        metering,
        shutdown.clone(),
    );
    let context = TestContext::new(last_unique_id);
    let executor = start_with_resource_limits_and_configure(
        deps,
        &context,
        limits.clone(),
        Arc::new(move |config| config.resource_usage_metering = metering),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent = agent_key!("Counter", "simulated-crash-during-pending-quota-stop");
    let id = executor.start_agent(&component.id, agent.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &agent, "increment", data_value!())
        .await?;
    let worker = executor
        .production_active_agent(&id)
        .await
        .unwrap()
        .primary();

    // The held outcome append keeps the invocation loop from claiming the quota stop.
    let (entered, release) = executor
        .gate_next_invocation_outcome_append(&id.agent_id)
        .await;
    let invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let agent = agent.clone();
        async move {
            executor
                .invoke_and_await_agent(&component, &agent, "increment", data_value!())
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(20), entered).await??;
    let mut exhausted = policy.clone();
    exhausted.available_memory_gb_seconds = 0;
    registry.set_policy(exhausted);
    let refresh = tokio::spawn({
        let limits = limits.clone();
        async move { limits.run_batch_for_test().await }
    });
    tokio::time::timeout(Duration::from_secs(20), async {
        while !worker.terminal_interrupt_pending_for_test() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the quota stop is pending")?;
    executor
        .as_requester(callers::user("https://idp.example", "alice"))
        .simulated_crash(&id)
        .await?;
    assert!(worker.terminal_interrupt_pending_for_test());
    release.send(false).unwrap();
    let _ = invocation.await?;
    executor
        .wait_for_status(&id, AgentStatus::Suspended, Duration::from_secs(20))
        .await?;
    refresh.await?;
    let controls = executor
        .stored_oplog(&id.agent_id)
        .await
        .into_iter()
        .filter(|entry| matches!(entry, OplogEntry::Control { .. }))
        .collect::<Vec<_>>();
    assert!(
        controls.is_empty(),
        "no record for a refused simulated crash: {controls:?}"
    );
    shutdown.cancel();
    Ok(())
}

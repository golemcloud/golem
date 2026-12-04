use super::*;
use golem_common::model::oplog::AgentError;
use golem_common::model::oplog::PublicOplogEntryWithIndex;
use golem_common::model::{InterruptKind, Timestamp};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::dsl::{AgentResult, SETTLE_TIMEOUT, spin_until, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::golem_config::SnapshotPolicy;
use golem_worker_executor_test_utils::assert_worker_error;
use pretty_assertions::assert_eq;
use test_r::test;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::api::interruption::support::available_quota_policy;

const COLLECT_METHOD: &str = "tcp_collect_p3";
const RECEIVE: &str = "sockets::types::tcp-socket::receive";
const RECEIVE_CHUNK: &str = "sockets::types::tcp-socket::receive-chunk";
/// How long the silent socket may stay open before the memory stop closes it, when the
/// monthly monitor's 30-second tick delivers the stop.
const MONITOR_TICK_TIMEOUT: Duration = Duration::from_secs(45);

/// The indexes of the `Start` entries of `function_name` after `boundary`.
fn starts_after(
    oplog: &[PublicOplogEntryWithIndex],
    function_name: &str,
    boundary: OplogIndex,
) -> Vec<OplogIndex> {
    oplog
        .starts_of(function_name)
        .into_iter()
        .map(|entry| entry.oplog_index)
        .filter(|index| *index > boundary)
        .collect()
}

/// The indexes of the `receive-chunk` `Start` entries.
fn chunk_starts(oplog: &[PublicOplogEntryWithIndex]) -> Vec<OplogIndex> {
    oplog
        .starts_of(RECEIVE_CHUNK)
        .into_iter()
        .map(|entry| entry.oplog_index)
        .collect()
}

/// A P3 TCP receive on a silent peer while monthly memory runs out, either through a policy
/// refresh or through the monitor tick.
struct SilentTcp {
    invocation: JoinHandle<anyhow::Result<AgentResult>>,
    worker_id: OwnedAgentId,
    before_invocation: Option<OplogIndex>,
    accepted_connections: Arc<AtomicUsize>,
    durable: bool,
    tick: bool,
    available_policy: MonthlyResourcePolicy,
    executor: TestWorkerExecutor,
    context: TestContext,
    resource_limits_grpc: Arc<ResourceLimitsGrpc>,
    registry: Arc<MutableResourceLimitsRegistry>,
}

/// The open receive parent and chunk Starts of the silent invocation.
struct SilentReceive {
    receive_start: OplogIndex,
    chunk_start: OplogIndex,
}

async fn memory_quota_exhaustion_interrupts_silent_tcp(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    agent_type: &str,
    durable: bool,
    tick: bool,
) -> anyhow::Result<()> {
    let available_policy = available_quota_policy();
    let mut initial_policy = available_policy.clone();
    if tick {
        initial_policy.available_memory_gb_seconds = 0;
        initial_policy.available_memory_byte_nanoseconds_remainder = 50_000_000_000_000_000;
    }
    let registry = Arc::new(MutableResourceLimitsRegistry::new(initial_policy));
    let metering = ResourceUsageMeteringConfig {
        compute: false,
        memory: true,
        filesystem: false,
    };
    let shutdown = CancellationToken::new();
    let resource_limits_grpc = ResourceLimitsGrpc::new(
        registry.clone(),
        UNBOUNDED_BATCH_INTERVAL,
        Duration::ZERO,
        metering,
        shutdown.clone(),
    );
    let resource_limits: Arc<dyn ResourceLimits> = resource_limits_grpc.clone();
    let context = TestContext::new(last_unique_id);
    let executor = start_with_resource_limits_and_configure(
        deps,
        &context,
        resource_limits,
        Arc::new(move |config| {
            config.agent_sockets.enabled = true;
            config.resource_usage_metering = metering;
        }),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let (connected_tx, connected_rx) = oneshot::channel();
    let (closed_tx, closed_rx) = oneshot::channel();
    let accepted_connections = Arc::new(AtomicUsize::new(0));
    let server_accepted_connections = accepted_connections.clone();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        server_accepted_connections.fetch_add(1, Ordering::SeqCst);
        let _ = connected_tx.send(());
        let mut byte = [0u8; 1];
        let _ = closed_tx.send(matches!(stream.read(&mut byte).await, Ok(0)));
    });

    let agent_id = match agent_type {
        "Networking" => agent_key!("Networking", format!("monthly-memory-silent-tcp-{durable}")),
        "EphemeralNetworking" => agent_key!(
            "EphemeralNetworking",
            format!("monthly-memory-silent-tcp-{durable}")
        ),
        _ => unreachable!("unexpected networking agent type"),
    };
    let invocation_key = IdempotencyKey::fresh();
    let (worker_id, before_invocation) = if durable {
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        wait_for_invocation_pair(&executor, &worker_id.agent_id, OplogIndex::INITIAL).await?;
        let before_invocation = executor.oplog_max_index(&worker_id).await?;
        (worker_id, Some(before_invocation))
    } else {
        (
            crate::agent::ephemeral_agent_id(
                &executor,
                component.environment_id,
                &agent_id,
                &invocation_key,
                COLLECT_METHOD,
            ),
            None,
        )
    };
    let invocation = {
        let executor = executor.clone();
        let component = component.clone();
        let agent_id = agent_id.clone();
        let invocation_key = invocation_key.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &agent_id,
                    &invocation_key,
                    COLLECT_METHOD,
                    data_value!(port),
                )
                .await
        })
    };
    within(SETTLE_TIMEOUT, "first TCP connection", connected_rx).await??;

    let mut scenario = SilentTcp {
        invocation,
        worker_id,
        before_invocation,
        accepted_connections,
        durable,
        tick,
        available_policy,
        executor,
        context,
        resource_limits_grpc,
        registry,
    };
    let silent = scenario.reach_silent_receive().await?;
    let admitted_revision = scenario.admitted_revision().await;
    if !tick {
        scenario.apply_exhausted_policy().await?;
    }

    assert!(
        within(MONITOR_TICK_TIMEOUT, "silent TCP socket closure", closed_rx).await??,
        "monthly memory exhaustion must close the silent TCP socket"
    );
    server.await?;
    assert_eq!(
        scenario.accepted_connections.load(Ordering::SeqCst),
        1,
        "completed connect replay must not open a second external connection"
    );

    if durable {
        scenario.recover_durable(&silent, admitted_revision).await?;
    } else {
        scenario.fail_ephemeral().await?;
    }

    shutdown.cancel();
    Ok(())
}

impl SilentTcp {
    /// Waits until the receive parent and its chunk Start are committed and open, with the
    /// invocation admitted but unfinished.
    async fn reach_silent_receive(&self) -> anyhow::Result<SilentReceive> {
        let executor = &self.executor;
        let worker_id = &self.worker_id;
        let durable = self.durable;
        let invocation_boundary = self.before_invocation.unwrap_or(OplogIndex::INITIAL);
        let (receive_start, chunk_start) =
            spin_until(SETTLE_TIMEOUT, "open silent receive", move || async move {
                if executor.commit_oplog(&worker_id.agent_id).await.is_err() {
                    return Ok(Err("oplog commit failed".to_string()));
                }
                let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
                let receive_starts = starts_after(&oplog, RECEIVE, invocation_boundary);
                let chunk_starts = starts_after(&oplog, RECEIVE_CHUNK, invocation_boundary);
                let invocation_pairs =
                    count_agent_invocation_pair_since(&oplog, invocation_boundary);
                if receive_starts.len() == 1 && chunk_starts.len() == 1 {
                    assert!(
                        oplog.call(receive_starts[0]).terminal_count() == 0,
                        "the silent receive parent must remain open before quota interruption"
                    );
                    assert!(
                        oplog.call(chunk_starts[0]).terminal_count() == 0,
                        "the silent receive chunk must remain open before quota interruption"
                    );
                    let expected_invocation_pairs = if durable { (1, 0) } else { (2, 1) };
                    assert_eq!(
                        invocation_pairs,
                        expected_invocation_pairs,
                        "the silent TCP invocation must be admitted but unfinished before quota interruption"
                    );
                    return Ok(Ok((receive_starts[0], chunk_starts[0])));
                }
                Ok(Err(format!(
                    "{} receive and {} chunk Starts",
                    receive_starts.len(),
                    chunk_starts.len()
                )))
            })
            .await?;
        Ok(SilentReceive {
            receive_start,
            chunk_start,
        })
    }

    /// The policy revision the admitted account initialized with.
    async fn admitted_revision(&self) -> u64 {
        assert_eq!(self.accepted_connections.load(Ordering::SeqCst), 1);
        self.resource_limits_grpc
            .initialized_policy_revision_for_test(self.context.account_id)
            .await
            .expect("the admitted account must have initialized limits")
    }

    /// Sets the policy with no memory left, and waits until the account entry applied it.
    async fn apply_exhausted_policy(&self) -> anyhow::Result<()> {
        let exhausted_revision = self.registry.current_limits().monthly_policy_revision + 1;
        let mut exhausted_policy = self.available_policy.clone();
        exhausted_policy.available_memory_gb_seconds = 0;
        let (refresh_started, refresh_release) = self.registry.delay_next_policy(exhausted_policy);
        let exhausted_refresh = {
            let resource_limits_grpc = self.resource_limits_grpc.clone();
            tokio::spawn(async move { resource_limits_grpc.run_batch_for_test().await })
        };
        within(
            SETTLE_TIMEOUT,
            "exhausted policy refresh start",
            refresh_started.acquire(),
        )
        .await??
        .forget();
        refresh_release.add_permits(1);
        within(
            SETTLE_TIMEOUT,
            "exhausted policy refresh",
            exhausted_refresh,
        )
        .await??;
        assert_eq!(
            self.resource_limits_grpc
                .initialized_policy_revision_for_test(self.context.account_id)
                .await,
            Some(exhausted_revision),
            "the target account entry must apply the exhausted Registry revision"
        );
        Ok(())
    }

    /// The durable worker suspends with both receive Starts open, settles its memory usage,
    /// and after a recovered policy the retained invocation reports the lost session under
    /// the original Starts.
    async fn recover_durable(
        &mut self,
        silent: &SilentReceive,
        admitted_revision: u64,
    ) -> anyhow::Result<()> {
        let executor = &self.executor;
        let worker_id = &self.worker_id;
        let registry = &self.registry;
        let resource_limits_grpc = &self.resource_limits_grpc;
        executor
            .wait_for_status(worker_id, AgentStatus::Suspended, SETTLE_TIMEOUT)
            .await?;

        let before_invocation = self
            .before_invocation
            .expect("durable invocation has an oplog boundary");
        let before_resume = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
        let committed_prefix = executor.stored_oplog(&worker_id.agent_id).await;
        assert_eq!(
            count_agent_invocation_pair_since(&before_resume, before_invocation),
            (1, 0),
            "the retained invocation must remain unfinished while suspended"
        );
        for interrupted_start in [silent.receive_start, silent.chunk_start] {
            assert!(before_resume.call(interrupted_start).ends.is_empty());
            assert!(
                before_resume
                    .call(interrupted_start)
                    .cancellations
                    .is_empty()
            );
        }

        if self.tick {
            // A policy boundary flushes the sub-unit remainder retained in the account accumulator.
            registry.set_policy(self.available_policy.clone());
            resource_limits_grpc.run_batch_for_test().await;
        }
        resource_limits_grpc.run_batch_for_test().await;
        let settled_usage = registry.applied_memory_byte_nanoseconds();
        assert!(
            settled_usage > 0,
            "the interrupted window must settle memory usage"
        );
        assert!(
            registry.applied_memory_byte_nanoseconds_at_revision(admitted_revision) > 0,
            "memory settlement must retain admitted policy revision {admitted_revision}"
        );
        let admitted_period = self.available_policy.period;
        assert!(registry.applied_updates().iter().any(|update| {
            update.monthly_policy_revision == admitted_revision
                && update.period == admitted_period
                && (update.memory_gb_seconds_delta > 0
                    || update.memory_byte_nanoseconds_remainder > 0)
        }));
        resource_limits_grpc.run_batch_for_test().await;
        assert_eq!(
            registry.applied_memory_byte_nanoseconds(),
            settled_usage,
            "a second batch must not accrue memory after physical cleanup"
        );

        let recovered_revision = registry.current_limits().monthly_policy_revision + 1;
        let (recovery_started, recovery_release) =
            registry.delay_next_policy(self.available_policy.clone());
        let recovery_refresh = {
            let resource_limits_grpc = resource_limits_grpc.clone();
            tokio::spawn(async move { resource_limits_grpc.run_batch_for_test().await })
        };
        within(
            SETTLE_TIMEOUT,
            "recovered policy refresh start",
            recovery_started.acquire(),
        )
        .await??
        .forget();
        recovery_release.add_permits(1);
        within(SETTLE_TIMEOUT, "recovered policy refresh", recovery_refresh).await??;
        assert_eq!(
            resource_limits_grpc
                .initialized_policy_revision_for_test(self.context.account_id)
                .await,
            Some(recovered_revision),
            "the target account entry must apply the recovered Registry revision"
        );
        executor.resume(worker_id, false).await?;
        let recovered = within(
            SETTLE_TIMEOUT,
            "retained invocation result",
            &mut self.invocation,
        )
        .await???;
        let recovered = recovered.into_typed::<Result<String, String>>()?;
        assert_eq!(recovered, Err("ErrorCode::ConnectionBroken".to_string()));
        executor
            .wait_for_status(worker_id, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;

        let after_resume = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
        let raw_after_resume = executor.stored_oplog(&worker_id.agent_id).await;
        assert!(raw_after_resume.len() >= committed_prefix.len());
        assert_eq!(
            &raw_after_resume[..committed_prefix.len()],
            committed_prefix.as_slice()
        );
        assert_eq!(
            count_agent_invocation_pair_since(&after_resume, before_invocation),
            (1, 1),
            "recovery must commit one retained invocation terminal"
        );
        assert!(
            !after_resume
                .iter()
                .any(|entry| entry.oplog_index > before_invocation
                    && matches!(entry.entry, PublicOplogEntry::Revert(_)))
        );
        for (function_name, interrupted_start) in [
            (RECEIVE, silent.receive_start),
            (RECEIVE_CHUNK, silent.chunk_start),
        ] {
            let starts = starts_after(&after_resume, function_name, before_invocation);
            assert_eq!(
                starts,
                vec![interrupted_start],
                "{function_name} must retain its original Start"
            );
            let call = after_resume.call(interrupted_start);
            assert_eq!(
                call.ends.len(),
                1,
                "{function_name} must settle under its original Start once"
            );
            assert!(call.cancellations.is_empty());
        }
        assert_eq!(self.accepted_connections.load(Ordering::SeqCst), 1);
        Ok(())
    }

    /// The ephemeral invocation fails with the memory exhaustion error.
    async fn fail_ephemeral(&mut self) -> anyhow::Result<()> {
        let error = within(
            SETTLE_TIMEOUT,
            "ephemeral invocation failure",
            &mut self.invocation,
        )
        .await??
        .expect_err("ephemeral monthly memory exhaustion must fail the invocation");
        assert_worker_error!(
            error,
            WorkerExecutorError::InvocationFailed {
                error: AgentError::EphemeralCannotSuspend(cannot_suspend),
                ..
            } if cannot_suspend.reason == "monthly memory exhausted"
        );
        self.executor
            .wait_for_status(&self.worker_id, AgentStatus::Failed, SETTLE_TIMEOUT)
            .await?;
        Ok(())
    }
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
#[test_r::tag(group5)]
async fn durable_memory_quota_exhaustion_interrupts_silent_tcp_and_recovers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    memory_quota_exhaustion_interrupts_silent_tcp(
        last_unique_id,
        deps,
        host_api_tests,
        "Networking",
        true,
        false,
    )
    .await
}

#[test]
#[tracing::instrument]
#[timeout("2m")]
#[test_r::tag(group5)]
async fn ephemeral_memory_quota_exhaustion_interrupts_silent_tcp_with_terminal_error(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    memory_quota_exhaustion_interrupts_silent_tcp(
        last_unique_id,
        deps,
        host_api_tests,
        "EphemeralNetworking",
        false,
        false,
    )
    .await
}

mod tick {
    use super::*;
    use test_r::test;

    #[test]
    #[timeout("2m")]
    async fn durable_memory_quota_monitor_tick_interrupts_silent_tcp_and_recovers(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
        _tracing: &Tracing,
    ) -> anyhow::Result<()> {
        memory_quota_exhaustion_interrupts_silent_tcp(
            last_unique_id,
            deps,
            host_api_tests,
            "Networking",
            true,
            true,
        )
        .await
    }

    #[test]
    #[timeout("2m")]
    async fn ephemeral_memory_quota_monitor_tick_interrupts_silent_tcp_with_terminal_error(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
        _tracing: &Tracing,
    ) -> anyhow::Result<()> {
        memory_quota_exhaustion_interrupts_silent_tcp(
            last_unique_id,
            deps,
            host_api_tests,
            "EphemeralNetworking",
            false,
            true,
        )
        .await
    }
}

test_r::tag_suite!(tick, group5);

#[test]
#[timeout("3m")]
#[test_r::tag(group5)]
async fn idle_tcp_reader_collection_does_not_create_a_receive_chunk_early(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    idle_tcp_reader_collection(last_unique_id, deps, fixture, true).await
}

#[test]
#[timeout("3m")]
#[test_r::tag(group5)]
async fn idle_tcp_reader_collection_does_not_create_a_receive_chunk_late(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    idle_tcp_reader_collection(last_unique_id, deps, fixture, false).await
}

async fn idle_tcp_reader_collection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    early: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.agent_sockets.enabled = true;
            config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("TcpGc", format!("idle-reader-{early}"), early);
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let gate: PromiseId = executor
        .invoke_and_await_agent(&component, &agent, "prepare", data_value!())
        .await?
        .into_typed()?;
    let snapshotted = &worker;
    let reading = &executor;
    spin_until(
        SETTLE_TIMEOUT,
        "snapshot after prepare",
        move || async move {
            let history = reading.get_oplog(snapshotted, OplogIndex::INITIAL).await?;
            Ok(if history.snapshot_indexes().is_empty() {
                Err("no snapshot yet".to_string())
            } else {
                Ok(())
            })
        },
    )
    .await?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        socket.write_all(b"x").await?;
        let mut byte = [0];
        assert_eq!(socket.read(&mut byte).await?, 0);
        Ok::<_, anyhow::Error>(())
    });
    executor
        .invoke_agent_with_key(
            &component,
            &agent,
            &IdempotencyKey::fresh(),
            "run",
            data_value!(port, gate.clone()),
        )
        .await?;
    let before = spin_until(
        SETTLE_TIMEOUT,
        "open promise wait of run",
        move || async move {
            let history = reading.committed_oplog(snapshotted).await?;
            Ok(
                if history
                    .starts_of("golem::api::get_promise_result")
                    .is_empty()
                {
                    Err("no get_promise_result Start yet".to_string())
                } else {
                    Ok(history)
                },
            )
        },
    )
    .await?;
    // There was one completed byte read, no EOF read and no pending read to cancel.
    assert_eq!(
        chunk_starts(&before).len(),
        1,
        "endpoint disposal is not a read"
    );
    executor
        .interrupt_loaded_worker(
            &worker.agent_id,
            InterruptKind::Suspend(Timestamp::now_utc()),
        )
        .await?;
    executor
        .wait_for_status(&worker, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    within(SETTLE_TIMEOUT, "peer EOF", peer).await???;
    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &gate, vec![])
        .await?;
    let observed: (bool, String) = executor
        .invoke_and_await_agent(&component, &agent, "inspect", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(observed, (true, "x".to_string()));
    let after = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(chunk_starts(&after), chunk_starts(&before));
    // The peer listener is gone: completed connect and read replay cannot reconnect.
    executor.delete_worker(&worker).await?;
    Ok(())
}

#[test]
#[timeout("3m")]
#[test_r::tag(group5)]
async fn partial_tcp_receive_preserves_completed_read_and_reports_session_loss(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overrides = TestExecutorOverrides::agent_sockets_enabled();
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let agent = agent_key!("Networking", "partial-tcp-receive-session-loss");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        socket.write_all(b"x").await?;
        let mut byte = [0];
        assert_eq!(socket.read(&mut byte).await?, 0);
        Ok::<_, anyhow::Error>(())
    });
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(&component, &agent, &key, COLLECT_METHOD, data_value!(port))
        .await?;
    let reading = &executor;
    let receiving = &worker;
    let chunks = spin_until(
        SETTLE_TIMEOUT,
        "completed first chunk and open second chunk",
        move || async move {
            let history = reading.committed_oplog(receiving).await?;
            let chunks = chunk_starts(&history);
            Ok(
                if chunks.len() == 2
                    && !history.call(chunks[0]).ends.is_empty()
                    && history.call(chunks[1]).ends.is_empty()
                {
                    Ok(chunks)
                } else {
                    Err(format!("{} chunk Starts", chunks.len()))
                },
            )
        },
    )
    .await?;
    let prefix = executor.stored_oplog(&worker.agent_id).await;
    executor
        .interrupt_loaded_worker(
            &worker.agent_id,
            InterruptKind::Suspend(Timestamp::now_utc()),
        )
        .await?;
    executor
        .wait_for_status(&worker, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;
    within(SETTLE_TIMEOUT, "peer EOF", peer).await???;
    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    executor.resume(&worker, false).await?;
    let result: Result<String, String> = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent,
            &key,
            COLLECT_METHOD,
            data_value!(port),
        )
        .await?
        .into_typed()?;
    assert_eq!(result, Err("ErrorCode::ConnectionBroken".to_string()));
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let recorded = executor.stored_oplog(&worker.agent_id).await;
    assert_eq!(&recorded[..prefix.len()], prefix.as_slice());
    let replayed_chunks = chunk_starts(&history);
    assert_eq!(replayed_chunks, chunks);
    for chunk in chunks {
        let call = history.call(chunk);
        assert_eq!(call.ends.len(), 1);
        assert!(call.cancellations.is_empty());
    }
    executor.delete_worker(&worker).await?;
    Ok(())
}

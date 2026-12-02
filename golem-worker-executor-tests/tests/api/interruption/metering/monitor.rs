use super::*;
use golem_common::model::agent::AgentMode;
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_test_framework::dsl::{GATE_TIMEOUT, SETTLE_TIMEOUT, within};
use golem_worker_executor_test_utils::assert_worker_error;
use pretty_assertions::assert_eq;
use test_r::test;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

async fn silent_tcp_monitor_controls(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    metering: ResourceUsageMeteringConfig,
    stale: bool,
) -> anyhow::Result<()> {
    let policy = available_quota_policy();
    // The resource only labels the harness; `metering` selects the metered dimensions.
    let quota = QuotaSetup::metering(Resource::Memory, metering)
        .policy(policy.clone())
        .configure(|config| config.agent_sockets.enabled = true)
        .start(deps, last_unique_id)
        .await?;
    let QuotaHarness {
        context,
        registry,
        limits,
        executor,
        ..
    } = &quota;
    if stale {
        // No Worker exists yet, so a full refresh cannot wait for its filesystem reply.
        let entry = limits.initialize_account(context.account_id).await?;
        let initial_revision = registry.current_limits().monthly_policy_revision;
        let mut exhausted = policy.clone();
        exhausted.available_memory_gb_seconds = 0;
        registry.set_policy(exhausted);
        within(
            SETTLE_TIMEOUT,
            "the exhausted policy batch",
            limits.run_batch_for_test(),
        )
        .await?;
        let exhausted_revision = registry.current_limits().monthly_policy_revision;
        assert_eq!(exhausted_revision, initial_revision + 1);
        assert_eq!(
            limits
                .initialized_policy_revision_for_test(context.account_id)
                .await,
            Some(exhausted_revision)
        );
        assert!(entry.monthly_capacity_is_exhausted_for_test(AgentMode::Durable));
        registry.limits.lock().unwrap().monthly_policy = policy.clone();
        within(
            SETTLE_TIMEOUT,
            "the same-revision credit batch",
            limits.run_batch_for_test(),
        )
        .await?;
        assert_eq!(
            limits
                .initialized_policy_revision_for_test(context.account_id)
                .await,
            Some(exhausted_revision)
        );
        assert_eq!(
            registry.current_limits().monthly_policy.period,
            policy.period
        );
        assert!(!entry.monthly_capacity_is_exhausted_for_test(AgentMode::Durable));
    }
    let component = quota.store(host_api_tests).await?;
    let agent = agent_key!("Networking", "monitor-controls");
    let worker = executor.start_agent(&component.id, agent.clone()).await?;
    let owned = worker.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let (connected_tx, connected_rx) = oneshot::channel();
    let (closed_tx, mut closed_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = connected_tx.send(());
        let mut byte = [0_u8];
        let closed = matches!(socket.read(&mut byte).await, Ok(0) | Err(_));
        let _ = closed_tx.send(closed);
    });
    let invocation = {
        let executor = executor.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(&component, &agent, "tcp_collect_p3", data_value!(port))
                .await
        })
    };
    within(SETTLE_TIMEOUT, "the TCP connection", connected_rx).await??;
    limits.initialize_account(context.account_id).await?;
    let active_worker = executor
        .production_active_agent(&owned)
        .await
        .unwrap()
        .primary();

    let mut refreshes = Vec::new();
    if stale {
        assert!(
            tokio::time::timeout(QUIET_WINDOW, &mut closed_rx)
                .await
                .is_err()
        );
        assert!(
            !invocation.is_finished(),
            "same-revision credit must allow the new silent window to remain live"
        );
    }

    let mut disabled_exhaustion = policy.clone();
    if !metering.compute {
        disabled_exhaustion.available_fuel = 0;
    }
    if !metering.memory {
        disabled_exhaustion.available_memory_gb_seconds = 0;
    }
    if !metering.filesystem {
        disabled_exhaustion.available_durable_storage_byte_seconds = 0;
        disabled_exhaustion.available_ephemeral_storage_byte_seconds = 0;
    }
    registry.set_policy(disabled_exhaustion);
    let first_refresh = applied_refresh(limits, registry, context.account_id).await?;
    assert!(
        tokio::time::timeout(QUIET_WINDOW, &mut closed_rx)
            .await
            .is_err()
    );
    assert!(!invocation.is_finished());

    let mut overage = policy;
    overage.mode = MonthlyUsageMode::AllowOverage;
    overage.available_fuel = 0;
    overage.available_memory_gb_seconds = 0;
    overage.available_durable_storage_byte_seconds = 0;
    overage.available_ephemeral_storage_byte_seconds = 0;
    {
        let mut current = registry.limits.lock().unwrap();
        current.monthly_policy = overage;
        current.monthly_usage_mode_revision += 1;
        current.monthly_policy_revision += 1;
    }
    let second_refresh = applied_refresh(limits, registry, context.account_id).await?;
    assert!(
        tokio::time::timeout(QUIET_WINDOW, &mut closed_rx)
            .await
            .is_err()
    );
    assert!(!invocation.is_finished());

    executor.interrupt(&worker).await?;
    assert!(within(SETTLE_TIMEOUT, "the socket close", closed_rx).await??);
    let error = within(SETTLE_TIMEOUT, "the interrupted invocation", invocation)
        .await??
        .expect_err("user interrupt must remain effective under every metering configuration");
    assert_worker_error!(
        error,
        WorkerExecutorError::Runtime { details } if details == USER_INTERRUPT,
        "the user interrupt, not a quota stop"
    );
    active_worker.join_accepted_stops_for_test().await?;
    active_worker.retained_cleanup_for_test().await?;
    refreshes.extend([first_refresh, second_refresh]);
    for refresh in refreshes {
        within(SETTLE_TIMEOUT, "the policy refresh", refresh).await??;
    }
    limits.run_batch_for_test().await;
    for update in registry.applied_updates() {
        if !metering.compute {
            assert_eq!(update.fuel_delta, 0);
        }
        if !metering.memory {
            assert_eq!(update.memory_gb_seconds_delta, 0);
            assert_eq!(update.memory_byte_nanoseconds_remainder, 0);
        }
        if !metering.filesystem {
            assert_eq!(update.durable_storage_byte_seconds_delta, 0);
            assert_eq!(update.ephemeral_storage_byte_seconds_delta, 0);
        }
    }
    server.await?;
    quota.shutdown();
    Ok(())
}

macro_rules! monitor_control {
    ($name:ident, $compute:expr, $memory:expr, $filesystem:expr) => {
        #[test]
        #[timeout("2m")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            silent_tcp_monitor_controls(
                last_unique_id,
                deps,
                host_api_tests,
                ResourceUsageMeteringConfig {
                    compute: $compute,
                    memory: $memory,
                    filesystem: $filesystem,
                },
                false,
            )
            .await
        }
    };
}

/// The runtime error of an invocation that a user interrupt stopped.
const USER_INTERRUPT: &str = "Interrupted via the Golem API";

#[test]
#[timeout("2m")]
async fn silent_tcp_after_same_revision_capacity_credit_stays_live(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    silent_tcp_monitor_controls(
        last_unique_id,
        deps,
        host_api_tests,
        ResourceUsageMeteringConfig {
            compute: false,
            memory: true,
            filesystem: false,
        },
        true,
    )
    .await
}

monitor_control!(silent_tcp_monitor_000, false, false, false);
monitor_control!(silent_tcp_monitor_001, false, false, true);
monitor_control!(silent_tcp_monitor_010, false, true, false);
monitor_control!(silent_tcp_monitor_011, false, true, true);
monitor_control!(silent_tcp_monitor_100, true, false, false);
monitor_control!(silent_tcp_monitor_101, true, false, true);
monitor_control!(silent_tcp_monitor_110, true, true, false);
monitor_control!(silent_tcp_monitor_111, true, true, true);

mod retries {
    use super::*;
    use golem_common::model::InterruptKind;
    use golem_common::model::oplog::{
        PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
    };
    use golem_test_framework::dsl::spin_until;
    use golem_test_framework::oplog::OplogView;
    use pretty_assertions::assert_eq;
    use test_r::test;
    use tokio::sync::broadcast::error::TryRecvError;
    use tokio_util::task::AbortOnDropHandle;

    const CHUNK_FUNCTION: &str = "sockets::types::tcp-socket::receive-chunk";

    #[test]
    #[timeout("60s")]
    async fn quota_exhaustion_after_capacity_updates_settles_and_recovers(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
        _tracing: &Tracing,
    ) -> anyhow::Result<()> {
        let available = available_quota_policy();
        let quota = QuotaSetup::metering_only(Resource::Memory)
            .policy(available.clone())
            .configure(|config| config.agent_sockets.enabled = true)
            .start(deps, last_unique_id)
            .await?;
        let QuotaHarness {
            registry,
            limits,
            executor,
            ..
        } = &quota;
        let component = quota.store(host_api_tests).await?;
        let name = agent_key!("Networking", "monthly-controlled-tick");
        let id = executor.start_agent(&component.id, name.clone()).await?;
        let owned = id.clone();
        let active = executor.production_active_agent(&owned).await.unwrap();
        let worker = active.primary();
        wait_evictable(&worker, "initial idle release").await?;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let (connected_tx, connected_rx) = oneshot::channel();
        let (closed_tx, mut closed_rx) = oneshot::channel();
        let server = AbortOnDropHandle::new(tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = connected_tx.send(());
            let mut byte = [0];
            let _ = closed_tx.send(matches!(socket.read(&mut byte).await, Ok(0)));
        }));
        let key = IdempotencyKey::fresh();
        let stored_key = executor
            .external_invocation_key(&id.agent_id, &key, "tcp_collect_p3")
            .await?;
        let invocation = AbortOnDropHandle::new(tokio::spawn({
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
                        "tcp_collect_p3",
                        data_value!(port),
                    )
                    .await
            }
        }));
        within(GATE_TIMEOUT, "the TCP connection", connected_rx).await??;
        // Connection acceptance precedes the guest's receive call. Require its open durable chunk.
        let owned_id = &id;
        let chunk = spin_until(GATE_TIMEOUT, "the open receive chunk", move || async move {
            let entries = executor.committed_oplog(owned_id).await?;
            Ok(match entries.starts_of(CHUNK_FUNCTION).first() {
                Some(entry) => Ok(entry.oplog_index),
                None => Err("no receive chunk yet".to_string()),
            })
        })
        .await?;
        let original_raw = executor.stored_oplog(&id.agent_id).await;
        let mut raw = worker.raw_interrupt_for_test();

        let first_refresh = quota.set_policy(available.clone()).await?;
        assert!(matches!(raw.try_recv(), Err(TryRecvError::Empty)));
        assert!(matches!(
            closed_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        let second_refresh = quota.set_policy(available.clone()).await?;
        assert!(matches!(raw.try_recv(), Err(TryRecvError::Empty)));
        assert!(matches!(
            closed_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        let (selected, release_outcome) = executor
            .gate_next_invocation_outcome_append(&id.agent_id)
            .await;
        let final_refresh = quota.exhaust().await?;
        within(GATE_TIMEOUT, "the selected outcome append", selected).await??;
        let quota_stop = worker.await_interrupt_for_test().await;
        assert!(matches!(quota_stop, InterruptKind::Suspend(_)));
        assert!(!invocation.is_finished());
        assert!(matches!(
            closed_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        let mut receipt = published_interrupt_receipt(worker.as_ref()).await?;
        release_outcome.send(false).unwrap();
        assert_eq!(
            within(GATE_TIMEOUT, "the quota stop signal", raw.recv()).await??,
            quota_stop
        );
        assert!(within(GATE_TIMEOUT, "the socket close", closed_rx).await??);
        within(GATE_TIMEOUT, "joined physical cleanup", async {
            worker.join_accepted_stops_for_test().await?;
            wait_unloaded(&worker, "the physical unload").await?;
            worker.retained_cleanup_for_test().await?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        within(GATE_TIMEOUT, "the interrupt receipt", receipt.recv()).await??;
        assert!(matches!(
            receipt.try_recv(),
            Err(TryRecvError::Empty | TryRecvError::Closed)
        ));
        // Capacity application precedes the worker's filesystem reply and physical cleanup.
        within(GATE_TIMEOUT, "the policy refreshes", async {
            tokio::try_join!(first_refresh, second_refresh, final_refresh)
        })
        .await??;
        limits.run_batch_for_test().await;
        let billed = registry.applied_memory_byte_nanoseconds();
        assert!(billed > 0, "pre-exhaustion memory remains billable");
        limits.run_batch_for_test().await;
        assert_eq!(registry.applied_memory_byte_nanoseconds(), billed);

        executor
            .wait_for_status(&id, AgentStatus::Suspended, GATE_TIMEOUT)
            .await?;
        let oplog = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
        assert_eq!(started_with_key(&oplog, &stored_key), 1);
        assert_eq!(
            count_agent_invocation_pair_since(&oplog, OplogIndex::INITIAL),
            (2, 1)
        );
        assert_eq!(
            oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Suspend(_))),
            1
        );
        assert!(oplog.iter().all(|entry| !matches!(
            &entry.entry,
            PublicOplogEntry::Interrupted(_) | PublicOplogEntry::Error(_)
        )));
        assert_eq!(oplog.call(chunk).terminal_count(), 0);
        let stopped_raw = executor.stored_oplog(&id.agent_id).await;
        assert!(stopped_raw.len() >= original_raw.len());
        assert_eq!(&stopped_raw[..original_raw.len()], original_raw.as_slice());
        server.await?;

        registry.set_policy(available);
        limits.run_batch_for_test().await;
        executor.resume(&id, false).await?;
        assert_eq!(
            within(GATE_TIMEOUT, "the resumed invocation", invocation)
                .await???
                .into_typed::<Result<String, String>>()?,
            Err("ErrorCode::ConnectionBroken".to_string())
        );
        wait_evictable(&worker, "the recovered idle release").await?;
        let recovered_raw = executor.stored_oplog(&id.agent_id).await;
        assert!(recovered_raw.len() >= stopped_raw.len());
        assert_eq!(&recovered_raw[..stopped_raw.len()], stopped_raw.as_slice());
        let recovered = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
        assert_eq!(
            count_agent_invocation_pair_since(&recovered, OplogIndex::INITIAL),
            (2, 2)
        );
        assert_eq!(started_with_key(&recovered, &stored_key), 1);
        quota.shutdown();
        Ok(())
    }

    /// The number of `AgentInvocationStarted` entries of the method invocation `key`.
    fn started_with_key(entries: &[PublicOplogEntryWithIndex], key: &InvocationId) -> usize {
        entries.count_of(|entry| {
            matches!(entry, PublicOplogEntry::AgentInvocationStarted(start)
                if matches!(&start.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                    if &method.invocation_id == key))
        })
    }
}

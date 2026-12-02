use super::*;
use anyhow::{Context as _, ensure};
use golem_common::model::InterruptKind;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::{OplogEntry, PublicOplogEntryWithIndex};
use golem_test_framework::dsl::{GATE_TIMEOUT, SETTLE_TIMEOUT, spin_until, within};
use golem_worker_executor::services::resource_limits::ResourceUsageFlusher;
use pretty_assertions::assert_eq;
use test_r::test;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::mpsc::unbounded_channel;
use tokio_util::task::AbortOnDropHandle;

const METHOD: &str = "tcp_collect_p3";
/// How long the test waits for the Store's first usage flush.
const USAGE_FLUSH_TIMEOUT: Duration = Duration::from_secs(35);

#[test]
#[timeout("2m")]
async fn durable_compute_reservation_survives_until_policy_exhaustion_then_suspends(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    pending_compute(last_unique_id, deps, host_api_tests, AgentMode::Durable).await
}

#[test]
#[timeout("2m")]
async fn ephemeral_compute_reservation_survives_until_policy_exhaustion_then_fails(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    pending_compute(last_unique_id, deps, host_api_tests, AgentMode::Ephemeral).await
}

async fn pending_compute(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    mode: AgentMode,
) -> anyhow::Result<()> {
    let policy = MonthlyResourcePolicy {
        period: AccountUsagePeriod::current(),
        mode: MonthlyUsageMode::HardLimit,
        available_fuel: FUEL_BUDGET,
        available_memory_gb_seconds: 0,
        available_memory_byte_nanoseconds_remainder: 0,
        available_durable_storage_byte_seconds: 0,
        available_durable_storage_byte_nanoseconds_remainder: 0,
        available_ephemeral_storage_byte_seconds: 0,
        available_ephemeral_storage_byte_nanoseconds_remainder: 0,
    };
    let quota = QuotaSetup::managed(Resource::Compute)
        .policy(policy)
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
    let component = quota.store(host_api_tests).await?;
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("Networking", "pending-compute")
    } else {
        agent_key!("EphemeralNetworking", "pending-compute")
    };
    let key = IdempotencyKey::fresh();
    let (target, boundary) = if durable {
        let id = executor.start_agent(&component.id, name.clone()).await?;
        wait_for_invocation_pair(executor, &id.agent_id, OplogIndex::INITIAL).await?;
        let boundary = executor.oplog_max_index(&id).await?;
        let owned = OwnedAgentId::new(context.default_environment_id, &id.agent_id);
        let worker = executor
            .production_active_agent(&owned)
            .await
            .unwrap()
            .primary();
        wait_evictable(&worker, "target permit release").await?;
        let target = QuotaTarget {
            worker,
            id: owned.agent_id,
            owned,
            mode,
        };
        (target, boundary)
    } else {
        let seed = quota
            .seed_agent(&component, agent_key!("Networking", "compute-seed"))
            .await?;
        wait_evictable(&seed, "seed permit release").await?;
        let target = quota
            .suspended_target(&seed, &component, &name, false, &key, METHOD)
            .await?;
        (target, OplogIndex::INITIAL)
    };
    let worker = &target.worker;
    let owned = &target.owned;
    // Observe calls to the registered usage dependency, without attributing them to a timer.
    let (flushed, mut flushes) = unbounded_channel();
    let usage_source: Arc<dyn ResourceUsageFlusher> = Arc::new(ObservedUsageFlusher {
        owner: Arc::downgrade(worker),
        send: flushed,
    });
    worker
        .owner_runtime_resources()
        .register_resource_usage_flusher(Arc::downgrade(&usage_source));
    let mut capacity_updates = limits
        .subscribe_capacity_updates_for_test(context.account_id)
        .await?;
    capacity_updates.borrow_and_update();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let invocation = AbortOnDropHandle::new(tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &name, &key, METHOD, data_value!(port))
                .await
        }
    }));
    let (mut socket, _) = within(SETTLE_TIMEOUT, "the TCP connection", listener.accept()).await??;
    let starts = spin_until(
        SETTLE_TIMEOUT,
        "two open receive starts",
        move || async move {
            let entries = executor.committed_oplog(owned).await?;
            let starts: Vec<_> = entries
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(start)
                        if entry.oplog_index > boundary
                            && matches!(
                                start.function_name.as_str(),
                                "sockets::types::tcp-socket::receive"
                                    | "sockets::types::tcp-socket::receive-chunk"
                            ) =>
                    {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                })
                .collect();
            if starts.len() == 2 {
                assert_open(&entries, &starts);
                assert_eq!(
                    count_agent_invocation_pair_since(&entries, boundary),
                    if durable { (1, 0) } else { (2, 1) }
                );
                return Ok(Ok(starts));
            }
            Ok(Err(format!("{} receive starts", starts.len())))
        },
    )
    .await?;
    let prefix = target.stored_oplog().await?;
    ensure!(!prefix.is_empty(), "committed invocation prefix is empty");
    let account = limits.initialize_account(context.account_id).await?;
    assert!(
        account.monthly_capacity_is_exhausted_for_test(mode),
        "the Store prepaid the remaining account fuel"
    );
    assert!(!invocation.is_finished());

    let mut raw = worker.raw_interrupt_for_test();
    within(
        USAGE_FLUSH_TIMEOUT,
        "the usage dependency flush",
        flushes.recv(),
    )
    .await?
    .context("usage dependency was not flushed")?;
    assert!(!capacity_updates.has_changed()?);
    drop(capacity_updates);
    assert!(matches!(raw.try_recv(), Err(TryRecvError::Empty)));
    assert!(!invocation.is_finished());
    // This is authoritative external account exhaustion, not fuel burned by the parked guest.
    let refresh = quota.exhaust().await?;
    assert!(matches!(
        within(SETTLE_TIMEOUT, "the quota stop signal", raw.recv()).await??,
        InterruptKind::Suspend(_)
    ));
    let mut byte = [0];
    assert_eq!(
        within(SETTLE_TIMEOUT, "the socket close", socket.read(&mut byte)).await??,
        0
    );
    spin_until(
        SETTLE_TIMEOUT,
        "the stopped worker unload",
        move || async move {
            Ok(if worker.is_loaded().await {
                Err("still loaded".to_string())
            } else {
                Ok(())
            })
        },
    )
    .await?;
    worker.join_accepted_stops_for_test().await?;
    worker.retained_cleanup_for_test().await?;
    refresh.await?;
    let history = target.raw_history().await?;
    let stopped_raw = target.stored_oplog().await?;
    ensure_stored_prefix(
        &stopped_raw,
        &prefix,
        "the stop must keep the committed invocation prefix",
    )?;
    assert!(
        !stopped_raw
            .values()
            .any(|entry| matches!(entry, OplogEntry::Revert { .. }))
    );
    let errors = history.errors();
    if durable {
        assert!(errors.is_empty(), "{errors:?}");
        assert!(history.suspends() > 0);
        let suspended = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        assert_open(&suspended, &starts);
        assert_eq!(
            count_agent_invocation_pair_since(&suspended, boundary),
            (1, 0)
        );
        assert!(!invocation.is_finished());
        quota.grant_and_resume(quota.policy.clone(), owned).await?;
        let result = within(SETTLE_TIMEOUT, "the resumed invocation", invocation)
            .await???
            .into_typed::<Result<String, String>>()?;
        assert_eq!(result, Err("ErrorCode::ConnectionBroken".to_string()));
        let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        let recovered_raw = target.stored_oplog().await?;
        ensure_stored_prefix(
            &recovered_raw,
            &stopped_raw,
            "the recovery must keep the stopped oplog",
        )?;
        assert_eq!(
            count_agent_invocation_pair_since(&recovered, boundary),
            (1, 1)
        );
        // Connect completed before suspension, so its replay must not repeat the external effect.
        assert!(
            tokio::time::timeout(QUIET_WINDOW, listener.accept())
                .await
                .is_err()
        );
    } else {
        ensure_ephemeral_stop_error(Resource::Compute, &errors)?;
        assert!(
            within(SETTLE_TIMEOUT, "the failed invocation", invocation)
                .await??
                .is_err()
        );
        assert_eq!(history.suspends(), 0);
    }
    spin_until(GATE_TIMEOUT, "the released worker", move || async move {
        Ok(
            if worker.is_loaded().await && worker.eviction_class().await.is_none() {
                Err("loaded without an eviction class".to_string())
            } else {
                Ok(())
            },
        )
    })
    .await?;
    limits.run_batch_for_test().await;
    let updates = registry.applied_updates();
    assert!(updates.iter().any(|u| u.fuel_delta > 0));
    let settled_fuel: i128 = updates
        .iter()
        .map(|update| i128::from(update.fuel_delta))
        .sum();
    assert!(
        settled_fuel > 0 && settled_fuel < i128::from(FUEL_BUDGET),
        "unused prepaid fuel must be refunded: {settled_fuel}"
    );
    for update in updates {
        assert_eq!(update.memory_gb_seconds_delta, 0);
        assert_eq!(update.memory_byte_nanoseconds_remainder, 0);
        assert_eq!(update.durable_storage_byte_seconds_delta, 0);
        assert_eq!(update.ephemeral_storage_byte_seconds_delta, 0);
        assert_eq!(update.durable_storage_byte_nanoseconds_remainder, 0);
        assert_eq!(update.ephemeral_storage_byte_nanoseconds_remainder, 0);
    }
    quota.shutdown();
    Ok(())
}

fn assert_open(entries: &[PublicOplogEntryWithIndex], starts: &[OplogIndex]) {
    for entry in entries {
        match &entry.entry {
            PublicOplogEntry::End(end) => assert!(!starts.contains(&end.start_index)),
            PublicOplogEntry::Cancelled(cancelled) => {
                assert!(!starts.contains(&cancelled.start_index))
            }
            _ => {}
        }
    }
}

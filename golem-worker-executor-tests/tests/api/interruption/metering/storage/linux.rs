use super::*;
use anyhow::{Context as _, ensure};
use golem_common::model::InterruptKind;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::OplogEntry;
use golem_test_framework::dsl::{GATE_TIMEOUT, SETTLE_TIMEOUT, spin_until, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::resource_limits::ResourceUsageFlusher;
use pretty_assertions::assert_eq;
use test_r::{test, timeout};
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::sync::mpsc::unbounded_channel;
use tokio_util::task::AbortOnDropHandle;

#[path = "nonmatching.rs"]
mod nonmatching;

const METHOD: &str = "tcp_collect_p3";
const CHUNK_FUNCTION: &str = "sockets::types::tcp-socket::receive-chunk";

#[test]
#[ignore = "requires the privileged managed XFS test runner"]
#[timeout("2m")]
async fn durable_pending_managed_xfs_storage_suspends_and_recovers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    pending_managed_xfs_storage(last_unique_id, deps, host_api_tests, AgentMode::Durable).await
}

#[test]
#[ignore = "requires the privileged managed XFS test runner"]
#[timeout("2m")]
async fn ephemeral_pending_managed_xfs_storage_fails_with_matching_resource_error(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    pending_managed_xfs_storage(last_unique_id, deps, host_api_tests, AgentMode::Ephemeral).await
}

async fn pending_managed_xfs_storage(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    mode: AgentMode,
) -> anyhow::Result<()> {
    let policy = MonthlyResourcePolicy {
        period: AccountUsagePeriod::current(),
        mode: MonthlyUsageMode::HardLimit,
        available_fuel: 0,
        available_memory_gb_seconds: 0,
        available_memory_byte_nanoseconds_remainder: 0,
        available_durable_storage_byte_seconds: 1,
        available_durable_storage_byte_nanoseconds_remainder: 0,
        available_ephemeral_storage_byte_seconds: 1,
        available_ephemeral_storage_byte_nanoseconds_remainder: 0,
    };
    let quota = QuotaSetup::metering_only(Resource::Storage)
        .managed_filesystem()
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
    let component = quota.store(host_api_tests).await?;
    let seed = quota
        .seed_agent(
            &component,
            agent_key!("Networking", "managed-xfs-storage-seed"),
        )
        .await?;
    wait_evictable(&seed, "seed permit release").await?;
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("Networking", "managed-xfs-storage")
    } else {
        agent_key!("EphemeralNetworking", "managed-xfs-storage")
    };
    let key = IdempotencyKey::fresh();
    let target = quota
        .suspended_target(&seed, &component, &name, durable, &key, METHOD)
        .await?;
    let worker = &target.worker;
    let owned = &target.owned;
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
    let chunk = spin_until(GATE_TIMEOUT, "open receive chunk", move || async move {
        let entries = executor.committed_oplog(owned).await?;
        Ok(match entries.starts_of(CHUNK_FUNCTION).first() {
            Some(entry) => Ok(entry.oplog_index),
            None => Err("no receive chunk yet".to_string()),
        })
    })
    .await?;
    let initial_revision = registry.current_limits().monthly_policy_revision;
    within(
        STORAGE_FLUSH_TIMEOUT,
        "the usage dependency flush",
        flushes.recv(),
    )
    .await?
    .context("usage dependency was not flushed")?;
    let prefix = target.stored_oplog().await?;
    ensure!(!prefix.is_empty(), "committed invocation prefix is empty");
    let mut raw = worker.raw_interrupt_for_test();
    let account = limits.initialize_account(context.account_id).await?;
    assert!(!account.monthly_capacity_is_exhausted_for_test(mode));
    assert!(!invocation.is_finished());
    allocate_storage(owned).await?;
    assert!(
        !invocation.is_finished(),
        "the invocation has not completed before storage allocation"
    );
    // No policy/rate update triggers exhaustion. Allow the periodic meter to run.
    assert!(matches!(
        within(
            STORAGE_MONITOR_TIMEOUT,
            "the storage quota stop",
            raw.recv()
        )
        .await??,
        InterruptKind::Suspend(_)
    ));
    assert!(!capacity_updates.has_changed()?);
    drop(capacity_updates);
    let other = if durable {
        AgentMode::Ephemeral
    } else {
        AgentMode::Durable
    };
    assert!(!account.monthly_capacity_is_exhausted_for_test(other));
    let mut byte = [0];
    assert_eq!(
        within(GATE_TIMEOUT, "socket close", socket.read(&mut byte)).await??,
        0
    );
    target.wait_unloaded("physical window release").await?;
    worker.join_accepted_stops_for_test().await?;
    worker.retained_cleanup_for_test().await?;
    limits.run_batch_for_test().await;
    let settled = registry.applied_updates();
    // System-clock allocation time includes measured overshoot beyond the one-byte-second cap.
    assert!(
        settled
            .iter()
            .any(|u| u.monthly_policy_revision == initial_revision
                && u.period == policy.period
                && if durable {
                    u.durable_storage_byte_seconds_delta > 1
                } else {
                    u.ephemeral_storage_byte_seconds_delta > 1
                }),
        "captured storage updates: {settled:?}",
    );
    for update in &settled {
        assert_eq!(update.fuel_delta, 0);
        assert_eq!(update.memory_gb_seconds_delta, 0);
        assert_eq!(update.memory_byte_nanoseconds_remainder, 0);
        assert_eq!(
            if durable {
                update.ephemeral_storage_byte_seconds_delta
            } else {
                update.durable_storage_byte_seconds_delta
            },
            0
        );
    }
    tokio::time::sleep(ACCRUAL_SETTLE).await;
    limits.run_batch_for_test().await;
    assert_storage_deleted(owned)?;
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
        assert_eq!(
            count_agent_invocation_pair_since(&suspended, OplogIndex::INITIAL),
            (2, 1)
        );
        assert_eq!(suspended.call(chunk).terminal_count(), 0);
        let mut grant = policy;
        grant.available_durable_storage_byte_seconds = u64::MAX;
        quota.grant_and_resume(grant, owned).await?;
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
            count_agent_invocation_pair_since(&recovered, OplogIndex::INITIAL),
            (2, 2)
        );
        assert!(
            tokio::time::timeout(QUIET_WINDOW, listener.accept())
                .await
                .is_err()
        );
    } else {
        assert_eq!(history.suspends(), 0);
        ensure_ephemeral_stop_error(Resource::Storage, &errors)?;
        assert!(
            within(GATE_TIMEOUT, "the failed invocation", invocation)
                .await??
                .is_err()
        );
    }
    quota.shutdown();
    Ok(())
}

use super::*;
use pretty_assertions::assert_eq;
use test_r::test;

#[test]
#[ignore = "requires the privileged managed XFS test runner"]
#[timeout("2m")]
async fn durable_pending_nonmatching_managed_xfs_storage_remains_running(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    nonmatching_storage(last_unique_id, deps, host_api_tests, AgentMode::Durable).await
}

#[test]
#[ignore = "requires the privileged managed XFS test runner"]
#[timeout("2m")]
async fn ephemeral_pending_nonmatching_managed_xfs_storage_remains_running(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    nonmatching_storage(last_unique_id, deps, host_api_tests, AgentMode::Ephemeral).await
}

async fn nonmatching_storage(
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
        available_durable_storage_byte_seconds: u64::MAX,
        available_durable_storage_byte_nanoseconds_remainder: 0,
        available_ephemeral_storage_byte_seconds: u64::MAX,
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
            agent_key!("Networking", "nonmatching-storage-seed"),
        )
        .await?;
    wait_evictable(&seed, "seed permit release").await?;
    let durable = mode == AgentMode::Durable;
    let other = if durable {
        AgentMode::Ephemeral
    } else {
        AgentMode::Durable
    };
    let name = if durable {
        agent_key!("Networking", "nonmatching-storage")
    } else {
        agent_key!("EphemeralNetworking", "nonmatching-storage")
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
    let initial_period = policy.period;
    let mut next_flush = async |revision| {
        loop {
            let observed_revision = flushes.recv().await.context("owner usage flusher closed")?;
            if observed_revision == revision {
                return Ok::<_, anyhow::Error>(());
            }
        }
    };
    within(
        STORAGE_FLUSH_TIMEOUT,
        "initial usage flush",
        next_flush(initial_revision),
    )
    .await??;
    let prefix = target.stored_oplog().await?;
    ensure!(!prefix.is_empty(), "committed invocation prefix is empty");
    let mut raw = worker.raw_interrupt_for_test();
    let account = limits.initialize_account(context.account_id).await?;
    assert!(!account.monthly_capacity_is_exhausted_for_test(mode));
    assert!(!account.monthly_capacity_is_exhausted_for_test(other));

    allocate_storage(owned).await?;
    spin_until(
        GATE_TIMEOUT,
        "positive managed XFS storage usage",
        move || async move {
            limits.run_batch_for_test().await;
            Ok(
                if registry.applied_updates().iter().any(|update| {
                    if durable {
                        update.durable_storage_byte_seconds_delta > 0
                    } else {
                        update.ephemeral_storage_byte_seconds_delta > 0
                    }
                }) {
                    Ok(())
                } else {
                    Err("no positive storage usage yet".to_string())
                },
            )
        },
    )
    .await?;
    let capacity_version = *capacity_updates.borrow_and_update();
    let mut opposite_exhausted = policy;
    if durable {
        opposite_exhausted.available_ephemeral_storage_byte_seconds = 0;
    } else {
        opposite_exhausted.available_durable_storage_byte_seconds = 0;
    }
    registry.set_policy(opposite_exhausted);
    let revision = registry.current_limits().monthly_policy_revision;
    assert!(revision > initial_revision);
    let refresh = applied_refresh(limits, registry, context.account_id).await?;
    within(
        GATE_TIMEOUT,
        "opposite storage policy was not applied",
        capacity_updates.changed(),
    )
    .await??;
    assert_eq!(
        *capacity_updates.borrow_and_update(),
        capacity_version.wrapping_add(1)
    );
    assert_eq!(
        limits
            .initialized_policy_revision_for_test(context.account_id)
            .await,
        Some(revision)
    );
    assert!(account.monthly_capacity_is_exhausted_for_test(other));
    assert!(!account.monthly_capacity_is_exhausted_for_test(mode));

    // Positive matching byte-time proves the managed XFS filesystem meter was enabled.
    let updates = registry.applied_updates();
    assert!(updates.iter().any(|update| {
        update.monthly_policy_revision == initial_revision
            && update.period == initial_period
            && if durable {
                update.durable_storage_byte_seconds_delta > 0
            } else {
                update.ephemeral_storage_byte_seconds_delta > 0
            }
    }));
    for update in updates {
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
    // A dependency flush observes the applied policy; it does not identify a monitor tick.
    within(
        STORAGE_FLUSH_TIMEOUT,
        "the usage flush at the applied policy",
        next_flush(revision),
    )
    .await??;
    assert!(!capacity_updates.has_changed()?);
    drop(capacity_updates);
    assert!(account.monthly_capacity_is_exhausted_for_test(other));
    assert!(!account.monthly_capacity_is_exhausted_for_test(mode));
    assert!(matches!(
        raw.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    let mut byte = [0];
    assert!(
        tokio::time::timeout(QUIET_WINDOW, socket.read(&mut byte))
            .await
            .is_err(),
        "opposite storage exhaustion must not close the silent socket"
    );
    assert!(!invocation.is_finished());
    let pending = executor.committed_oplog(owned).await?;
    assert_eq!(
        count_agent_invocation_pair_since(&pending, OplogIndex::INITIAL),
        (2, 1)
    );
    assert_eq!(pending.call(chunk).terminal_count(), 0);

    executor.interrupt(owned).await?;
    assert!(matches!(
        within(GATE_TIMEOUT, "the user interrupt signal", raw.recv()).await??,
        InterruptKind::Interrupt(_)
    ));
    assert_eq!(
        within(GATE_TIMEOUT, "the socket close", socket.read(&mut byte)).await??,
        0
    );
    let error = within(GATE_TIMEOUT, "the interrupted invocation", invocation)
        .await??
        .expect_err("ordinary user interruption must terminate the pending invocation");
    assert!(!error.to_string().contains("monthly"));
    target
        .wait_unloaded("the interrupted worker unload")
        .await?;
    worker.join_accepted_stops_for_test().await?;
    worker.retained_cleanup_for_test().await?;
    within(GATE_TIMEOUT, "the policy refresh", refresh).await??;
    let stopped_raw = target.stored_oplog().await?;
    ensure_stored_prefix(
        &stopped_raw,
        &prefix,
        "the interruption must keep the committed invocation prefix",
    )?;
    assert!(
        !stopped_raw
            .values()
            .any(|entry| matches!(entry, OplogEntry::Revert { .. }))
    );
    quota.shutdown();
    Ok(())
}

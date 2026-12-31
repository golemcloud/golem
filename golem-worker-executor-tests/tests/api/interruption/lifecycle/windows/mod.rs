use super::*;
use anyhow::Context as _;
use golem_common::model::InterruptKind;
use golem_common::model::Timestamp;
use golem_common::model::oplog::OplogEntry;
use golem_test_framework::dsl::{GATE_TIMEOUT, spin_until, within};
use golem_worker_executor::services::HasOplog;
use golem_worker_executor::services::oplog::TEST_READ;
use golem_worker_executor::workerctx::default::Context as WorkerContext;
use pretty_assertions::assert_eq;
use test_r::test;
use tokio::sync::broadcast::error::TryRecvError;

mod pickup;
mod retained_terminal;

/// Spins until `worker` has an eviction class: its invocation released the idle permit.
async fn idle_permit_released(worker: &Worker<WorkerContext>, what: &str) -> anyhow::Result<()> {
    spin_until(GATE_TIMEOUT, what, move || async move {
        Ok(match worker.eviction_class().await {
            Some(_) => Ok(()),
            None => Err("no eviction class".to_string()),
        })
    })
    .await
}

#[test]
#[timeout("60s")]
async fn monthly_stop_queued_after_reconstruction_suspends_the_pending_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let policy = available_quota_policy();
    let registry = Arc::new(MutableResourceLimitsRegistry::new(policy.clone()));
    let shutdown = CancellationToken::new();
    let _shutdown = shutdown.clone().drop_guard();
    let metering = ResourceUsageMeteringConfig {
        compute: false,
        memory: true,
        filesystem: false,
    };
    let limits = ResourceLimitsGrpc::new(
        registry.clone(),
        UNBOUNDED_BATCH_INTERVAL,
        Duration::ZERO,
        metering,
        shutdown,
    );
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                config.resource_usage_metering = metering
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
    let name = agent_key!("Counter", "monthly-after-reconstruction");
    let id = executor.start_agent(&component.id, name.clone()).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent_with_key(
                &component,
                &name,
                &IdempotencyKey::fresh(),
                "increment",
                data_value!()
            )
            .await?
            .into_typed::<u32>()?,
        1
    );
    let worker = executor.active_agent(&id).await.unwrap().primary();
    {
        let worker = &worker;
        spin_until(GATE_TIMEOUT, "idle unload", move || async move {
            Ok(if worker.stop_if_idle().await {
                Ok(())
            } else {
                Err("not idle yet".to_string())
            })
        })
        .await?;
    }
    // The next invocation reconstructs the agent. The monthly stop arrives after the replay
    // has run, before the invocation loop takes queued interrupts.
    let (reconstructed, release) = executor.gate_next_prepared_instance(&id.agent_id);
    let key = IdempotencyKey::fresh();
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
                    "increment",
                    data_value!(),
                )
                .await
        }
    });
    within(GATE_TIMEOUT, "reconstruction", reconstructed).await??;
    limits.initialize_account(context.account_id).await?;
    let mut exhausted = policy.clone();
    exhausted.available_memory_gb_seconds = 0;
    registry.set_policy(exhausted);
    let refresh = applied_refresh(&limits, &registry, context.account_id).await?;
    let mut terminal = worker.terminal_interrupt();
    within(
        GATE_TIMEOUT,
        "queued monthly stop",
        terminal.wait_for(|pending| *pending),
    )
    .await??;
    release.send(()).unwrap();
    executor
        .wait_for_status(&id, AgentStatus::Suspended, GATE_TIMEOUT)
        .await?;
    refresh.await?;
    registry.set_policy(policy);
    applied_refresh(&limits, &registry, context.account_id)
        .await?
        .await?;
    executor.resume(&id, false).await?;
    assert_eq!(invocation.await??.into_typed::<u32>()?, 2);
    Ok(())
}

#[test]
#[timeout("60s")]
async fn same_cached_worker_reconstructs_and_enforces_current_quota(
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
        UNBOUNDED_BATCH_INTERVAL,
        Duration::ZERO,
        metering,
        shutdown.clone(),
    );
    let context = TestContext::new(last_unique_id);
    let executor = start_with_resource_limits_and_configure(
        deps,
        &context,
        limits.clone(),
        Arc::new(move |config| {
            config.resource_usage_metering = metering;
            config.oplog.max_payload_size = 1;
        }),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let name = agent_key!("Counter", "monthly-stale-target");
    let id = executor.start_agent(&component.id, name.clone()).await?;
    let key = IdempotencyKey::fresh();
    let stored_key = executor
        .external_invocation_key(&id.agent_id, &key, "increment")
        .await?;
    assert_eq!(
        executor
            .invoke_and_await_agent_with_key(&component, &name, &key, "increment", data_value!())
            .await?
            .into_typed::<u32>()?,
        1
    );
    let owned = id.clone();
    let active = executor.production_active_agent(&owned).await.unwrap();
    let worker = active.primary();
    idle_permit_released(&worker, "initial idle permit release").await?;
    let original_tip = worker.oplog().current_oplog_index().await;
    let original = worker
        .oplog()
        .read_exact(TEST_READ, OplogIndex::INITIAL, original_tip.as_u64())
        .await?;
    let original_raw = executor.stored_oplog(&id.agent_id).await;
    let (_, _, payload) = completed_invocation_payload(&original, &stored_key)?;
    let (old_replay, release_old_replay) =
        executor.gate_next_oplog_payload_read(&id.agent_id, payload.clone());
    worker.set_interrupting(InterruptKind::Restart).await?;
    within(
        GATE_TIMEOUT,
        "old completed invocation payload acquisition",
        old_replay,
    )
    .await??;
    limits.initialize_account(context.account_id).await?;
    let capacity = || {
        worker
            .owner_runtime_resources()
            .with_monthly_capacity(worker.agent_mode(), |capacity| capacity)
    };
    let initial = capacity();
    let user_suspend = InterruptKind::Suspend(Timestamp::now_utc());
    let mut raw = worker.raw_interrupt_for_test();
    worker.set_interrupting(user_suspend).await?;
    assert_eq!(
        within(GATE_TIMEOUT, "the raw interrupt", raw.recv()).await??,
        user_suspend
    );
    let mut updates = limits
        .subscribe_capacity_updates_for_test(context.account_id)
        .await?;
    drop(updates.borrow_and_update());
    let mut exhausted = policy.clone();
    exhausted.available_memory_gb_seconds = 0;
    registry.set_policy(exhausted.clone());
    let old_refresh = applied_refresh(&limits, &registry, context.account_id).await?;
    within(
        GATE_TIMEOUT,
        "old exhausted capacity applied before recorded invocation payload delivery",
        updates.changed(),
    )
    .await??;
    let old = capacity();
    assert_eq!(
        old.exhaustion.map(|value| value.reason()),
        Some("monthly memory exhausted")
    );
    assert_eq!(old.policy_revision, initial.policy_revision + 1);
    assert_eq!(old.period, initial.period);
    assert_eq!(old.fuel_generation, initial.fuel_generation);

    // A same-revision credit allows ordinary reconstruction without invalidating the proposal's revision.
    assert!(!updates.has_changed()?);
    drop(updates.borrow_and_update());
    registry.limits.lock().unwrap().monthly_policy = policy;
    let restored_refresh = applied_refresh(&limits, &registry, context.account_id).await?;
    within(
        GATE_TIMEOUT,
        "same-revision credit applied",
        updates.changed(),
    )
    .await??;
    let credited = capacity();
    assert_eq!(credited.exhaustion, None);
    assert_eq!(credited.policy_revision, old.policy_revision);
    assert_eq!(credited.period, old.period);
    assert_eq!(credited.fuel_generation, old.fuel_generation);
    drop(updates);
    release_old_replay.send(()).unwrap();
    within(GATE_TIMEOUT, "old window physical cleanup", async {
        worker.join_accepted_stops_for_test().await?;
        while worker.is_loaded().await {
            tokio::task::yield_now().await;
        }
        worker.retained_cleanup_for_test().await
    })
    .await??;
    let old_raw = executor.stored_oplog(&id.agent_id).await;
    assert!(old_raw.len() >= original_raw.len());
    assert_eq!(&old_raw[..original_raw.len()], original_raw.as_slice());
    within(GATE_TIMEOUT, "the old policy refresh", old_refresh).await??;
    within(
        GATE_TIMEOUT,
        "the restored policy refresh",
        restored_refresh,
    )
    .await??;

    let (new_replay, release_new_replay) =
        executor.gate_next_oplog_payload_read(&id.agent_id, payload);
    let resume = tokio::spawn({
        let executor = executor.clone();
        let id = id.clone();
        async move { executor.resume(&id, false).await }
    });
    within(
        GATE_TIMEOUT,
        "replacement completed invocation payload acquisition",
        new_replay,
    )
    .await??;
    let current = capacity();
    assert!(Arc::ptr_eq(
        &worker,
        &executor
            .production_active_agent(&owned)
            .await
            .unwrap()
            .primary()
    ));
    assert_eq!(current.policy_revision, old.policy_revision);
    assert_eq!(current.period, old.period);

    let mut updates = limits
        .subscribe_capacity_updates_for_test(context.account_id)
        .await?;
    drop(updates.borrow_and_update());
    let mut raw = worker.raw_interrupt_for_test();
    registry.limits.lock().unwrap().monthly_policy = exhausted;
    let new_refresh = applied_refresh(&limits, &registry, context.account_id).await?;
    within(
        GATE_TIMEOUT,
        "replacement exhausted at original revision",
        updates.changed(),
    )
    .await??;
    let current = capacity();
    assert_eq!(current.policy_revision, old.policy_revision);
    assert_eq!(current.period, old.period);
    assert_eq!(current.fuel_generation, old.fuel_generation);
    assert_eq!(current.exhaustion, old.exhaustion);
    drop(updates);
    eprintln!("[stale-target] replacement otherwise eligible: {current:?}");
    let quota_stop = worker.await_interrupt_for_test().await;
    assert!(matches!(quota_stop, InterruptKind::Suspend(_)));
    let mut receipt = published_interrupt_receipt(worker.as_ref()).await?;
    assert!(matches!(receipt.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(
        within(GATE_TIMEOUT, "the raw interrupt", raw.recv()).await??,
        quota_stop
    );
    assert_eq!(
        worker.selected_owner_failure_for_test().await,
        Some(ToolOwnerFailureMetadata::Lifecycle)
    );
    release_new_replay.send(()).unwrap();
    within(GATE_TIMEOUT, "current target physical cleanup", async {
        worker.join_accepted_stops_for_test().await?;
        while worker.is_loaded().await {
            tokio::task::yield_now().await;
        }
        worker.retained_cleanup_for_test().await
    })
    .await??;
    within(GATE_TIMEOUT, "the stop receipt", receipt.recv()).await??;
    assert!(matches!(
        receipt.try_recv(),
        Err(TryRecvError::Empty | TryRecvError::Closed)
    ));
    within(GATE_TIMEOUT, "the new policy refresh", new_refresh).await??;
    within(GATE_TIMEOUT, "the resume", resume).await???;
    assert_eq!(
        worker
            .oplog()
            .read_exact(TEST_READ, OplogIndex::INITIAL, original_tip.as_u64())
            .await?,
        original
    );
    let stopped = raw_history(&worker).await?.entries;
    let stopped_raw = executor.stored_oplog(&id.agent_id).await;
    assert!(stopped_raw.len() >= old_raw.len());
    assert_eq!(&stopped_raw[..old_raw.len()], old_raw.as_slice());
    assert!(
        !stopped
            .values()
            .any(|entry| matches!(entry, OplogEntry::Revert { .. }))
    );
    assert_eq!(
        stopped
            .values()
            .filter(|e| matches!(e, OplogEntry::AgentInvocationStarted { .. }))
            .count(),
        2
    );
    assert_eq!(
        stopped
            .values()
            .filter(|e| matches!(e, OplogEntry::AgentInvocationFinished { .. }))
            .count(),
        2
    );
    assert_eq!(
        stopped
            .values()
            .filter(|e| matches!(e, OplogEntry::Suspend { .. }))
            .count(),
        2
    );
    assert!(
        !stopped
            .values()
            .any(|e| matches!(e, OplogEntry::Error { .. } | OplogEntry::Interrupted { .. }))
    );
    eprintln!(
        "[stale-target] real old window replaced, current target accepted, one current receipt, joined cleanup, completed history unchanged"
    );
    shutdown.cancel();
    Ok(())
}

mod activation {
    use super::*;
    use golem_common::model::agent::AgentMode;
    use golem_worker_executor::model::{ExecutionStatus, LookupResult};
    use golem_worker_executor::services::HasEvents;
    use golem_worker_executor::services::events::Event;
    use pretty_assertions::assert_eq;
    use test_r::test;

    /// The wait-suspend grace that keeps the invocation in its promise wait for the whole test.
    const NO_WAIT_SUSPEND: Duration = Duration::from_secs(3600);

    #[test]
    #[timeout("60s")]
    async fn consumed_suspend_teardown_does_not_survive_reactivation(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
        _tracing: &Tracing,
    ) -> anyhow::Result<()> {
        let context = TestContext::new(last_unique_id);
        let shutdown = CancellationToken::new();
        let metering = ResourceUsageMeteringConfig {
            compute: true,
            memory: false,
            filesystem: false,
        };
        let limits = ResourceLimitsGrpc::new(
            Arc::new(MutableResourceLimitsRegistry::new(available_quota_policy())),
            UNBOUNDED_BATCH_INTERVAL,
            Duration::ZERO,
            metering,
            shutdown.clone(),
        );
        let executor = start_with_resource_limits_and_configure(
            deps,
            &context,
            limits,
            Arc::new(move |config| {
                config.resource_usage_metering = metering;
                // The stop must find the invocation in its promise wait, not suspended by it.
                config.suspend.wait_suspend_grace = NO_WAIT_SUSPEND;
            }),
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_counters)
            .store()
            .await?;
        let name = agent_key!("Counter", "consumed-suspend");
        let id = executor.start_agent(&component.id, name.clone()).await?;
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &name, "increment", data_value!())
                .await?
                .into_typed::<u32>()?,
            1
        );
        let active = executor.production_active_agent(&id).await.unwrap();
        let worker = active.primary();
        idle_permit_released(&worker, "initial idle permit release").await?;
        assert!(worker.is_loaded().await);
        let fingerprint = worker.get_initial_worker_metadata().fingerprint;
        let key = IdempotencyKey::fresh();
        let stored_key = executor
            .external_invocation_key(&id.agent_id, &key, "increment_after_promise")
            .await?;
        // Finish scheduling before suspending so an outstanding caller or retry
        // cannot issue a startup request during teardown.
        executor
            .invoke_agent_with_key(
                &component,
                &name,
                &key,
                "increment_after_promise",
                data_value!(),
            )
            .await?;
        let promise = wait_for_promise_wait(&executor, &id.agent_id).await?;
        assert!(matches!(
            &*worker
                .owner_runtime_resources()
                .execution_status()
                .read()
                .unwrap(),
            ExecutionStatus::Running { .. }
        ));
        let accepted = InterruptKind::Suspend(Timestamp::now_utc());
        let mut receipt = worker
            .set_interrupting(accepted)
            .await?
            .context("a stop of a started invocation has a receipt")?;
        worker.join_accepted_stops_for_test().await?;
        assert_eq!(
            worker.selected_owner_failure_for_test().await,
            Some(ToolOwnerFailureMetadata::Lifecycle)
        );
        within(GATE_TIMEOUT, "the stop receipt", receipt.recv()).await??;
        wait_unloaded(&worker, "the stopped worker to unload").await?;
        worker.retained_cleanup_for_test().await?;
        let before_resume = raw_history(&worker).await?.entries;
        let suspends_before = before_resume
            .values()
            .filter(|e| matches!(e, OplogEntry::Suspend { .. }))
            .count();
        assert_eq!(suspends_before, 1);
        assert!(matches!(
            worker.lookup_invocation_result(&stored_key).await?,
            LookupResult::Pending
        ));
        executor.resume(&id, false).await?;
        executor
            .complete_promise(&context.default_environment_id, &promise, Vec::new())
            .await?;
        let result = within(
            GATE_TIMEOUT,
            "the resumed invocation's result",
            executor.invoke_and_await_agent_with_key(
                &component,
                &name,
                &key,
                "increment_after_promise",
                data_value!(),
            ),
        )
        .await;
        let entries = raw_history(&worker).await?.entries;
        let suspends_after = entries
            .values()
            .filter(|e| matches!(e, OplogEntry::Suspend { .. }))
            .count();
        eprintln!(
            "[lifecycle-regression] next demand: suspend markers {suspends_before} -> {suspends_after}, result={result:?}"
        );
        assert_eq!(
            suspends_after, 1,
            "one accepted stop must produce only one Suspend across reconstruction"
        );
        assert_eq!(result??.into_typed::<u32>()?, 2);
        assert_eq!(stored_key_starts(&entries, &stored_key).len(), 1);
        assert_eq!(
            entries
                .values()
                .filter(|e| matches!(e, OplogEntry::AgentInvocationFinished { .. }))
                .count(),
            3
        );
        assert!(
            !entries
                .values()
                .any(|e| matches!(e, OplogEntry::Interrupted { .. } | OplogEntry::Error { .. }))
        );
        assert_eq!(
            worker.get_initial_worker_metadata().fingerprint,
            fingerprint
        );
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &name, "increment", data_value!())
                .await?
                .into_typed::<u32>()?,
            3
        );
        shutdown.cancel();
        Ok(())
    }

    #[test]
    #[timeout("60s")]
    async fn explicit_interrupt_preserves_queued_invocation_behind_selected_writer_and_quota(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
        _tracing: &Tracing,
    ) -> anyhow::Result<()> {
        let policy = available_quota_policy();
        let registry = Arc::new(MutableResourceLimitsRegistry::new(policy.clone()));
        let shutdown = CancellationToken::new();
        let metering = ResourceUsageMeteringConfig {
            compute: true,
            memory: false,
            filesystem: false,
        };
        let limits = ResourceLimitsGrpc::new(
            registry.clone(),
            UNBOUNDED_BATCH_INTERVAL,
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
        let name = agent_key!("Counter", "frozen-interrupt-admission");
        let id = executor.start_agent(&component.id, name.clone()).await?;
        let active = executor.production_active_agent(&id).await.unwrap();
        let worker = active.primary();
        let mut events = worker.events().subscribe();
        let initial = raw_history(&worker).await?.entries;
        let constructor_key = initial
            .values()
            .find_map(|entry| match entry {
                OplogEntry::PendingAgentInvocation {
                    invocation_id: idempotency_key,
                    ..
                } => Some(*idempotency_key),
                _ => None,
            })
            .context("reserved constructor invocation")?;
        match worker.lookup_invocation_result(&constructor_key).await? {
            LookupResult::Complete(result) => {
                result?;
            }
            LookupResult::Pending => {
                events
                    .wait_for(|event| match event {
                        Event::InvocationCompleted {
                            agent_id,
                            idempotency_key,
                            result,
                        } if agent_id == &id.agent_id && idempotency_key == &constructor_key => {
                            Some(*result.clone())
                        }
                        _ => None,
                    })
                    .await??;
            }
            result => anyhow::bail!("constructor has no successful completion: {result:?}"),
        }
        let fingerprint = worker.get_initial_worker_metadata().fingerprint;
        let (selected, release_selected) = executor
            .gate_next_invocation_outcome_append(&id.agent_id)
            .await;
        let completed_key = IdempotencyKey::fresh();
        let stored_completed_key = executor
            .external_invocation_key(&id.agent_id, &completed_key, "increment")
            .await?;
        let first = tokio::spawn({
            let executor = executor.clone();
            let component = component.clone();
            let name = name.clone();
            let completed_key = completed_key.clone();
            async move {
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &name,
                        &completed_key,
                        "increment",
                        data_value!(),
                    )
                    .await
            }
        });
        selected.await?;
        // The selected result's terminal append keeps later work queued.
        let key = IdempotencyKey::fresh();
        let stored_key = executor
            .external_invocation_key(&id.agent_id, &key, "increment")
            .await?;
        executor
            .invoke_agent_with_key(&component, &name, &key, "increment", data_value!())
            .await?;
        let mut raw = worker.raw_interrupt_for_test();
        let accepted = InterruptKind::Interrupt(Timestamp::now_utc());
        let mut receipt = worker
            .set_interrupting(accepted)
            .await?
            .context("accepted user stop has no receipt")?;
        assert_eq!(
            worker.selected_owner_failure_for_test().await,
            Some(ToolOwnerFailureMetadata::Lifecycle)
        );
        assert_eq!(worker.await_interrupt_for_test().await, accepted);
        let entry = limits.initialize_account(context.account_id).await?;
        assert!(!entry.monthly_capacity_is_exhausted_for_test(AgentMode::Durable));
        let mut capacity_updates = limits
            .subscribe_capacity_updates_for_test(context.account_id)
            .await?;
        let mut exhausted = policy.clone();
        exhausted.available_fuel = 0;
        registry.set_policy(exhausted);
        let refresh = tokio::spawn({
            let limits = limits.clone();
            async move { limits.run_batch_for_test().await }
        });
        capacity_updates
            .wait_for(|_| entry.monthly_capacity_is_exhausted_for_test(AgentMode::Durable))
            .await?;
        drop(capacity_updates);
        assert!(entry.monthly_capacity_is_exhausted_for_test(AgentMode::Durable));
        let blocked = raw_history(&worker).await?.entries;
        assert_eq!(stored_key_starts(&blocked, &stored_completed_key).len(), 1);
        assert_eq!(
            blocked
                .values()
                .filter(|e| matches!(e, OplogEntry::AgentInvocationFinished { .. }))
                .count(),
            1,
            "only the constructor has finished before the selected writer append"
        );
        assert_eq!(blocked.values().filter(|e| matches!(e, OplogEntry::PendingAgentInvocation { invocation_id: idempotency_key, .. } if idempotency_key == &stored_key)).count(), 1);
        assert_eq!(stored_key_starts(&blocked, &stored_key).len(), 0);
        assert!(!blocked.values().any(|e| matches!(
            e,
            OplogEntry::Interrupted { .. } | OplogEntry::Suspend { .. } | OplogEntry::Error { .. }
        )));
        release_selected.send(false).unwrap();
        assert_eq!(first.await??.into_typed::<u32>()?, 1);
        assert_eq!(
            within(GATE_TIMEOUT, "the raw interrupt", raw.recv()).await??,
            accepted
        );
        worker.join_accepted_stops_for_test().await?;
        assert_eq!(
            worker.selected_owner_failure_for_test().await,
            Some(ToolOwnerFailureMetadata::Lifecycle)
        );
        within(
            GATE_TIMEOUT,
            "the stopped worker's command loop",
            worker.await_ready_to_process_commands(),
        )
        .await??;
        worker.retained_cleanup_for_test().await?;
        assert!(!worker.is_loaded().await);
        refresh.await?;
        receipt.recv().await?;
        assert!(matches!(
            receipt.try_recv(),
            Err(TryRecvError::Empty | TryRecvError::Closed)
        ));
        assert!(matches!(
            raw.try_recv(),
            Err(TryRecvError::Empty | TryRecvError::Closed)
        ));
        let entries = raw_history(&worker).await?.entries;
        let interrupted = entries
            .values()
            .filter(|e| matches!(e, OplogEntry::Interrupted { .. }))
            .count();
        let suspended = entries
            .values()
            .filter(|e| matches!(e, OplogEntry::Suspend { .. }))
            .count();
        eprintln!(
            "[lifecycle-regression] accepted={accepted:?}, owner={:?}, Interrupted={interrupted}, Suspend={suspended}",
            worker.selected_owner_failure_for_test().await
        );
        assert_eq!(
            (interrupted, suspended),
            (1, 0),
            "the explicit Interrupt owns the invocation terminal"
        );
        assert_eq!(stored_key_starts(&entries, &stored_key).len(), 0);
        assert_eq!(entries.values().filter(|e| matches!(e, OplogEntry::PendingAgentInvocation { invocation_id: idempotency_key, .. } if idempotency_key == &stored_key)).count(), 1);
        assert_eq!(
            entries
                .values()
                .filter(|e| matches!(e, OplogEntry::AgentInvocationFinished { .. }))
                .count(),
            2
        );
        assert!(
            !entries
                .values()
                .any(|e| matches!(e, OplogEntry::Error { .. }))
        );
        registry.set_policy(policy);
        limits.run_batch_for_test().await;
        executor.resume(&id, false).await?;
        assert_eq!(
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &name,
                    &key,
                    "increment",
                    data_value!()
                )
                .await?
                .into_typed::<u32>()?,
            2
        );
        let recovered = raw_history(&worker).await?.entries;
        assert_eq!(stored_key_starts(&recovered, &stored_key).len(), 1);
        assert_eq!(recovered.values().filter(|e| matches!(e, OplogEntry::PendingAgentInvocation { invocation_id: idempotency_key, .. } if idempotency_key == &stored_key)).count(), 1);
        assert_eq!(
            stored_key_starts(&recovered, &stored_completed_key).len(),
            1
        );
        assert_eq!(
            recovered
                .values()
                .filter(|e| matches!(e, OplogEntry::AgentInvocationFinished { .. }))
                .count(),
            3
        );
        assert_eq!(
            recovered
                .values()
                .filter(|e| matches!(e, OplogEntry::Interrupted { .. }))
                .count(),
            1
        );
        assert!(
            !recovered
                .values()
                .any(|e| matches!(e, OplogEntry::Suspend { .. } | OplogEntry::Error { .. }))
        );
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &name, "increment", data_value!())
                .await?
                .into_typed::<u32>()?,
            3
        );
        assert_eq!(
            worker.get_initial_worker_metadata().fingerprint,
            fingerprint
        );
        shutdown.cancel();
        Ok(())
    }
}

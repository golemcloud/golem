use super::*;
use golem_worker_executor_test_utils::callers;

mod initialization {
    use super::*;
    use anyhow::Context as _;
    use golem_common::model::InterruptKind;
    use golem_common::model::agent::AgentMode;
    use golem_common::model::oplog::{AgentError, OplogEntry, OplogErrorKind};
    use golem_worker_executor::services::{HasOplog, UsesAllDeps};
    use golem_worker_executor::worker::Worker;
    use pretty_assertions::assert_eq;
    use test_r::test;

    macro_rules! preparation_test {
        ($name:ident, $durable:expr) => {
            #[test]
            #[timeout("2m")]
            async fn $name(
                last_unique_id: &LastUniqueId,
                deps: &WorkerExecutorTestDependencies,
                #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
                _tracing: &Tracing,
            ) -> anyhow::Result<()> {
                quota_stop_during_core_initialization(
                    last_unique_id,
                    deps,
                    agent_counters,
                    $durable,
                )
                .await
            }
        };
    }

    preparation_test!(durable_quota_stop_during_real_core_initialization, true);
    preparation_test!(ephemeral_quota_stop_during_real_core_initialization, false);

    async fn quota_stop_during_core_initialization(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        agent_counters: &PrecompiledComponent,
        durable: bool,
    ) -> anyhow::Result<()> {
        let policy = MonthlyResourcePolicy {
            period: AccountUsagePeriod::current(),
            mode: MonthlyUsageMode::HardLimit,
            available_fuel: u64::MAX,
            available_memory_gb_seconds: u64::MAX,
            available_memory_byte_nanoseconds_remainder: 0,
            available_durable_storage_byte_seconds: u64::MAX,
            available_durable_storage_byte_nanoseconds_remainder: 0,
            available_ephemeral_storage_byte_seconds: u64::MAX,
            available_ephemeral_storage_byte_nanoseconds_remainder: 0,
        };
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
        let seed_id = executor
            .start_agent(&component.id, agent_key!("Counter", "preparation-seed"))
            .await?;
        let seed = executor
            .production_active_agent(&seed_id.clone())
            .await
            .unwrap()
            .primary();
        wait_for_invocation_pair(&executor, &seed_id.agent_id, OplogIndex::INITIAL).await?;
        tokio::time::timeout(Duration::from_secs(10), async {
            while seed.eviction_class().await.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .context("seed idle")?;
        let name = if durable {
            agent_key!("Counter", "monthly-preparation")
        } else {
            agent_key!("EphemeralCounter", "monthly-preparation")
        };
        let key = IdempotencyKey::fresh();
        let id = invocation_agent_id(
            &executor,
            component.environment_id,
            &name,
            durable,
            &key,
            "increment",
        );
        let owned = OwnedAgentId::new(context.default_environment_id, &id);
        let worker = Worker::get_or_create_suspended_with_freshness(
            seed.all(),
            &owned,
            None,
            vec![],
            None,
            None,
            &InvocationContextStack::fresh(),
            callers::anonymous(),
            golem_common::model::agent::InvocationFreshnessDisposition::MayExist,
            invocation_create_intent(&executor, component.id, &name, durable, &key, "increment"),
            Some(if durable {
                AgentMode::Durable
            } else {
                AgentMode::Ephemeral
            }),
        )
        .await?;
        let mut initializer = worker
            .owner_execution()
            .test_gate_next_monotonic_clock_start();
        Worker::start_if_needed(worker.clone()).await?;
        tokio::time::timeout(Duration::from_secs(10), initializer.entered())
            .await
            .context("core initializer gate")?;
        let before = executor.get_oplog(&owned, OplogIndex::INITIAL).await?;
        assert!(before.iter().any(|e| matches!(&e.entry, PublicOplogEntry::Start(start) if start.function_name == "monotonic_clock::now")));
        assert!(
            !before
                .iter()
                .any(|e| matches!(e.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        );
        let mut raw = worker.raw_interrupt_for_test();
        let helper = worker.await_interrupt_for_test();
        let mut exhausted = policy.clone();
        exhausted.available_memory_gb_seconds = 0;
        registry.set_policy(exhausted);
        let refresh = tokio::spawn({
            let limits = limits.clone();
            async move { limits.run_batch_for_test().await }
        });
        let quota_stop = worker.await_interrupt_for_test().await;
        assert!(matches!(quota_stop, InterruptKind::Suspend(_)));
        let mut receipt = published_interrupt_receipt(worker.as_ref()).await?;
        assert!(matches!(
            receipt.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), raw.recv())
                .await
                .context("preparation raw interrupt")??,
            quota_stop
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), helper).await?,
            quota_stop
        );
        initializer.release();
        tokio::time::timeout(
            Duration::from_secs(10),
            worker.join_accepted_stops_for_test(),
        )
        .await
        .context("preparation stop joins")??;
        tokio::time::timeout(Duration::from_secs(10), async {
            while worker.is_loaded().await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .context("preparation physical unload")?;
        worker.retained_cleanup_for_test().await?;
        refresh.await?;
        let entries = worker
            .oplog()
            .read_exact(
                OplogIndex::INITIAL,
                worker.oplog().current_oplog_index().await.as_u64(),
            )
            .await?;
        let errors: Vec<_> = entries
            .values()
            .filter_map(|e| match e {
                OplogEntry::Error { error, kind, .. } => Some((error, kind)),
                _ => None,
            })
            .collect();
        let suspends = entries
            .values()
            .filter(|e| matches!(e, OplogEntry::Suspend { .. }))
            .count();
        let received = receipt.try_recv();
        assert_eq!(
            received,
            Ok(()),
            "accepted preparation stop must acknowledge after physical unload"
        );
        assert!(matches!(
            receipt.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty
                | tokio::sync::broadcast::error::TryRecvError::Closed)
        ));
        assert!(
            !entries.values().any(|e| matches!(
                e,
                OplogEntry::AgentInvocationStarted { .. }
                    | OplogEntry::AgentInvocationFinished { .. }
            )),
            "core initialization cannot fabricate a guest invocation"
        );
        if durable {
            assert!(
                errors.is_empty(),
                "monthly preparation wrote recovery failure: {errors:?}"
            );
            assert_eq!(suspends, 1);
            registry.set_policy(policy);
            limits.run_batch_for_test().await;
            executor.resume(&owned, false).await?;
            assert_eq!(
                executor
                    .invoke_and_await_agent(&component, &name, "increment", data_value!())
                    .await?
                    .into_typed::<u32>()?,
                1
            );
            let recovered = executor.get_oplog(&owned, OplogIndex::INITIAL).await?;
            assert_eq!(
                recovered
                    .iter()
                    .filter(|e| matches!(e.entry, PublicOplogEntry::AgentInvocationStarted(_)))
                    .count(),
                2
            );
            assert_eq!(
                recovered
                    .iter()
                    .filter(|e| matches!(e.entry, PublicOplogEntry::AgentInvocationFinished(_)))
                    .count(),
                2
            );
        } else {
            assert!(
                matches!(
                    errors.as_slice(),
                    [(
                        AgentError::EphemeralCannotSuspend(_),
                        OplogErrorKind::Recovery
                    )]
                ),
                "{errors:?}"
            );
            assert_eq!(suspends, 0);
        }
        shutdown.cancel();
        Ok(())
    }
}

mod loaded_compute_admission {
    use super::*;
    use anyhow::Context as _;
    use golem_worker_executor::services::HasOplog;
    use pretty_assertions::assert_eq;
    use test_r::test;

    #[test]
    #[timeout("60s")]
    async fn exhausted_compute_after_idle_preserves_queued_invocation_and_recovers(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
        _tracing: &Tracing,
    ) -> anyhow::Result<()> {
        let policy = MonthlyResourcePolicy {
            period: AccountUsagePeriod::current(),
            mode: MonthlyUsageMode::HardLimit,
            available_fuel: u64::MAX,
            available_memory_gb_seconds: u64::MAX,
            available_memory_byte_nanoseconds_remainder: 0,
            available_durable_storage_byte_seconds: u64::MAX,
            available_durable_storage_byte_nanoseconds_remainder: 0,
            available_ephemeral_storage_byte_seconds: u64::MAX,
            available_ephemeral_storage_byte_nanoseconds_remainder: 0,
        };
        let registry = Arc::new(MutableResourceLimitsRegistry::new(policy.clone()));
        let shutdown = CancellationToken::new();
        let metering = ResourceUsageMeteringConfig {
            compute: true,
            memory: true,
            filesystem: true,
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
        let name = agent_key!("Counter", "loaded-compute-admission");
        let id = executor.start_agent(&component.id, name.clone()).await?;
        let owned = id.clone();
        let active = executor.production_active_agent(&owned).await.unwrap();
        let worker = active.primary();
        wait_for_invocation_pair(&executor, &id.agent_id, OplogIndex::INITIAL)
            .await
            .context("constructor Finished must commit before installing the setup append gate")?;
        tokio::time::timeout(
            Duration::from_secs(10),
            worker.await_ready_to_process_commands(),
        )
        .await
        .context("constructor did not finish before the setup invocation")??;
        let setup_key = IdempotencyKey::fresh();
        let mut finished = executor
            .gate_next_invocation_finished_append(&id.agent_id)
            .await;
        let setup = tokio_util::task::AbortOnDropHandle::new(tokio::spawn({
            let executor = executor.clone();
            let component = component.clone();
            let name = name.clone();
            async move {
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &name,
                        &setup_key,
                        "increment",
                        data_value!(),
                    )
                    .await
            }
        }));
        tokio::time::timeout(Duration::from_secs(10), finished.entered()).await?;
        assert!(matches!(
            finished.entry(),
            golem_common::model::oplog::OplogEntry::AgentInvocationFinished {
                method_name: Some(method),
                ..
            } if method == "increment"
        ));
        // Both requests queue a wake while the real Finished append holds the invocation.
        // The invocation drains both markers in its existing window, leaving stale wakes.
        let mut first_ready = std::pin::pin!(worker.await_ready_to_process_commands());
        let mut second_ready = std::pin::pin!(worker.await_ready_to_process_commands());
        assert!(futures::poll!(&mut first_ready).is_pending());
        assert!(futures::poll!(&mut second_ready).is_pending());
        drop(finished);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), setup)
                .await
                .context("setup result did not settle after its Finished append was released")???
                .into_typed::<u32>()?,
            1
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            first_ready.await?;
            second_ready.await
        })
        .await??;
        let entry = limits.initialize_account(context.account_id).await?;
        // The awaited physical update follows both wake notifications on the same
        // command queue. Its reply proves they were handled, not merely enqueued.
        tokio::time::timeout(
            Duration::from_secs(10),
            entry.apply_agent_filesystem_limit(u64::MAX),
        )
        .await?
        .map_err(|(owner, error)| anyhow::anyhow!("filesystem update for {owner}: {error}"))?;
        tokio::time::timeout(Duration::from_secs(10), async {
            while worker.eviction_class().await.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert!(
            worker
                .get_last_known_status()
                .await
                .pending_invocations
                .is_empty()
        );
        assert!(worker.is_loaded().await);
        let fingerprint = worker.get_initial_worker_metadata().fingerprint;
        let mut exhausted = policy.clone();
        exhausted.available_fuel = 0;
        registry.set_policy(exhausted.clone());
        tokio::time::timeout(Duration::from_secs(10), limits.run_batch_for_test()).await?;
        assert!(worker.is_loaded().await);
        assert_eq!(worker.selected_owner_failure_for_test().await, None);
        let key = IdempotencyKey::fresh();
        let stored_key = executor
            .external_invocation_key(&id.agent_id, &key, "increment")
            .await?;
        let before = executor.oplog_max_index(&id).await?;
        executor
            .invoke_agent_with_key(&component, &name, &key, "increment", data_value!())
            .await?;
        executor
            .wait_for_status(&id, AgentStatus::Suspended, Duration::from_secs(10))
            .await?;
        worker.join_accepted_stops_for_test().await?;
        tokio::time::timeout(Duration::from_secs(10), async {
            while worker.is_loaded().await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .context("compute admission must physically stop without entering the queued invocation")?;
        worker.retained_cleanup_for_test().await?;
        let stopped_prefix = executor.stored_oplog(&id.agent_id).await;
        let entries = worker
            .oplog()
            .read_exact(
                OplogIndex::INITIAL,
                worker.oplog().current_oplog_index().await.as_u64(),
            )
            .await?;
        use golem_common::model::oplog::OplogEntry;
        let final_suspends: Vec<_> = entries
            .iter()
            .filter_map(|(index, entry)| match entry {
                OplogEntry::Suspend { timestamp } => Some((*index, *timestamp)),
                _ => None,
            })
            .collect();
        assert_eq!(entries.values().filter(|entry| matches!(entry, OplogEntry::AgentInvocationStarted { invocation_id: idempotency_key, .. } if idempotency_key == &stored_key)).count(), 0);
        assert!(!entries.values().any(|entry| matches!(
            entry,
            OplogEntry::Interrupted { .. } | OplogEntry::Error { .. }
        )));
        assert_eq!(
            entries
                .values()
                .filter(|entry| matches!(entry, OplogEntry::Suspend { .. }))
                .count(),
            1,
            "one admission Suspend must remain authoritative: {final_suspends:?}"
        );
        assert_eq!(
            entries
                .values()
                .filter(|entry| matches!(entry, OplogEntry::AgentInvocationStarted { .. }))
                .count(),
            2
        );
        assert_eq!(
            entries
                .values()
                .filter(|entry| matches!(entry, OplogEntry::AgentInvocationFinished { .. }))
                .count(),
            2
        );
        registry.set_policy(policy);
        limits.run_batch_for_test().await;
        executor.resume(&id, false).await?;
        wait_for_invocation_pair(&executor, &id.agent_id, before).await?;
        let oplog = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
        assert_eq!(count_agent_invocation_pair_since(&oplog, before), (1, 1));
        assert_eq!(
            worker.get_initial_worker_metadata().fingerprint,
            fingerprint
        );
        let recovered = worker
            .oplog()
            .read_exact(
                OplogIndex::INITIAL,
                worker.oplog().current_oplog_index().await.as_u64(),
            )
            .await?;
        assert_eq!(recovered.values().filter(|entry| matches!(entry, OplogEntry::AgentInvocationStarted { invocation_id: idempotency_key, .. } if idempotency_key == &stored_key)).count(), 1);
        let recovered_raw = executor.stored_oplog(&id.agent_id).await;
        assert!(recovered_raw.len() >= stopped_prefix.len());
        assert_eq!(
            &recovered_raw[..stopped_prefix.len()],
            stopped_prefix.as_slice(),
            "ordinary reconstruction must retain the complete committed admission prefix"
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
}

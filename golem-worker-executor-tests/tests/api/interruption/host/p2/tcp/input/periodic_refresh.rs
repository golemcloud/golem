use super::*;
use crate::api::interruption::support::{RawHistory, stop_when_idle};
use anyhow::Context as _;
use golem_test_framework::oplog::OplogView;
use test_r::test;

#[test]
#[timeout("2m")]
async fn durable_periodic_refresh_stops_overage_tcp_after_owner_selects_hard_limit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    periodic_refresh_stops_overage_tcp(last_unique_id, deps, component, AgentMode::Durable).await
}

#[test]
#[timeout("2m")]
async fn ephemeral_periodic_refresh_stops_overage_tcp_after_owner_selects_hard_limit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    periodic_refresh_stops_overage_tcp(last_unique_id, deps, component, AgentMode::Ephemeral).await
}

/// The batch interval of the uncontrolled periodic service: ordinary timer ticks drive it.
const REFRESH_TICK: Duration = Duration::from_millis(100);

async fn periodic_refresh_stops_overage_tcp(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    mode: AgentMode,
) -> anyhow::Result<()> {
    let mut policy = Resource::Memory.policy();
    policy.mode = MonthlyUsageMode::AllowOverage;
    policy.available_memory_gb_seconds = 0;
    let quota = QuotaSetup::metering_only(Resource::Memory)
        .policy(policy)
        .batch_interval(REFRESH_TICK)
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
            agent_key!("Networking", "periodic-refresh-seed"),
        )
        .await
        .context("seed initialization")?;
    stop_when_idle(&seed, "seed idle teardown").await?;
    limits.initialize_account(context.account_id).await?;
    // Observe ordinary ticks after seed settlement; do not drive a second batch beside the timer.
    let mut updates = limits
        .subscribe_capacity_updates_for_test(context.account_id)
        .await?;
    for _ in 0..2 {
        updates.borrow_and_update();
        within(
            GATE_TIMEOUT,
            "ordinary seed refresh tick",
            updates.changed(),
        )
        .await??;
    }
    drop(updates);
    let baseline_updates = registry.applied_updates().len();
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("Networking", "periodic-policy-refresh")
    } else {
        agent_key!("EphemeralNetworking", "periodic-policy-refresh")
    };
    let key = IdempotencyKey::fresh();
    let method = Operation::Read.method();
    let target = quota
        .suspended_target(&seed, &component, &name, durable, &key, method)
        .await?;
    let owned = &target.owned;
    let worker = &target.worker;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let mut invocation = Some(AbortOnDropHandle::new(tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &name, &key, method, data_value!(port))
                .await
        }
    })));
    let mut refresh = None;
    let result = async {
        let (mut peer, _) =
            within(GATE_TIMEOUT, "initial TCP connection", listener.accept()).await??;
        let invocation_ref = &invocation;
        let (initial, setup) = spin_until(GATE_TIMEOUT, "the TCP read Start", move || async move {
            let entries = executor.committed_oplog(owned).await?;
            if let Ok(setup) = input_setup(&entries, Operation::Read) {
                return Ok(Ok((entries, setup)));
            }
            ensure!(!request_is_finished(invocation_ref));
            Ok(Err(format!("{} entries", entries.len())))
        })
        .await?;
        let admitted_revision = registry.current_limits().monthly_policy_revision;
        ensure!(count_agent_invocation_pair_since(&initial, OplogIndex::INITIAL) == (2, 1));
        let prefix = target.stored_oplog().await?;
        ensure!(!prefix.is_empty(), "committed invocation prefix");
        let mut raw = worker.raw_interrupt_for_test();
        let mut updates = limits
            .subscribe_capacity_updates_for_test(context.account_id)
            .await?;
        updates.borrow_and_update();
        within(
            GATE_TIMEOUT,
            "ordinary overage refresh with a silent TCP peer",
            updates.changed(),
        )
        .await??;
        ensure!(
            !request_is_finished(&invocation),
            "overage must keep the silent invocation live"
        );

        // The owner selects the hard limit; the next ordinary refresh tick applies it.
        {
            let mut current = registry.limits.lock().unwrap();
            current.monthly_policy.mode = MonthlyUsageMode::HardLimit;
            current.monthly_usage_mode_revision += 1;
            current.monthly_policy_revision += 1;
        }
        ensure!(matches!(
            within(GATE_TIMEOUT, "suspend signal", raw.recv()).await??,
            InterruptKind::Suspend(_)
        ));
        let mut byte = [0];
        ensure!(within(GATE_TIMEOUT, "peer closure", peer.read(&mut byte)).await?? == 0);
        within(GATE_TIMEOUT, "stop, unload and retained cleanup", async {
            worker.join_accepted_stops_for_test().await?;
            while worker.is_loaded().await {
                tokio::task::yield_now().await;
            }
            worker.retained_cleanup_for_test().await
        })
        .await??;
        ensure_stored_prefix(
            &target.stored_oplog().await?,
            &prefix,
            "stop changed the full committed prefix",
        )?;
        let stopped = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(input_setup(&stopped, Operation::Read)? == setup);
        ensure!(
            stopped.call(setup.1).terminal_count() == 0,
            "the stop leaves the read pending"
        );
        let stored = RawHistory {
            entries: target.stored_oplog().await?,
        };
        let errors = stored.errors();
        let suspends = stored.suspends();
        if durable {
            ensure!(errors.is_empty() && suspends == 1);
            ensure!(count_agent_invocation_pair_since(&stopped, OplogIndex::INITIAL) == (2, 1));
            ensure!(!request_is_finished(&invocation));
        } else {
            ensure!(suspends == 0);
            ensure_ephemeral_stop_error(Resource::Memory, &errors)?;
            ensure!(
                join_request(&mut invocation, "ephemeral monthly result")
                    .await?
                    .is_err()
            );
        }

        // Settlement through ordinary ticks: the closed window is charged once and stops.
        for _ in 0..2 {
            updates.borrow_and_update();
            within(
                GATE_TIMEOUT,
                "ordinary post-close settlement tick",
                updates.changed(),
            )
            .await??;
        }
        let settled = registry.applied_updates();
        check_accounting(
            &settled[baseline_updates..],
            Resource::Memory,
            durable,
            admitted_revision,
            quota.policy.period,
        )?;
        let settled_count = settled.len();
        updates.borrow_and_update();
        within(
            GATE_TIMEOUT,
            "ordinary closed-window zero-usage tick",
            updates.changed(),
        )
        .await??;
        for update in &registry.applied_updates()[settled_count..] {
            ensure!(
                update.memory_gb_seconds_delta == 0
                    && update.memory_byte_nanoseconds_remainder == 0,
                "closed window accrued usage: {update:?}"
            );
        }

        let mut grant = quota.policy.clone();
        grant.mode = MonthlyUsageMode::HardLimit;
        grant.available_memory_gb_seconds = u64::MAX;
        registry.set_policy(grant);
        let grant_revision = registry.current_limits().monthly_policy_revision;
        within(GATE_TIMEOUT, "the granted policy", async {
            while limits
                .initialized_policy_revision_for_test(context.account_id)
                .await
                != Some(grant_revision)
            {
                updates.changed().await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        drop(updates);

        if durable {
            executor.resume(owned, false).await?;
            let (mut peer, _) =
                within(GATE_TIMEOUT, "fixture reconnect", listener.accept()).await??;
            peer.write_all(b"x").await?;
            Operation::Read.assert_result(
                join_request(&mut invocation, "durable continuation").await??,
                1,
            )?;
            let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
            ensure!(poll_starts(&recovered).len() == 2 && poll_starts(&recovered)[0] == setup.0);
            ensure!(
                recovered.call(setup.1).terminal_count() == 1
                    && ends_with_connection_loss(&recovered, setup.1),
                "the pending read completes with the lost connection"
            );
            ensure_stored_prefix(
                &target.stored_oplog().await?,
                &prefix,
                "recovery changed the full committed prefix",
            )?;
            ensure!(count_agent_invocation_pair_since(&recovered, OplogIndex::INITIAL) == (2, 2));
            assert_settled_history(&recovered)?;
            Operation::Read.assert_result(
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &name,
                        &key,
                        method,
                        data_value!(port),
                    )
                    .await?,
                1,
            )?;
        } else {
            ensure!(
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &name,
                        &key,
                        method,
                        data_value!(port)
                    )
                    .await
                    .is_err()
            );
            let probe_key = IdempotencyKey::fresh();
            let probe = executor.invoke_and_await_agent_with_key(
                &component,
                &name,
                &probe_key,
                method,
                data_value!(port),
            );
            let probe_peer = async {
                let (mut peer, _) = listener.accept().await?;
                peer.write_all(b"x").await?;
                ensure!(peer.read(&mut byte).await? == 0);
                Ok::<_, anyhow::Error>(())
            };
            let (result, ()) = within(GATE_TIMEOUT, "fresh ephemeral probe", async {
                tokio::try_join!(probe, probe_peer)
            })
            .await??;
            Operation::Read.assert_result(result, 0)?;
        }
        ensure!(
            tokio::time::timeout(QUIET_WINDOW, listener.accept())
                .await
                .is_err(),
            "a terminal/cached original key must not reconnect"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;
    drop(listener);
    finish_input_test(
        result,
        executor,
        &target.id,
        worker,
        &mut invocation,
        &mut refresh,
    )
    .await
}

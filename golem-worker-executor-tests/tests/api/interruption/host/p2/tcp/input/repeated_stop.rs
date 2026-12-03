use super::*;
use crate::api::interruption::support::STORAGE_MONITOR_TIMEOUT;
use anyhow::Context as _;
use golem_common::model::Timestamp;
use test_r::test;
use tokio::sync::broadcast::error::TryRecvError;

macro_rules! repeated_stop_case {
    ($name:ident, $mode:ident, $user_stop:expr) => {
        #[test]
        #[ignore = "requires the privileged managed XFS test runner"]
        #[timeout("2m")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            repeated_stop(
                last_unique_id,
                deps,
                host_api_tests,
                AgentMode::$mode,
                $user_stop,
            )
            .await
        }
    };
}

repeated_stop_case!(
    durable_claimed_quota_stop_preserves_reason_after_policy_update,
    Durable,
    false
);
repeated_stop_case!(
    ephemeral_claimed_quota_stop_preserves_reason_after_policy_update,
    Ephemeral,
    false
);
repeated_stop_case!(
    durable_claimed_user_stop_preserves_reason_after_policy_update,
    Durable,
    true
);
repeated_stop_case!(
    ephemeral_claimed_user_stop_preserves_reason_after_policy_update,
    Ephemeral,
    true
);

/// How long the test checks that the outcome gate keeps the native socket open.
const RETAINED_SOCKET_WINDOW: Duration = Duration::from_millis(20);

async fn repeated_stop(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    mode: AgentMode,
    user_stop: bool,
) -> anyhow::Result<()> {
    let mut policy = Resource::Storage.policy();
    policy.available_durable_storage_byte_seconds = 1;
    policy.available_ephemeral_storage_byte_seconds = 1;
    policy.available_memory_gb_seconds = u64::MAX;
    let metering = ResourceUsageMeteringConfig {
        compute: false,
        memory: true,
        filesystem: true,
    };
    let quota = QuotaSetup::metering(Resource::Storage, metering)
        .managed_filesystem()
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
    let mut refresh = None;
    let component = quota.store(host_api_tests).await?;
    let seed = quota
        .idle_seed(&component, agent_key!("Networking", "repeated-stop-seed"))
        .await?;
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("Networking", "repeated-stop")
    } else {
        agent_key!("EphemeralNetworking", "repeated-stop")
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
    let mut release_outcome = None;
    let result = async {
        let (mut peer, _) =
            within(SETTLE_TIMEOUT, "first TCP connection", listener.accept()).await??;
        spin_until(GATE_TIMEOUT, "the TCP read Start", move || async move {
            let entries = executor.committed_oplog(owned).await?;
            Ok(match input_setup(&entries, Operation::Read) {
                Ok(_) => Ok(()),
                Err(error) => Err(error.to_string()),
            })
        })
        .await?;
        limits.initialize_account(context.account_id).await?;
        let mut raw = worker.raw_interrupt_for_test();
        let helper = worker.await_interrupt_for_test();
        let (selected, release) = executor
            .gate_next_invocation_outcome_append(&target.id)
            .await;
        release_outcome = Some(release);
        let mut selected = Some(selected);
        let mut receipt = None;
        let mut signal = None;
        if user_stop {
            let kind = InterruptKind::Interrupt(Timestamp::now_utc());
            receipt = worker.set_interrupting(kind).await?;
            within(
                GATE_TIMEOUT,
                "the gated outcome append",
                selected.take().unwrap(),
            )
            .await??;
            signal = Some(kind);
        }
        allocate_storage(owned).await?;
        if !user_stop {
            // Storage exhaustion is sampled on the ordinary 30-second monitor cadence.
            within(
                STORAGE_MONITOR_TIMEOUT,
                "storage exhaustion must publish the first stop",
                worker.await_interrupt_for_test(),
            )
            .await?;
            receipt = Some(published_interrupt_receipt(worker.as_ref()).await?);
            within(
                GATE_TIMEOUT,
                "the gated outcome append",
                selected.take().unwrap(),
            )
            .await??;
        }
        let observed = within(GATE_TIMEOUT, "the stop signal", raw.recv()).await??;
        if let Some(requested) = signal {
            ensure!(observed == requested);
        }
        let signal = observed;
        ensure!(user_stop || matches!(signal, InterruptKind::Suspend(_)));
        let mut receipt = receipt.context("missing first stop receipt")?;
        ensure!(within(GATE_TIMEOUT, "the first interrupt", helper).await? == signal);
        ensure!(
            within(
                GATE_TIMEOUT,
                "the retained interrupt",
                worker.await_interrupt_for_test()
            )
            .await?
                == signal
        );
        ensure!(
            worker.selected_owner_failure_for_test().await
                == Some(ToolOwnerFailureMetadata::Lifecycle)
        );
        ensure!(worker.is_loaded().await);
        ensure!(!request_is_finished(&invocation));
        ensure!(matches!(receipt.try_recv(), Err(TryRecvError::Empty)));

        // A different exhausted resource must not replace the first retained reason either.
        let mut exhausted = quota.policy.clone();
        exhausted.available_memory_gb_seconds = 0;
        registry.set_policy(exhausted);
        start_refresh(limits, registry, context.account_id, &mut refresh).await?;
        ensure!(
            worker.selected_owner_failure_for_test().await
                == Some(ToolOwnerFailureMetadata::Lifecycle)
        );
        ensure!(
            within(
                GATE_TIMEOUT,
                "the retained interrupt",
                worker.await_interrupt_for_test()
            )
            .await?
                == signal
        );
        ensure!(matches!(raw.try_recv(), Err(TryRecvError::Closed)));
        ensure!(matches!(receipt.try_recv(), Err(TryRecvError::Empty)));
        let mut byte = [0];
        ensure!(
            tokio::time::timeout(RETAINED_SOCKET_WINDOW, peer.read(&mut byte))
                .await
                .is_err(),
            "outcome gate must retain the native socket"
        );
        release_outcome.take().unwrap().send(false).unwrap();
        within(GATE_TIMEOUT, "the stop receipt", receipt.recv()).await??;
        ensure!(within(GATE_TIMEOUT, "peer closure", peer.read(&mut byte)).await?? == 0);
        target.wait_unloaded("physical window closure").await?;
        target.settle_stops().await?;
        join_request(&mut refresh, "stop refresh").await?;
        ensure!(receipt.try_recv().is_err(), "one stop receipt only");
        ensure!(raw.try_recv().is_err(), "one typed publication only");

        let stopped = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(count_agent_invocation_pair_since(&stopped, OplogIndex::INITIAL) == (2, 1));
        let history = target.raw_history().await?;
        let errors = history.errors();
        let suspends = history.suspends();
        let interrupted = history.interrupts();
        if user_stop {
            ensure!(
                errors.is_empty() && suspends == 0 && interrupted == 1,
                "{:?}",
                history.entries
            );
            ensure!(
                join_request(&mut invocation, "invocation result")
                    .await?
                    .is_err()
            );
        } else if durable {
            ensure!(
                errors.is_empty() && suspends == 1 && interrupted == 0,
                "{:?}",
                history.entries
            );
            ensure!(!request_is_finished(&invocation));
        } else {
            ensure!(suspends == 0 && interrupted == 0);
            ensure_ephemeral_stop_error(Resource::Storage, &errors)?;
            ensure!(
                join_request(&mut invocation, "invocation result")
                    .await?
                    .is_err()
            );
            // Terminal ephemeral failure must take the archival branch, not a late TryStop.
            spin_until(
                GATE_TIMEOUT,
                "ephemeral archival removes the stopped owner",
                move || async move {
                    Ok(match executor.production_active_agent(owned).await {
                        Some(_) => Err("the owner is still active".to_string()),
                        None => Ok(()),
                    })
                },
            )
            .await?;
        }
        limits.run_batch_for_test().await;
        assert_storage_deleted(owned)?;

        if durable && !user_stop {
            let mut grant = quota.policy.clone();
            grant.available_durable_storage_byte_seconds = u64::MAX;
            registry.set_policy(grant);
            start_refresh(limits, registry, context.account_id, &mut refresh).await?;
            join_request(&mut refresh, "policy refresh").await?;
            executor.resume(owned, false).await?;
            // The pending read fails with the lost connection, and the fixture reconnects.
            let (mut peer, _) =
                within(GATE_TIMEOUT, "fixture reconnect", listener.accept()).await??;
            peer.write_all(b"x").await?;
            Operation::Read.assert_result(
                join_request(&mut invocation, "invocation result").await??,
                1,
            )?;
            let history = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
            ensure!(count_agent_invocation_pair_since(&history, OplogIndex::INITIAL) == (2, 2));
            assert_settled_history(&history)?;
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
            ensure!(
                tokio::time::timeout(QUIET_WINDOW, listener.accept())
                    .await
                    .is_err()
            );
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Some(release) = release_outcome {
        let _ = release.send(false);
    }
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

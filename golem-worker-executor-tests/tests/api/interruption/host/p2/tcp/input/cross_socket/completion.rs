use super::*;
use crate::api::interruption::support::wait_unloaded;
use test_r::test;

#[test]
#[timeout("2m")]
async fn durable_p2_cross_socket_splice_completion_before_stop_and_history_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let quota = QuotaSetup::metering_only(Resource::Memory)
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
    let mut refresh = None;
    let component = quota.store(host_api_tests).await?;
    let name = agent_key!("Networking", "p2-cross-splice-completion-history");
    let id = executor.start_agent(&component.id, name.clone()).await?;
    wait_for_invocation_pair(executor, &id.agent_id, OplogIndex::INITIAL).await?;
    let worker = executor
        .production_active_agent(&id)
        .await
        .unwrap()
        .primary();
    stop_when_idle(&worker, "target idle teardown").await?;
    let source = TcpListener::bind("127.0.0.1:0").await?;
    let destination = TcpListener::bind("127.0.0.1:0").await?;
    let source_port = source.local_addr()?.port();
    let destination_port = destination.local_addr()?.port();
    ensure!(source_port != destination_port);
    let key = IdempotencyKey::fresh();
    let mut invocation = Some(AbortOnDropHandle::new(tokio::spawn({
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
                    data_value!(source_port, destination_port),
                )
                .await
        }
    })));
    let result = async {
        let mut splice = peers(&source, &destination).await?;
        let (selected, release) = executor
            .gate_next_invocation_outcome_append(&id.agent_id)
            .await;
        splice.echo().await?;
        within(GATE_TIMEOUT, "the gated outcome append", selected).await??;
        let starts = cross_setup(&executor.committed_oplog(&id).await?, 2)?;
        let mut raw = worker.raw_interrupt_for_test();
        let mut exhausted = policy.clone();
        exhausted.available_memory_gb_seconds = 0;
        registry.set_policy(exhausted);
        start_refresh(limits, registry, context.account_id, &mut refresh).await?;
        let owner = &worker;
        spin_until(
            GATE_TIMEOUT,
            "the selected owner failure",
            move || async move {
                Ok(match owner.selected_owner_failure_for_test().await {
                    Some(_) => Ok(()),
                    None => Err("no owner failure selected".to_string()),
                })
            },
        )
        .await?;
        within(
            GATE_TIMEOUT,
            "accepted stops",
            worker.join_accepted_stops_for_test(),
        )
        .await??;
        ensure!(!request_is_finished(&invocation));
        release.send(false).unwrap();
        ensure!(
            join_request(&mut invocation, "invocation result")
                .await??
                .into_typed::<Result<(u32, u64), String>>()?
                == Ok((0, 1))
        );
        ensure!(matches!(
            within(GATE_TIMEOUT, "suspend signal", raw.recv()).await??,
            InterruptKind::Suspend(_)
        ));
        within(
            GATE_TIMEOUT,
            "accepted stops",
            worker.join_accepted_stops_for_test(),
        )
        .await??;
        wait_unloaded(&worker, "completion-first physical unload").await?;
        within(
            GATE_TIMEOUT,
            "retained cleanup",
            worker.retained_cleanup_for_test(),
        )
        .await??;
        join_request(&mut refresh, "stop refresh").await?;
        ensure!(!worker.is_loaded().await);
        let completed = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
        ensure!(cross_setup(&completed, 2)? == starts);
        assert_settled_history(&completed)?;
        ensure!(count_agent_invocation_pair_since(&completed, OplogIndex::INITIAL) == (2, 2));
        ensure!(
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &name,
                    &key,
                    METHOD,
                    data_value!(source_port, destination_port)
                )
                .await?
                .into_typed::<Result<(u32, u64), String>>()?
                == Ok((0, 1))
        );
        ensure_no_connection(&source, &destination).await?;
        registry.set_policy(policy.clone());
        start_refresh(limits, registry, context.account_id, &mut refresh).await?;
        join_request(&mut refresh, "policy refresh").await?;
        let fresh_key = IdempotencyKey::fresh();
        let fresh = executor.invoke_and_await_agent_with_key(
            &component,
            &name,
            &fresh_key,
            METHOD,
            data_value!(source_port, destination_port),
        );
        let peer_work = async {
            // The completed historical splice replays from the oplog without connecting.
            peers(&source, &destination).await?.echo().await
        };
        let (fresh, ()) = within(GATE_TIMEOUT, "fresh invocation", async {
            tokio::try_join!(fresh, peer_work)
        })
        .await??;
        ensure!(fresh.into_typed::<Result<(u32, u64), String>>()? == Ok((0, 1)));
        ensure_no_connection(&source, &destination).await?;
        let history = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
        ensure!(count_agent_invocation_pair_since(&history, OplogIndex::INITIAL) == (3, 3));
        ensure!(cross_setup(&history, 4)?.len() == 4);
        assert_settled_history(&history)?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    drop(source);
    drop(destination);
    finish_input_test(
        result,
        executor,
        &id.agent_id,
        &worker,
        &mut invocation,
        &mut refresh,
    )
    .await
}

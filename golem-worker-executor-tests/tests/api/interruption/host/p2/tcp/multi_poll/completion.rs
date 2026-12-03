use super::*;
use crate::api::interruption::support::stop_when_idle;
use test_r::test;

#[test]
#[timeout("2m")]
async fn durable_p2_multi_poll_duplicate_indices_completion_before_stop_and_history_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    completion_and_history(last_unique_id, deps, host_api_tests, true).await
}

#[test]
#[timeout("2m")]
async fn durable_p2_multi_poll_completion_before_stop_and_history_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    completion_and_history(last_unique_id, deps, host_api_tests, false).await
}

async fn completion_and_history(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    duplicate: bool,
) -> anyhow::Result<()> {
    let method = if duplicate {
        "tcp_inputs_duplicate_poll_p2"
    } else {
        METHOD
    };
    let count = if duplicate { 3 } else { 2 };
    let quota = QuotaSetup::metering_only(Resource::Memory)
        .configure(|config| config.agent_sockets.enabled = true)
        .start(deps, last_unique_id)
        .await?;
    let executor = &quota.executor;
    let component = quota.store(host_api_tests).await?;
    let name = agent_key!("Networking", "p2-multi-poll-completion-history");
    let id = executor.start_agent(&component.id, name.clone()).await?;
    wait_for_invocation_pair(executor, &id.agent_id, OplogIndex::INITIAL).await?;
    let target = QuotaTarget {
        worker: executor
            .production_active_agent(&id)
            .await
            .unwrap()
            .primary(),
        owned: id.clone(),
        id: id.agent_id,
        mode: AgentMode::Durable,
    };
    let worker = &target.worker;
    stop_when_idle(worker, "target idle teardown").await?;
    let listeners = listeners().await?;
    let first_port = listeners[0].local_addr()?.port();
    let second_port = listeners[1].local_addr()?.port();
    let key = IdempotencyKey::fresh();
    let stored_key = executor
        .external_invocation_key(&id.agent_id, &key, method)
        .await?;
    let mut invocation = tokio::spawn({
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
                    method,
                    data_value!(first_port, second_port),
                )
                .await
        }
    });
    let result = async {
        let mut effects = PeerEffects::default();
        let mut peers = accept_pair(&listeners, &mut effects).await?;
        let start = wait_for_input_poll(executor, &id.agent_id, &stored_key, count).await?;
        let (selected, release) = executor.gate_next_invocation_outcome_append(&id.agent_id).await;
        release_second(&mut peers, &mut effects).await?;
        within(GATE_TIMEOUT, "the gated outcome append", selected).await??;
        let completed_poll = executor.committed_oplog(&id).await?;
        let recorded = poll_result(&completed_poll, start)?;
        assert_indices(&recorded, duplicate)?;
        ensure!(input_poll(&completed_poll, &stored_key, count, Some(&recorded))? == start);
        assert_invocation(&completed_poll, &stored_key, 0)?;
        let mut raw = worker.raw_interrupt_for_test();
        let refresh = quota.exhaust().await?;
        let owner = worker;
        spin_until(GATE_TIMEOUT, "the selected owner failure", move || async move {
            Ok(match owner.selected_owner_failure_for_test().await {
                Some(_) => Ok(()),
                None => Err("no owner failure selected".to_string()),
            })
        })
        .await?;
        within(GATE_TIMEOUT, "accepted stops", worker.join_accepted_stops_for_test()).await??;
        ensure!(!invocation.is_finished());
        release.send(false).unwrap();
        let result = within(GATE_TIMEOUT, "the completed invocation", &mut invocation)
            .await???
            .into_typed::<Result<(u32, Vec<u32>), String>>()?;
        ensure!(result == Ok((0, recorded.clone())));
        ensure!(matches!(
            within(GATE_TIMEOUT, "suspend signal", raw.recv()).await??,
            InterruptKind::Suspend(_)
        ));
        within(GATE_TIMEOUT, "accepted stops", worker.join_accepted_stops_for_test()).await??;
        target.wait_unloaded("completion-first physical unload").await?;
        within(GATE_TIMEOUT, "retained cleanup", worker.retained_cleanup_for_test()).await??;
        refresh.await?;
        ensure!(!worker.is_loaded().await);
        closed_pair(&mut peers, &mut effects).await?;
        ensure!(effects.accepts == [1, 1] && effects.closed == [1, 1] && effects.sent == [0, 1]);
        let completed = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
        ensure!(input_poll(&completed, &stored_key, count, Some(&recorded))? == start);
        assert_invocation(&completed, &stored_key, 1)?;
        settled_history(&completed)?;
        ensure!(count_agent_invocation_pair_since(&completed, OplogIndex::INITIAL) == (2, 2));
        let cached = executor.invoke_and_await_agent_with_key(
            &component, &name, &key, method, data_value!(first_port, second_port),
        ).await?.into_typed::<Result<(u32, Vec<u32>), String>>()?;
        ensure!(cached == Ok((0, recorded.clone())));
        no_connections(&listeners).await?;
        ensure!(!worker.is_loaded().await);

        quota.set_policy(quota.policy.clone()).await?.await?;
        // Physical reconstruction replays the completed connects, poll and reads from the
        // oplog: the historical peers get no connection.
        let fresh_key = IdempotencyKey::fresh();
        let stored_fresh_key = executor
            .external_invocation_key(&id.agent_id, &fresh_key, method)
            .await?;
        let fresh = executor.invoke_and_await_agent_with_key(
            &component, &name, &fresh_key, method, data_value!(first_port, second_port),
        );
        let peers = async {
            let mut fresh_peers = accept_pair(&listeners, &mut effects).await?;
            release_second(&mut fresh_peers, &mut effects).await?;
            closed_pair(&mut fresh_peers, &mut effects).await?;
            Ok::<_, anyhow::Error>(())
        };
        let (fresh, ()) = within(GATE_TIMEOUT, "fresh invocation", async { tokio::try_join!(fresh, peers) }).await??;
        let (losses, fresh_result) = fresh.into_typed::<Result<(u32, Vec<u32>), String>>()?.map_err(anyhow::Error::msg)?;
        ensure!(losses == 0);
        assert_indices(&fresh_result, duplicate)?;
        no_connections(&listeners).await?;
        ensure!(effects.accepts == [2, 2] && effects.closed == [2, 2] && effects.sent == [0, 2]);
        let history = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
        ensure!(input_poll(&history, &stored_key, count, Some(&recorded))? == start);
        input_poll(&history, &stored_fresh_key, count, Some(&fresh_result))?;
        ensure!(poll_starts(&history).len() == 6, "completed history adds no poll Start");
        assert_invocation(&history, &stored_key, 1)?;
        assert_invocation(&history, &stored_fresh_key, 1)?;
        ensure!(count_agent_invocation_pair_since(&history, OplogIndex::INITIAL) == (3, 3));
        settled_history(&history)?;
        info!(%key, %fresh_key, %start, duplicate, ?recorded, ?effects,
            "B readiness indices persisted; completed history replayed without connecting; fresh poll completed separately");
        Ok::<_, anyhow::Error>(())
    }.await;
    drop(listeners);
    if result.is_err() {
        target.abandon(executor, &mut invocation).await;
        abort_unfinished(&mut invocation).await;
    }
    drop(target);
    drop(quota);
    result
}

fn assert_indices(indices: &[u32], duplicate: bool) -> anyhow::Result<()> {
    let mut sorted = indices.to_vec();
    sorted.sort_unstable();
    if duplicate {
        ensure!(
            sorted == [0, 2],
            "B alone ready in [B, A, B] must return both indices: {indices:?}"
        );
    } else {
        ensure!(indices == [1], "only B ready in [A, B]: {indices:?}");
    }
    Ok(())
}

use super::*;
use golem_worker_executor::worker::{CreateIntent, NewOwner};
use test_r::test;

#[test]
#[timeout("2m")]
async fn websocket_handshake_completion_before_quota_exhaustion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let quota = QuotaSetup::managed(Resource::Memory)
        .configure(|config| config.max_websocket_connections = 1)
        .start(deps, last_unique_id)
        .await?;
    let component = quota.store(host_api_tests).await?;
    let name = agent_key!("WebsocketTest", "monthly-ws-handshake-completion");
    let key = IdempotencyKey::fresh();
    let id = crate::agent::keyed_agent_id(component.environment_id, &name).agent_id;
    let owned = OwnedAgentId::new(quota.context.default_environment_id, &id);
    let seed = quota
        .seed_agent(
            &component,
            agent_key!("WebsocketTest", "monthly-ws-handshake-control-seed"),
        )
        .await?;
    let target = quota
        .suspended_target_with(
            &seed,
            owned,
            AgentMode::Durable,
            CreateIntent::Create {
                ancestors: Default::default(),
                parent_invocation: None,
                owner: NewOwner::keyed(component.id, name.clone()),
                idempotency_key: None,
                exclusive: false,
            },
        )
        .await?;
    let executor = &quota.executor;
    let worker = &target.worker;
    let owned = &target.owned;
    let pool = worker.websocket_connection_pool();
    let free = within(
        POOL_TIMEOUT,
        "WebSocket pool initially free",
        pool.acquire(),
    )
    .await??;
    drop(free);
    let mut peer = Peer::start_with_held_handshake(true).await?;
    let stored_key = executor.external_invocation_key(&id, &key, METHOD).await?;
    let mut invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        let url = peer.url.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &name, &key, METHOD, data_value!(url))
                .await
        }
    });
    let mut invocation_joined = false;
    let result = async {
        let held = peer.held().await?;
        ensure!(held.number == 1);
        let open = executor.committed_oplog(owned).await?;
        let connect = pool::connect_start(&open, 0, 0)?;
        ensure!(worker.is_loaded().await);
        peer.assert_effects(1, 0, 0)?;
        held.release
            .send(())
            .map_err(|_| anyhow::anyhow!("peer stopped before Upgrade release"))?;
        let handshake = peer.handshake().await?;
        ensure!(handshake.number == 1);
        handshake
            .send
            .send("completed".to_string())
            .map_err(|_| anyhow::anyhow!("frame gate closed"))?;
        let completed = within(
            WEBSOCKET_CALL_TIMEOUT,
            "completed WebSocket invocation",
            &mut invocation,
        )
        .await?;
        invocation_joined = true;
        let completed = completed??;
        ensure!(completed.into_typed::<String>()? == "completed");
        let history = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(pool::connect_start(&history, 1, 1)? == connect);
        assert_invocation(&history, &stored_key, 1)?;
        assert_settled_history(&history)?;
        peer.assert_effects(1, 1, 1)?;
        quota.exhaust().await?.await?;
        let cached = executor
            .invoke_and_await_agent_with_key(
                &component,
                &name,
                &key,
                METHOD,
                data_value!(peer.url.clone()),
            )
            .await?;
        ensure!(cached.into_typed::<String>()? == "completed");
        peer.assert_effects(1, 1, 1)?;
        let after = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        assert_invocation(&after, &stored_key, 1)?;
        ensure!(pool::connect_start(&after, 1, 1)? == connect);
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let mut cleanup_errors = Vec::new();
    if !invocation_joined {
        if !invocation.is_finished() {
            match tokio::time::timeout(GATE_TIMEOUT, executor.interrupt(owned)).await {
                Ok(Ok(())) => {}
                other => cleanup_errors.push(format!("interrupt: {other:?}")),
            }
        }
        match tokio::time::timeout(GATE_TIMEOUT, &mut invocation).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => cleanup_errors.push(format!("invocation join: {error:#}")),
            Err(error) => {
                cleanup_errors.push(format!("invocation join: {error:#}"));
                invocation.abort();
                match tokio::time::timeout(GATE_TIMEOUT, &mut invocation).await {
                    Ok(Err(error)) if error.is_cancelled() => {}
                    other => cleanup_errors.push(format!("aborted invocation join: {other:?}")),
                }
            }
        }
    }
    retire(
        executor,
        worker,
        owned,
        false,
        "completion worker",
        &mut cleanup_errors,
    )
    .await;
    match tokio::time::timeout(POOL_TIMEOUT, pool.acquire()).await {
        Ok(Ok(permit)) => drop(permit),
        other => cleanup_errors.push(format!("WebSocket pool permit: {other:?}")),
    }
    if let Err(error) = peer.finish().await {
        cleanup_errors.push(format!("peer shutdown: {error:#}"));
    }
    drop((peer, pool, target, seed));
    drop(quota);
    if cleanup_errors.is_empty() {
        result
    } else {
        let failures = cleanup_errors.join("; ");
        match result {
            Ok(()) => Err(anyhow::anyhow!("cleanup failed: {failures}")),
            Err(error) => Err(error.context(format!("cleanup failed: {failures}"))),
        }
    }
}

use super::reconnect_pool::{OpenOperation, Path, PendingReconnect, evict_holder, operation_start};
use super::*;
use test_r::test;

macro_rules! handshake_case {
    ($name:ident, Storage, $path:ident) => {
        handshake_case!(#[ignore = "requires the privileged managed XFS test runner"] $name, Storage, $path);
    };
    ($(#[$attr:meta])* $name:ident, $resource:ident, $path:ident) => {
        $(#[$attr])*
        #[test]
        #[timeout("2m")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            pending_reconnect_handshake(
                last_unique_id,
                deps,
                host_api_tests,
                Resource::$resource,
                Path::$path,
                false,
            )
            .await
        }
    };
}
handshake_case!(
    durable_websocket_reconnect_handshake_receive_memory_quota,
    Memory,
    Accessor
);
handshake_case!(
    durable_websocket_reconnect_handshake_receive_compute_quota_prepaid,
    Compute,
    Accessor
);
#[cfg(target_os = "linux")]
mod storage {
    use super::*;
    use test_r::test;

    handshake_case!(
        durable_websocket_reconnect_handshake_receive_managed_xfs_storage_quota,
        Storage,
        Accessor
    );
    handshake_case!(
        durable_websocket_reconnect_handshake_close_managed_xfs_storage_quota,
        Storage,
        Direct
    );
}
handshake_case!(
    durable_websocket_reconnect_handshake_close_memory_quota,
    Memory,
    Direct
);
handshake_case!(
    durable_websocket_reconnect_handshake_close_compute_quota_prepaid,
    Compute,
    Direct
);

#[test]
#[timeout("2m")]
async fn websocket_reconnect_handshake_receive_completion_before_quota_exhaustion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    pending_reconnect_handshake(
        last_unique_id,
        deps,
        host_api_tests,
        Resource::Memory,
        Path::Accessor,
        true,
    )
    .await
}

#[test]
#[timeout("2m")]
async fn websocket_reconnect_handshake_close_completion_before_quota_exhaustion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    pending_reconnect_handshake(
        last_unique_id,
        deps,
        host_api_tests,
        Resource::Memory,
        Path::Direct,
        true,
    )
    .await
}

pub(super) async fn pending_reconnect_handshake(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    resource: Resource,
    path: Path,
    completion_first: bool,
) -> anyhow::Result<()> {
    let mut scenario =
        PendingReconnect::start(last_unique_id, deps, host_api_tests, resource, path, true).await?;
    let result = run(&mut scenario, completion_first).await;
    scenario.finish(result).await
}

async fn run(scenario: &mut PendingReconnect, completion_first: bool) -> anyhow::Result<()> {
    let stored_first_key = scenario.complete_original().await?;
    let target_updates_start = scenario.complete_holder().await?;
    evict_holder(&scenario.holder, &scenario.pool, &mut scenario.peer, true).await?;
    let (held, open) =
        reach_held_operation(scenario, stored_first_key, target_updates_start).await?;
    if completion_first {
        return complete_before_exhaustion(scenario, held, &open).await;
    }
    stop_on_quota(scenario, &open).await?;
    drop(held.release);
    let mut grant = scenario.quota.policy.clone();
    grant.available_durable_storage_byte_seconds = u64::MAX;
    scenario
        .quota
        .grant_and_resume(grant, &scenario.target.owned)
        .await?;
    repair_and_replay(scenario, &open).await
}

/// Starts the target's fresh operation after the holder was evicted, and waits until the peer
/// read the third Upgrade request and withholds its response. Checks that the operation Start
/// is committed and that the reconnect handshake owns the only pool slot.
async fn reach_held_operation(
    scenario: &mut PendingReconnect,
    stored_first_key: InvocationId,
    target_updates_start: usize,
) -> anyhow::Result<(peer::HeldHandshake, OpenOperation)> {
    let path = scenario.path;
    let method = path.method();
    let executor = &scenario.quota.executor;
    let owned = &scenario.target.owned;
    let key = IdempotencyKey::fresh();
    let stored_key = executor
        .external_invocation_key(&scenario.target.id, &key, method)
        .await?;
    scenario.invocation = Some(tokio::spawn({
        let executor = executor.clone();
        let component = scenario.component.clone();
        let key = key.clone();
        let name = scenario.name.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &name, &key, method, data_value!())
                .await
        }
    }));
    let held = scenario.peer.held().await?;
    ensure!(held.number == 3);
    let open = executor.committed_oplog(owned).await?;
    let start = operation_start(&open, path, 0, 0)?;
    assert_invocation(&open, &stored_key, 0)?;
    assert_invocation(&open, &stored_first_key, 1)?;
    ensure!(count_agent_invocation_pair_since(&open, OplogIndex::INITIAL) == (3, 2));
    let initial = scenario
        .target
        .worker
        .owner_runtime_resources()
        .with_monthly_capacity(AgentMode::Durable, |capacity| capacity);
    ensure!(initial.exhaustion.is_none());
    ensure!(scenario.target.worker.is_loaded().await && !scenario.holder.is_loaded().await);
    let account = scenario
        .quota
        .limits
        .initialize_account(scenario.quota.context.account_id)
        .await?;
    scenario.peer.assert_effects(3, 2, 2)?;
    {
        let acquire = scenario.pool.acquire();
        tokio::pin!(acquire);
        ensure!(
            futures::poll!(acquire).is_pending(),
            "reconnect handshake must own the only pool slot"
        );
    }
    info!(?path, resource = ?scenario.quota.resource, %start, ?key, "reconnect operation recorded with third handshake response withheld");
    Ok((
        held,
        OpenOperation {
            key,
            stored_key,
            stored_first_key,
            start,
            initial,
            account,
            target_updates_start,
        },
    ))
}

/// Releases the third Upgrade response before any quota change, so the fresh operation
/// completes; its cached result survives a later exhaustion.
async fn complete_before_exhaustion(
    scenario: &mut PendingReconnect,
    held: peer::HeldHandshake,
    open: &OpenOperation,
) -> anyhow::Result<()> {
    let path = scenario.path;
    let method = path.method();
    let executor = &scenario.quota.executor;
    let owned = &scenario.target.owned;
    let start = open.start;
    held.release
        .send(())
        .map_err(|_| anyhow::anyhow!("third response gate closed"))?;
    let third = scenario.peer.handshake().await?;
    ensure!(third.number == 3);
    if path == Path::Accessor {
        third
            .send
            .send("completed".into())
            .map_err(|_| anyhow::anyhow!("frame gate closed"))?;
    }
    let done = within(
        WEBSOCKET_CALL_TIMEOUT,
        "completed fresh operation",
        scenario.invocation.as_mut().unwrap(),
    )
    .await??;
    scenario.target_joined = true;
    if path == Path::Accessor {
        ensure!(done?.into_typed::<String>()? == "completed");
    } else {
        ensure!(done?.into_typed::<Result<(), String>>()?.is_ok());
    }
    if path == Path::Direct {
        scenario.peer.closed(3).await?;
    }
    let completed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
    ensure!(operation_start(&completed, path, 1, 1)? == start);
    ensure!(
        operation_start(&completed, path, 1, 0).is_err(),
        "Finished cannot retain an undelivered operation"
    );
    let delivery = completed
        .call(start)
        .deliveries
        .first()
        .map(|entry| entry.oplog_index)
        .context("completed operation delivery")?;
    let before_delivery: Vec<_> = completed
        .iter()
        .filter(|entry| entry.oplog_index < delivery)
        .cloned()
        .collect();
    // An oplog read can observe the real End before the guest takes its result.
    ensure!(operation_start(&before_delivery, path, 1, 0)? == start);
    ensure!(
        operation_start(&before_delivery, path, 1, 1).is_err(),
        "completed history still requires its delivery marker"
    );
    if path == Path::Accessor {
        assert_receive_terminal(&completed, start, 1)?;
    }
    assert_invocation(&completed, &open.stored_key, 1)?;
    scenario
        .peer
        .assert_effects(3, 3, if path == Path::Accessor { 3 } else { 2 })?;
    scenario.quota.exhaust().await?.await?;
    let cached = executor
        .invoke_and_await_agent_with_key(
            &scenario.component,
            &scenario.name,
            &open.key,
            method,
            data_value!(),
        )
        .await?;
    if path == Path::Accessor {
        ensure!(cached.into_typed::<String>()? == "completed");
    } else {
        ensure!(cached.into_typed::<Result<(), String>>()?.is_ok());
    }
    scenario
        .peer
        .assert_effects(3, 3, if path == Path::Accessor { 3 } else { 2 })?;
    Ok(())
}

/// Exhausts the quota while the third Upgrade response is withheld, and checks that the stop
/// closes that socket, releases the pool slot and suspends the target with the operation open.
async fn stop_on_quota(
    scenario: &mut PendingReconnect,
    open: &OpenOperation,
) -> anyhow::Result<()> {
    let path = scenario.path;
    let resource = scenario.quota.resource;
    let start = open.start;
    let (signal, refresh) = scenario.exhaust_and_signal(open).await?;
    scenario.peer.assert_effects(3, 2, 2)?;
    info!(?path, ?resource, %start, ?signal, "monthly stop with third handshake response withheld");
    scenario.peer.closed(3).await?;
    scenario
        .target
        .wait_unloaded("target physical unload with third 101 withheld")
        .await?;
    scenario.target.settle_stops().await?;
    if let Some(refresh) = refresh {
        refresh.await?;
    }
    let slot = within(
        POOL_TIMEOUT,
        "stopped handshake still holds pool slot",
        scenario.pool.acquire(),
    )
    .await??;
    drop(slot);
    scenario.peer.assert_effects(3, 2, 2)?;
    scenario.check_stopped_and_settled(open).await
}

/// After the resume, the operation is repaired under the same Start over a fourth connection,
/// the repaired Close terminalizes the saved handle, and the completed history replays
/// offline.
async fn repair_and_replay(
    scenario: &mut PendingReconnect,
    open: &OpenOperation,
) -> anyhow::Result<()> {
    let path = scenario.path;
    let method = path.method();
    let executor = &scenario.quota.executor;
    let owned = &scenario.target.owned;
    let id = &scenario.target.id;
    let start = open.start;
    let fourth = scenario.peer.handshake().await?;
    ensure!(fourth.number == 4);
    let repairing = executor.committed_oplog(owned).await?;
    let intermediate_terminals = if path == Path::Accessor {
        0
    } else {
        repairing.call(start).terminal_count()
    };
    let intermediate_deliveries = usize::from(!repairing.call(start).deliveries.is_empty());
    ensure!(
        intermediate_terminals <= 1
            && operation_start(
                &repairing,
                path,
                intermediate_terminals,
                intermediate_deliveries
            )? == start
    );
    if path == Path::Accessor {
        assert_invocation(&repairing, &open.stored_key, 0)?;
    }
    scenario.peer.assert_effects(4, 3, 2)?;
    if path == Path::Accessor {
        fourth
            .send
            .send("repaired".into())
            .map_err(|_| anyhow::anyhow!("repair frame gate closed"))?;
    }
    let done = within(
        WEBSOCKET_CALL_TIMEOUT,
        "retained target invocation",
        scenario.invocation.as_mut().unwrap(),
    )
    .await??;
    scenario.target_joined = true;
    if path == Path::Accessor {
        ensure!(done?.into_typed::<String>()? == "repaired");
    } else {
        ensure!(done?.into_typed::<Result<(), String>>()?.is_ok());
    }
    if path == Path::Direct {
        scenario.peer.closed(4).await?;
    }
    let repaired = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
    ensure!(operation_start(&repaired, path, 1, 1)? == start);
    if path == Path::Accessor {
        assert_receive_terminal(&repaired, start, 1)?;
    }
    assert_settled_history(&repaired)?;
    assert_invocation(&repaired, &open.stored_first_key, 1)?;
    assert_invocation(&repaired, &open.stored_key, 1)?;
    ensure!(count_agent_invocation_pair_since(&repaired, OplogIndex::INITIAL) == (3, 3));
    let cached = executor
        .invoke_and_await_agent_with_key(
            &scenario.component,
            &scenario.name,
            &open.key,
            method,
            data_value!(),
        )
        .await?;
    if path == Path::Accessor {
        ensure!(cached.into_typed::<String>()? == "repaired");
    } else {
        ensure!(cached.into_typed::<Result<(), String>>()?.is_ok());
    }
    scenario
        .peer
        .assert_effects(4, 3, if path == Path::Accessor { 3 } else { 2 })?;
    let terminal_probe_key = if path == Path::Direct {
        let probe_key = IdempotencyKey::fresh();
        let closed = executor
            .invoke_and_await_agent_with_key(
                &scenario.component,
                &scenario.name,
                &probe_key,
                "receive_next_from_persisted_result",
                data_value!(),
            )
            .await?
            .into_typed::<Result<String, String>>()?;
        ensure!(
            matches!(closed, Err(ref error) if error.contains("Closed")),
            "repaired Close must terminalize the saved handle: {closed:?}"
        );
        scenario.peer.assert_effects(4, 3, 2)?;
        Some(
            executor
                .external_invocation_key(id, &probe_key, "receive_next_from_persisted_result")
                .await?,
        )
    } else {
        None
    };
    let stored_noop_key = recover_after_idle_eviction(
        executor,
        &scenario.target,
        &mut scenario.peer,
        (path == Path::Accessor).then_some(4),
        "idle target eviction",
        &scenario.component,
        &scenario.name,
    )
    .await?;
    scenario
        .peer
        .assert_effects(4, 3, if path == Path::Accessor { 3 } else { 2 })?;
    let replayed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
    ensure!(operation_start(&replayed, path, 1, 1)? == start);
    assert_invocation(&replayed, &open.stored_key, 1)?;
    assert_invocation(&replayed, &stored_noop_key, 1)?;
    if let Some(probe_key) = &terminal_probe_key {
        assert_invocation(&replayed, probe_key, 1)?;
    }
    assert_settled_history(&replayed)?;
    let invocation_count = 4 + usize::from(terminal_probe_key.is_some());
    ensure!(
        count_agent_invocation_pair_since(&replayed, OplogIndex::INITIAL)
            == (invocation_count, invocation_count)
    );
    Ok(())
}

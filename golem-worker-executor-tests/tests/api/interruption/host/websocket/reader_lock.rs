use super::*;
use anyhow::{Context as _, ensure};
use golem_common::model::oplog::HostResponseGolemApiPromiseId;
use golem_common::model::oplog::host_functions::host_response_from_typed_schema_value;
use golem_worker_executor::worker::Worker;
use golem_worker_executor_test_utils::callers;
use test_r::test;

const TIMED_RECEIVE: &str = "golem:websocket/client::receive-with-timeout";

async fn establish_reader_order(
    executor: &golem_worker_executor_test_utils::TestWorkerExecutor,
    id: &AgentId,
    key: &golem_common::model::InvocationId,
) -> anyhow::Result<()> {
    let entries = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            executor.commit_oplog(id).await?;
            let entries = executor
                .get_oplog(
                    &OwnedAgentId::new(executor.context.default_environment_id, id),
                    OplogIndex::INITIAL,
                )
                .await?;
            if starts_named(&entries, RECEIVE).len() == 1 {
                break Ok::<_, anyhow::Error>(entries);
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    const CREATE: &str = "golem::api::create_promise";
    let creates = starts_named(&entries, CREATE);
    ensure!(creates.len() == 1 && creates[0] < starts_named(&entries, RECEIVE)[0]);
    let response = entries
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) if end.start_index == creates[0] => end.response.clone(),
            _ => None,
        })
        .context("reader barrier create must have a committed response")?;
    let promise = HostResponseGolemApiPromiseId::try_from(
        host_response_from_typed_schema_value(CREATE, response).map_err(anyhow::Error::msg)?,
    )
    .map_err(anyhow::Error::msg)?
    .promise_id;
    ensure!(&promise.agent_id == id && promise.oplog_idx == creates[0]);
    ensure!(terminal_count(&entries, creates[0]) == 1);
    executor
        .complete_promise(&executor.context.default_environment_id, &promise, vec![1])
        .await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            executor.commit_oplog(id).await?;
            let entries = executor
                .get_oplog(
                    &OwnedAgentId::new(executor.context.default_environment_id, id),
                    OplogIndex::INITIAL,
                )
                .await?;
            if starts_named(&entries, TIMED_RECEIVE).len() == 1 {
                assert_invocation(&entries, key, 0)?;
                break Ok::<_, anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    Ok(())
}

#[test]
#[timeout("2m")]
async fn durable_websocket_two_receive_interruption(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let policy = Resource::Memory.policy();
    let registry = Arc::new(MutableResourceLimitsRegistry::new(policy));
    let shutdown = CancellationToken::new();
    let _shutdown_guard = shutdown.clone().drop_guard();
    let limits = ResourceLimitsGrpc::new(
        registry,
        Duration::from_secs(3600),
        Duration::ZERO,
        Resource::Memory.metering(),
        shutdown,
    );
    let context = TestContext::new(last_unique_id);
    let executor = start_with_resource_limits_and_configure(
        deps,
        &context,
        limits.clone(),
        Arc::new(move |config| {
            config.resource_usage_metering = Resource::Memory.metering();
            config.limits.fuel_to_borrow = FUEL_BUDGET;
            config.max_websocket_connections = 1;
        }),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let seed_id = executor
        .start_agent(&component.id, agent_key!("WebsocketTest", "lock-seed"))
        .await?;
    let seed = executor
        .production_active_agent(&seed_id.clone())
        .await
        .context("seed Worker missing")?
        .primary();
    wait_for_invocation_pair(&executor, &seed_id.agent_id, OplogIndex::INITIAL).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !seed.stop_if_idle().await {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    limits.run_batch_for_test().await;
    let name = agent_key!("WebsocketTest", "lock-contention");
    let key = IdempotencyKey::fresh();
    let id = crate::agent::keyed_agent_id(component.environment_id, &name).agent_id;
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
        golem_worker_executor::worker::CreateIntent::Create {
            owner: golem_worker_executor::worker::NewOwner::keyed(component.id, name.clone()),
            idempotency_key: None,
            exclusive: false,
        },
        Some(AgentMode::Durable),
    )
    .await?;
    let mut peer = Peer::start().await?;
    let stored_key = executor
        .external_invocation_key(&id, &key, "receive_lock_contention")
        .await?;
    let mut invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let key = key.clone();
        let name = name.clone();
        let url = peer.url.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &name,
                    &key,
                    "receive_lock_contention",
                    data_value!(url, 300_000u64),
                )
                .await
        }
    });
    let result = async {
        let handshake = peer.handshake().await?;
        ensure!(handshake.number == 1);
        establish_reader_order(&executor, &id, &stored_key).await?;
        executor.commit_oplog(&id).await?;
        let entries = executor.get_oplog(&owned, OplogIndex::INITIAL).await?;
        let receives = starts_named(&entries, RECEIVE);
        let timed = starts_named(&entries, TIMED_RECEIVE);
        ensure!(receives.len() == 1 && timed.len() == 1 && receives[0] < timed[0], "not two ordered receive Starts: {entries:#?}");
        ensure!(starts_named(&entries, CONNECT).len() == 1);
        for start in [receives[0], timed[0]] {
            assert_receive_terminal(&entries, start, 0)?;
        }
        assert_invocation(&entries, &stored_key, 0)?;
        ensure!(count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL) == (2, 1));
        ensure!(worker.is_loaded().await);
        ensure!(!invocation.is_finished());
        peer.assert_counts(1, 0)?;
        let pool = worker.websocket_connection_pool();
        {
            let acquire = pool.acquire();
            tokio::pin!(acquire);
            ensure!(futures::poll!(acquire).is_pending());
        }
        info!(%key, %id, untimed_start = %receives[0], timed_start = %timed[0], "Two receive Starts recorded with peer frames withheld");
        let first_frame = handshake.send;
        // Keep the peer frame withheld until interruption closes the socket.
        tokio::time::timeout(Duration::from_secs(10), executor.interrupt(&owned)).await??;
        peer.closed(1).await?;
        tokio::time::timeout(Duration::from_secs(10), worker.join_accepted_stops_for_test()).await??;
        tokio::time::timeout(Duration::from_secs(10), worker.retained_cleanup_for_test()).await??;
        ensure!(!worker.is_loaded().await);
        peer.assert_counts(1, 0)?;
        drop(first_frame);
        Ok::<_, anyhow::Error>(())
    }.await;
    let mut cleanup_errors = Vec::new();
    handshake::retire_handshake_worker(
        &executor,
        &worker,
        &id,
        !invocation.is_finished(),
        &mut cleanup_errors,
    )
    .await;
    pool::settle_invocation("lock reachability", &mut invocation, &mut cleanup_errors).await;
    if let Err(error) = peer.finish().await {
        cleanup_errors.push(format!("peer shutdown: {error:#}"));
    }
    if cleanup_errors.is_empty() {
        result
    } else {
        Err(anyhow::anyhow!(
            "{result:?}; cleanup: {}",
            cleanup_errors.join("; ")
        ))
    }
}

macro_rules! lock_case {
    ($name:ident, Storage, $mode:ident) => {
        lock_case!(#[ignore = "requires the privileged managed XFS test runner"] $name, Storage, $mode);
    };
    ($(#[$attr:meta])* $name:ident, $resource:ident, $mode:ident) => {
        $(#[$attr])*
        #[test]
        #[timeout("2m")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            pending_reader_lock(
                last_unique_id,
                deps,
                host_api_tests,
                Resource::$resource,
                AgentMode::$mode,
            )
            .await
        }
    };
}
lock_case!(
    durable_websocket_reader_lock_stop_only_memory_quota,
    Memory,
    Durable
);
lock_case!(
    ephemeral_websocket_reader_lock_stop_only_memory_quota,
    Memory,
    Ephemeral
);
lock_case!(
    durable_websocket_reader_lock_stop_only_compute_quota_prepaid,
    Compute,
    Durable
);
lock_case!(
    ephemeral_websocket_reader_lock_stop_only_compute_quota_prepaid,
    Compute,
    Ephemeral
);
#[cfg(target_os = "linux")]
mod storage {
    use super::*;
    use test_r::test;

    lock_case!(
        durable_websocket_reader_lock_stop_only_managed_xfs_storage_quota,
        Storage,
        Durable
    );
    lock_case!(
        ephemeral_websocket_reader_lock_stop_only_managed_xfs_storage_quota,
        Storage,
        Ephemeral
    );
}

fn lock_receive_starts(
    entries: &[PublicOplogEntryWithIndex],
    terminals: usize,
) -> anyhow::Result<(OplogIndex, OplogIndex)> {
    let untimed = starts_named(entries, RECEIVE);
    let timed = starts_named(entries, TIMED_RECEIVE);
    let connect = starts_named(entries, CONNECT);
    ensure!(
        connect.len() == 1
            && untimed.len() == 1
            && timed.len() == 1
            && connect[0] < untimed[0]
            && untimed[0] < timed[0],
        "one ordered Connect/untimed/timed Start: {entries:#?}"
    );
    for entry in entries {
        match &entry.entry {
            PublicOplogEntry::Start(start) => {
                ensure!(start.parent_start_index.is_none() && start.observational_owner.is_none());
                if entry.oplog_index == timed[0] {
                    ensure!(matches!(
                        start.durable_function_type,
                        PublicDurableFunctionType::WriteRemote(_)
                    ));
                    ensure!(
                        format!("{:?}", start.request).contains("300000"),
                        "wrong timeout request: {start:?}"
                    );
                }
                ensure!(
                    terminal_count(entries, entry.oplog_index)
                        == if entry.oplog_index == untimed[0] || entry.oplog_index == timed[0] {
                            terminals
                        } else {
                            1
                        }
                );
            }
            PublicOplogEntry::Cancelled(_)
            | PublicOplogEntry::CompletionDiscarded(_)
            | PublicOplogEntry::Revert(_) => {
                anyhow::bail!("unexpected terminal or revert: {entry:?}")
            }
            _ => {}
        }
    }
    for start in [untimed[0], timed[0]] {
        assert_receive_terminal(entries, start, terminals)?;
    }
    Ok((untimed[0], timed[0]))
}

async fn pending_reader_lock(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    resource: Resource,
    mode: AgentMode,
) -> anyhow::Result<()> {
    let policy = resource.policy();
    let registry = Arc::new(MutableResourceLimitsRegistry::new(policy.clone()));
    let metering = resource.metering();
    let shutdown = CancellationToken::new();
    let _shutdown_guard = shutdown.clone().drop_guard();
    let limits = ResourceLimitsGrpc::new(
        registry.clone(),
        Duration::from_secs(3600),
        Duration::ZERO,
        metering,
        shutdown,
    );
    let context = TestContext::new(last_unique_id);
    let filesystem = managed_filesystem_config(metering)?;
    let executor = start_with_resource_limits_and_configure(
        deps,
        &context,
        limits.clone(),
        Arc::new(move |config| {
            config.resource_usage_metering = metering;
            if let Some(filesystem) = &filesystem {
                config.filesystem_storage.mode = filesystem.clone();
            }
            config.limits.fuel_to_borrow = FUEL_BUDGET;
            config.max_websocket_connections = 1;
        }),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let seed_id = executor
        .start_agent(
            &component.id,
            agent_key!("WebsocketTest", "monthly-ws-seed"),
        )
        .await?;
    let seed = executor
        .production_active_agent(&seed_id.clone())
        .await
        .unwrap()
        .primary();
    wait_for_invocation_pair(&executor, &seed_id.agent_id, OplogIndex::INITIAL).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !seed.stop_if_idle().await {
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("seed idle stop")?;
    // Settle the seed before the target's accounting interval begins.
    limits.run_batch_for_test().await;
    if resource == Resource::Memory {
        registry.set_policy(policy.clone());
        applied_refresh(&limits, &registry, context.account_id)
            .await?
            .await?;
        limits.run_batch_for_test().await;
    }
    let target_updates_start = registry.applied_updates().len();
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("WebsocketTest", "monthly-ws-timed-receive")
    } else {
        agent_key!("EphemeralWebsocketTest", "monthly-ws-timed-receive")
    };
    let key = IdempotencyKey::fresh();
    let id = invocation_agent_id(
        &executor,
        component.environment_id,
        &name,
        durable,
        &key,
        "receive_lock_contention",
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
        invocation_create_intent(
            &executor,
            component.id,
            &name,
            durable,
            &key,
            "receive_lock_contention",
        ),
        Some(mode),
    )
    .await?;
    let mut peer = Peer::start().await?;
    let stored_key = executor
        .external_invocation_key(&id, &key, "receive_lock_contention")
        .await?;
    let mut invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        let url = peer.url.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &name,
                    &key,
                    "receive_lock_contention",
                    data_value!(url, 300_000u64),
                )
                .await
        }
    });
    let mut target_joined = false;
    let mut probe_id = None;
    let mut first_gate = None;
    let mut second_gate = None;
    let result = async {
        let first = peer.handshake().await?;
        first_gate = Some(first.send);
        second_gate = Some(first.send_second);
        ensure!(first.number == 1);
        establish_reader_order(&executor, &id, &stored_key).await?;
        let receive_starts = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                executor.commit_oplog(&id).await?;
                let entries = executor.get_oplog(&owned, OplogIndex::INITIAL).await?;
                if entries.iter().any(|entry| matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == TIMED_RECEIVE)) {
                    let start = lock_receive_starts(&entries, 0)?;
                    assert_invocation(&entries, &stored_key, 0)?;
                    ensure!(count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL) == (2, 1));
                    return Ok::<_, anyhow::Error>(start);
                }
                tokio::task::yield_now().await;
            }
        }).await.context("committed open receive under unfinished method")??;
        let receive_start = receive_starts.1;
        let initial = worker.owner_runtime_resources().with_monthly_capacity(mode, |capacity| capacity);
        let mut raw = worker.raw_interrupt_for_test();
        let account = limits.initialize_account(context.account_id).await?;
        ensure!(initial.exhaustion.is_none(), "{initial:?}");
        peer.assert_counts(1, 0)?;
        ensure!(worker.is_loaded().await);
        let pool = worker.websocket_connection_pool();
        {
            let acquire = pool.acquire();
            tokio::pin!(acquire);
            ensure!(futures::poll!(acquire).is_pending(), "live socket must hold the only WebSocket slot");
        }
        ensure!(!invocation.is_finished());
        info!(
            ?resource, ?mode, %key, ?id, %receive_start, ?initial, handshakes = 1, frames = 0,
            "Two committed open receive Starts with peer frames withheld"
        );

        if resource == Resource::Compute {
            ensure!(initial.fuel_generation.is_some());
            ensure!(!account.prepaid_fuel_is_exhausted(mode, initial.fuel_generation));
            ensure!(
                account.monthly_capacity_is_exhausted_for_test(mode),
                "Store must prepay the remaining fuel"
            );
            ensure!(!invocation.is_finished());
        }
        ensure!(!invocation.is_finished());
        peer.assert_counts(1, 0)?;
        if resource == Resource::Storage {
            allocate_storage_with_billing_refresh(&owned, &limits, &registry, &policy, durable).await?;
        }
        let mut exhausted = policy.clone();
        match resource {
            Resource::Memory => exhausted.available_memory_gb_seconds = 0,
            Resource::Compute => exhausted.available_fuel = 0,
            Resource::Storage if durable => exhausted.available_durable_storage_byte_seconds = 0,
            Resource::Storage => exhausted.available_ephemeral_storage_byte_seconds = 0,
        }
        registry.set_policy(exhausted);
        let refresh = Some(applied_refresh(&limits, &registry, context.account_id).await?);
        let signal = tokio::time::timeout(Duration::from_secs(10), raw.recv()).await??;
        ensure!(matches!(signal, InterruptKind::Suspend(_)));
        if resource == Resource::Storage {
            let other = if durable {
                AgentMode::Ephemeral
            } else {
                AgentMode::Durable
            };
            ensure!(!account.monthly_capacity_is_exhausted_for_test(other));
        }
        // Keep the frame gate held until monthly stop closes the physical socket.
        peer.closed(1).await?;
        tokio::time::timeout(Duration::from_secs(10), async {
            while worker.is_loaded().await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .with_context(|| format!("physical window closure: invocation_finished={}", invocation.is_finished()))?;
        tokio::time::timeout(
            Duration::from_secs(10),
            worker.join_accepted_stops_for_test(),
        )
        .await??;
        tokio::time::timeout(Duration::from_secs(10), worker.retained_cleanup_for_test()).await??;
        if let Some(refresh) = refresh {
            refresh.await?;
        }
        drop(first_gate.take());
        drop(second_gate.take());
        let released_slot = tokio::time::timeout(Duration::from_secs(5), pool.acquire())
            .await.context("retired socket must release WebSocket slot")??;
        drop(released_slot);
        let stopped = executor.get_oplog(&owned, OplogIndex::INITIAL).await?;
        assert_invocation(&stopped, &stored_key, 0)?;
        ensure!(
            lock_receive_starts(&stopped, 0)?.1 == receive_start,
            "interruption must leave the original receive Start open"
        );
        peer.assert_counts(1, 0)?;
        let entries = worker
            .oplog()
            .read_exact(
                OplogIndex::INITIAL,
                worker.oplog().current_oplog_index().await.as_u64(),
            )
            .await?;
        let errors: Vec<_> = entries
            .values()
            .filter_map(|entry| match entry {
                OplogEntry::Error { error, .. } => Some(error),
                _ => None,
            })
            .collect();
        for entry in entries.values() {
            match entry {
                OplogEntry::Error { kind, entity_parent_start_index, .. } => {
                    ensure!(*kind == OplogErrorKind::Invocation && entity_parent_start_index.is_none(), "primary invocation error, not recovery: {entry:?}");
                }
                OplogEntry::Interrupted { .. } | OplogEntry::Exited { .. } => {
                    anyhow::bail!("unexpected lifecycle terminal: {entry:?}");
                }
                _ => {}
            }
        }
        let suspends = entries
            .values()
            .filter(|entry| matches!(entry, OplogEntry::Suspend { .. }))
            .count();
        if durable {
            ensure!(errors.is_empty(), "{errors:?}");
            ensure!(suspends == 1);
            ensure!(count_agent_invocation_pair_since(&stopped, OplogIndex::INITIAL) == (2, 1));
            ensure!(!invocation.is_finished());
        } else {
            ensure!(suspends == 0);
            match resource {
                Resource::Compute => {
                    ensure!(
                        matches!(errors.as_slice(), [AgentError::EphemeralFuelExhausted(_)]),
                        "{errors:?}"
                    );
                }
                _ => {
                    ensure!(
                        matches!(errors.as_slice(), [AgentError::EphemeralCannotSuspend(reason)]
                            if reason.reason == resource.reason(false)),
                        "{errors:?}"
                    );
                }
            }
            let failed = tokio::time::timeout(Duration::from_secs(10), &mut invocation).await?;
            target_joined = true;
            ensure!(failed?.is_err());
        }
        executor.wait_for_status(&owned, if durable { AgentStatus::Suspended } else { AgentStatus::Failed }, Duration::from_secs(10)).await?;
        ensure!(count_agent_invocation_pair_since(&stopped, OplogIndex::INITIAL) == (2, 1));
        info!(?resource, ?mode, ?errors, suspends, "Reader-lock stop retained one unfinished method with mode-specific lifecycle outcome");
        flush_stopped_usage(&limits, &registry, resource).await?;
        let settled = registry.applied_updates();
        check_accounting(
            &settled[target_updates_start..],
            resource,
            durable,
            initial.policy_revision + u64::from(resource == Resource::Storage),
            initial.period,
        )?;
        info!(?resource, ?mode, ?settled, "WebSocket stopped execution window settlement");
        let settled_count = settled.len();
        tokio::time::sleep(Duration::from_millis(150)).await;
        limits.run_batch_for_test().await;
        if resource == Resource::Storage { assert_storage_deleted(&owned)?; }
        // Idle policy refreshes may still emit updates, but cannot charge a closed window.
        for update in &registry.applied_updates()[settled_count..] {
            ensure!(
                update.fuel_delta == 0
                    && update.memory_gb_seconds_delta == 0
                    && update.memory_byte_nanoseconds_remainder == 0
                    && update.durable_storage_byte_seconds_delta == 0
                    && update.durable_storage_byte_nanoseconds_remainder == 0
                    && update.ephemeral_storage_byte_seconds_delta == 0
                    && update.ephemeral_storage_byte_nanoseconds_remainder == 0,
                "closed window must stop accruing: {update:?}"
            );
        }
        info!(
            ?resource, ?mode, %receive_start, handshakes = 1, frames = 0,
            "Monthly stop closed silent WebSocket socket and settled usage; receives remain open"
        );

        if !durable {
            let mut grant = policy;
            grant.available_durable_storage_byte_seconds = u64::MAX;
            grant.available_ephemeral_storage_byte_seconds = u64::MAX;
            registry.set_policy(grant);
            applied_refresh(&limits, &registry, context.account_id).await?.await?;
            let retry = tokio::time::timeout(Duration::from_secs(10), executor.invoke_and_await_agent_with_key(&component, &name, &key, "receive_lock_contention", data_value!(peer.url.clone(), 300_000u64))).await?;
            ensure!(retry.is_err(), "failed ephemeral invocation cannot recover after capacity returns");
            peer.assert_counts(1, 0)?;
            // An independent durable Worker proves the failed connection released the only slot.
            let probe_name = agent_key!("WebsocketTest", "monthly-ws-pool-probe");
            let probe_agent_id = crate::agent::keyed_agent_id(component.environment_id, &probe_name).agent_id;
            probe_id = Some(probe_agent_id);
            let probe_key = IdempotencyKey::fresh();
            let probe = executor.invoke_and_await_agent_with_key(&component, &probe_name, &probe_key, "receive_lock_contention", data_value!(peer.url.clone(), 300_000u64));
            let response = async {
                let second = peer.handshake().await?;
                ensure!(second.number == 2);
                let stored_probe_key = executor.external_invocation_key(&probe_agent_id, &probe_key, "receive_lock_contention").await?;
                establish_reader_order(&executor, &probe_agent_id, &stored_probe_key).await?;
                second.send.send("probe-1".to_string()).map_err(|_| anyhow::anyhow!("first probe frame gate closed"))?;
                second.send_second.send("probe-2".to_string()).map_err(|_| anyhow::anyhow!("second probe frame gate closed"))?;
                Ok::<_, anyhow::Error>(())
            };
            let (probe, ()) = tokio::time::timeout(Duration::from_secs(15), async { tokio::try_join!(probe, response) }).await??;
            let (first, Some(second)) = probe
                .into_typed::<Result<(String, Option<String>), String>>()?
                .map_err(|error| anyhow::anyhow!("independent probe failed: {error}"))?
            else {
                anyhow::bail!("independent probe timed receive returned None");
            };
            let mut payloads = vec![first, second];
            payloads.sort();
            ensure!(payloads == vec!["probe-1".to_string(), "probe-2".to_string()]);
            let failed = executor.get_oplog(&owned, OplogIndex::INITIAL).await?;
            ensure!(lock_receive_starts(&failed, 0)?.1 == receive_start);
            assert_invocation(&failed, &stored_key, 0)?;
            ensure!(count_agent_invocation_pair_since(&failed, OplogIndex::INITIAL) == (2, 1));
            ensure!(failed.iter().filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_))).count() == 1);
            ensure!(!worker.is_loaded().await);
            peer.assert_counts(2, 2)?;
            executor.wait_for_status(&owned, AgentStatus::Failed, Duration::from_secs(10)).await?;
            info!(?resource, %key, %receive_start, handshakes = 2, frames = 2, "Ephemeral failure stayed terminal after capacity restoration; independent Worker reused WebSocket slot");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        peer.assert_counts(if durable { 1 } else { 2 }, if durable { 0 } else { 2 })?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let mut cleanup_errors = Vec::new();
    if let Some(probe_id) = &probe_id {
        let owned = OwnedAgentId::new(context.default_environment_id, probe_id);
        if let Some(probe) = executor.production_active_agent(&owned).await {
            handshake::retire_handshake_worker(
                &executor,
                &probe.primary(),
                probe_id,
                false,
                &mut cleanup_errors,
            )
            .await;
        }
    }
    handshake::retire_handshake_worker(
        &executor,
        &worker,
        &id,
        result.is_err() && !target_joined && !invocation.is_finished(),
        &mut cleanup_errors,
    )
    .await;
    if !target_joined {
        if result.is_ok() && durable {
            // An accepted suspension leaves the original invocation pending.
            if invocation.is_finished() {
                cleanup_errors.push("suspended invocation unexpectedly settled".to_string());
            }
            invocation.abort();
            match tokio::time::timeout(Duration::from_secs(10), &mut invocation).await {
                Ok(Err(error)) if error.is_cancelled() => {}
                other => cleanup_errors.push(format!("suspended invocation abort: {other:?}")),
            }
        } else {
            pool::settle_invocation("reader-lock stop", &mut invocation, &mut cleanup_errors).await;
        }
    }
    match tokio::time::timeout(
        Duration::from_secs(5),
        worker.websocket_connection_pool().acquire(),
    )
    .await
    {
        Ok(Ok(permit)) => drop(permit),
        other => cleanup_errors.push(format!("WebSocket pool permit: {other:?}")),
    }
    if let Err(error) = peer.finish().await {
        cleanup_errors.push(format!("peer shutdown: {error:#}"));
    }
    drop(first_gate);
    drop(second_gate);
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

#[test]
#[timeout("2m")]
async fn durable_websocket_two_receives_with_second_frame_timeout(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let policy = Resource::Memory.policy();
    let registry = Arc::new(MutableResourceLimitsRegistry::new(policy));
    let shutdown = CancellationToken::new();
    let _shutdown_guard = shutdown.clone().drop_guard();
    let limits = ResourceLimitsGrpc::new(
        registry,
        Duration::from_secs(3600),
        Duration::ZERO,
        Resource::Memory.metering(),
        shutdown,
    );
    let context = TestContext::new(last_unique_id);
    let executor = start_with_resource_limits_and_configure(
        deps,
        &context,
        limits.clone(),
        Arc::new(move |config| {
            config.resource_usage_metering = Resource::Memory.metering();
            config.limits.fuel_to_borrow = FUEL_BUDGET;
            config.max_websocket_connections = 1;
        }),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let seed_id = executor
        .start_agent(
            &component.id,
            agent_key!("WebsocketTest", "timeout-lock-seed"),
        )
        .await?;
    let seed = executor
        .production_active_agent(&seed_id.clone())
        .await
        .context("seed Worker missing")?
        .primary();
    wait_for_invocation_pair(&executor, &seed_id.agent_id, OplogIndex::INITIAL).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !seed.stop_if_idle().await {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    limits.run_batch_for_test().await;
    let name = agent_key!("WebsocketTest", "timeout-lock-contention");
    let key = IdempotencyKey::fresh();
    let id = crate::agent::keyed_agent_id(component.environment_id, &name).agent_id;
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
        golem_worker_executor::worker::CreateIntent::Create {
            owner: golem_worker_executor::worker::NewOwner::keyed(component.id, name.clone()),
            idempotency_key: None,
            exclusive: false,
        },
        Some(AgentMode::Durable),
    )
    .await?;
    let mut peer = Peer::start().await?;
    let stored_key = executor
        .external_invocation_key(&id, &key, "receive_lock_contention")
        .await?;
    let mut invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let key = key.clone();
        let name = name.clone();
        let url = peer.url.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &name,
                    &key,
                    "receive_lock_contention",
                    data_value!(url, 250u64),
                )
                .await
        }
    });
    let result = async {
        let handshake = peer.handshake().await?;
        ensure!(handshake.number == 1);
        establish_reader_order(&executor, &id, &stored_key).await?;
        let mut raw = worker.raw_interrupt_for_test();
        executor.commit_oplog(&id).await?;
        let entries = executor.get_oplog(&owned, OplogIndex::INITIAL).await?;
        let untimed = starts_named(&entries, RECEIVE);
        let timed = starts_named(&entries, TIMED_RECEIVE);
        ensure!(starts_named(&entries, CONNECT).len() == 1 && untimed.len() == 1 && timed.len() == 1 && untimed[0] < timed[0]);
        for start in [untimed[0], timed[0]] { assert_receive_terminal(&entries, start, 0)?; }
        assert_invocation(&entries, &stored_key, 0)?;
        peer.assert_counts(1, 0)?;
        tokio::time::sleep(Duration::from_millis(800)).await;
        ensure!(!invocation.is_finished());
        executor.commit_oplog(&id).await?;
        let before_release = executor.get_oplog(&owned, OplogIndex::INITIAL).await?;
        for start in [untimed[0], timed[0]] { assert_receive_terminal(&before_release, start, 0)?; }
        ensure!(raw.try_recv().is_err());
        peer.assert_counts(1, 0)?;
        handshake.send.send("first".to_string()).map_err(|_| anyhow::anyhow!("first frame gate closed"))?;
        let result = tokio::time::timeout(Duration::from_secs(10), &mut invocation).await.context("timed frame did not expire after lock acquisition")??;
        ensure!(result?.into_typed::<Result<(String, Option<String>), String>>()? == Ok(("first".to_string(), None)));
        ensure!(raw.try_recv().is_err());
        let complete = executor.get_oplog(&owned, OplogIndex::INITIAL).await?;
        for start in [untimed[0], timed[0]] { assert_receive_terminal(&complete, start, 1)?; }
        assert_invocation(&complete, &stored_key, 1)?;
        assert_settled_history(&complete)?;
        ensure!(count_agent_invocation_pair_since(&complete, OplogIndex::INITIAL) == (2, 2));
        peer.assert_counts(1, 1)?;
        // A withheld second frame cannot account for the timed None result.
        tokio::time::timeout(Duration::from_secs(10), async {
            while !worker.stop_if_idle().await {
                tokio::task::yield_now().await;
            }
        })
        .await.context("idle retirement after guest timeout")?;
        peer.closed(1).await?;
        tokio::time::timeout(Duration::from_secs(10), worker.join_accepted_stops_for_test()).await??;
        tokio::time::timeout(Duration::from_secs(10), worker.retained_cleanup_for_test()).await??;
        ensure!(!worker.is_loaded().await);
        limits.initialize_account(context.account_id).await?;
        let slot = tokio::time::timeout(Duration::from_secs(5), worker.websocket_connection_pool().acquire()).await??;
        drop(slot);
        drop(handshake.send_second);
        info!(%key, untimed = %untimed[0], timed = %timed[0], "Two receives stayed open beyond requested timeout; one frame then produced a string and timed None");
        Ok::<_, anyhow::Error>(())
    }.await;
    let mut cleanup_errors = Vec::new();
    handshake::retire_handshake_worker(
        &executor,
        &worker,
        &id,
        result.is_err() && !invocation.is_finished(),
        &mut cleanup_errors,
    )
    .await;
    if !invocation.is_finished() {
        pool::settle_invocation("timeout-after-lock", &mut invocation, &mut cleanup_errors).await;
    }
    if let Err(error) = peer.finish().await {
        cleanup_errors.push(format!("peer shutdown: {error:#}"));
    }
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

use super::peer::HeldHandshake;
use super::*;
use golem_worker_executor::durable_host::websocket::WebSocketConnectionPool;
use test_r::test;

macro_rules! handshake_case {
    ($name:ident, Storage, $mode:ident) => {
        handshake_case!(#[ignore = "requires the privileged managed XFS test runner"] $name, Storage, $mode);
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
            pending_handshake(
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

handshake_case!(durable_websocket_handshake_memory_quota, Memory, Durable);
handshake_case!(
    ephemeral_websocket_handshake_memory_quota,
    Memory,
    Ephemeral
);
handshake_case!(
    durable_websocket_handshake_compute_quota_prepaid,
    Compute,
    Durable
);
handshake_case!(
    ephemeral_websocket_handshake_compute_quota_prepaid,
    Compute,
    Ephemeral
);
#[cfg(target_os = "linux")]
mod storage {
    use super::*;
    use test_r::test;

    handshake_case!(
        durable_websocket_handshake_managed_xfs_storage_quota,
        Storage,
        Durable
    );
    handshake_case!(
        ephemeral_websocket_handshake_managed_xfs_storage_quota,
        Storage,
        Ephemeral
    );
}

/// A durable or ephemeral `connect_and_receive_first` whose connect is open while the peer
/// withholds the Upgrade response, when a monthly quota stop arrives.
struct PendingHandshake {
    quota: QuotaHarness,
    component: ComponentDto,
    name: ParsedAgentKey,
    key: IdempotencyKey,
    stored_key: InvocationId,
    target: QuotaTarget,
    pool: WebSocketConnectionPool,
    peer: Peer,
    invocation: JoinHandle<anyhow::Result<AgentResult>>,
    /// The first update of the target's accounting interval.
    target_updates_start: usize,
    target_joined: bool,
    probe_id: Option<AgentId>,
}

/// The window when the connect Start is committed and the peer withholds the Upgrade response.
struct OpenConnect {
    held: HeldHandshake,
    connect: OplogIndex,
    initial: MonthlyCapacity,
    raw: broadcast::Receiver<InterruptKind>,
    account: Arc<AtomicResourceEntry>,
}

async fn pending_handshake(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    resource: Resource,
    mode: AgentMode,
) -> anyhow::Result<()> {
    let quota = QuotaSetup::managed(resource)
        .configure(|config| config.max_websocket_connections = 1)
        .start(deps, last_unique_id)
        .await?;
    let component = quota.store(host_api_tests).await?;
    let seed = quota
        .seed_agent(
            &component,
            agent_key!("WebsocketTest", "monthly-ws-handshake-seed"),
        )
        .await?;
    stop_when_idle(&seed, "seed idle teardown").await?;
    // Refund the seed Store before the target borrows the full account budget.
    quota.limits.run_batch_for_test().await;
    if resource == Resource::Memory {
        quota.set_policy(quota.policy.clone()).await?.await?;
        quota.limits.run_batch_for_test().await;
    }
    let target_updates_start = quota.registry.applied_updates().len();
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("WebsocketTest", "monthly-ws-handshake")
    } else {
        agent_key!("EphemeralWebsocketTest", "monthly-ws-handshake")
    };
    let key = IdempotencyKey::fresh();
    let target = quota
        .suspended_target(&seed, &component, &name, durable, &key, METHOD)
        .await?;
    let pool = target.worker.websocket_connection_pool();
    let free = within(
        POOL_TIMEOUT,
        "WebSocket pool initially free",
        pool.acquire(),
    )
    .await??;
    drop(free);
    let peer = Peer::start_with_held_handshake(true).await?;
    let stored_key = quota
        .executor
        .external_invocation_key(&target.id, &key, METHOD)
        .await?;
    let invocation = tokio::spawn({
        let executor = quota.executor.clone();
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
    let mut scenario = PendingHandshake {
        quota,
        component,
        name,
        key,
        stored_key,
        target,
        pool,
        peer,
        invocation,
        target_updates_start,
        target_joined: false,
        probe_id: None,
    };

    let result = scenario.run().await;
    let PendingHandshake {
        quota,
        target,
        pool,
        mut peer,
        mut invocation,
        target_joined,
        probe_id,
        ..
    } = scenario;
    let executor = &quota.executor;
    let mut cleanup_errors = Vec::new();
    if let Some(probe_id) = &probe_id {
        let owned = OwnedAgentId::new(quota.context.default_environment_id, probe_id);
        if let Some(probe) = executor.production_active_agent(&owned).await {
            retire(
                executor,
                &probe.primary(),
                &owned,
                false,
                probe_id,
                &mut cleanup_errors,
            )
            .await;
        }
    }
    retire(
        executor,
        &target.worker,
        &target.owned,
        !target_joined && !invocation.is_finished(),
        &target.id,
        &mut cleanup_errors,
    )
    .await;
    if !target_joined {
        pool::settle_invocation("handshake", &mut invocation, &mut cleanup_errors).await;
    }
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

impl PendingHandshake {
    async fn run(&mut self) -> anyhow::Result<()> {
        let OpenConnect {
            held,
            connect,
            initial,
            raw,
            account,
        } = self.reach_open_connect().await?;
        self.stop_on_quota(raw, connect, initial, &account).await?;
        self.check_settled_accounting(connect, initial).await?;

        drop(held.release);
        let mut grant = self.quota.policy.clone();
        grant.available_durable_storage_byte_seconds = u64::MAX;
        grant.available_ephemeral_storage_byte_seconds = u64::MAX;
        self.quota.set_policy(grant).await?.await?;
        if self.target.durable() {
            self.recover_durable(connect).await?;
        } else {
            self.probe_ephemeral(connect).await?;
        }
        // Keep accepting to detect unintended reconnects after the asserted work has completed.
        tokio::time::sleep(QUIET_WINDOW).await;
        self.peer.assert_effects(2, 1, 1)?;
        Ok(())
    }

    /// Runs the guest until the peer read the Upgrade request and the connect Start is
    /// committed, with the Upgrade response withheld.
    async fn reach_open_connect(&mut self) -> anyhow::Result<OpenConnect> {
        let resource = self.quota.resource;
        let mode = self.target.mode;
        let held = self.peer.held().await?;
        ensure!(held.number == 1);
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let stored_key = &self.stored_key;
        let connect = spin_until(
            OPEN_CALL_TIMEOUT,
            "committed open connect during native handshake",
            move || async move {
                let entries = executor.committed_oplog(owned).await?;
                if !starts_named(&entries, CONNECT).is_empty() {
                    let start = pool::connect_start(&entries, 0, 0)?;
                    assert_invocation(&entries, stored_key, 0)?;
                    ensure!(
                        count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL) == (2, 1)
                    );
                    return Ok(Ok(start));
                }
                Ok(Err("no connect Start".to_string()))
            },
        )
        .await?;
        let worker = &self.target.worker;
        let initial = worker
            .owner_runtime_resources()
            .with_monthly_capacity(mode, |capacity| capacity);
        let raw = worker.raw_interrupt_for_test();
        let account = self
            .quota
            .limits
            .initialize_account(self.quota.context.account_id)
            .await?;
        ensure!(initial.exhaustion.is_none(), "{initial:?}");
        self.peer.assert_effects(1, 0, 0)?;
        ensure!(worker.is_loaded().await);
        {
            let acquire = self.pool.acquire();
            tokio::pin!(acquire);
            ensure!(
                futures::poll!(acquire).is_pending(),
                "handshake owns the only WebSocket slot"
            );
        }
        ensure!(!self.invocation.is_finished());
        info!(?resource, ?mode, key = %self.key, id = ?self.target.id, %connect, ?initial, "Peer received Upgrade request and withheld response");
        Ok(OpenConnect {
            held,
            connect,
            initial,
            raw,
            account,
        })
    }

    /// Exhausts the quota and checks that the stop closed the TCP socket before the Upgrade
    /// response, released the pool slot and left the connect Start open, with the mode's
    /// lifecycle outcome.
    async fn stop_on_quota(
        &mut self,
        mut raw: broadcast::Receiver<InterruptKind>,
        connect: OplogIndex,
        initial: MonthlyCapacity,
        account: &AtomicResourceEntry,
    ) -> anyhow::Result<()> {
        let resource = self.quota.resource;
        let mode = self.target.mode;
        let durable = self.target.durable();
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        if resource == Resource::Compute {
            ensure!(initial.fuel_generation.is_some());
            ensure!(!account.prepaid_fuel_is_exhausted(mode, initial.fuel_generation));
            ensure!(
                account.monthly_capacity_is_exhausted_for_test(mode),
                "Store must prepay the remaining fuel"
            );
            ensure!(!self.invocation.is_finished());
        }
        ensure!(!self.invocation.is_finished());
        self.peer.assert_effects(1, 0, 0)?;
        if resource == Resource::Storage {
            allocate_storage_with_billing_refresh(
                owned,
                &self.quota.limits,
                &self.quota.registry,
                &self.quota.policy,
                durable,
            )
            .await?;
        }
        let mut exhausted = self.quota.policy.clone();
        match resource {
            Resource::Memory => exhausted.available_memory_gb_seconds = 0,
            Resource::Compute => exhausted.available_fuel = 0,
            Resource::Storage if durable => exhausted.available_durable_storage_byte_seconds = 0,
            Resource::Storage => exhausted.available_ephemeral_storage_byte_seconds = 0,
        }
        let refresh = Some(self.quota.set_policy(exhausted).await?);
        let signal = within(GATE_TIMEOUT, "suspend signal", raw.recv()).await??;
        ensure!(matches!(signal, InterruptKind::Suspend(_)));
        if resource == Resource::Storage {
            let other = if durable {
                AgentMode::Ephemeral
            } else {
                AgentMode::Durable
            };
            ensure!(!account.monthly_capacity_is_exhausted_for_test(other));
        }
        // The Upgrade response remains withheld until the original TCP socket closes.
        self.peer.closed(1).await?;
        self.target
            .wait_unloaded("physical window closure with Upgrade response withheld")
            .await?;
        self.target.settle_stops().await?;
        if let Some(refresh) = refresh {
            refresh.await?;
        }
        let released_slot = within(
            POOL_TIMEOUT,
            "interrupted handshake must release WebSocket slot",
            self.pool.acquire(),
        )
        .await??;
        drop(released_slot);
        let stopped = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        assert_invocation(&stopped, &self.stored_key, 0)?;
        ensure!(pool::connect_start(&stopped, 0, 0)? == connect);
        self.peer.assert_effects(1, 0, 0)?;
        let history = self.target.raw_history().await?;
        let errors = history.errors();
        for entry in history.entries.values() {
            match entry {
                OplogEntry::Error {
                    kind,
                    entity_parent_start_index,
                    ..
                } => {
                    ensure!(
                        *kind == OplogErrorKind::Invocation && entity_parent_start_index.is_none(),
                        "primary invocation error, not recovery: {entry:?}"
                    );
                }
                OplogEntry::Interrupted { .. } | OplogEntry::Exited { .. } => {
                    anyhow::bail!("unexpected lifecycle terminal: {entry:?}");
                }
                _ => {}
            }
        }
        let suspends = history.suspends();
        if durable {
            ensure!(errors.is_empty(), "{errors:?}");
            ensure!(suspends == 1);
            ensure!(count_agent_invocation_pair_since(&stopped, OplogIndex::INITIAL) == (2, 1));
            ensure!(!self.invocation.is_finished());
        } else {
            ensure!(suspends == 0);
            ensure_ephemeral_stop_error(resource, &errors)?;
            let failed = within(
                GATE_TIMEOUT,
                "ephemeral invocation failure",
                &mut self.invocation,
            )
            .await?;
            self.target_joined = true;
            ensure!(failed?.is_err());
        }
        executor
            .wait_for_status(
                owned,
                if durable {
                    AgentStatus::Suspended
                } else {
                    AgentStatus::Failed
                },
                GATE_TIMEOUT,
            )
            .await?;
        ensure!(count_agent_invocation_pair_since(&stopped, OplogIndex::INITIAL) == (2, 1));
        info!(
            ?resource,
            ?mode,
            ?errors,
            suspends,
            "Handshake stop retained one unfinished method with mode-specific lifecycle outcome"
        );
        Ok(())
    }

    /// The target's closed window is charged at its revision and stops accruing.
    async fn check_settled_accounting(
        &self,
        connect: OplogIndex,
        initial: MonthlyCapacity,
    ) -> anyhow::Result<()> {
        let quota = &self.quota;
        let resource = quota.resource;
        let mode = self.target.mode;
        flush_stopped_usage(&quota.limits, &quota.registry, resource).await?;
        let settled = quota.registry.applied_updates();
        let target_updates = &settled[self.target_updates_start..];
        check_accounting(
            target_updates,
            resource,
            self.target.durable(),
            initial.policy_revision + u64::from(resource == Resource::Storage),
            initial.period,
        )?;
        info!(
            ?resource,
            ?mode,
            ?target_updates,
            "WebSocket stopped execution window settlement"
        );
        let settled_count = settled.len();
        tokio::time::sleep(ACCRUAL_SETTLE).await;
        quota.limits.run_batch_for_test().await;
        if resource == Resource::Storage {
            assert_storage_deleted(&self.target.owned)?;
        }
        // Idle policy refreshes may still emit updates, but cannot charge a closed window.
        ensure_closed_window_stops_accruing(&quota.registry.applied_updates()[settled_count..])?;
        info!(
            ?resource, ?mode, %connect, handshakes = 1, frames = 0,
            "Monthly stop closed TCP before Upgrade response and settled usage; connect remains open"
        );
        Ok(())
    }

    /// Resumes the durable target: the original connect is repaired under the same Start with
    /// a new TCP handshake, and the completed history replays offline.
    async fn recover_durable(&mut self, connect: OplogIndex) -> anyhow::Result<()> {
        let resource = self.quota.resource;
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let key = &self.key;
        executor.resume(owned, false).await?;
        let second = self.peer.handshake().await?;
        ensure!(second.number == 2);
        let repairing = spin_until(
            OPEN_CALL_TIMEOUT,
            "repaired connect and pending receive",
            move || async move {
                let entries = executor.committed_oplog(owned).await?;
                if !starts_named(&entries, RECEIVE).is_empty() {
                    return Ok(Ok(entries));
                }
                Ok(Err("no receive Start".to_string()))
            },
        )
        .await?;
        ensure!(pool::connect_start(&repairing, 1, 0)? == connect);
        assert_invocation(&repairing, &self.stored_key, 0)?;
        self.peer.assert_effects(2, 1, 0)?;
        second
            .send
            .send("recovered".to_string())
            .map_err(|_| anyhow::anyhow!("recovery frame gate closed"))?;
        let resumed = within(
            WEBSOCKET_CALL_TIMEOUT,
            "retained WebSocket invocation continuation",
            &mut self.invocation,
        )
        .await??;
        self.target_joined = true;
        ensure!(resumed?.into_typed::<String>()? == "recovered");
        let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(pool::connect_start(&recovered, 1, 1)? == connect);
        assert_settled_history(&recovered)?;
        assert_invocation(&recovered, &self.stored_key, 1)?;
        ensure!(count_agent_invocation_pair_since(&recovered, OplogIndex::INITIAL) == (2, 2));
        let cached = executor
            .invoke_and_await_agent_with_key(
                &self.component,
                &self.name,
                key,
                METHOD,
                data_value!(self.peer.url.clone()),
            )
            .await?;
        ensure!(cached.into_typed::<String>()? == "recovered");
        self.peer.assert_effects(2, 1, 1)?;
        info!(?resource, %key, %connect, handshakes = 2, frames = 1,
            "Original connect repaired under same Start; one method Finished; new TCP handshake");

        let stored_noop_key = recover_after_idle_eviction(
            executor,
            &self.target,
            &mut self.peer,
            Some(2),
            "idle eviction before completed WebSocket history",
            &self.component,
            &self.name,
        )
        .await?;
        self.peer.assert_effects(2, 1, 1)?;
        let replayed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(pool::connect_start(&replayed, 1, 1)? == connect);
        ensure!(count_agent_invocation_pair_since(&replayed, OplogIndex::INITIAL) == (3, 3));
        assert_settled_history(&replayed)?;
        assert_invocation(&replayed, &self.stored_key, 1)?;
        assert_invocation(&replayed, &stored_noop_key, 1)?;

        self.peer.assert_effects(2, 1, 1)?;
        Ok(())
    }

    /// The failed ephemeral invocation stays terminal after capacity returns, and an
    /// independent durable Worker proves that the failed connection released the only slot.
    async fn probe_ephemeral(&mut self, connect: OplogIndex) -> anyhow::Result<()> {
        let resource = self.quota.resource;
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let key = &self.key;
        let retry = within(
            GATE_TIMEOUT,
            "ephemeral retry",
            executor.invoke_and_await_agent_with_key(
                &self.component,
                &self.name,
                key,
                METHOD,
                data_value!(self.peer.url.clone()),
            ),
        )
        .await?;
        ensure!(
            retry.is_err(),
            "failed ephemeral invocation cannot recover after capacity returns"
        );
        self.peer.assert_effects(1, 0, 0)?;
        let probe_name = agent_key!("WebsocketTest", "monthly-ws-handshake-probe");
        self.probe_id =
            Some(crate::agent::keyed_agent_id(self.component.environment_id, &probe_name).agent_id);
        let probe_key = IdempotencyKey::fresh();
        let probe = executor.invoke_and_await_agent_with_key(
            &self.component,
            &probe_name,
            &probe_key,
            METHOD,
            data_value!(self.peer.url.clone()),
        );
        let peer = &mut self.peer;
        let response = async {
            let second = peer.handshake().await?;
            ensure!(second.number == 2);
            second
                .send
                .send("probe".to_string())
                .map_err(|_| anyhow::anyhow!("pool probe frame gate closed"))?;
            Ok::<_, anyhow::Error>(())
        };
        let (probe, ()) = within(WEBSOCKET_CALL_TIMEOUT, "pool probe", async {
            tokio::try_join!(probe, response)
        })
        .await??;
        ensure!(probe.into_typed::<String>()? == "probe");
        let failed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(pool::connect_start(&failed, 0, 0)? == connect);
        assert_invocation(&failed, &self.stored_key, 0)?;
        ensure!(count_agent_invocation_pair_since(&failed, OplogIndex::INITIAL) == (2, 1));
        ensure!(failed.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))) == 1);
        ensure!(!self.target.worker.is_loaded().await);
        self.peer.assert_effects(2, 1, 1)?;
        executor
            .wait_for_status(owned, AgentStatus::Failed, GATE_TIMEOUT)
            .await?;
        info!(?resource, %key, %connect, handshakes = 2, frames = 1, "Ephemeral failure stayed terminal after capacity restoration; independent Worker reused WebSocket slot");
        Ok(())
    }
}

use super::*;
use crate::api::interruption::support::RawHistory;
use golem_test_framework::dsl::poll_until;
use golem_worker_executor::durable_host::websocket::WebSocketConnectionPool;
use test_r::test;

/// How often the test retries the idle stop of the holder after the target stop settles.
const HOLDER_IDLE_RETRY: Duration = Duration::from_millis(10);

macro_rules! pool_case {
    ($name:ident, Storage, $mode:ident) => {
        pool_case!(#[ignore = "requires the privileged managed XFS test runner"] $name, Storage, $mode);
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
            pending_pool_acquire(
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

pool_case!(durable_websocket_initial_pool_memory_quota, Memory, Durable);
pool_case!(
    ephemeral_websocket_initial_pool_memory_quota,
    Memory,
    Ephemeral
);
pool_case!(
    durable_websocket_initial_pool_compute_quota_prepaid,
    Compute,
    Durable
);
pool_case!(
    ephemeral_websocket_initial_pool_compute_quota_prepaid,
    Compute,
    Ephemeral
);
#[cfg(target_os = "linux")]
mod storage {
    use super::*;
    use test_r::test;

    pool_case!(
        durable_websocket_initial_pool_managed_xfs_storage_quota,
        Storage,
        Durable
    );
    pool_case!(
        ephemeral_websocket_initial_pool_managed_xfs_storage_quota,
        Storage,
        Ephemeral
    );
}

pub(super) fn connect_start(
    entries: &[PublicOplogEntryWithIndex],
    terminals: usize,
    receive_terminals: usize,
) -> anyhow::Result<OplogIndex> {
    ensure!(terminals <= 1, "one connect outcome at most");
    let starts = starts_named(entries, CONNECT);
    ensure!(starts.len() == 1, "one initial connect Start: {entries:#?}");
    ensure!(
        starts_named(entries, RECEIVE).len() == terminals,
        "unexpected receive Start count for connect terminal count {terminals}"
    );
    for entry in entries {
        match &entry.entry {
            PublicOplogEntry::Start(start) => {
                if entry.oplog_index == starts[0] {
                    ensure!(
                        start.parent_start_index.is_none() && start.observational_owner.is_none()
                    );
                    ensure!(matches!(
                        start.durable_function_type,
                        PublicDurableFunctionType::WriteRemote(_)
                    ));
                    ensure!(start.request.is_some());
                }
                let expected = if entry.oplog_index == starts[0] {
                    terminals
                } else if start.function_name == RECEIVE {
                    receive_terminals
                } else {
                    1
                };
                ensure!(
                    entries.call(entry.oplog_index).terminal_count() == expected,
                    "unexpected call terminal: {entry:?}"
                );
            }
            PublicOplogEntry::Cancelled(_)
            | PublicOplogEntry::CompletionDiscarded(_)
            | PublicOplogEntry::Revert(_) => {
                anyhow::bail!("no fabricated terminal or revert: {entry:?}")
            }
            _ => {}
        }
    }
    let call = entries.call(starts[0]);
    ensure!(call.terminal_count() == terminals);
    ensure!(call.ends.len() == terminals && call.deliveries.len() == terminals);
    if terminals == 1 {
        let end = call.ends[0].oplog_index;
        let delivered = call.deliveries[0].oplog_index;
        let receive = starts_named(entries, RECEIVE)[0];
        ensure!(starts[0] < end && end < delivered && delivered < receive);
    }
    Ok(starts[0])
}

/// A target whose initial connect waits for the only WebSocket pool slot, which the live
/// socket of an idle holder owns, when a monthly quota stop arrives.
struct PendingPoolAcquire {
    quota: QuotaHarness,
    component: ComponentDto,
    name: ParsedAgentKey,
    key: IdempotencyKey,
    stored_key: InvocationId,
    target: QuotaTarget,
    holder: Arc<Worker<WorkerContext>>,
    holder_id: OwnedAgentId,
    holder_key: IdempotencyKey,
    stored_holder_key: InvocationId,
    pool: WebSocketConnectionPool,
    peer: Peer,
    holder_invocation: JoinHandle<anyhow::Result<AgentResult>>,
    invocation: Option<JoinHandle<anyhow::Result<AgentResult>>>,
    probe_id: Option<AgentId>,
    holder_joined: bool,
    target_joined: bool,
}

/// The window when the target's connect Start is committed and the target waits for the
/// holder's pool slot.
struct OpenConnect {
    connect: OplogIndex,
    initial: MonthlyCapacity,
    raw: broadcast::Receiver<InterruptKind>,
}

async fn pending_pool_acquire(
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
    let executor = &quota.executor;
    let component = quota.store(host_api_tests).await?;
    let holder_id = executor
        .start_agent(
            &component.id,
            agent_key!("WebsocketTest", "monthly-ws-pool-holder"),
        )
        .await?;
    let holder = executor
        .production_active_agent(&holder_id.clone())
        .await
        .unwrap()
        .primary();
    wait_for_invocation_pair(executor, &holder_id.agent_id, OplogIndex::INITIAL).await?;
    let holder_key = IdempotencyKey::fresh();
    let stored_holder_key = executor
        .external_invocation_key(&holder_id.agent_id, &holder_key, METHOD)
        .await?;
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("WebsocketTest", "monthly-ws-pool-target")
    } else {
        agent_key!("EphemeralWebsocketTest", "monthly-ws-pool-target")
    };
    let key = IdempotencyKey::fresh();
    let target = quota
        .suspended_target(&holder, &component, &name, durable, &key, METHOD)
        .await?;
    let stored_key = executor
        .external_invocation_key(&target.id, &key, METHOD)
        .await?;
    let peer = Peer::start().await?;
    let holder_name = agent_key!("WebsocketTest", "monthly-ws-pool-holder");
    // Start the holder only after fallible target setup; everything after this spawn
    // runs inside the cleanup scope below.
    let holder_invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let url = peer.url.clone();
        let key = holder_key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &holder_name,
                    &key,
                    METHOD,
                    data_value!(url),
                )
                .await
        }
    });
    let pool = holder.websocket_connection_pool();
    let mut scenario = PendingPoolAcquire {
        quota,
        component,
        name,
        key,
        stored_key,
        target,
        holder,
        holder_id,
        holder_key,
        stored_holder_key,
        pool,
        peer,
        holder_invocation,
        invocation: None,
        probe_id: None,
        holder_joined: false,
        target_joined: false,
    };

    let result = scenario.run().await;
    let PendingPoolAcquire {
        quota,
        target,
        holder,
        holder_id,
        pool,
        mut peer,
        mut holder_invocation,
        mut invocation,
        probe_id,
        holder_joined,
        target_joined,
        ..
    } = scenario;
    let executor = &quota.executor;
    let mut cleanup_errors = Vec::new();
    // The holder may be in Running or Stopping; release its slot before the target.
    retire(
        executor,
        &holder,
        &holder_id,
        !holder_joined && !holder_invocation.is_finished(),
        "holder",
        &mut cleanup_errors,
    )
    .await;
    retire(
        executor,
        &target.worker,
        &target.owned,
        invocation
            .as_ref()
            .is_some_and(|handle| !target_joined && !handle.is_finished()),
        "target",
        &mut cleanup_errors,
    )
    .await;
    if let Some(probe_id) = &probe_id {
        let probe_owned = OwnedAgentId::new(quota.context.default_environment_id, probe_id);
        if let Some(probe) = executor.production_active_agent(&probe_owned).await {
            retire(
                executor,
                &probe.primary(),
                &probe_owned,
                false,
                "probe",
                &mut cleanup_errors,
            )
            .await;
        }
    }
    if !holder_joined {
        settle_invocation("holder", &mut holder_invocation, &mut cleanup_errors).await;
    }
    if let Some(invocation) = invocation.as_mut().filter(|_| !target_joined) {
        settle_invocation("target", invocation, &mut cleanup_errors).await;
    }
    // Polling an acquire only proves that a permit is currently unavailable.
    // Acquire it after retiring every socket owner, including on an early failure.
    match tokio::time::timeout(POOL_TIMEOUT, pool.acquire()).await {
        Ok(Ok(permit)) => drop(permit),
        Ok(Err(error)) => cleanup_errors.push(format!("pool permit: {error:#}")),
        Err(error) => cleanup_errors.push(format!("pool permit not released: {error:#}")),
    }
    if let Err(error) = peer.finish().await {
        cleanup_errors.push(format!("peer shutdown: {error:#}"));
    }
    drop((peer, pool, target, holder));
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

impl PendingPoolAcquire {
    async fn run(&mut self) -> anyhow::Result<()> {
        let (account, target_updates_start) = self.complete_holder().await?;
        let OpenConnect {
            connect,
            initial,
            raw,
        } = self.reach_open_connect(&account).await?;
        let history = self.stop_on_quota(raw, connect, &account).await?;
        self.check_settled_accounting(connect, initial, target_updates_start, &history)
            .await?;
        self.evict_holder().await?;

        let mut grant = self.quota.policy.clone();
        grant.available_durable_storage_byte_seconds = u64::MAX;
        grant.available_ephemeral_storage_byte_seconds = u64::MAX;
        self.quota.set_policy(grant).await?.await?;
        let durable = self.target.durable();
        if durable {
            self.recover_durable(connect).await?;
        } else {
            self.probe_ephemeral(connect).await?;
        }
        tokio::time::sleep(QUIET_WINDOW).await;
        self.peer
            .assert_counts(if durable { 3 } else { 2 }, if durable { 3 } else { 2 })?;
        Ok(())
    }

    /// Completes the holder's method; its live socket keeps the only pool slot while the
    /// holder Worker is idle. Returns the account entry and the first update of the target's
    /// accounting interval.
    async fn complete_holder(&mut self) -> anyhow::Result<(Arc<AtomicResourceEntry>, usize)> {
        let resource = self.quota.resource;
        let mode = self.target.mode;
        let executor = &self.quota.executor;
        let holder_id = &self.holder_id;
        let first = self.peer.handshake().await?;
        ensure!(first.number == 1);
        first
            .send
            .send("holder".to_owned())
            .map_err(|_| anyhow::anyhow!("holder frame gate closed"))?;
        let held = within(
            WEBSOCKET_CALL_TIMEOUT,
            "holder method completion",
            &mut self.holder_invocation,
        )
        .await?;
        self.holder_joined = true;
        let held = held??;
        ensure!(held.into_typed::<String>()? == "holder");
        let holder_history = executor.get_oplog(holder_id, OplogIndex::INITIAL).await?;
        assert_invocation(&holder_history, &self.stored_holder_key, 1)?;
        ensure!(count_agent_invocation_pair_since(&holder_history, OplogIndex::INITIAL) == (2, 2));
        receive_start(&holder_history, 1)?;
        self.peer.assert_counts(1, 1)?;
        executor
            .wait_for_status(holder_id, AgentStatus::Idle, GATE_TIMEOUT)
            .await?;
        ensure!(
            self.holder.is_loaded().await,
            "STOP: holder must remain loaded idle"
        );
        let account = self
            .quota
            .limits
            .initialize_account(self.quota.context.account_id)
            .await?;
        {
            let acquire = self.pool.acquire();
            tokio::pin!(acquire);
            ensure!(
                futures::poll!(acquire).is_pending(),
                "STOP: idle holder lost the real pool slot"
            );
        }
        // Flush the holder's completed window before starting the target. Every
        // subsequent positive usage update occurs while the holder is idle.
        self.quota.limits.run_batch_for_test().await;
        let target_updates_start = self.quota.registry.applied_updates().len();
        info!(?resource, ?mode, %holder_id, holder_key = %self.holder_key, "Completed holder method; live socket owns pool slot while its Worker is idle");
        Ok((account, target_updates_start))
    }

    /// Starts the target invocation and runs it until its connect Start is committed while it
    /// waits for the holder's pool slot.
    async fn reach_open_connect(
        &mut self,
        account: &AtomicResourceEntry,
    ) -> anyhow::Result<OpenConnect> {
        let resource = self.quota.resource;
        let mode = self.target.mode;
        self.invocation = Some(tokio::spawn({
            let executor = self.quota.executor.clone();
            let component = self.component.clone();
            let name = self.name.clone();
            let key = self.key.clone();
            let url = self.peer.url.clone();
            async move {
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &name,
                        &key,
                        METHOD,
                        data_value!(url),
                    )
                    .await
            }
        }));
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let stored_key = &self.stored_key;
        let connect = spin_until(
            OPEN_CALL_TIMEOUT,
            "target committed open connect under pool contention",
            move || async move {
                let entries = executor.committed_oplog(owned).await?;
                if !starts_named(&entries, CONNECT).is_empty() {
                    let start = connect_start(&entries, 0, 0)?;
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
        let invocation = self.invocation.as_ref().unwrap();
        let initial = worker
            .owner_runtime_resources()
            .with_monthly_capacity(mode, |capacity| capacity);
        let raw = worker.raw_interrupt_for_test();
        ensure!(initial.exhaustion.is_none(), "{initial:?}");
        ensure!(worker.is_loaded().await);
        ensure!(!invocation.is_finished());
        self.peer.assert_counts(1, 1)?;
        {
            let acquire = self.pool.acquire();
            tokio::pin!(acquire);
            ensure!(
                futures::poll!(acquire).is_pending(),
                "STOP: holder lost slot before target stop"
            );
        }
        if resource == Resource::Compute {
            ensure!(initial.fuel_generation.is_some());
            ensure!(!account.prepaid_fuel_is_exhausted(mode, initial.fuel_generation));
            ensure!(
                account.monthly_capacity_is_exhausted_for_test(mode),
                "target Store must prepay fuel"
            );
            ensure!(!invocation.is_finished());
        }
        Ok(OpenConnect {
            connect,
            initial,
            raw,
        })
    }

    /// Exhausts the quota while the target waits for the pool permit, and checks that the
    /// stop unloads the target with its connect open while the idle holder keeps its slot.
    /// Returns the target's raw history after the stop.
    async fn stop_on_quota(
        &mut self,
        mut raw: broadcast::Receiver<InterruptKind>,
        connect: OplogIndex,
        account: &AtomicResourceEntry,
    ) -> anyhow::Result<RawHistory> {
        let resource = self.quota.resource;
        let durable = self.target.durable();
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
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
        ensure!(
            self.holder.is_loaded().await,
            "STOP: account cap also stopped idle holder"
        );
        {
            let acquire = self.pool.acquire();
            tokio::pin!(acquire);
            ensure!(
                futures::poll!(acquire).is_pending(),
                "STOP: holder pool slot vanished at quota publication"
            );
        }
        self.peer.assert_counts(1, 1)?;
        info!(?resource, mode = ?self.target.mode, %connect, ?signal, id = %self.target.id, key = %self.key, "Typed monthly stop accepted while target still waits for holder's pool permit; no target peer connection");

        self.target
            .wait_unloaded("target physical unload before holder release")
            .await?;
        self.target.settle_stops().await?;
        if let Some(refresh) = refresh {
            refresh.await?;
        }
        ensure!(
            self.holder.is_loaded().await,
            "STOP: holder unloaded under target's cap"
        );
        self.peer.assert_counts(1, 1)?;
        {
            let acquire = self.pool.acquire();
            tokio::pin!(acquire);
            ensure!(
                futures::poll!(acquire).is_pending(),
                "STOP: holder lost its slot before explicit eviction"
            );
        }
        let stopped = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(connect_start(&stopped, 0, 0)? == connect);
        assert_invocation(&stopped, &self.stored_key, 0)?;
        let history = self.target.raw_history().await?;
        let errors = history.errors();
        for entry in history.entries.values() {
            match entry {
                OplogEntry::Error {
                    kind,
                    entity_parent_start_index,
                    ..
                } => ensure!(
                    *kind == OplogErrorKind::Invocation && entity_parent_start_index.is_none(),
                    "{entry:?}"
                ),
                OplogEntry::Interrupted { .. } | OplogEntry::Exited { .. } => {
                    anyhow::bail!("unexpected lifecycle terminal: {entry:?}")
                }
                _ => {}
            }
        }
        let suspends = history.suspends();
        if durable {
            ensure!(errors.is_empty(), "{errors:?}");
            ensure!(suspends == 1);
            ensure!(!self.invocation.as_ref().unwrap().is_finished());
        } else {
            ensure!(suspends == 0);
            ensure_ephemeral_stop_error(resource, &errors)?;
            let failed = within(
                GATE_TIMEOUT,
                "ephemeral invocation failure",
                self.invocation.as_mut().unwrap(),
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
        Ok(history)
    }

    /// The target's closed window is charged at its revision and stops accruing.
    async fn check_settled_accounting(
        &self,
        connect: OplogIndex,
        initial: MonthlyCapacity,
        target_updates_start: usize,
        history: &RawHistory,
    ) -> anyhow::Result<()> {
        let quota = &self.quota;
        let resource = quota.resource;
        flush_stopped_usage(&quota.limits, &quota.registry, resource).await?;
        let settled = quota.registry.applied_updates();
        check_accounting(
            &settled[target_updates_start..],
            resource,
            self.target.durable(),
            initial.policy_revision + u64::from(resource == Resource::Storage),
            initial.period,
        )?;
        let settled_count = settled.len();
        tokio::time::sleep(ACCRUAL_SETTLE).await;
        quota.limits.run_batch_for_test().await;
        if resource == Resource::Storage {
            assert_storage_deleted(&self.target.owned)?;
        }
        ensure_closed_window_stops_accruing(&quota.registry.applied_updates()[settled_count..])?;
        let errors = history.errors();
        let suspends = history.suspends();
        info!(?resource, mode = ?self.target.mode, %connect, ?errors, suspends, target_updates_start, target_updates = settled.len() - target_updates_start, handshakes = 1, frames = 1, "Stopped target with incomplete connect before holder released pool slot");
        Ok(())
    }

    /// Evicts the idle holder once the target stop settled; its socket closes and frees the
    /// pool slot.
    async fn evict_holder(&mut self) -> anyhow::Result<()> {
        let holder = &self.holder;
        poll_until(
            GATE_TIMEOUT,
            HOLDER_IDLE_RETRY,
            "holder must become idle and unload after target stop settles",
            move || async move {
                Ok(if holder.stop_if_idle().await {
                    Ok(())
                } else {
                    Err("holder not idle yet".to_string())
                })
            },
        )
        .await?;
        self.peer.closed(1).await?;
        wait_unloaded(holder, "holder unload").await?;
        settle_stops(holder).await?;
        let released = within(
            POOL_TIMEOUT,
            "unloading holder must free pool slot",
            self.pool.acquire(),
        )
        .await??;
        drop(released);
        Ok(())
    }

    /// Resumes the durable target after the holder released the slot: the original connect
    /// Start is repaired, the completed history replays offline, and an independent fresh
    /// receive connects once.
    async fn recover_durable(&mut self, connect: OplogIndex) -> anyhow::Result<()> {
        let resource = self.quota.resource;
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let id = &self.target.id;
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
        ensure!(connect_start(&repairing, 1, 0)? == connect);
        assert_invocation(&repairing, &self.stored_key, 0)?;
        self.peer.assert_counts(2, 1)?;
        second
            .send
            .send("recovered".to_owned())
            .map_err(|_| anyhow::anyhow!("recovery frame gate closed"))?;
        let resumed = within(
            WEBSOCKET_CALL_TIMEOUT,
            "retained target invocation",
            self.invocation.as_mut().unwrap(),
        )
        .await?;
        self.target_joined = true;
        let resumed = resumed??;
        ensure!(resumed.into_typed::<String>()? == "recovered");
        let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(connect_start(&recovered, 1, 1)? == connect);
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
        self.peer.assert_counts(2, 2)?;
        info!(?resource, %key, %connect, handshakes = 2, frames = 2, "Original connect Start repaired with one method result and one peer frame after holder release");
        let stored_noop_key = recover_after_idle_eviction(
            executor,
            &self.target,
            &mut self.peer,
            Some(2),
            "idle target eviction before offline completed replay",
            &self.component,
            &self.name,
        )
        .await?;
        self.peer.assert_counts(2, 2)?;
        let replayed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(connect_start(&replayed, 1, 1)? == connect);
        ensure!(count_agent_invocation_pair_since(&replayed, OplogIndex::INITIAL) == (3, 3));
        assert_settled_history(&replayed)?;
        assert_invocation(&replayed, &self.stored_key, 1)?;
        assert_invocation(&replayed, &stored_noop_key, 1)?;
        let fresh_key = IdempotencyKey::fresh();
        let stored_fresh_key = executor
            .external_invocation_key(id, &fresh_key, "receive_next_from_persisted")
            .await?;
        let fresh = executor.invoke_and_await_agent_with_key(
            &self.component,
            &self.name,
            &fresh_key,
            "receive_next_from_persisted",
            data_value!(),
        );
        let peer = &mut self.peer;
        let response = async {
            let third = peer.handshake().await?;
            ensure!(third.number == 3);
            third
                .send
                .send("fresh".to_owned())
                .map_err(|_| anyhow::anyhow!("fresh frame gate closed"))?;
            Ok::<_, anyhow::Error>(())
        };
        let (fresh, ()) = within(WEBSOCKET_CALL_TIMEOUT, "fresh receive", async {
            tokio::try_join!(fresh, response)
        })
        .await??;
        ensure!(fresh.into_typed::<String>()? == "fresh");
        self.peer.assert_counts(3, 3)?;
        let history = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(count_agent_invocation_pair_since(&history, OplogIndex::INITIAL) == (4, 4));
        ensure!(starts_named(&history, CONNECT) == starts_named(&recovered, CONNECT));
        ensure!(starts_named(&history, RECEIVE).len() == 2);
        assert_settled_history(&history)?;
        assert_invocation(&history, &self.stored_key, 1)?;
        assert_invocation(&history, &stored_noop_key, 1)?;
        assert_invocation(&history, &stored_fresh_key, 1)?;
        info!(?resource, %key, %connect, handshakes = 3, frames = 3, "Completed history replayed offline; independent fresh receive connected once");
        Ok(())
    }

    /// The failed ephemeral target does not recover, and an independent Worker uses the freed
    /// slot.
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
        ensure!(retry.is_err(), "failed ephemeral target must not recover");
        self.peer.assert_counts(1, 1)?;
        let probe_name = agent_key!("WebsocketTest", "monthly-ws-pool-probe");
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
                .send("probe".to_owned())
                .map_err(|_| anyhow::anyhow!("probe frame gate closed"))?;
            Ok::<_, anyhow::Error>(())
        };
        let (probe, ()) = within(WEBSOCKET_CALL_TIMEOUT, "pool probe", async {
            tokio::try_join!(probe, response)
        })
        .await??;
        ensure!(probe.into_typed::<String>()? == "probe");
        self.peer.assert_counts(2, 2)?;
        let failed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(connect_start(&failed, 0, 0)? == connect);
        assert_invocation(&failed, &self.stored_key, 0)?;
        ensure!(count_agent_invocation_pair_since(&failed, OplogIndex::INITIAL) == (2, 1));
        ensure!(!self.target.worker.is_loaded().await);
        executor
            .wait_for_status(owned, AgentStatus::Failed, GATE_TIMEOUT)
            .await?;
        info!(?resource, %key, %connect, handshakes = 2, frames = 2, "Ephemeral failure remained terminal; independent Worker used freed slot");
        Ok(())
    }
}

pub(super) async fn settle_invocation<T>(
    name: &str,
    invocation: &mut JoinHandle<T>,
    errors: &mut Vec<String>,
) {
    match tokio::time::timeout(GATE_TIMEOUT, &mut *invocation).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => errors.push(format!("{name} invocation task: {error:#}")),
        Err(error) => {
            errors.push(format!(
                "{name} invocation did not settle after retirement: {error:#}"
            ));
            invocation.abort();
            if let Err(error) = (&mut *invocation).await
                && !error.is_cancelled()
            {
                errors.push(format!("{name} aborted invocation task: {error:#}"));
            }
        }
    }
}

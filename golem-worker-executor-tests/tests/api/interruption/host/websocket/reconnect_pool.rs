use super::*;
use golem_worker_executor::durable_host::websocket::WebSocketConnectionPool;
use golem_worker_executor::worker::{CreateIntent, NewOwner};
use test_r::test;

const CLOSE: &str = "golem:websocket/client::close";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Path {
    Accessor,
    Direct,
}

impl Path {
    /// The target method that reconnects the persisted handle on this path.
    pub(super) fn method(self) -> &'static str {
        if self == Path::Accessor {
            "receive_next_from_persisted"
        } else {
            "close_persisted_result"
        }
    }
}

macro_rules! reconnect_case {
    ($name:ident, Storage, $path:ident) => {
        reconnect_case!(#[ignore = "requires the privileged managed XFS test runner"] $name, Storage, $path);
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
            pending_reconnect(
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
reconnect_case!(
    durable_websocket_reconnect_pool_receive_memory_quota,
    Memory,
    Accessor
);
reconnect_case!(
    durable_websocket_reconnect_pool_receive_compute_quota_prepaid,
    Compute,
    Accessor
);
#[cfg(target_os = "linux")]
mod storage {
    use super::*;
    use test_r::test;

    reconnect_case!(
        durable_websocket_reconnect_pool_receive_managed_xfs_storage_quota,
        Storage,
        Accessor
    );
    reconnect_case!(
        durable_websocket_reconnect_pool_close_managed_xfs_storage_quota,
        Storage,
        Direct
    );
}
reconnect_case!(
    durable_websocket_reconnect_pool_close_memory_quota,
    Memory,
    Direct
);
reconnect_case!(
    durable_websocket_reconnect_pool_close_compute_quota_prepaid,
    Compute,
    Direct
);

#[test]
#[timeout("2m")]
async fn websocket_reconnect_pool_receive_completion_before_quota_exhaustion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    pending_reconnect(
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
async fn websocket_reconnect_pool_close_completion_before_quota_exhaustion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    pending_reconnect(
        last_unique_id,
        deps,
        host_api_tests,
        Resource::Memory,
        Path::Direct,
        true,
    )
    .await
}

pub(super) fn operation_start(
    entries: &[PublicOplogEntryWithIndex],
    path: Path,
    terminals: usize,
    deliveries: usize,
) -> anyhow::Result<OplogIndex> {
    ensure!(deliveries <= terminals && terminals <= 1);
    let connect = starts_named(entries, CONNECT);
    let first_receive = starts_named(entries, RECEIVE);
    let operations = starts_named(
        entries,
        if path == Path::Accessor {
            RECEIVE
        } else {
            CLOSE
        },
    );
    ensure!(
        connect.len() == 1
            && first_receive
                .first()
                .is_some_and(|first| connect[0] < *first)
    );
    ensure!(
        operations.len() == if path == Path::Accessor { 2 } else { 1 },
        "fresh operation missing/duplicated: {entries:#?}"
    );
    let start = *operations.last().unwrap();
    if entries.iter().any(|entry| {
        entry.oplog_index > start
            && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
    }) {
        ensure!(
            terminals == 1 && deliveries == 1,
            "finished invocation requires an End and its delivery"
        );
    }
    ensure!(
        entries.call(connect[0]).terminal_count() == 1,
        "historical Connect must remain completed"
    );
    ensure!(entries.call(start).terminal_count() == terminals);
    OplogRules::of(entries)
        .calls(Calls::matching("the operation Start", move |entry, _| {
            entry.oplog_index == start
        }))
        .each_has(Terminals::exactly(terminals))
        .calls(Calls::all().except(start))
        .each_has(Terminals::exactly(1))
        .count(
            "Cancelled, CompletionDiscarded or Revert",
            Count::exactly(0),
            |entry| {
                matches!(
                    entry,
                    PublicOplogEntry::Cancelled(_)
                        | PublicOplogEntry::CompletionDiscarded(_)
                        | PublicOplogEntry::Revert(_)
                )
            },
        )
        .ensure()?;
    let call = entries.call(start);
    ensure!(
        call.deliveries.len() == deliveries,
        "operation marker count {}",
        call.deliveries.len()
    );
    if terminals == 1 {
        let end = call
            .ends
            .first()
            .context("operation must end, not cancel")?;
        ensure!(start < end.oplog_index);
        if deliveries == 1 {
            ensure!(end.oplog_index < call.deliveries[0].oplog_index);
        }
    }
    Ok(start)
}

/// A durable target whose fresh operation on its persisted handle must reconnect while the
/// only WebSocket pool slot is taken, when a monthly quota stop arrives. `reconnect_handshake`
/// shares the setup, the first phases and the cleanup.
pub(super) struct PendingReconnect {
    pub(super) quota: QuotaHarness,
    pub(super) component: ComponentDto,
    pub(super) name: ParsedAgentKey,
    pub(super) path: Path,
    pub(super) seed: Arc<Worker<WorkerContext>>,
    pub(super) target: QuotaTarget,
    pub(super) holder: Arc<Worker<WorkerContext>>,
    pub(super) holder_id: OwnedAgentId,
    pub(super) pool: WebSocketConnectionPool,
    pub(super) peer: Peer,
    pub(super) invocation: Option<JoinHandle<anyhow::Result<AgentResult>>>,
    pub(super) holder_invocation: Option<JoinHandle<anyhow::Result<AgentResult>>>,
    pub(super) target_joined: bool,
    pub(super) holder_joined: bool,
}

/// The window when the target's fresh operation Start is committed.
pub(super) struct OpenOperation {
    pub(super) key: IdempotencyKey,
    pub(super) stored_key: InvocationId,
    pub(super) stored_first_key: InvocationId,
    pub(super) start: OplogIndex,
    pub(super) initial: MonthlyCapacity,
    pub(super) account: Arc<AtomicResourceEntry>,
    pub(super) target_updates_start: usize,
}

async fn pending_reconnect(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    resource: Resource,
    path: Path,
    completion_first: bool,
) -> anyhow::Result<()> {
    let mut scenario =
        PendingReconnect::start(last_unique_id, deps, host_api_tests, resource, path, false)
            .await?;
    let result = scenario.run(completion_first).await;
    scenario.finish(result).await
}

impl PendingReconnect {
    /// Starts the executor, the idle seed, the suspended keyed target and its peer, and the
    /// holder agent. With `hold_third` the peer withholds the Upgrade response of the third
    /// connection.
    pub(super) async fn start(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        host_api_tests: &PrecompiledComponent,
        resource: Resource,
        path: Path,
        hold_third: bool,
    ) -> anyhow::Result<Self> {
        let mut policy = resource.policy();
        if resource == Resource::Compute {
            policy.available_fuel = 2 * FUEL_BUDGET;
        }
        let quota = QuotaSetup::managed(resource)
            .policy(policy)
            .configure(|config| config.max_websocket_connections = 1)
            .start(deps, last_unique_id)
            .await?;
        let component = quota.store(host_api_tests).await?;
        let name = agent_key!("WebsocketTest", "monthly-ws-reconnect-target");
        let id = crate::agent::keyed_agent_id(component.environment_id, &name).agent_id;
        let seed = quota
            .idle_seed(
                &component,
                agent_key!("WebsocketTest", "monthly-ws-reconnect-seed"),
            )
            .await?;
        let owned = OwnedAgentId::new(quota.context.default_environment_id, &id);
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
        let pool = target.worker.websocket_connection_pool();
        let peer = if hold_third {
            Peer::start_holding_third(path == Path::Direct).await?
        } else if path == Path::Direct {
            Peer::start_allowing_close().await?
        } else {
            Peer::start().await?
        };
        let holder_id = quota
            .executor
            .start_agent(
                &component.id,
                agent_key!("WebsocketTest", "monthly-ws-reconnect-holder"),
            )
            .await?;
        let holder = quota
            .executor
            .production_active_agent(&holder_id.clone())
            .await
            .context("holder missing")?
            .primary();
        Ok(Self {
            quota,
            component,
            name,
            path,
            seed,
            target,
            holder,
            holder_id,
            pool,
            peer,
            invocation: None,
            holder_invocation: None,
            target_joined: false,
            holder_joined: false,
        })
    }

    /// Retires the target first, and the holder only when the target released its Store;
    /// never frees the holder merely to mask a stuck target acquire.
    pub(super) async fn finish(self, result: anyhow::Result<()>) -> anyhow::Result<()> {
        let PendingReconnect {
            quota,
            seed,
            target,
            holder,
            holder_id,
            pool,
            mut peer,
            mut invocation,
            mut holder_invocation,
            target_joined,
            holder_joined,
            ..
        } = self;
        let executor = &quota.executor;
        let mut cleanup_errors = Vec::new();
        retire(
            executor,
            &target.worker,
            &target.owned,
            invocation
                .as_ref()
                .is_some_and(|handle| !target_joined && !handle.is_finished()),
            &target.id,
            &mut cleanup_errors,
        )
        .await;
        if let Some(handle) = invocation.as_mut().filter(|_| !target_joined) {
            pool::settle_invocation("target", handle, &mut cleanup_errors).await;
        }
        let target_cleanup_error_count = cleanup_errors.len();
        if target_cleanup_error_count == 0 && !target.worker.is_loaded().await {
            retire(
                executor,
                &holder,
                &holder_id,
                holder_invocation
                    .as_ref()
                    .is_some_and(|handle| !holder_joined && !handle.is_finished()),
                &holder_id.agent_id,
                &mut cleanup_errors,
            )
            .await;
            if let Some(handle) = holder_invocation.as_mut().filter(|_| !holder_joined) {
                pool::settle_invocation("holder", handle, &mut cleanup_errors).await;
            }
            match tokio::time::timeout(POOL_TIMEOUT, pool.acquire()).await {
                Ok(Ok(slot)) => drop(slot),
                other => cleanup_errors.push(format!("pool permit: {other:?}")),
            }
        } else {
            cleanup_errors.push(format!(
                "holder retained: target cleanup had {target_cleanup_error_count} error(s) or Store release could not be verified"
            ));
            if let Some(handle) = holder_invocation.as_mut().filter(|_| !holder_joined) {
                pool::settle_invocation("holder", handle, &mut cleanup_errors).await;
            }
        }
        if let Err(error) = peer.finish().await {
            cleanup_errors.push(format!("peer shutdown: {error:#}"));
        }
        drop((peer, pool, holder, target, seed));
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

    async fn run(&mut self, completion_first: bool) -> anyhow::Result<()> {
        let stored_first_key = self.complete_original().await?;
        let target_updates_start = self.complete_holder().await?;
        {
            let acquire = self.pool.acquire();
            tokio::pin!(acquire);
            ensure!(
                futures::poll!(acquire).is_pending(),
                "holder must own the real socket pool slot"
            );
        }
        let open = self
            .reach_open_operation(stored_first_key, target_updates_start)
            .await?;
        if completion_first {
            return self.complete_before_exhaustion(&open).await;
        }
        self.stop_on_quota(&open).await?;
        evict_holder(&self.holder, &self.pool, &mut self.peer, true).await?;
        let mut grant = self.quota.policy.clone();
        grant.available_durable_storage_byte_seconds = u64::MAX;
        self.quota
            .grant_and_resume(grant, &self.target.owned)
            .await?;
        self.repair_and_replay(&open).await
    }

    /// Persists a genuine completed Connect and the saved guest handle, then discards the
    /// target's Store. Returns the stored key of that first invocation.
    pub(super) async fn complete_original(&mut self) -> anyhow::Result<InvocationId> {
        let quota = &self.quota;
        let executor = &quota.executor;
        let owned = &self.target.owned;
        let first_key = IdempotencyKey::fresh();
        let stored_first_key = executor
            .external_invocation_key(&self.target.id, &first_key, METHOD)
            .await?;
        let first_call = executor.invoke_and_await_agent_with_key(
            &self.component,
            &self.name,
            &first_key,
            METHOD,
            data_value!(self.peer.url.clone()),
        );
        let peer = &mut self.peer;
        let first_frame = async {
            let first = peer.handshake().await?;
            ensure!(first.number == 1);
            first
                .send
                .send("original".to_owned())
                .map_err(|_| anyhow::anyhow!("first frame gate closed"))?;
            Ok::<_, anyhow::Error>(())
        };
        let (first_result, ()) = within(WEBSOCKET_CALL_TIMEOUT, "original invocation", async {
            tokio::try_join!(first_call, first_frame)
        })
        .await??;
        ensure!(first_result.into_typed::<String>()? == "original");
        let original = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        pool::connect_start(&original, 1, 1)?;
        assert_receive_terminal(&original, starts_named(&original, RECEIVE)[0], 1)?;
        assert_invocation(&original, &stored_first_key, 1)?;
        ensure!(count_agent_invocation_pair_since(&original, OplogIndex::INITIAL) == (2, 2));
        stop_when_idle(&self.target.worker, "target idle eviction").await?;
        self.peer.closed(1).await?;
        self.target.wait_unloaded("target idle unload").await?;
        self.target.settle_stops().await?;
        let slot = within(POOL_TIMEOUT, "released pool slot", self.pool.acquire()).await??;
        drop(slot);
        quota.limits.run_batch_for_test().await;
        if quota.resource == Resource::Memory {
            quota.set_policy(quota.policy.clone()).await?.await?;
            quota.limits.run_batch_for_test().await;
        }
        Ok(stored_first_key)
    }

    /// Completes the holder's method and waits until the holder Worker is idle and loaded;
    /// its live socket keeps the only pool slot. Returns the first update of the target's accounting interval.
    pub(super) async fn complete_holder(&mut self) -> anyhow::Result<usize> {
        let executor = &self.quota.executor;
        let target_updates_start = self.quota.registry.applied_updates().len();
        let holder_key = IdempotencyKey::fresh();
        self.holder_invocation = Some(tokio::spawn({
            let executor = executor.clone();
            let component = self.component.clone();
            let key = holder_key.clone();
            let url = self.peer.url.clone();
            async move {
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &agent_key!("WebsocketTest", "monthly-ws-reconnect-holder"),
                        &key,
                        METHOD,
                        data_value!(url),
                    )
                    .await
            }
        }));
        let second = self.peer.handshake().await?;
        ensure!(second.number == 2);
        second
            .send
            .send("holder".to_owned())
            .map_err(|_| anyhow::anyhow!("holder frame gate closed"))?;
        let held = within(
            WEBSOCKET_CALL_TIMEOUT,
            "holder method completion",
            self.holder_invocation.as_mut().unwrap(),
        )
        .await??;
        self.holder_joined = true;
        ensure!(held?.into_typed::<String>()? == "holder");
        executor
            .wait_for_status(&self.holder_id, AgentStatus::Idle, GATE_TIMEOUT)
            .await?;
        ensure!(
            self.holder.is_loaded().await,
            "holder must stay loaded idle"
        );
        Ok(target_updates_start)
    }

    /// Starts the target's fresh operation and waits until its Start is committed while the
    /// holder owns the only socket.
    async fn reach_open_operation(
        &mut self,
        stored_first_key: InvocationId,
        target_updates_start: usize,
    ) -> anyhow::Result<OpenOperation> {
        let path = self.path;
        let method = path.method();
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let key = IdempotencyKey::fresh();
        let stored_key = executor
            .external_invocation_key(&self.target.id, &key, method)
            .await?;
        self.invocation = Some(tokio::spawn({
            let executor = executor.clone();
            let component = self.component.clone();
            let key = key.clone();
            let name = self.name.clone();
            async move {
                executor
                    .invoke_and_await_agent_with_key(&component, &name, &key, method, data_value!())
                    .await
            }
        }));
        let open = spin_until(
            OPEN_CALL_TIMEOUT,
            "committed fresh operation Start",
            move || async move {
                let entries = executor.committed_oplog(owned).await?;
                Ok(match operation_start(&entries, path, 0, 0) {
                    Ok(_) => Ok(entries),
                    Err(error) => Err(format!("{error:#}")),
                })
            },
        )
        .await?;
        let start = operation_start(&open, path, 0, 0)?;
        assert_invocation(&open, &stored_key, 0)?;
        assert_invocation(&open, &stored_first_key, 1)?;
        ensure!(count_agent_invocation_pair_since(&open, OplogIndex::INITIAL) == (3, 2));
        let initial = self
            .target
            .worker
            .owner_runtime_resources()
            .with_monthly_capacity(AgentMode::Durable, |capacity| capacity);
        ensure!(initial.exhaustion.is_none());
        ensure!(self.target.worker.is_loaded().await && self.holder.is_loaded().await);
        let account = self
            .quota
            .limits
            .initialize_account(self.quota.context.account_id)
            .await?;
        self.peer.assert_counts(2, 2)?;
        info!(?path, resource = ?self.quota.resource, %start, ?key, "reconnect operation recorded while holder owns sole socket");
        Ok(OpenOperation {
            key,
            stored_key,
            stored_first_key,
            start,
            initial,
            account,
            target_updates_start,
        })
    }

    /// Evicts the holder before any quota change, so the fresh operation reconnects and
    /// completes; its cached result survives a later exhaustion.
    async fn complete_before_exhaustion(&mut self, open: &OpenOperation) -> anyhow::Result<()> {
        let path = self.path;
        let method = path.method();
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let start = open.start;
        evict_holder(&self.holder, &self.pool, &mut self.peer, false).await?;
        let third = self.peer.handshake().await?;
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
            self.invocation.as_mut().unwrap(),
        )
        .await??;
        self.target_joined = true;
        if path == Path::Accessor {
            ensure!(done?.into_typed::<String>()? == "completed");
        } else {
            ensure!(done?.into_typed::<Result<(), String>>()?.is_ok());
        }
        if path == Path::Direct {
            self.peer.closed(3).await?;
        }
        let completed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(operation_start(&completed, path, 1, 1)? == start);
        if path == Path::Accessor {
            assert_receive_terminal(&completed, start, 1)?;
        }
        assert_invocation(&completed, &open.stored_key, 1)?;
        self.peer
            .assert_effects(3, 3, if path == Path::Accessor { 3 } else { 2 })?;
        self.quota.exhaust().await?.await?;
        let cached = executor
            .invoke_and_await_agent_with_key(
                &self.component,
                &self.name,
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
        self.peer
            .assert_effects(3, 3, if path == Path::Accessor { 3 } else { 2 })?;
        Ok(())
    }

    /// Exhausts the quota of the harness's resource while the fresh operation is open, and
    /// waits for the suspend signal. Returns the signal and the policy refresh task.
    pub(super) async fn exhaust_and_signal(
        &self,
        open: &OpenOperation,
    ) -> anyhow::Result<(InterruptKind, Option<JoinHandle<()>>)> {
        let resource = self.quota.resource;
        let initial = open.initial;
        let account = &open.account;
        let mut raw = self.target.worker.raw_interrupt_for_test();
        if resource == Resource::Compute {
            ensure!(
                initial.fuel_generation.is_some()
                    && !account
                        .prepaid_fuel_is_exhausted(AgentMode::Durable, initial.fuel_generation)
            );
        }
        if resource == Resource::Storage {
            allocate_storage_with_billing_refresh(
                &self.target.owned,
                &self.quota.limits,
                &self.quota.registry,
                &self.quota.policy,
                true,
            )
            .await?;
        }
        let mut exhausted = self.quota.policy.clone();
        match resource {
            Resource::Memory => exhausted.available_memory_gb_seconds = 0,
            Resource::Compute => exhausted.available_fuel = 0,
            Resource::Storage => exhausted.available_durable_storage_byte_seconds = 0,
        }
        let refresh = Some(self.quota.set_policy(exhausted).await?);
        let signal = within(GATE_TIMEOUT, "suspend signal", raw.recv()).await??;
        ensure!(matches!(signal, InterruptKind::Suspend(_)));
        Ok((signal, refresh))
    }

    /// Exhausts the quota while the holder still owns the socket, and checks that the stop
    /// suspends the target with the operation open and settles its closed window.
    async fn stop_on_quota(&mut self, open: &OpenOperation) -> anyhow::Result<()> {
        let path = self.path;
        let resource = self.quota.resource;
        let start = open.start;
        let (signal, refresh) = self.exhaust_and_signal(open).await?;
        ensure!(self.holder.is_loaded().await);
        self.peer.assert_counts(2, 2)?;
        info!(?path, ?resource, %start, ?signal, "monthly stop while holder still owns socket");
        self.target
            .wait_unloaded("target physical unload before holder eviction")
            .await?;
        self.target.settle_stops().await?;
        if let Some(refresh) = refresh {
            refresh.await?;
        }
        ensure!(self.holder.is_loaded().await);
        {
            let acquire = self.pool.acquire();
            tokio::pin!(acquire);
            ensure!(
                futures::poll!(acquire).is_pending(),
                "holder socket released before target teardown"
            );
        }
        self.peer.assert_counts(2, 2)?;
        self.check_stopped_and_settled(open).await
    }

    /// The stopped target keeps its operation open and its invocation unfinished, is
    /// suspended with no error, and its closed window is charged and stops accruing.
    pub(super) async fn check_stopped_and_settled(
        &self,
        open: &OpenOperation,
    ) -> anyhow::Result<()> {
        let path = self.path;
        let resource = self.quota.resource;
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let start = open.start;
        let initial = open.initial;
        let account = &open.account;
        let stopped = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(operation_start(&stopped, path, 0, 0)? == start);
        assert_invocation(&stopped, &open.stored_key, 0)?;
        let history = self.target.raw_history().await?;
        ensure!(history.suspends() == 1);
        ensure!(
            history.count(|entry| matches!(
                entry,
                OplogEntry::Error { .. }
                    | OplogEntry::Interrupted { .. }
                    | OplogEntry::Exited { .. }
            )) == 0
        );
        ensure!(!self.invocation.as_ref().unwrap().is_finished());
        executor
            .wait_for_status(owned, AgentStatus::Suspended, GATE_TIMEOUT)
            .await?;
        let quota = &self.quota;
        flush_stopped_usage(&quota.limits, &quota.registry, resource).await?;
        let updates = quota.registry.applied_updates();
        check_accounting(
            &updates[open.target_updates_start..],
            resource,
            true,
            initial.policy_revision + u64::from(resource == Resource::Storage),
            initial.period,
        )?;
        let count = updates.len();
        tokio::time::sleep(ACCRUAL_SETTLE).await;
        quota.limits.run_batch_for_test().await;
        if resource == Resource::Storage {
            assert_storage_deleted(owned)?;
        }
        ensure_closed_window_stops_accruing(&quota.registry.applied_updates()[count..])?;
        if resource == Resource::Storage {
            ensure!(!account.monthly_capacity_is_exhausted_for_test(AgentMode::Ephemeral));
        }
        Ok(())
    }

    /// After the holder is evicted and the target resumes, the operation is repaired under
    /// the same Start, and the completed history replays offline.
    async fn repair_and_replay(&mut self, open: &OpenOperation) -> anyhow::Result<()> {
        let path = self.path;
        let method = path.method();
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let start = open.start;
        let third = self.peer.handshake().await?;
        ensure!(third.number == 3);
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
        self.peer.assert_effects(3, 3, 2)?;
        if path == Path::Accessor {
            third
                .send
                .send("repaired".into())
                .map_err(|_| anyhow::anyhow!("repair frame gate closed"))?;
        }
        let done = within(
            WEBSOCKET_CALL_TIMEOUT,
            "retained target invocation",
            self.invocation.as_mut().unwrap(),
        )
        .await??;
        self.target_joined = true;
        if path == Path::Accessor {
            ensure!(done?.into_typed::<String>()? == "repaired");
        } else {
            ensure!(done?.into_typed::<Result<(), String>>()?.is_ok());
        }
        if path == Path::Direct {
            self.peer.closed(3).await?;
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
                &self.component,
                &self.name,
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
        self.peer
            .assert_effects(3, 3, if path == Path::Accessor { 3 } else { 2 })?;
        let stored_noop_key = recover_after_idle_eviction(
            executor,
            &self.target,
            &mut self.peer,
            (path == Path::Accessor).then_some(3),
            "idle target eviction",
            &self.component,
            &self.name,
        )
        .await?;
        self.peer
            .assert_effects(3, 3, if path == Path::Accessor { 3 } else { 2 })?;
        let replayed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(operation_start(&replayed, path, 1, 1)? == start);
        assert_invocation(&replayed, &open.stored_key, 1)?;
        assert_invocation(&replayed, &stored_noop_key, 1)?;
        assert_settled_history(&replayed)?;
        ensure!(count_agent_invocation_pair_since(&replayed, OplogIndex::INITIAL) == (4, 4));
        Ok(())
    }
}

pub(super) async fn evict_holder(
    holder: &Worker<WorkerContext>,
    pool: &WebSocketConnectionPool,
    peer: &mut Peer,
    probe_pool: bool,
) -> anyhow::Result<()> {
    stop_when_idle(holder, "holder idle eviction").await?;
    peer.closed(2).await?;
    wait_unloaded(holder, "holder unload").await?;
    settle_stops(holder).await?;
    if probe_pool {
        let released = within(POOL_TIMEOUT, "holder pool release", pool.acquire()).await??;
        drop(released);
    }
    Ok(())
}

use super::*;
use golem_common::model::oplog::HostResponseGolemApiPromiseId;
use golem_common::model::oplog::host_functions::host_response_from_typed_schema_value;
use golem_worker_executor::worker::{CreateIntent, NewOwner};
use test_r::test;

const TIMED_RECEIVE: &str = "golem:websocket/client::receive-with-timeout";
const CREATE: &str = "golem::api::create_promise";
const LOCK_METHOD: &str = "receive_lock_contention";

/// How long the second-frame-timeout scenario keeps both receives open: well past the
/// 250 ms timeout the timed receive requested.
const PAST_REQUESTED_TIMEOUT: Duration = Duration::from_millis(800);

async fn establish_reader_order(
    executor: &TestWorkerExecutor,
    id: &AgentId,
    key: &InvocationId,
) -> anyhow::Result<()> {
    let owned = &OwnedAgentId::new(executor.context.default_environment_id, id);
    let entries = spin_until(GATE_TIMEOUT, "untimed receive Start", move || async move {
        let entries = executor.committed_oplog(owned).await?;
        if starts_named(&entries, RECEIVE).len() == 1 {
            return Ok(Ok(entries));
        }
        Ok(Err("no single untimed receive Start".to_string()))
    })
    .await?;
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
    ensure!(entries.call(creates[0]).terminal_count() == 1);
    executor
        .complete_promise(&executor.context.default_environment_id, &promise, vec![1])
        .await?;
    spin_until(GATE_TIMEOUT, "timed receive Start", move || async move {
        let entries = executor.committed_oplog(owned).await?;
        if starts_named(&entries, TIMED_RECEIVE).len() == 1 {
            assert_invocation(&entries, key, 0)?;
            return Ok(Ok(()));
        }
        Ok(Err("no single timed receive Start".to_string()))
    })
    .await
}

/// The harness of a reader-lock test, its stored component and its idle seed.
struct LockSetup {
    quota: QuotaHarness,
    component: ComponentDto,
    seed: Arc<Worker<WorkerContext>>,
}

/// Starts the Memory-metered executor with one WebSocket slot, stops `seed` when idle and
/// runs one usage batch.
async fn lock_setup(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    seed: ParsedAgentKey,
) -> anyhow::Result<LockSetup> {
    let quota = QuotaSetup::managed(Resource::Memory)
        .configure(|config| config.max_websocket_connections = 1)
        .start(deps, last_unique_id)
        .await?;
    let component = quota.store(host_api_tests).await?;
    let seed = quota.seed_agent(&component, seed).await?;
    stop_when_idle(&seed, "seed idle stop").await?;
    quota.limits.run_batch_for_test().await;
    Ok(LockSetup {
        quota,
        component,
        seed,
    })
}

/// The suspended keyed target `name`, created through `seed`'s services.
async fn keyed_target(
    quota: &QuotaHarness,
    seed: &Worker<WorkerContext>,
    component: &ComponentDto,
    name: &ParsedAgentKey,
) -> anyhow::Result<QuotaTarget> {
    let id = crate::agent::keyed_agent_id(component.environment_id, name).agent_id;
    let owned = OwnedAgentId::new(quota.context.default_environment_id, &id);
    quota
        .suspended_target_with(
            seed,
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
        .await
}

#[test]
#[timeout("2m")]
async fn durable_websocket_two_receive_interruption(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let LockSetup {
        quota,
        component,
        seed,
    } = lock_setup(
        last_unique_id,
        deps,
        host_api_tests,
        agent_key!("WebsocketTest", "lock-seed"),
    )
    .await?;
    let name = agent_key!("WebsocketTest", "lock-contention");
    let key = IdempotencyKey::fresh();
    let target = keyed_target(&quota, &seed, &component, &name).await?;
    let executor = &quota.executor;
    let worker = &target.worker;
    let owned = &target.owned;
    let id = target.id;
    let mut peer = Peer::start().await?;
    let stored_key = executor
        .external_invocation_key(&id, &key, LOCK_METHOD)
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
                    LOCK_METHOD,
                    data_value!(url, 300_000u64),
                )
                .await
        }
    });
    let result = async {
        let handshake = peer.handshake().await?;
        ensure!(handshake.number == 1);
        establish_reader_order(executor, &id, &stored_key).await?;
        let entries = executor.committed_oplog(owned).await?;
        let receives = starts_named(&entries, RECEIVE);
        let timed = starts_named(&entries, TIMED_RECEIVE);
        ensure!(
            receives.len() == 1 && timed.len() == 1 && receives[0] < timed[0],
            "not two ordered receive Starts: {entries:#?}"
        );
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
        within(GATE_TIMEOUT, "interrupt", executor.interrupt(owned)).await??;
        peer.closed(1).await?;
        settle_stops(worker).await?;
        ensure!(!worker.is_loaded().await);
        peer.assert_counts(1, 0)?;
        drop(first_frame);
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let mut cleanup_errors = Vec::new();
    retire(
        executor,
        worker,
        owned,
        !invocation.is_finished(),
        &id,
        &mut cleanup_errors,
    )
    .await;
    pool::settle_invocation("lock reachability", &mut invocation, &mut cleanup_errors).await;
    if let Err(error) = peer.finish().await {
        cleanup_errors.push(format!("peer shutdown: {error:#}"));
    }
    drop((peer, target, seed));
    drop(quota);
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
    let (untimed, timed) = (untimed[0], timed[0]);
    for entry in entries {
        if let PublicOplogEntry::Start(start) = &entry.entry {
            ensure!(start.parent_start_index.is_none() && start.observational_owner.is_none());
        }
    }
    for start in starts_at(entries, timed) {
        ensure!(matches!(
            start.durable_function_type,
            PublicDurableFunctionType::WriteRemote(_)
        ));
        ensure!(
            format!("{:?}", start.request).contains("300000"),
            "wrong timeout request: {start:?}"
        );
    }
    OplogRules::of(entries)
        .calls(Calls::matching(
            "the untimed and timed receive Starts",
            move |entry, _| entry.oplog_index == untimed || entry.oplog_index == timed,
        ))
        .each_has(Terminals::exactly(terminals))
        .calls(Calls::all().except(untimed).except(timed))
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
    for start in [untimed, timed] {
        assert_receive_terminal(entries, start, terminals)?;
    }
    Ok((untimed, timed))
}

/// A durable or ephemeral `receive_lock_contention` whose untimed receive holds the reader
/// lock and whose timed receive waits for it, with both peer frames withheld, when a monthly
/// quota stop arrives.
struct PendingReaderLock {
    quota: QuotaHarness,
    component: ComponentDto,
    name: ParsedAgentKey,
    key: IdempotencyKey,
    stored_key: InvocationId,
    target: QuotaTarget,
    peer: Peer,
    invocation: JoinHandle<anyhow::Result<AgentResult>>,
    /// The first update of the target's accounting interval.
    target_updates_start: usize,
    target_joined: bool,
    probe_id: Option<AgentId>,
    /// The two frame gates of the first connection, held until the stop closes its socket.
    first_gate: Option<oneshot::Sender<String>>,
    second_gate: Option<oneshot::Sender<String>>,
}

/// The window when both receive Starts are committed and the peer has sent no frame.
struct OpenReceives {
    receive_start: OplogIndex,
    initial: MonthlyCapacity,
    raw: broadcast::Receiver<InterruptKind>,
    account: Arc<AtomicResourceEntry>,
}

async fn pending_reader_lock(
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
        .seed_agent(&component, agent_key!("WebsocketTest", "monthly-ws-seed"))
        .await?;
    stop_when_idle(&seed, "seed idle stop").await?;
    // Settle the seed before the target's accounting interval begins.
    quota.limits.run_batch_for_test().await;
    if resource == Resource::Memory {
        quota.set_policy(quota.policy.clone()).await?.await?;
        quota.limits.run_batch_for_test().await;
    }
    let target_updates_start = quota.registry.applied_updates().len();
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("WebsocketTest", "monthly-ws-timed-receive")
    } else {
        agent_key!("EphemeralWebsocketTest", "monthly-ws-timed-receive")
    };
    let key = IdempotencyKey::fresh();
    let target = quota
        .suspended_target(&seed, &component, &name, durable, &key, LOCK_METHOD)
        .await?;
    let peer = Peer::start().await?;
    let stored_key = quota
        .executor
        .external_invocation_key(&target.id, &key, LOCK_METHOD)
        .await?;
    let invocation = tokio::spawn({
        let executor = quota.executor.clone();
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
                    LOCK_METHOD,
                    data_value!(url, 300_000u64),
                )
                .await
        }
    });
    let mut scenario = PendingReaderLock {
        quota,
        component,
        name,
        key,
        stored_key,
        target,
        peer,
        invocation,
        target_updates_start,
        target_joined: false,
        probe_id: None,
        first_gate: None,
        second_gate: None,
    };

    let result = scenario.run().await;
    let PendingReaderLock {
        quota,
        target,
        mut peer,
        mut invocation,
        target_joined,
        probe_id,
        first_gate,
        second_gate,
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
        result.is_err() && !target_joined && !invocation.is_finished(),
        &target.id,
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
            match tokio::time::timeout(GATE_TIMEOUT, &mut invocation).await {
                Ok(Err(error)) if error.is_cancelled() => {}
                other => cleanup_errors.push(format!("suspended invocation abort: {other:?}")),
            }
        } else {
            pool::settle_invocation("reader-lock stop", &mut invocation, &mut cleanup_errors).await;
        }
    }
    match tokio::time::timeout(
        POOL_TIMEOUT,
        target.worker.websocket_connection_pool().acquire(),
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
    drop((peer, target, seed));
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

impl PendingReaderLock {
    async fn run(&mut self) -> anyhow::Result<()> {
        let OpenReceives {
            receive_start,
            initial,
            raw,
            account,
        } = self.reach_open_receives().await?;
        self.stop_on_quota(raw, receive_start, initial, &account)
            .await?;
        self.check_settled_accounting(receive_start, initial)
            .await?;
        let durable = self.target.durable();
        if !durable {
            self.probe_ephemeral(receive_start).await?;
        }
        tokio::time::sleep(QUIET_WINDOW).await;
        self.peer
            .assert_counts(if durable { 1 } else { 2 }, if durable { 0 } else { 2 })?;
        Ok(())
    }

    /// Runs the guest until the reader order is established and both receive Starts are
    /// committed under the unfinished method, with both peer frames withheld.
    async fn reach_open_receives(&mut self) -> anyhow::Result<OpenReceives> {
        let resource = self.quota.resource;
        let mode = self.target.mode;
        let first = self.peer.handshake().await?;
        self.first_gate = Some(first.send);
        self.second_gate = Some(first.send_second);
        ensure!(first.number == 1);
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let stored_key = &self.stored_key;
        establish_reader_order(executor, &self.target.id, stored_key).await?;
        let receive_starts = spin_until(
            OPEN_CALL_TIMEOUT,
            "committed open receive under unfinished method",
            move || async move {
                let entries = executor.committed_oplog(owned).await?;
                if !entries.starts_of(TIMED_RECEIVE).is_empty() {
                    let start = lock_receive_starts(&entries, 0)?;
                    assert_invocation(&entries, stored_key, 0)?;
                    ensure!(
                        count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL) == (2, 1)
                    );
                    return Ok(Ok(start));
                }
                Ok(Err("no timed receive Start".to_string()))
            },
        )
        .await?;
        let receive_start = receive_starts.1;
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
        self.peer.assert_counts(1, 0)?;
        ensure!(worker.is_loaded().await);
        let pool = worker.websocket_connection_pool();
        {
            let acquire = pool.acquire();
            tokio::pin!(acquire);
            ensure!(
                futures::poll!(acquire).is_pending(),
                "live socket must hold the only WebSocket slot"
            );
        }
        ensure!(!self.invocation.is_finished());
        info!(
            ?resource, ?mode, key = %self.key, id = ?self.target.id, %receive_start, ?initial, handshakes = 1, frames = 0,
            "Two committed open receive Starts with peer frames withheld"
        );
        Ok(OpenReceives {
            receive_start,
            initial,
            raw,
            account,
        })
    }

    /// Exhausts the quota and checks that the stop closed the silent socket, released the pool
    /// slot and left both receive Starts open, with the mode's lifecycle outcome.
    async fn stop_on_quota(
        &mut self,
        mut raw: broadcast::Receiver<InterruptKind>,
        receive_start: OplogIndex,
        initial: MonthlyCapacity,
        account: &AtomicResourceEntry,
    ) -> anyhow::Result<()> {
        let resource = self.quota.resource;
        let mode = self.target.mode;
        let durable = self.target.durable();
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let worker = &self.target.worker;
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
        self.peer.assert_counts(1, 0)?;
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
        // Keep the frame gate held until monthly stop closes the physical socket.
        self.peer.closed(1).await?;
        self.target
            .wait_unloaded("physical window closure")
            .await
            .with_context(|| {
                format!(
                    "physical window closure: invocation_finished={}",
                    self.invocation.is_finished()
                )
            })?;
        self.target.settle_stops().await?;
        if let Some(refresh) = refresh {
            refresh.await?;
        }
        drop(self.first_gate.take());
        drop(self.second_gate.take());
        let pool = worker.websocket_connection_pool();
        let released_slot = within(
            POOL_TIMEOUT,
            "retired socket must release WebSocket slot",
            pool.acquire(),
        )
        .await??;
        drop(released_slot);
        let stopped = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        assert_invocation(&stopped, &self.stored_key, 0)?;
        ensure!(
            lock_receive_starts(&stopped, 0)?.1 == receive_start,
            "interruption must leave the original receive Start open"
        );
        self.peer.assert_counts(1, 0)?;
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
            "Reader-lock stop retained one unfinished method with mode-specific lifecycle outcome"
        );
        Ok(())
    }

    /// The target's closed window is charged at its revision and stops accruing.
    async fn check_settled_accounting(
        &self,
        receive_start: OplogIndex,
        initial: MonthlyCapacity,
    ) -> anyhow::Result<()> {
        let quota = &self.quota;
        let resource = quota.resource;
        let mode = self.target.mode;
        flush_stopped_usage(&quota.limits, &quota.registry, resource).await?;
        let settled = quota.registry.applied_updates();
        check_accounting(
            &settled[self.target_updates_start..],
            resource,
            self.target.durable(),
            initial.policy_revision + u64::from(resource == Resource::Storage),
            initial.period,
        )?;
        info!(
            ?resource,
            ?mode,
            ?settled,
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
            ?resource, ?mode, %receive_start, handshakes = 1, frames = 0,
            "Monthly stop closed silent WebSocket socket and settled usage; receives remain open"
        );
        Ok(())
    }

    /// Restores capacity; the failed ephemeral invocation stays terminal, and an independent
    /// durable Worker proves that the failed connection released the only slot.
    async fn probe_ephemeral(&mut self, receive_start: OplogIndex) -> anyhow::Result<()> {
        let resource = self.quota.resource;
        let mut grant = self.quota.policy.clone();
        grant.available_durable_storage_byte_seconds = u64::MAX;
        grant.available_ephemeral_storage_byte_seconds = u64::MAX;
        self.quota.set_policy(grant).await?.await?;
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
                LOCK_METHOD,
                data_value!(self.peer.url.clone(), 300_000u64),
            ),
        )
        .await?;
        ensure!(
            retry.is_err(),
            "failed ephemeral invocation cannot recover after capacity returns"
        );
        self.peer.assert_counts(1, 0)?;
        let probe_name = agent_key!("WebsocketTest", "monthly-ws-pool-probe");
        let probe_agent_id =
            crate::agent::keyed_agent_id(self.component.environment_id, &probe_name).agent_id;
        self.probe_id = Some(probe_agent_id);
        let probe_key = IdempotencyKey::fresh();
        let probe = executor.invoke_and_await_agent_with_key(
            &self.component,
            &probe_name,
            &probe_key,
            LOCK_METHOD,
            data_value!(self.peer.url.clone(), 300_000u64),
        );
        let peer = &mut self.peer;
        let response = async {
            let second = peer.handshake().await?;
            ensure!(second.number == 2);
            let stored_probe_key = executor
                .external_invocation_key(&probe_agent_id, &probe_key, LOCK_METHOD)
                .await?;
            establish_reader_order(executor, &probe_agent_id, &stored_probe_key).await?;
            second
                .send
                .send("probe-1".to_string())
                .map_err(|_| anyhow::anyhow!("first probe frame gate closed"))?;
            second
                .send_second
                .send("probe-2".to_string())
                .map_err(|_| anyhow::anyhow!("second probe frame gate closed"))?;
            Ok::<_, anyhow::Error>(())
        };
        let (probe, ()) = within(WEBSOCKET_CALL_TIMEOUT, "pool probe", async {
            tokio::try_join!(probe, response)
        })
        .await??;
        let (first, Some(second)) = probe
            .into_typed::<Result<(String, Option<String>), String>>()?
            .map_err(|error| anyhow::anyhow!("independent probe failed: {error}"))?
        else {
            anyhow::bail!("independent probe timed receive returned None");
        };
        let mut payloads = vec![first, second];
        payloads.sort();
        ensure!(payloads == vec!["probe-1".to_string(), "probe-2".to_string()]);
        let failed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(lock_receive_starts(&failed, 0)?.1 == receive_start);
        assert_invocation(&failed, &self.stored_key, 0)?;
        ensure!(count_agent_invocation_pair_since(&failed, OplogIndex::INITIAL) == (2, 1));
        ensure!(failed.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))) == 1);
        ensure!(!self.target.worker.is_loaded().await);
        self.peer.assert_counts(2, 2)?;
        executor
            .wait_for_status(owned, AgentStatus::Failed, GATE_TIMEOUT)
            .await?;
        info!(?resource, %key, %receive_start, handshakes = 2, frames = 2, "Ephemeral failure stayed terminal after capacity restoration; independent Worker reused WebSocket slot");
        Ok(())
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
    let LockSetup {
        quota,
        component,
        seed,
    } = lock_setup(
        last_unique_id,
        deps,
        host_api_tests,
        agent_key!("WebsocketTest", "timeout-lock-seed"),
    )
    .await?;
    let name = agent_key!("WebsocketTest", "timeout-lock-contention");
    let key = IdempotencyKey::fresh();
    let target = keyed_target(&quota, &seed, &component, &name).await?;
    let executor = &quota.executor;
    let worker = &target.worker;
    let owned = &target.owned;
    let id = target.id;
    let mut peer = Peer::start().await?;
    let stored_key = executor
        .external_invocation_key(&id, &key, LOCK_METHOD)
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
                    LOCK_METHOD,
                    data_value!(url, 250u64),
                )
                .await
        }
    });
    let result = async {
        let handshake = peer.handshake().await?;
        ensure!(handshake.number == 1);
        establish_reader_order(executor, &id, &stored_key).await?;
        let mut raw = worker.raw_interrupt_for_test();
        let entries = executor.committed_oplog(owned).await?;
        let untimed = starts_named(&entries, RECEIVE);
        let timed = starts_named(&entries, TIMED_RECEIVE);
        ensure!(
            starts_named(&entries, CONNECT).len() == 1
                && untimed.len() == 1
                && timed.len() == 1
                && untimed[0] < timed[0]
        );
        for start in [untimed[0], timed[0]] {
            assert_receive_terminal(&entries, start, 0)?;
        }
        assert_invocation(&entries, &stored_key, 0)?;
        peer.assert_counts(1, 0)?;
        tokio::time::sleep(PAST_REQUESTED_TIMEOUT).await;
        ensure!(!invocation.is_finished());
        let before_release = executor.committed_oplog(owned).await?;
        for start in [untimed[0], timed[0]] {
            assert_receive_terminal(&before_release, start, 0)?;
        }
        ensure!(raw.try_recv().is_err());
        peer.assert_counts(1, 0)?;
        handshake
            .send
            .send("first".to_string())
            .map_err(|_| anyhow::anyhow!("first frame gate closed"))?;
        let result = within(
            GATE_TIMEOUT,
            "timed frame did not expire after lock acquisition",
            &mut invocation,
        )
        .await??;
        ensure!(
            result?.into_typed::<Result<(String, Option<String>), String>>()?
                == Ok(("first".to_string(), None))
        );
        ensure!(raw.try_recv().is_err());
        let complete = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        for start in [untimed[0], timed[0]] {
            assert_receive_terminal(&complete, start, 1)?;
        }
        assert_invocation(&complete, &stored_key, 1)?;
        assert_settled_history(&complete)?;
        ensure!(count_agent_invocation_pair_since(&complete, OplogIndex::INITIAL) == (2, 2));
        peer.assert_counts(1, 1)?;
        // A withheld second frame cannot account for the timed None result.
        stop_when_idle(worker, "idle retirement after guest timeout").await?;
        peer.closed(1).await?;
        settle_stops(worker).await?;
        ensure!(!worker.is_loaded().await);
        quota
            .limits
            .initialize_account(quota.context.account_id)
            .await?;
        let slot = within(
            POOL_TIMEOUT,
            "free WebSocket pool slot",
            worker.websocket_connection_pool().acquire(),
        )
        .await??;
        drop(slot);
        drop(handshake.send_second);
        info!(%key, untimed = %untimed[0], timed = %timed[0], "Two receives stayed open beyond requested timeout; one frame then produced a string and timed None");
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let mut cleanup_errors = Vec::new();
    retire(
        executor,
        worker,
        owned,
        result.is_err() && !invocation.is_finished(),
        &id,
        &mut cleanup_errors,
    )
    .await;
    if !invocation.is_finished() {
        pool::settle_invocation("timeout-after-lock", &mut invocation, &mut cleanup_errors).await;
    }
    if let Err(error) = peer.finish().await {
        cleanup_errors.push(format!("peer shutdown: {error:#}"));
    }
    drop((peer, target, seed));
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

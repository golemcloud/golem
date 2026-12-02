use super::*;
use golem_worker_executor::worker::{CreateIntent, NewOwner};
use test_r::test;

macro_rules! timed_case {
    ($name:ident, Storage, $mode:ident) => {
        timed_case!(#[ignore = "requires the privileged managed XFS test runner"] $name, Storage, $mode);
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
            pending_timed_receive(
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

timed_case!(
    durable_websocket_timed_receive_memory_quota,
    Memory,
    Durable
);
timed_case!(
    ephemeral_websocket_timed_receive_memory_quota,
    Memory,
    Ephemeral
);
timed_case!(
    durable_websocket_timed_receive_compute_quota_prepaid,
    Compute,
    Durable
);
timed_case!(
    ephemeral_websocket_timed_receive_compute_quota_prepaid,
    Compute,
    Ephemeral
);
#[cfg(target_os = "linux")]
mod storage {
    use super::*;
    use test_r::test;

    timed_case!(
        durable_websocket_timed_receive_managed_xfs_storage_quota,
        Storage,
        Durable
    );
    timed_case!(
        ephemeral_websocket_timed_receive_managed_xfs_storage_quota,
        Storage,
        Ephemeral
    );
}

const TIMED_RECEIVE: &str = "golem:websocket/client::receive-with-timeout";
const TIMED_METHOD: &str = "receive_with_timeout_test";

/// How long the test waits for the committed timed receive Start before the guest's
/// one-second receive timeout returns.
const TIMED_START_TIMEOUT: Duration = Duration::from_secs(5);

fn timed_receive_start(
    entries: &[PublicOplogEntryWithIndex],
    terminals: usize,
) -> anyhow::Result<OplogIndex> {
    let starts = starts_named(entries, TIMED_RECEIVE);
    ensure!(
        starts_named(entries, RECEIVE).is_empty(),
        "untimed receive Start in timed call"
    );
    let connects = starts_named(entries, CONNECT);
    ensure!(starts.len() == 1, "one receive Start: {entries:#?}");
    ensure!(
        connects.len() == 1 && connects[0] < starts[0],
        "one prior connect Start"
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
                    let request = start
                        .request
                        .as_ref()
                        .context("timed receive request missing")?;
                    ensure!(
                        format!("{request:?}").contains("300000"),
                        "wrong timed receive duration: {request:?}"
                    );
                }
                ensure!(
                    entries.call(entry.oplog_index).terminal_count()
                        == if entry.oplog_index == starts[0] {
                            terminals
                        } else {
                            1
                        }
                );
            }
            PublicOplogEntry::Cancelled(_)
            | PublicOplogEntry::CompletionDiscarded(_)
            | PublicOplogEntry::Revert(_) => {
                anyhow::bail!("no invented terminal or revert: {entry:?}")
            }
            _ => {}
        }
    }
    assert_receive_terminal(entries, starts[0], terminals)?;
    Ok(starts[0])
}

/// A durable or ephemeral `receive_with_timeout_test` whose timed receive is open, with no peer
/// frame and a long requested timeout, when a monthly quota stop arrives.
struct PendingTimedReceive {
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
    /// The frame gate of the first connection, held until the stop closes its socket.
    first_gate: Option<oneshot::Sender<String>>,
}

/// The window when the timed receive Start is committed and the peer has sent no frame.
struct OpenTimedReceive {
    receive_start: OplogIndex,
    initial: MonthlyCapacity,
    raw: broadcast::Receiver<InterruptKind>,
    account: Arc<AtomicResourceEntry>,
}

async fn pending_timed_receive(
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
    stop_when_idle(&seed, "seed idle teardown").await?;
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
        .suspended_target(&seed, &component, &name, durable, &key, TIMED_METHOD)
        .await?;
    let peer = Peer::start().await?;
    let stored_key = quota
        .executor
        .external_invocation_key(&target.id, &key, TIMED_METHOD)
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
                    TIMED_METHOD,
                    data_value!(url, 300_000u64),
                )
                .await
        }
    });
    let mut scenario = PendingTimedReceive {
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
    };

    let result = scenario.run().await;
    let PendingTimedReceive {
        quota,
        target,
        mut peer,
        mut invocation,
        target_joined,
        probe_id,
        first_gate,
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
        pool::settle_invocation("timed receive", &mut invocation, &mut cleanup_errors).await;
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

impl PendingTimedReceive {
    async fn run(&mut self) -> anyhow::Result<()> {
        let OpenTimedReceive {
            receive_start,
            initial,
            raw,
            account,
        } = self.reach_open_timed_receive().await?;
        self.stop_on_quota(raw, receive_start, initial, &account)
            .await?;
        self.check_settled_accounting(receive_start, initial)
            .await?;

        let mut grant = self.quota.policy.clone();
        grant.available_durable_storage_byte_seconds = u64::MAX;
        grant.available_ephemeral_storage_byte_seconds = u64::MAX;
        self.quota.set_policy(grant).await?.await?;
        if self.target.durable() {
            self.recover_durable(receive_start).await?;
        } else {
            self.probe_ephemeral(receive_start).await?;
        }
        // Keep accepting to detect unintended reconnects after the asserted work has completed.
        tokio::time::sleep(QUIET_WINDOW).await;
        self.peer.assert_counts(2, 1)?;
        Ok(())
    }

    /// Runs the guest until the peer completed the handshake and the timed receive Start is
    /// committed under the unfinished method, with no peer frame.
    async fn reach_open_timed_receive(&mut self) -> anyhow::Result<OpenTimedReceive> {
        let resource = self.quota.resource;
        let mode = self.target.mode;
        let first = self.peer.handshake().await?;
        self.first_gate = Some(first.send);
        ensure!(first.number == 1);
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let stored_key = &self.stored_key;
        let receive_start = spin_until(
            OPEN_CALL_TIMEOUT,
            "committed open receive under unfinished method",
            move || async move {
                let entries = executor.committed_oplog(owned).await?;
                if !entries.starts_of(TIMED_RECEIVE).is_empty() {
                    let start = timed_receive_start(&entries, 0)?;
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
            "Peer completed handshake; timed receive Start committed; no peer frame"
        );
        Ok(OpenTimedReceive {
            receive_start,
            initial,
            raw,
            account,
        })
    }

    /// Exhausts the quota and checks that the stop closed the silent socket, released the pool
    /// slot and left the timed receive Start open, with the mode's lifecycle outcome.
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
        drop(self.first_gate.take());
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
            self::timed_receive_start(&stopped, 0)? == receive_start,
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
            "WebSocket stop retained one unfinished method with mode-specific lifecycle outcome"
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
            "Monthly stop closed silent WebSocket socket and settled usage; receive remains open"
        );
        Ok(())
    }

    /// Resumes the durable target: the original timed receive is repaired under the same
    /// Start, and the completed history replays offline.
    async fn recover_durable(&mut self, receive_start: OplogIndex) -> anyhow::Result<()> {
        let resource = self.quota.resource;
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let key = &self.key;
        executor.resume(owned, false).await?;
        let second = self.peer.handshake().await?;
        ensure!(second.number == 2);
        let repairing = executor.committed_oplog(owned).await?;
        ensure!(self::timed_receive_start(&repairing, 0)? == receive_start);
        assert_invocation(&repairing, &self.stored_key, 0)?;
        self.peer.assert_counts(2, 0)?;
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
        let resumed = resumed?;
        ensure!(resumed.into_typed::<Option<String>>()? == Some("recovered".to_string()));
        let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(self::timed_receive_start(&recovered, 1)? == receive_start);
        assert_settled_history(&recovered)?;
        assert_invocation(&recovered, &self.stored_key, 1)?;
        ensure!(count_agent_invocation_pair_since(&recovered, OplogIndex::INITIAL) == (2, 2));
        let cached = executor
            .invoke_and_await_agent_with_key(
                &self.component,
                &self.name,
                key,
                TIMED_METHOD,
                data_value!(self.peer.url.clone(), 300_000u64),
            )
            .await?;
        ensure!(cached.into_typed::<Option<String>>()? == Some("recovered".to_string()));
        self.peer.assert_counts(2, 1)?;
        info!(?resource, %key, %receive_start, handshakes = 2, frames = 1,
            "Original receive repaired under same Start; one method Finished; reconstructed socket observed");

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
        self.peer.assert_counts(2, 1)?;
        let replayed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(self::timed_receive_start(&replayed, 1)? == receive_start);
        ensure!(count_agent_invocation_pair_since(&replayed, OplogIndex::INITIAL) == (3, 3));
        assert_settled_history(&replayed)?;
        assert_invocation(&replayed, &self.stored_key, 1)?;
        assert_invocation(&replayed, &stored_noop_key, 1)?;
        Ok(())
    }

    /// The failed ephemeral invocation stays terminal after capacity returns, and an
    /// independent durable Worker proves that the failed connection released the only slot.
    async fn probe_ephemeral(&mut self, receive_start: OplogIndex) -> anyhow::Result<()> {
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
                TIMED_METHOD,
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
        self.probe_id =
            Some(crate::agent::keyed_agent_id(self.component.environment_id, &probe_name).agent_id);
        let probe_key = IdempotencyKey::fresh();
        let probe = executor.invoke_and_await_agent_with_key(
            &self.component,
            &probe_name,
            &probe_key,
            TIMED_METHOD,
            data_value!(self.peer.url.clone(), 300_000u64),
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
        ensure!(probe.into_typed::<Option<String>>()? == Some("probe".to_string()));
        let failed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(self::timed_receive_start(&failed, 0)? == receive_start);
        assert_invocation(&failed, &self.stored_key, 0)?;
        ensure!(count_agent_invocation_pair_since(&failed, OplogIndex::INITIAL) == (2, 1));
        ensure!(failed.count_of(|entry| matches!(entry, PublicOplogEntry::Error(_))) == 1);
        ensure!(!self.target.worker.is_loaded().await);
        self.peer.assert_counts(2, 1)?;
        executor
            .wait_for_status(owned, AgentStatus::Failed, GATE_TIMEOUT)
            .await?;
        info!(?resource, %key, %receive_start, handshakes = 2, frames = 1, "Ephemeral failure stayed terminal after capacity restoration; independent Worker reused WebSocket slot");
        Ok(())
    }
}

#[test]
#[timeout("2m")]
async fn durable_websocket_timed_receive_timeout_before_quota_stop(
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
    let seed = quota
        .seed_agent(
            &component,
            agent_key!("WebsocketTest", "monthly-ws-timeout-seed"),
        )
        .await?;
    stop_when_idle(&seed, "seed idle teardown").await?;
    quota.limits.run_batch_for_test().await;
    let name = agent_key!("WebsocketTest", "monthly-ws-timeout-first");
    let key = IdempotencyKey::fresh();
    let id = crate::agent::keyed_agent_id(component.environment_id, &name).agent_id;
    let owned = OwnedAgentId::new(quota.context.default_environment_id, &id);
    let target = quota
        .suspended_target_with(
            &seed,
            owned,
            AgentMode::Durable,
            CreateIntent::Create {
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
    let mut peer = Peer::start().await?;
    let stored_key = executor
        .external_invocation_key(&id, &key, TIMED_METHOD)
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
                    TIMED_METHOD,
                    data_value!(url, 1000u64),
                )
                .await
        }
    });
    let mut joined = false;
    let mut first_gate = None;
    let result = async {
        let held = peer.handshake().await?;
        first_gate = Some(held.send);
        ensure!(held.number == 1);
        let stored_key = &stored_key;
        let start = spin_until(
            TIMED_START_TIMEOUT,
            "committed timed Start before timeout",
            move || async move {
                let entries = executor.committed_oplog(owned).await?;
                let starts = starts_named(&entries, TIMED_RECEIVE);
                if starts.len() == 1 {
                    ensure!(starts_named(&entries, CONNECT).len() == 1);
                    ensure!(starts_named(&entries, RECEIVE).is_empty());
                    assert_receive_terminal(&entries, starts[0], 0)?;
                    assert_invocation(&entries, stored_key, 0)?;
                    return Ok(Ok(starts[0]));
                }
                Ok(Err(format!("{} timed receive Starts", starts.len())))
            },
        )
        .await?;
        let mut raw = worker.raw_interrupt_for_test();
        peer.assert_counts(1, 0)?;
        ensure!(!invocation.is_finished());
        let returned = within(
            GATE_TIMEOUT,
            "guest timeout did not return",
            &mut invocation,
        )
        .await??;
        joined = true;
        ensure!(returned?.into_typed::<Option<String>>()?.is_none());
        ensure!(raw.try_recv().is_err(), "timeout must precede monthly stop");
        peer.assert_counts(1, 0)?;
        let complete = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        let starts = starts_named(&complete, TIMED_RECEIVE);
        ensure!(starts == vec![start]);
        assert_receive_terminal(&complete, start, 1)?;
        assert_settled_history(&complete)?;
        assert_invocation(&complete, stored_key, 1)?;
        ensure!(count_agent_invocation_pair_since(&complete, OplogIndex::INITIAL) == (2, 2));
        stop_when_idle(worker, "idle unload after completed timeout").await?;
        peer.closed(1).await?;
        settle_stops(worker).await?;
        ensure!(!worker.is_loaded().await);
        quota
            .limits
            .initialize_account(quota.context.account_id)
            .await?;
        let free = within(POOL_TIMEOUT, "free WebSocket pool slot", pool.acquire()).await??;
        drop(free);
        quota.exhaust().await?.await?;
        let cached = executor
            .invoke_and_await_agent_with_key(
                &component,
                &name,
                &key,
                TIMED_METHOD,
                data_value!(peer.url.clone(), 1000u64),
            )
            .await?;
        ensure!(cached.into_typed::<Option<String>>()?.is_none());
        let after = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(starts_named(&after, TIMED_RECEIVE) == vec![start]);
        assert_invocation(&after, stored_key, 1)?;
        assert_receive_terminal(&after, start, 1)?;
        ensure!(raw.try_recv().is_err());
        peer.assert_counts(1, 0)?;
        drop(first_gate.take());
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let mut cleanup_errors = Vec::new();
    retire(
        executor,
        worker,
        owned,
        !joined && !invocation.is_finished(),
        &id,
        &mut cleanup_errors,
    )
    .await;
    if !joined {
        pool::settle_invocation("timeout-first", &mut invocation, &mut cleanup_errors).await;
    }
    match tokio::time::timeout(POOL_TIMEOUT, pool.acquire()).await {
        Ok(Ok(permit)) => drop(permit),
        other => cleanup_errors.push(format!("WebSocket pool permit: {other:?}")),
    }
    if let Err(error) = peer.finish().await {
        cleanup_errors.push(format!("peer shutdown: {error:#}"));
    }
    drop(first_gate);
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

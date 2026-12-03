mod completion;
mod handshake;
mod peer;
mod pool;
mod reader_lock;
mod reconnect_handshake;
mod reconnect_pool;
mod timed_receive;

use super::*;
use anyhow::{Context as _, ensure};
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::public_oplog_entry::StartParams;
use golem_common::model::oplog::{
    OplogEntry, OplogErrorKind, PublicDurableFunctionType, PublicOplogEntryWithIndex,
};
use golem_common::model::{InterruptKind, InvocationId};
use golem_test_framework::dsl::{AgentResult, GATE_TIMEOUT, spin_until, within};
use golem_test_framework::oplog::{Calls, Count, OplogRules, OplogShape, OplogView, Terminals};
use golem_worker_executor::services::HasWebSocketConnectionPool;
use golem_worker_executor::services::resource_limits::{AtomicResourceEntry, MonthlyCapacity};
use golem_worker_executor::worker::Worker;
use golem_worker_executor::workerctx::default::Context as WorkerContext;
use std::fmt::Display;
use test_r::test;
use tokio::sync::{broadcast, oneshot};

use crate::api::interruption::support::{
    ACCRUAL_SETTLE, OPEN_CALL_TIMEOUT, POOL_TIMEOUT, QUIET_WINDOW, QuotaHarness, QuotaSetup,
    QuotaTarget, Resource, check_accounting, ensure_closed_window_stops_accruing,
    ensure_ephemeral_stop_error, settle_stops, stop_when_idle, wait_unloaded,
};
use peer::{Handshake, Peer};

macro_rules! pending_case {
    ($name:ident, Storage, $mode:ident) => {
        pending_case!(#[ignore = "requires the privileged managed XFS test runner"] $name, Storage, $mode);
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
            pending_receive(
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

pending_case!(durable_websocket_receive_memory_quota, Memory, Durable);
pending_case!(ephemeral_websocket_receive_memory_quota, Memory, Ephemeral);
pending_case!(
    durable_websocket_receive_compute_quota_prepaid,
    Compute,
    Durable
);
pending_case!(
    ephemeral_websocket_receive_compute_quota_prepaid,
    Compute,
    Ephemeral
);
#[cfg(target_os = "linux")]
mod storage {
    use super::*;
    use test_r::test;

    pending_case!(
        durable_websocket_receive_managed_xfs_storage_quota,
        Storage,
        Durable
    );
    pending_case!(
        ephemeral_websocket_receive_managed_xfs_storage_quota,
        Storage,
        Ephemeral
    );
}

const RECEIVE: &str = "golem:websocket/client::receive";
const CONNECT: &str = "golem:websocket/client::connect";
const METHOD: &str = "connect_and_receive_first";

/// How long a test waits for a peer handshake, or for a method of the WebSocket agent to
/// finish once the peer has what the method needs.
const WEBSOCKET_CALL_TIMEOUT: Duration = Duration::from_secs(15);

fn receive_start(
    entries: &[PublicOplogEntryWithIndex],
    terminals: usize,
) -> anyhow::Result<OplogIndex> {
    let starts = starts_named(entries, RECEIVE);
    let connects = starts_named(entries, CONNECT);
    ensure!(starts.len() == 1, "one receive Start: {entries:#?}");
    ensure!(
        connects.len() == 1 && connects[0] < starts[0],
        "one prior connect Start"
    );
    let receive = starts[0];
    for start in starts_at(entries, receive) {
        ensure!(start.parent_start_index.is_none() && start.observational_owner.is_none());
        ensure!(matches!(
            start.durable_function_type,
            PublicDurableFunctionType::WriteRemote(_)
        ));
        ensure!(start.request.is_some());
    }
    OplogRules::of(entries)
        .calls(Calls::matching("the receive Start", move |entry, _| {
            entry.oplog_index == receive
        }))
        .each_has(Terminals::exactly(terminals))
        .calls(Calls::all().except(receive))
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
    assert_receive_terminal(entries, receive, terminals)?;
    Ok(receive)
}

fn starts_at(
    entries: &[PublicOplogEntryWithIndex],
    index: OplogIndex,
) -> impl Iterator<Item = &StartParams> {
    entries
        .iter()
        .filter(move |entry| entry.oplog_index == index)
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) => Some(start),
            _ => None,
        })
}

/// A durable or ephemeral `connect_and_receive_first` whose untimed receive is open, with no
/// peer frame, when a monthly quota stop arrives.
struct PendingReceive {
    quota: QuotaHarness,
    component: ComponentDto,
    name: ParsedAgentKey,
    key: IdempotencyKey,
    stored_key: InvocationId,
    target: QuotaTarget,
    peer: Peer,
    invocation: JoinHandle<anyhow::Result<AgentResult>>,
}

/// The window when the receive Start is committed and the peer has sent no frame.
struct OpenReceive {
    first: Handshake,
    receive_start: OplogIndex,
    initial: MonthlyCapacity,
    raw: broadcast::Receiver<InterruptKind>,
    account: Arc<AtomicResourceEntry>,
}

async fn pending_receive(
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
    // Refunds the seed Store before the target borrows the full account budget.
    let seed = quota
        .idle_seed(&component, agent_key!("WebsocketTest", "monthly-ws-seed"))
        .await?;
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("WebsocketTest", "monthly-ws-receive")
    } else {
        agent_key!("EphemeralWebsocketTest", "monthly-ws-receive")
    };
    let key = IdempotencyKey::fresh();
    let target = quota
        .suspended_target(&seed, &component, &name, durable, &key, METHOD)
        .await?;
    let stored_key = quota
        .executor
        .external_invocation_key(&target.id, &key, METHOD)
        .await?;
    let peer = Peer::start().await?;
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
    let mut scenario = PendingReceive {
        quota,
        component,
        name,
        key,
        stored_key,
        target,
        peer,
        invocation,
    };

    let result = scenario.run().await;
    let PendingReceive {
        quota,
        target,
        mut peer,
        mut invocation,
        ..
    } = scenario;
    let cleanup = peer.finish().await;
    if result.is_err() {
        target.abandon(&quota.executor, &mut invocation).await;
        invocation.abort();
    }
    drop((peer, target, seed));
    drop(quota);
    result.and(cleanup)
}

impl PendingReceive {
    async fn run(&mut self) -> anyhow::Result<()> {
        let OpenReceive {
            first,
            receive_start,
            initial,
            raw,
            account,
        } = self.reach_open_receive().await?;
        let Handshake {
            send: frame,
            send_second: _second_frame,
            ..
        } = first;
        self.stop_on_quota(frame, raw, receive_start, initial, &account)
            .await?;
        self.check_settled_accounting(receive_start, initial)
            .await?;

        let mut grant = self.quota.policy.clone();
        grant.available_durable_storage_byte_seconds = u64::MAX;
        grant.available_ephemeral_storage_byte_seconds = u64::MAX;
        self.quota.set_policy(grant).await?.await?;
        let durable = self.target.durable();
        if durable {
            self.recover_durable(receive_start).await?;
        } else {
            self.probe_ephemeral(receive_start).await?;
        }
        // Keep accepting to detect unintended reconnects after the asserted work has completed.
        tokio::time::sleep(QUIET_WINDOW).await;
        self.peer
            .assert_counts(if durable { 3 } else { 2 }, if durable { 2 } else { 1 })?;
        Ok(())
    }

    /// Runs the guest until the peer completed the handshake and the untimed receive Start is
    /// committed under the unfinished method, with no peer frame.
    async fn reach_open_receive(&mut self) -> anyhow::Result<OpenReceive> {
        let resource = self.quota.resource;
        let mode = self.target.mode;
        let first = self.peer.handshake().await?;
        ensure!(first.number == 1);
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let stored_key = &self.stored_key;
        let receive_start = spin_until(
            OPEN_CALL_TIMEOUT,
            "committed open receive under unfinished method",
            move || async move {
                let entries = executor.committed_oplog(owned).await?;
                if !entries.starts_of(RECEIVE).is_empty() {
                    let start = receive_start(&entries, 0)?;
                    assert_invocation(&entries, stored_key, 0)?;
                    ensure!(
                        count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL) == (2, 1)
                    );
                    return Ok(Ok(start));
                }
                Ok(Err("no receive Start".to_string()))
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
            "Peer completed handshake; committed open untimed receive; unfinished method; no peer frame"
        );
        Ok(OpenReceive {
            first,
            receive_start,
            initial,
            raw,
            account,
        })
    }

    /// Exhausts the quota and checks that the stop closed the silent socket, released the pool
    /// slot and left the receive Start open, with the mode's lifecycle outcome.
    async fn stop_on_quota(
        &mut self,
        frame: oneshot::Sender<String>,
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
        drop(frame);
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
            self::receive_start(&stopped, 0)? == receive_start,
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
            ensure!(
                within(
                    GATE_TIMEOUT,
                    "ephemeral invocation failure",
                    &mut self.invocation
                )
                .await??
                .is_err()
            );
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

    /// The closed window is charged at its revision and stops accruing.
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
            &settled,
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

    /// Resumes the durable target: the original receive is repaired under the same Start, the
    /// completed history replays offline, and only a fresh receive reconnects.
    async fn recover_durable(&mut self, receive_start: OplogIndex) -> anyhow::Result<()> {
        let resource = self.quota.resource;
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let id = &self.target.id;
        let key = &self.key;
        executor.resume(owned, false).await?;
        let second = self.peer.handshake().await?;
        ensure!(second.number == 2);
        let repairing = executor.committed_oplog(owned).await?;
        ensure!(self::receive_start(&repairing, 0)? == receive_start);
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
        .await???;
        ensure!(resumed.into_typed::<String>()? == "recovered");
        let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(self::receive_start(&recovered, 1)? == receive_start);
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
        ensure!(self::receive_start(&replayed, 1)? == receive_start);
        ensure!(count_agent_invocation_pair_since(&replayed, OplogIndex::INITIAL) == (3, 3));
        assert_settled_history(&replayed)?;
        assert_invocation(&replayed, &self.stored_key, 1)?;
        assert_invocation(&replayed, &stored_noop_key, 1)?;

        // Only a fresh receive may reconnect the reconstructed, persisted handle.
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
                .send("fresh".to_string())
                .map_err(|_| anyhow::anyhow!("fresh frame gate closed"))?;
            Ok::<_, anyhow::Error>(())
        };
        let (fresh, ()) = within(WEBSOCKET_CALL_TIMEOUT, "fresh receive", async {
            tokio::try_join!(fresh, response)
        })
        .await??;
        ensure!(fresh.into_typed::<String>()? == "fresh");
        self.peer.assert_counts(3, 2)?;
        let history = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(count_agent_invocation_pair_since(&history, OplogIndex::INITIAL) == (4, 4));
        let receives = starts_named(&history, RECEIVE);
        ensure!(receives.len() == 2 && receives[0] == receive_start);
        ensure!(starts_named(&history, CONNECT) == starts_named(&recovered, CONNECT));
        for start in receives {
            assert_receive_terminal(&history, start, 1)?;
        }
        assert_settled_history(&history)?;
        assert_invocation(&history, &self.stored_key, 1)?;
        assert_invocation(&history, &stored_noop_key, 1)?;
        assert_invocation(&history, &stored_fresh_key, 1)?;
        info!(?resource, %key, %receive_start, handshakes = 3, frames = 2, "Completed WebSocket history stayed offline; distinct fresh receive completed");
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
                METHOD,
                data_value!(self.peer.url.clone()),
            ),
        )
        .await?;
        ensure!(
            retry.is_err(),
            "failed ephemeral invocation cannot recover after capacity returns"
        );
        self.peer.assert_counts(1, 0)?;
        let probe_name = agent_key!("WebsocketTest", "monthly-ws-pool-probe");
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
        ensure!(self::receive_start(&failed, 0)? == receive_start);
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

fn starts_named(entries: &[PublicOplogEntryWithIndex], name: &str) -> Vec<OplogIndex> {
    entries
        .starts_of(name)
        .into_iter()
        .map(|entry| entry.oplog_index)
        .collect()
}

fn assert_receive_terminal(
    entries: &[PublicOplogEntryWithIndex],
    start: OplogIndex,
    count: usize,
) -> anyhow::Result<()> {
    let call = entries.call(start);
    ensure!(call.terminal_count() == count);
    ensure!(call.deliveries.len() == count);
    if count == 1 {
        let end = call
            .ends
            .first()
            .context("receive needs End, not Cancelled")?;
        ensure!(start < end.oplog_index && end.oplog_index < call.deliveries[0].oplog_index);
    }
    Ok(())
}

fn assert_settled_history(entries: &[PublicOplogEntryWithIndex]) -> anyhow::Result<()> {
    OplogShape::of(entries)
        .no_background_work()
        .forbid(
            "a failed invocation, cancellation, error hint, discard or revert",
            |entry| {
                matches!(
                    entry,
                    PublicOplogEntry::AgentInvocationFailed(_)
                        | PublicOplogEntry::Cancelled(_)
                        | PublicOplogEntry::Error(_)
                        | PublicOplogEntry::CompletionDiscarded(_)
                        | PublicOplogEntry::Revert(_)
                )
            },
        )
        .ensure_settled()
}

/// Evicts the idle `target`, waits until the peer sees socket `closed` close when it is
/// given, and joins the target's stops. Then replays the completed history with a `noop`
/// invocation that performs no network work, and returns the stored key of that invocation.
async fn recover_after_idle_eviction(
    executor: &TestWorkerExecutor,
    target: &QuotaTarget,
    peer: &mut Peer,
    closed: Option<usize>,
    what: &str,
    component: &ComponentDto,
    name: &ParsedAgentKey,
) -> anyhow::Result<InvocationId> {
    stop_when_idle(&target.worker, what).await?;
    if let Some(closed) = closed {
        peer.closed(closed).await?;
    }
    wait_unloaded(&target.worker, "idle target unload").await?;
    settle_stops(&target.worker).await?;

    // Reconstruct completed history with an invocation that performs no network work.
    let noop_key = IdempotencyKey::fresh();
    let stored_noop_key = executor
        .external_invocation_key(&target.id, &noop_key, "noop")
        .await?;
    let noop = within(
        WEBSOCKET_CALL_TIMEOUT,
        "noop replay of completed history",
        executor.invoke_and_await_agent_with_key(component, name, &noop_key, "noop", data_value!()),
    )
    .await??;
    ensure!(noop.into_typed::<String>()? == "ok");
    Ok(stored_noop_key)
}

/// Retires `worker` after a scenario: stops it when idle, interrupts it when it is still
/// loaded or `pending` names an unfinished invocation, and joins its stops and retained
/// cleanup. Each failure is added to `errors` under `label`.
async fn retire(
    executor: &TestWorkerExecutor,
    worker: &Worker<WorkerContext>,
    owned: &OwnedAgentId,
    pending: bool,
    label: impl Display,
    errors: &mut Vec<String>,
) {
    let idle = match tokio::time::timeout(GATE_TIMEOUT, worker.stop_if_idle()).await {
        Ok(idle) => idle,
        Err(error) => {
            errors.push(format!("{label} idle stop: {error:#}"));
            false
        }
    };
    // Stopping is not "loaded"; always join its stop and retained cleanup.
    if !idle && (worker.is_loaded().await || pending) {
        match tokio::time::timeout(GATE_TIMEOUT, executor.interrupt(owned)).await {
            Ok(Ok(())) => {}
            other => errors.push(format!("{label} interrupt: {other:?}")),
        }
    }
    match tokio::time::timeout(GATE_TIMEOUT, worker.join_accepted_stops_for_test()).await {
        Ok(Ok(())) => {}
        other => errors.push(format!("{label} stop join: {other:?}")),
    }
    match tokio::time::timeout(GATE_TIMEOUT, worker.retained_cleanup_for_test()).await {
        Ok(Ok(())) => {}
        other => errors.push(format!("{label} retained cleanup: {other:?}")),
    }
    if worker.is_loaded().await {
        errors.push(format!("{label} still holds a Store"));
    }
}

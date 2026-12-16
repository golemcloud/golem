mod completion;

use super::*;
use anyhow::{Context as _, ensure};
use golem_common::model::InterruptKind;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::public_oplog_entry::StartParams;
use golem_common::model::oplog::{
    OplogEntry, PublicDurableFunctionType, PublicOplogEntryWithIndex,
};
use golem_test_framework::dsl::{AgentResult, GATE_TIMEOUT, spin_until, within};
use golem_test_framework::oplog::{Calls, Count, OplogRules, OplogView, Terminals};
use golem_worker_executor::services::resource_limits::{AtomicResourceEntry, MonthlyCapacity};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use test_r::test;
use tokio::net::UdpSocket;
use tokio::sync::broadcast;

use crate::api::interruption::support::{
    ACCRUAL_SETTLE, QuotaHarness, QuotaSetup, QuotaTarget, Resource, STORAGE_MONITOR_TIMEOUT,
    UsageFlushes, check_accounting, ensure_closed_window_stops_accruing,
    ensure_ephemeral_stop_error, ensure_stored_prefix, settle_stops, stop_when_idle, wait_unloaded,
};

const METHOD: &str = "udp_receive_wait_p3";
const RECEIVE: &str = "sockets::types::udp-socket::receive";
/// How often the recovery sender repeats its datagram until the retained invocation returns.
const RESEND_INTERVAL: Duration = Duration::from_millis(20);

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

pending_case!(durable_p3_udp_receive_memory_quota, Memory, Durable);
pending_case!(ephemeral_p3_udp_receive_memory_quota, Memory, Ephemeral);
pending_case!(
    durable_p3_udp_receive_compute_quota_prepaid,
    Compute,
    Durable
);
pending_case!(
    ephemeral_p3_udp_receive_compute_quota_prepaid,
    Compute,
    Ephemeral
);
#[cfg(target_os = "linux")]
mod storage {
    use super::*;
    use test_r::test;

    pending_case!(
        durable_p3_udp_receive_managed_xfs_storage_quota,
        Storage,
        Durable
    );
    pending_case!(
        ephemeral_p3_udp_receive_managed_xfs_storage_quota,
        Storage,
        Ephemeral
    );
}

async fn ready_address(peer: &UdpSocket) -> anyhow::Result<SocketAddr> {
    let mut bytes = [0; 32];
    let (count, source) = within(
        GATE_TIMEOUT,
        "readiness datagram",
        peer.recv_from(&mut bytes),
    )
    .await??;
    ensure!(&bytes[..count] == b"ready");
    Ok(source)
}

async fn admitted_receive(
    executor: &TestWorkerExecutor,
    id: &AgentId,
) -> anyhow::Result<OplogIndex> {
    let owned = &OwnedAgentId::new(executor.context.default_environment_id, id);
    spin_until(
        GATE_TIMEOUT,
        "committed UDP receive Start",
        move || async move {
            let entries = executor.committed_oplog(owned).await?;
            Ok(receive_start(&entries, 0).map_err(|error| error.to_string()))
        },
    )
    .await
}

fn receive_start(
    entries: &[PublicOplogEntryWithIndex],
    terminals: usize,
) -> anyhow::Result<OplogIndex> {
    let starts: Vec<_> = entries
        .starts_of(RECEIVE)
        .into_iter()
        .map(|entry| entry.oplog_index)
        .collect();
    ensure!(starts.len() == 1, "one receive Start: {entries:#?}");
    let receive = starts[0];
    for entry in entries {
        if let PublicOplogEntry::Start(start) = &entry.entry {
            ensure!(start.parent_start_index.is_none() && start.observational_owner.is_none());
        }
    }
    for start in starts_at(entries, receive) {
        ensure!(matches!(
            start.durable_function_type,
            PublicDurableFunctionType::ReadRemote(_)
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
    let delivered = entries.call(receive).deliveries.len();
    ensure!(delivered == terminals, "receive delivery: {entries:#?}");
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

/// A P3 UDP receive that is open, with no response datagram, while a monthly quota stop
/// arrives.
struct PendingReceive {
    quota: QuotaHarness,
    component: ComponentDto,
    name: ParsedAgentKey,
    key: IdempotencyKey,
    stored_key: InvocationId,
    target: QuotaTarget,
    flushes: UsageFlushes,
    peer: UdpSocket,
    address: SocketAddr,
    port: u16,
    ready_port: u16,
    invocation: JoinHandle<anyhow::Result<AgentResult>>,
    /// The native receive address that the failure cleanup releases with a datagram.
    failure_address: Option<SocketAddr>,
}

/// The state when the receive Start is committed and the peer has sent no response datagram.
struct OpenReceive {
    start: OplogIndex,
    initial: MonthlyCapacity,
    prefix: BTreeMap<OplogIndex, OplogEntry>,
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
    let mut policy = resource.policy();
    policy.available_durable_storage_byte_seconds = 1;
    policy.available_ephemeral_storage_byte_seconds = 1;
    let quota = QuotaSetup::managed(resource)
        .policy(policy)
        .configure(|config| config.agent_sockets.enabled = true)
        .start(deps, last_unique_id)
        .await?;
    let component = quota.store(host_api_tests).await?;
    let seed = quota
        .idle_seed(&component, agent_key!("Networking", "p3-udp-receive-seed"))
        .await?;
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("Networking", "monthly-p3-udp-receive")
    } else {
        agent_key!("EphemeralNetworking", "monthly-p3-udp-receive")
    };
    let key = IdempotencyKey::fresh();
    let target = quota
        .suspended_target(&seed, &component, &name, durable, &key, METHOD)
        .await?;
    let stored_key = quota
        .executor
        .external_invocation_key(&target.id, &key, METHOD)
        .await?;
    let flushes = quota.observe_usage(&target).await?;
    let reservation = UdpSocket::bind("127.0.0.1:0").await?;
    let address = reservation.local_addr()?;
    let port = address.port();
    drop(reservation);
    let peer = UdpSocket::bind("127.0.0.1:0").await?;
    let ready_port = peer.local_addr()?.port();
    let invocation = tokio::spawn({
        let executor = quota.executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &name,
                    &key,
                    METHOD,
                    data_value!(port, ready_port),
                )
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
        flushes,
        peer,
        address,
        port,
        ready_port,
        invocation,
        failure_address: None,
    };

    let result = scenario.run().await;
    let PendingReceive {
        quota,
        target,
        flushes,
        peer,
        failure_address,
        mut invocation,
        ..
    } = scenario;
    // Release a stuck native receive only after recording failure, never on the passing stop path.
    if result.is_err() {
        if let Some(address) = failure_address
            && let Ok(sender) = UdpSocket::bind("127.0.0.1:0").await
        {
            let _ = sender.send_to(b"failure-cleanup", address).await;
        }
        target.abandon(&quota.executor, &mut invocation).await;
    }
    drop((peer, flushes, target, seed));
    drop(quota);
    result
}

impl PendingReceive {
    async fn run(&mut self) -> anyhow::Result<()> {
        let open = self.reach_open_receive().await?;
        let start = open.start;
        let initial = open.initial;
        let stopped_raw = self.stop_on_quota(open).await?;
        self.check_settled_accounting(start, initial).await?;

        if self.target.durable() {
            let recovered_raw = self.recover(start, &stopped_raw).await?;
            self.replay_completed_history(start, &recovered_raw).await?;
        }
        Ok(())
    }

    /// Runs the guest until its UDP receive Start is committed, with no datagram from the peer.
    async fn reach_open_receive(&mut self) -> anyhow::Result<OpenReceive> {
        ensure!(ready_address(&self.peer).await? == self.address);
        self.failure_address = Some(self.address);
        let executor = &self.quota.executor;
        admitted_receive(executor, &self.target.id).await?;
        let entries = executor.committed_oplog(&self.target.owned).await?;
        let start = receive_start(&entries, 0)?;
        assert_invocation(&entries, &self.stored_key, 0)?;
        ensure!(count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL) == (2, 1));
        let mode = self.target.mode;
        let initial = self
            .target
            .worker
            .owner_runtime_resources()
            .with_monthly_capacity(mode, |capacity| capacity);
        if self.quota.resource != Resource::Memory {
            within(
                GATE_TIMEOUT,
                "initial owner usage flush",
                self.flushes.next(initial.policy_revision),
            )
            .await??;
        }
        let prefix = self.target.stored_oplog().await?;
        ensure!(
            !prefix.is_empty(),
            "committed UDP invocation prefix is empty"
        );
        let raw = self.target.worker.raw_interrupt_for_test();
        let account = self
            .quota
            .limits
            .initialize_account(self.quota.context.account_id)
            .await?;
        ensure!(initial.exhaustion.is_none(), "{initial:?}");
        ensure!(self.target.worker.is_loaded().await);
        ensure!(!self.invocation.is_finished());
        info!(
            resource = ?self.quota.resource, ?mode, key = %self.key, id = ?self.target.id,
            receive_start = %start, ?initial,
            "UDP receive Start committed; peer has sent no response datagram"
        );
        Ok(OpenReceive {
            start,
            initial,
            prefix,
            raw,
            account,
        })
    }

    /// Exhausts the quota and checks that the stop retired the open receive: the worker
    /// unloads, the native port is free again, and the stopped oplog keeps the prefix with the
    /// receive Start open. Returns the stored oplog after the stop.
    async fn stop_on_quota(
        &mut self,
        open: OpenReceive,
    ) -> anyhow::Result<BTreeMap<OplogIndex, OplogEntry>> {
        let OpenReceive {
            start,
            initial,
            prefix,
            mut raw,
            account,
        } = open;
        let resource = self.quota.resource;
        let mode = self.target.mode;
        let durable = self.target.durable();

        if resource == Resource::Compute {
            ensure!(initial.fuel_generation.is_some());
            ensure!(!account.prepaid_fuel_is_exhausted(mode, initial.fuel_generation));
            ensure!(
                account.monthly_capacity_is_exhausted_for_test(mode),
                "Store must prepay the remaining fuel"
            );
            self.flushes.next(initial.policy_revision).await?;
            within(
                GATE_TIMEOUT,
                "next owner usage flush",
                self.flushes.next(initial.policy_revision),
            )
            .await??;
            self.flushes.expect_no_capacity_update()?;
            ensure!(!self.invocation.is_finished());
        }
        let refresh = if resource == Resource::Storage {
            allocate_storage(&self.target.owned).await?;
            // A usage flush does not prove the storage meter has run. The stop below
            // must allow its ordinary 30-second cadence on the original revision.
            self.flushes.next(initial.policy_revision).await?;
            self.flushes.expect_no_capacity_update()?;
            None
        } else {
            Some(self.quota.exhaust().await?)
        };
        let stop_timeout = if resource == Resource::Storage {
            STORAGE_MONITOR_TIMEOUT
        } else {
            GATE_TIMEOUT
        };
        let signal = within(
            stop_timeout,
            "monthly capacity stop while UDP receive is pending",
            raw.recv(),
        )
        .await??;
        ensure!(matches!(signal, InterruptKind::Suspend(_)));
        if resource == Resource::Storage {
            let other = if durable {
                AgentMode::Ephemeral
            } else {
                AgentMode::Durable
            };
            ensure!(!account.monthly_capacity_is_exhausted_for_test(other));
        }
        // No datagram is sent until stop-driven physical unload has finished.
        let worker = &self.target.worker;
        let invocation = &self.invocation;
        spin_until(GATE_TIMEOUT, "physical worker unload", move || async move {
            Ok(if worker.is_loaded().await {
                Err(format!("invocation_finished={}", invocation.is_finished()))
            } else {
                Ok(())
            })
        })
        .await?;
        // UDP has no EOF. Rebinding the exact native address proves socket retirement.
        drop(
            UdpSocket::bind(self.address)
                .await
                .context("retired UDP port must be reusable")?,
        );
        self.target.settle_stops().await?;
        if let Some(refresh) = refresh {
            refresh.await?;
        }

        let stopped = self
            .quota
            .executor
            .get_oplog(&self.target.owned, OplogIndex::INITIAL)
            .await?;
        let stopped_raw = self.target.stored_oplog().await?;
        ensure_stored_prefix(
            &stopped_raw,
            &prefix,
            "the full committed UDP prefix must survive stop",
        )?;
        ensure!(
            stopped_raw
                .values()
                .all(|entry| !matches!(entry, OplogEntry::Revert { .. }))
        );
        assert_invocation(&stopped, &self.stored_key, 0)?;
        ensure!(
            receive_start(&stopped, 0)? == start,
            "interruption must leave the original receive Start open"
        );
        let history = self.target.raw_history().await?;
        let errors = history.errors();
        if durable {
            ensure!(errors.is_empty(), "{errors:?}");
            ensure!(history.suspends() == 1);
            ensure!(count_agent_invocation_pair_since(&stopped, OplogIndex::INITIAL) == (2, 1));
            ensure!(!self.invocation.is_finished());
        } else {
            ensure!(history.suspends() == 0);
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
        Ok(stopped_raw)
    }

    /// The closed window is charged at its revision and stops accruing.
    async fn check_settled_accounting(
        &self,
        start: OplogIndex,
        initial: MonthlyCapacity,
    ) -> anyhow::Result<()> {
        let quota = &self.quota;
        quota.limits.run_batch_for_test().await;
        let settled = quota.registry.applied_updates();
        check_accounting(
            &settled,
            quota.resource,
            self.target.durable(),
            initial.policy_revision,
            initial.period,
        )?;
        let settled_count = settled.len();
        tokio::time::sleep(ACCRUAL_SETTLE).await;
        quota.limits.run_batch_for_test().await;
        if quota.resource == Resource::Storage {
            assert_storage_deleted(&self.target.owned)?;
        }
        // Idle policy refreshes may still emit updates, but cannot charge a closed window.
        ensure_closed_window_stops_accruing(&quota.registry.applied_updates()[settled_count..])?;
        info!(
            resource = ?quota.resource, mode = ?self.target.mode, receive_start = %start,
            "Monthly stop released UDP port without a response datagram or receive terminal"
        );
        Ok(())
    }

    /// Grants the quota and resumes the durable worker; the original receive Start finishes
    /// with the recovery datagram and a cached lookup sends no readiness. Returns the stored
    /// oplog after the recovery.
    async fn recover(
        &mut self,
        start: OplogIndex,
        stopped_raw: &BTreeMap<OplogIndex, OplogEntry>,
    ) -> anyhow::Result<BTreeMap<OplogIndex, OplogEntry>> {
        let mut grant = self.quota.policy.clone();
        if self.quota.resource == Resource::Storage {
            grant.available_durable_storage_byte_seconds = u64::MAX;
        }
        self.quota
            .grant_and_resume(grant, &self.target.owned)
            .await?;
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        ensure!(receive_start(&executor.committed_oplog(owned).await?, 0)? == start);
        let sender = UdpSocket::bind("127.0.0.1:0").await?;
        // Bind executes again on replay; the recorded readiness send does not.
        let address = self.address;
        let invocation = &mut self.invocation;
        let resumed = within(GATE_TIMEOUT, "retained invocation continuation", async {
            let mut interval = tokio::time::interval(RESEND_INTERVAL);
            loop {
                tokio::select! {
                    result = &mut *invocation => break Ok::<_, anyhow::Error>(result??),
                    _ = interval.tick() => { sender.send_to(b"recovered", address).await?; }
                }
            }
        })
        .await??;
        ensure!(resumed.into_typed::<Result<Vec<u8>, String>>()? == Ok(b"recovered".to_vec()));
        let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        let recovered_raw = self.target.stored_oplog().await?;
        ensure_stored_prefix(
            &recovered_raw,
            stopped_raw,
            "the full stopped prefix must survive UDP reconstruction",
        )?;
        ensure!(receive_start(&recovered, 1)? == start);
        assert_settled_history(&recovered)?;
        assert_invocation(&recovered, &self.stored_key, 1)?;
        ensure!(count_agent_invocation_pair_since(&recovered, OplogIndex::INITIAL) == (2, 2));
        let (port, ready_port) = (self.port, self.ready_port);
        let cached = executor
            .invoke_and_await_agent_with_key(
                &self.component,
                &self.name,
                &self.key,
                METHOD,
                data_value!(port, ready_port),
            )
            .await?;
        ensure!(cached.into_typed::<Result<Vec<u8>, String>>()? == Ok(b"recovered".to_vec()));
        ensure!(
            matches!(self.peer.try_recv_from(&mut [0; 32]), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "cached lookup must not send readiness"
        );
        drop(sender);
        self.failure_address = None;
        Ok(recovered_raw)
    }

    /// Evicts the idle worker, so a fresh invocation reconstructs the completed history with
    /// the sender gone; only the fresh receive needs a datagram.
    async fn replay_completed_history(
        &self,
        start: OplogIndex,
        recovered_raw: &BTreeMap<OplogIndex, OplogEntry>,
    ) -> anyhow::Result<()> {
        let worker = &self.target.worker;
        // Force real reconstruction of completed history with the sender gone.
        stop_when_idle(worker, "idle eviction before completed-history replay").await?;
        wait_unloaded(worker, "unload before completed-history replay").await?;
        settle_stops(worker).await?;
        drop(UdpSocket::bind(self.address).await?);
        let executor = &self.quota.executor;
        let fresh_key = IdempotencyKey::fresh();
        let stored_fresh_key = executor
            .external_invocation_key(&self.target.id, &fresh_key, METHOD)
            .await?;
        let (port, ready_port) = (self.port, self.ready_port);
        let fresh = executor.invoke_and_await_agent_with_key(
            &self.component,
            &self.name,
            &fresh_key,
            METHOD,
            data_value!(port, ready_port),
        );
        let address = self.address;
        let release_fresh = async {
            // Only fresh work sends readiness; completed history needs no response.
            ensure!(ready_address(&self.peer).await? == address);
            let sender = UdpSocket::bind("127.0.0.1:0").await?;
            ensure!(sender.send_to(b"fresh", address).await? == 5);
            Ok::<_, anyhow::Error>(())
        };
        let (fresh, ()) = within(
            GATE_TIMEOUT,
            "completed-history replay and fresh receive",
            async { tokio::try_join!(fresh, release_fresh) },
        )
        .await??;
        ensure!(fresh.into_typed::<Result<Vec<u8>, String>>()? == Ok(b"fresh".to_vec()));
        let history = executor
            .get_oplog(&self.target.owned, OplogIndex::INITIAL)
            .await?;
        let history_raw = self.target.stored_oplog().await?;
        ensure_stored_prefix(
            &history_raw,
            recovered_raw,
            "completed-history reconstruction must preserve the full recovered prefix",
        )?;
        ensure!(count_agent_invocation_pair_since(&history, OplogIndex::INITIAL) == (3, 3));
        let starts: Vec<_> = history
            .starts_of(RECEIVE)
            .into_iter()
            .map(|entry| entry.oplog_index)
            .collect();
        ensure!(starts.len() == 2 && starts[0] == start);
        for receive in starts {
            ensure!(history.call(receive).terminal_count() == 1);
            ensure!(history.call(receive).deliveries.len() == 1);
        }
        assert_settled_history(&history)?;
        assert_invocation(&history, &self.stored_key, 1)?;
        assert_invocation(&history, &stored_fresh_key, 1)?;
        info!(resource = ?self.quota.resource, key = %self.key, receive_start = %start,
            "Original receive Start repaired once; completed history needed no datagram; fresh receive consumed its own datagram");
        Ok(())
    }
}

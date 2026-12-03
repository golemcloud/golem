use super::*;
use anyhow::ensure;
use golem_common::model::InterruptKind;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::{OplogEntry, PublicOplogEntryWithIndex};
use golem_test_framework::dsl::{AgentResult, GATE_TIMEOUT, SETTLE_TIMEOUT, spin_until, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::resource_limits::{AtomicResourceEntry, MonthlyCapacity};
use std::collections::BTreeMap;
use test_r::test;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;

use crate::api::interruption::support::{
    QUIET_WINDOW, QuotaHarness, QuotaSetup, QuotaTarget, Resource, UsageFlushes, check_accounting,
    ensure_closed_window_stops_accruing, ensure_ephemeral_stop_error, ensure_stored_prefix,
};

const METHOD: &str = "tcp_input_block_p2";
const POLL_FUNCTION: &str = "io::poll::poll";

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
            pending_block(
                last_unique_id,
                deps,
                host_api_tests,
                Resource::$resource,
                AgentMode::$mode,
                false,
            )
            .await
        }
    };
}

pending_case!(durable_p2_block_memory_quota, Memory, Durable);
pending_case!(ephemeral_p2_block_memory_quota, Memory, Ephemeral);
pending_case!(durable_p2_block_compute_quota_prepaid, Compute, Durable);
pending_case!(ephemeral_p2_block_compute_quota_prepaid, Compute, Ephemeral);
#[cfg(target_os = "linux")]
mod storage {
    use super::*;
    use test_r::test;

    pending_case!(durable_p2_block_managed_xfs_storage_quota, Storage, Durable);
    pending_case!(
        ephemeral_p2_block_managed_xfs_storage_quota,
        Storage,
        Ephemeral
    );
}

#[test]
#[timeout("2m")]
async fn repeated_monthly_stop_preserves_replayed_connect_and_repaired_input_poll(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    pending_block(
        last_unique_id,
        deps,
        host_api_tests,
        Resource::Memory,
        AgentMode::Durable,
        true,
    )
    .await
}

/// A P2 blocking read whose input poll is open while a monthly quota stop arrives.
struct PendingPoll {
    quota: QuotaHarness,
    component: ComponentDto,
    name: ParsedAgentKey,
    key: IdempotencyKey,
    target: QuotaTarget,
    flushes: UsageFlushes,
    listener: TcpListener,
    port: u16,
    invocation: JoinHandle<anyhow::Result<AgentResult>>,
    connections: u32,
}

/// The state of the window when the input poll is open and the peer has sent nothing.
struct OpenInputPoll {
    peer: TcpStream,
    poll_start: OplogIndex,
    initial: MonthlyCapacity,
    prefix: BTreeMap<OplogIndex, OplogEntry>,
    raw: broadcast::Receiver<InterruptKind>,
    account: Arc<AtomicResourceEntry>,
}

/// What the first stop left in the oplog.
struct StoppedPoll {
    stopped: Vec<PublicOplogEntryWithIndex>,
    retained_raw: BTreeMap<OplogIndex, OplogEntry>,
}

async fn pending_block(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    resource: Resource,
    mode: AgentMode,
    repeat_stop: bool,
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
        .idle_seed(&component, agent_key!("Networking", "p2-block-seed"))
        .await?;
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("Networking", "monthly-p2-block")
    } else {
        agent_key!("EphemeralNetworking", "monthly-p2-block")
    };
    let key = IdempotencyKey::fresh();
    let target = quota
        .suspended_target(&seed, &component, &name, durable, &key, METHOD)
        .await?;
    let flushes = quota.observe_usage(&target).await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let invocation = tokio::spawn({
        let executor = quota.executor.clone();
        let component = component.clone();
        let name = name.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(&component, &name, &key, METHOD, data_value!(port))
                .await
        }
    });
    let mut scenario = PendingPoll {
        quota,
        component,
        name,
        key,
        target,
        flushes,
        listener,
        port,
        invocation,
        connections: 0,
    };

    let result = scenario.run(repeat_stop).await;
    // On a failed parked-wait assertion the peer is dropped before stopping the Worker.
    let PendingPoll {
        quota,
        target,
        flushes,
        listener,
        mut invocation,
        ..
    } = scenario;
    drop(listener);
    if result.is_err() {
        target.abandon(&quota.executor, &mut invocation).await;
    }
    drop((flushes, target, seed));
    drop(quota);
    result
}

impl PendingPoll {
    async fn run(&mut self, repeat_stop: bool) -> anyhow::Result<()> {
        let open = self.reach_open_input_poll().await?;
        let OpenInputPoll {
            peer,
            poll_start,
            initial,
            prefix,
            raw,
            account,
        } = open;
        let mut peer = peer;
        let stopped = self
            .stop_on_quota(&mut peer, &prefix, raw, poll_start, initial, &account)
            .await?;
        self.check_settled_accounting(poll_start, initial).await?;

        if self.target.durable() {
            let mut grant = self.quota.policy.clone();
            if self.quota.resource == Resource::Storage {
                grant.available_durable_storage_byte_seconds = u64::MAX;
            }
            self.quota
                .grant_and_resume(grant.clone(), &self.target.owned)
                .await?;
            let mut losses = 1;
            let mut retained_raw = stopped.retained_raw.clone();
            if repeat_stop {
                retained_raw = self
                    .repeat_stop_on_reconnect(&stopped, retained_raw, poll_start, grant)
                    .await?;
                losses += 1;
            }
            self.recover_and_reconnect(&stopped, &retained_raw, poll_start, losses)
                .await?;
        }
        drop(peer);
        Ok(())
    }

    /// Runs the guest until its connect poll finished and its input poll is open, with no data
    /// from the peer.
    async fn reach_open_input_poll(&mut self) -> anyhow::Result<OpenInputPoll> {
        let (peer, _) = within(
            SETTLE_TIMEOUT,
            "first TCP connection",
            self.listener.accept(),
        )
        .await??;
        self.connections = 1;
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let invocation = &self.invocation;
        let poll_start = spin_until(GATE_TIMEOUT, "open input IoPollPoll", move || async move {
            let entries = executor.committed_oplog(owned).await?;
            let polls = poll_starts(&entries);
            if polls.len() == 2 {
                ensure!(
                    entries.call(polls[0]).terminal_count() == 1,
                    "connect poll must finish"
                );
                ensure!(
                    entries.call(polls[1]).terminal_count() == 0,
                    "input poll must remain open"
                );
                ensure!(count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL) == (2, 1));
                return Ok(Ok(polls[1]));
            }
            ensure!(
                !invocation.is_finished(),
                "guest returned before input poll: {entries:#?}"
            );
            Ok(Err(format!("{} poll starts", polls.len())))
        })
        .await?;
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
        ensure!(!prefix.is_empty(), "committed input-poll prefix is empty");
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
            resource = ?self.quota.resource, ?mode, %poll_start, ?initial, connections = self.connections,
            "P2 input poll Start committed; peer has sent no data"
        );
        Ok(OpenInputPoll {
            peer,
            poll_start,
            initial,
            prefix,
            raw,
            account,
        })
    }

    /// Exhausts the quota and checks that the stop retired the open input poll: the socket
    /// closes, the window unloads, and the stopped oplog keeps the prefix with no poll terminal.
    async fn stop_on_quota(
        &mut self,
        peer: &mut TcpStream,
        prefix: &BTreeMap<OplogIndex, OplogEntry>,
        mut raw: broadcast::Receiver<InterruptKind>,
        poll_start: OplogIndex,
        initial: MonthlyCapacity,
        account: &AtomicResourceEntry,
    ) -> anyhow::Result<StoppedPoll> {
        let resource = self.quota.resource;
        let mode = self.target.mode;
        let durable = self.target.durable();
        let worker = self.target.worker.clone();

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
            // Keep the original revision: actual timer delivery, not a policy update,
            // triggers this storage check. The existing whole-test bound includes cadence.
            self.flushes.next(initial.policy_revision).await?;
            self.flushes.expect_no_capacity_update()?;
            None
        } else {
            Some(self.quota.exhaust().await?)
        };
        // A usage flush can already be queued and does not acknowledge a capacity check.
        // Storage-only enforcement uses the normal 30-second monthly monitor cadence.
        let signal = within(self.quota.signal_timeout(), "suspend signal", raw.recv()).await??;
        ensure!(matches!(signal, InterruptKind::Suspend(_)));
        if resource == Resource::Storage {
            let other = if durable {
                AgentMode::Ephemeral
            } else {
                AgentMode::Durable
            };
            ensure!(!account.monthly_capacity_is_exhausted_for_test(other));
        }
        // Nothing is sent or closed by the peer to make the input poll ready.
        let mut byte = [0];
        let closed = tokio::time::timeout(GATE_TIMEOUT, peer.read(&mut byte)).await;
        ensure!(
            closed.is_ok(),
            "socket still open: signal={signal:?}, loaded={}, finished={}",
            worker.is_loaded().await,
            self.invocation.is_finished()
        );
        ensure!(closed.unwrap()? == 0);
        self.target.wait_unloaded("physical window closure").await?;
        self.target.settle_stops().await?;
        if let Some(refresh) = refresh {
            refresh.await?;
        }

        let stopped = self
            .quota
            .executor
            .get_oplog(&self.target.owned, OplogIndex::INITIAL)
            .await?;
        let retained_raw = self.target.stored_oplog().await?;
        ensure_stored_prefix(
            &retained_raw,
            prefix,
            "the complete committed input-poll prefix must survive stop",
        )?;
        ensure!(
            retained_raw
                .values()
                .all(|entry| !matches!(entry, OplogEntry::Revert { .. }))
        );
        ensure!(
            stopped.call(poll_start).terminal_count() == 0,
            "interruption cannot invent a poll terminal"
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
        Ok(StoppedPoll {
            stopped,
            retained_raw,
        })
    }

    /// The closed window is charged at its revision and stops accruing.
    async fn check_settled_accounting(
        &self,
        poll_start: OplogIndex,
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
        quota.limits.run_batch_for_test().await;
        if quota.resource == Resource::Storage {
            assert_storage_deleted(&self.target.owned)?;
        }
        // Idle policy refreshes may still emit updates, but cannot charge a closed window.
        ensure_closed_window_stops_accruing(&quota.registry.applied_updates()[settled_count..])?;
        info!(
            resource = ?quota.resource, mode = ?self.target.mode, %poll_start, connections = self.connections,
            "Monthly stop retired P2 input poll before peer release, with no poll terminal"
        );
        Ok(())
    }

    /// After the resume, the repaired poll of the lost connection is ready at once, the read
    /// reports the loss, and the fixture reconnects. A second memory stop arrives while the
    /// input poll of the new connection is pending. Returns the stored oplog after that stop.
    async fn repeat_stop_on_reconnect(
        &mut self,
        stopped: &StoppedPoll,
        retained_raw: BTreeMap<OplogIndex, OplogEntry>,
        poll_start: OplogIndex,
        grant: MonthlyResourcePolicy,
    ) -> anyhow::Result<BTreeMap<OplogIndex, OplogEntry>> {
        let (mut replay_peer, _) = within(
            GATE_TIMEOUT,
            "fixture reconnect after the visible loss",
            self.listener.accept(),
        )
        .await??;
        self.connections += 1;
        let quota = &self.quota;
        let replay_revision = quota.registry.current_limits().monthly_policy_revision;
        let mut replay_signal = self.target.worker.raw_interrupt_for_test();
        let connect_start = poll_starts(&stopped.stopped)[0];
        let executor = &quota.executor;
        let owned = &self.target.owned;
        let invocation = &self.invocation;
        let second_poll = spin_until(
            GATE_TIMEOUT,
            "input poll of the reconnected connection",
            move || async move {
                let entries = executor.committed_oplog(owned).await?;
                let polls = poll_starts(&entries);
                if polls.len() == 4 && entries.call(polls[3]).terminal_count() == 0 {
                    return Ok(Ok(polls[3]));
                }
                ensure!(
                    !invocation.is_finished(),
                    "guest returned before the second input poll"
                );
                Ok(Err(format!("{} poll starts", polls.len())))
            },
        )
        .await?;
        let reconstructed = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(reconstructed.call(connect_start).terminal_count() == 1);
        ensure!(
            reconstructed.call(poll_start).terminal_count() == 1,
            "replay repairs the original input poll"
        );
        ensure!(!self.invocation.is_finished());

        let mut exhausted = grant.clone();
        exhausted.available_memory_gb_seconds = 0;
        let refresh = quota.set_policy(exhausted).await?;
        let signal = within(GATE_TIMEOUT, "second suspend signal", replay_signal.recv()).await??;
        ensure!(matches!(signal, InterruptKind::Suspend(_)));
        let mut byte = [0];
        ensure!(
            within(
                GATE_TIMEOUT,
                "reconnected peer closure",
                replay_peer.read(&mut byte)
            )
            .await??
                == 0
        );
        self.target
            .wait_unloaded("reconstructed input physical unload")
            .await?;
        self.target.settle_stops().await?;
        refresh.await?;
        ensure!(!self.invocation.is_finished());

        let replay_stopped = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        let replay_raw = self.target.stored_oplog().await?;
        ensure_stored_prefix(
            &replay_raw,
            &retained_raw,
            "the full first stopped prefix must survive the repeated stop",
        )?;
        let polls = poll_starts(&replay_stopped);
        ensure!(polls.len() == 4 && polls[..2] == poll_starts(&stopped.stopped)[..]);
        ensure!(replay_stopped.call(connect_start).terminal_count() == 1);
        ensure!(replay_stopped.call(poll_start).terminal_count() == 1);
        ensure!(replay_stopped.call(second_poll).terminal_count() == 0);
        ensure!(count_agent_invocation_pair_since(&replay_stopped, OplogIndex::INITIAL) == (2, 1));
        let history = self.target.raw_history().await?;
        ensure!(history.suspends() == 2);
        ensure!(
            history.count(|entry| matches!(
                entry,
                OplogEntry::Error { .. } | OplogEntry::Cancelled { .. }
            )) == 0
        );
        quota.limits.run_batch_for_test().await;
        check_accounting(
            &quota.registry.applied_updates(),
            Resource::Memory,
            true,
            replay_revision,
            grant.period,
        )?;
        info!(%poll_start, %second_poll, connections = self.connections,
            "Repeated monthly stop retired the reconnected input; original terminals preserved");
        quota.grant_and_resume(grant, owned).await?;
        drop(replay_peer);
        Ok(replay_raw)
    }

    /// The repaired input poll is ready, the read reports the lost connection, and the fixture
    /// reconnects. The retained invocation completes once, a same-key lookup returns its
    /// result without connecting, and a fresh invocation succeeds.
    async fn recover_and_reconnect(
        &mut self,
        stopped: &StoppedPoll,
        retained_raw: &BTreeMap<OplogIndex, OplogEntry>,
        poll_start: OplogIndex,
        losses: u32,
    ) -> anyhow::Result<()> {
        let (mut resumed_peer, _) = within(
            GATE_TIMEOUT,
            "fixture reconnect after the visible loss",
            self.listener.accept(),
        )
        .await??;
        self.connections += 1;
        resumed_peer.write_all(b"x").await?;
        let resumed = within(
            GATE_TIMEOUT,
            "retained invocation continuation",
            &mut self.invocation,
        )
        .await???
        .into_typed::<Result<(u32, Vec<u8>), String>>()?;
        ensure!(
            resumed == Ok((losses, b"x".to_vec())),
            "reconstructed P2 block returned {resumed:?}"
        );

        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        let recovered_raw = self.target.stored_oplog().await?;
        ensure_stored_prefix(
            &recovered_raw,
            retained_raw,
            "the full stopped prefix must survive ordinary P2 reconstruction",
        )?;
        let polls = poll_starts(&recovered);
        ensure!(
            polls.len() == 2 + 2 * losses as usize
                && polls[..2] == poll_starts(&stopped.stopped)[..],
            "repair must retain the original Start; each reconnect adds a connect and an input poll"
        );
        ensure!(recovered.call(poll_start).terminal_count() == 1);
        ensure!(recovered.call(poll_start).cancellations.is_empty());
        ensure!(count_agent_invocation_pair_since(&recovered, OplogIndex::INITIAL) == (2, 2));

        let port = self.port;
        let cached = executor
            .invoke_and_await_agent_with_key(
                &self.component,
                &self.name,
                &self.key,
                METHOD,
                data_value!(port),
            )
            .await?
            .into_typed::<Result<(u32, Vec<u8>), String>>()?;
        ensure!(cached == Ok((losses, b"x".to_vec())));
        ensure!(
            count_agent_invocation_pair_since(
                &executor.get_oplog(owned, OplogIndex::INITIAL).await?,
                OplogIndex::INITIAL,
            ) == (2, 2)
        );
        ensure!(
            tokio::time::timeout(QUIET_WINDOW, self.listener.accept())
                .await
                .is_err(),
            "same-key lookup cannot reconnect"
        );

        let fresh =
            executor.invoke_and_await_agent(&self.component, &self.name, METHOD, data_value!(port));
        let listener = &self.listener;
        let fresh_peer = async {
            let (mut peer, _) = listener.accept().await?;
            peer.write_all(b"y").await?;
            Ok::<_, anyhow::Error>(())
        };
        let (fresh, _) = within(GATE_TIMEOUT, "fresh invocation", async {
            tokio::try_join!(fresh, fresh_peer)
        })
        .await??;
        ensure!(fresh.into_typed::<Result<(u32, Vec<u8>), String>>()? == Ok((0, b"y".to_vec())));
        self.connections += 1;
        info!(
            resource = ?self.quota.resource, %poll_start, connections = self.connections,
            "Original poll repaired; loss visible; fixture reconnected; cached lookup did not connect; fresh invocation succeeded"
        );
        Ok(())
    }
}

fn poll_starts(entries: &[PublicOplogEntryWithIndex]) -> Vec<OplogIndex> {
    entries
        .starts_of(POLL_FUNCTION)
        .into_iter()
        .map(|entry| entry.oplog_index)
        .collect()
}

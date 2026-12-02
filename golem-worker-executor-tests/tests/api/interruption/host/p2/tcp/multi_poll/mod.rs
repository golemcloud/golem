mod completion;
mod history;
mod peers;

use super::*;
use anyhow::{Context as _, ensure};
use golem_common::model::InterruptKind;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::PublicOplogEntryWithIndex;
use golem_test_framework::dsl::{AgentResult, GATE_TIMEOUT, spin_until, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::resource_limits::{AtomicResourceEntry, MonthlyCapacity};
use golem_worker_executor::worker::Worker;
use golem_worker_executor::workerctx::default::Context as WorkerContext;
use test_r::test;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;

use crate::api::interruption::support::{
    ACCRUAL_SETTLE, QUIET_WINDOW, QuotaHarness, QuotaSetup, QuotaTarget, RawHistory, Resource,
    abort_unfinished, check_accounting, ensure_closed_window_stops_accruing,
    ensure_ephemeral_stop_error, invocation_agent_id,
};
use history::{assert_invocation, input_poll, poll_result, poll_starts, settled_history};
use peers::*;

const METHOD: &str = "tcp_inputs_poll_p2";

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
            pending_multi_poll(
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

pending_case!(durable_p2_multi_poll_memory_quota, Memory, Durable);
pending_case!(ephemeral_p2_multi_poll_memory_quota, Memory, Ephemeral);
pending_case!(
    durable_p2_multi_poll_compute_quota_prepaid,
    Compute,
    Durable
);
pending_case!(
    ephemeral_p2_multi_poll_compute_quota_prepaid,
    Compute,
    Ephemeral
);
#[cfg(target_os = "linux")]
mod storage {
    use super::*;
    use test_r::test;

    pending_case!(
        durable_p2_multi_poll_managed_xfs_storage_quota,
        Storage,
        Durable
    );
    pending_case!(
        ephemeral_p2_multi_poll_managed_xfs_storage_quota,
        Storage,
        Ephemeral
    );
}

/// A P2 multi-poll over two TCP inputs that is open while a monthly quota stop arrives.
struct PendingMultiPoll {
    quota: QuotaHarness,
    seed: Arc<Worker<WorkerContext>>,
    component: ComponentDto,
    name: ParsedAgentKey,
    key: IdempotencyKey,
    stored_key: InvocationId,
    target: QuotaTarget,
    /// The fresh ephemeral identities the test creates after the stop.
    fresh_targets: Vec<QuotaTarget>,
    listeners: [TcpListener; 2],
    ports: (u16, u16),
    invocation: JoinHandle<anyhow::Result<AgentResult>>,
    effects: PeerEffects,
}

/// The state of the window when the multi-poll is open and neither peer has sent data.
struct OpenMultiPoll {
    peers: [TcpStream; 2],
    poll_start: OplogIndex,
    initial: MonthlyCapacity,
    raw: broadcast::Receiver<InterruptKind>,
    account: Arc<AtomicResourceEntry>,
}

/// What the stop left in the oplog.
struct StoppedMultiPoll {
    stopped: Vec<PublicOplogEntryWithIndex>,
    raw: RawHistory,
}

async fn pending_multi_poll(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    resource: Resource,
    mode: AgentMode,
) -> anyhow::Result<()> {
    let quota = QuotaSetup::managed(resource)
        .configure(|config| config.agent_sockets.enabled = true)
        .start(deps, last_unique_id)
        .await?;
    let component = quota.store(host_api_tests).await?;
    // Refunds the seed Store before the target borrows the full account budget.
    let seed = quota
        .idle_seed(&component, agent_key!("Networking", "p2-multi-poll-seed"))
        .await?;
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("Networking", "monthly-p2-multi-poll")
    } else {
        agent_key!("EphemeralNetworking", "monthly-p2-multi-poll")
    };
    let key = IdempotencyKey::fresh();
    let target = quota
        .suspended_target(&seed, &component, &name, durable, &key, METHOD)
        .await?;
    let stored_key = quota
        .executor
        .external_invocation_key(&target.id, &key, METHOD)
        .await?;
    let listeners = listeners().await?;
    let ports = (
        listeners[0].local_addr()?.port(),
        listeners[1].local_addr()?.port(),
    );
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
                    data_value!(ports.0, ports.1),
                )
                .await
        }
    });
    let mut scenario = PendingMultiPoll {
        quota,
        seed,
        component,
        name,
        key,
        stored_key,
        target,
        fresh_targets: Vec::new(),
        listeners,
        ports,
        invocation,
        effects: PeerEffects::default(),
    };

    let result = scenario.run().await;
    // On a failed parked-wait assertion the peers are dropped before stopping the Worker.
    let PendingMultiPoll {
        quota,
        seed,
        target,
        fresh_targets,
        listeners,
        mut invocation,
        ..
    } = scenario;
    drop(listeners);
    if result.is_err() {
        for target in std::iter::once(&target).chain(&fresh_targets) {
            target.stop_after_failure(&quota.executor).await;
        }
        if !invocation.is_finished() {
            let _ = tokio::time::timeout(GATE_TIMEOUT, &mut invocation).await;
        }
        abort_unfinished(&mut invocation).await;
    }
    drop((fresh_targets, target, seed));
    drop(quota);
    result
}

impl PendingMultiPoll {
    async fn run(&mut self) -> anyhow::Result<()> {
        let OpenMultiPoll {
            mut peers,
            poll_start,
            initial,
            raw,
            account,
        } = self.reach_open_multi_poll().await?;
        let stop_started = tokio::time::Instant::now();
        let stopped = self
            .stop_on_quota(&mut peers, raw, poll_start, initial, &account)
            .await?;
        self.check_settled_accounting(poll_start, initial, stop_started)
            .await?;

        let quota = &self.quota;
        let mut grant = quota.policy.clone();
        if quota.resource == Resource::Storage {
            grant.available_durable_storage_byte_seconds = u64::MAX;
            grant.available_ephemeral_storage_byte_seconds = u64::MAX;
        }
        if self.target.durable() {
            quota.grant_and_resume(grant, &self.target.owned).await?;
            self.recover_durable(&stopped, poll_start).await?;
        } else {
            quota.set_policy(grant).await?.await?;
            self.retry_ephemeral(&stopped, poll_start).await?;
        }
        no_connections(&self.listeners).await?;
        info!(resource = ?self.quota.resource, mode = ?self.target.mode, key = %self.key, %poll_start, effects = ?self.effects,
            "Peer effects counted separately from same-key lookup and fresh invocation");
        Ok(())
    }

    /// Runs the guest until both connects finished and its count-2 multi-poll is committed,
    /// with no data from either peer.
    async fn reach_open_multi_poll(&mut self) -> anyhow::Result<OpenMultiPoll> {
        let executor = &self.quota.executor;
        let worker = &self.target.worker;
        let mode = self.target.mode;
        let peers = accept_pair(&self.listeners, &mut self.effects).await?;
        wait_for_input_poll(executor, &self.target.id, &self.stored_key, 2).await?;
        let entries = executor.committed_oplog(&self.target.owned).await?;
        let poll_start = input_poll(&entries, &self.stored_key, 2, None)?;
        assert_invocation(&entries, &self.stored_key, 0)?;
        ensure!(count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL) == (2, 1));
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
        ensure!(self.effects.accepts == [1, 1] && self.effects.sent == [0, 0]);
        ensure!(worker.is_loaded().await);
        ensure!(!self.invocation.is_finished());
        info!(
            resource = ?self.quota.resource, ?mode, key = %self.key, id = ?self.target.id, %poll_start, effects = ?self.effects,
            "Two-input poll has a committed count-2 Start; peers have sent no data"
        );
        Ok(OpenMultiPoll {
            peers,
            poll_start,
            initial,
            raw,
            account,
        })
    }

    /// Exhausts the quota and checks that the stop retired the open multi-poll: both sockets
    /// close, the window unloads, and the stopped oplog has no poll terminal.
    async fn stop_on_quota(
        &mut self,
        peers: &mut [TcpStream; 2],
        mut raw: broadcast::Receiver<InterruptKind>,
        poll_start: OplogIndex,
        initial: MonthlyCapacity,
        account: &AtomicResourceEntry,
    ) -> anyhow::Result<StoppedMultiPoll> {
        let quota = &self.quota;
        let resource = quota.resource;
        let mode = self.target.mode;
        let durable = self.target.durable();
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
        if resource == Resource::Storage {
            allocate_storage_with_billing_refresh(
                owned,
                &quota.limits,
                &quota.registry,
                &quota.policy,
                durable,
            )
            .await?;
        }
        let mut exhausted = quota.policy.clone();
        match resource {
            Resource::Memory => exhausted.available_memory_gb_seconds = 0,
            Resource::Compute => exhausted.available_fuel = 0,
            Resource::Storage if durable => exhausted.available_durable_storage_byte_seconds = 0,
            Resource::Storage => exhausted.available_ephemeral_storage_byte_seconds = 0,
        }
        let refresh = quota.set_policy(exhausted).await?;
        let signal = within(GATE_TIMEOUT, "suspend signal", raw.recv()).await??;
        ensure!(matches!(signal, InterruptKind::Suspend(_)));
        ensure!(
            worker.selected_owner_failure_for_test().await
                == Some(ToolOwnerFailureMetadata::Lifecycle)
        );
        if resource == Resource::Storage {
            let other = if durable {
                AgentMode::Ephemeral
            } else {
                AgentMode::Durable
            };
            ensure!(!account.monthly_capacity_is_exhausted_for_test(other));
        }
        // Neither peer sends or closes before the Worker retires both sockets.
        closed_pair(peers, &mut self.effects).await?;
        ensure!(self.effects.closed == [1, 1] && self.effects.sent == [0, 0]);
        self.target.wait_unloaded("physical window closure").await?;
        self.target.settle_stops().await?;
        refresh.await?;
        if resource == Resource::Storage {
            assert_storage_deleted(owned)?;
        }
        let stopped = quota.executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(input_poll(&stopped, &self.stored_key, 2, None)? == poll_start);
        assert_invocation(&stopped, &self.stored_key, 0)?;
        let raw = self.target.raw_history().await?;
        let errors = raw.errors();
        if durable {
            ensure!(errors.is_empty(), "{errors:?}");
            ensure!(raw.suspends() == 1);
            ensure!(count_agent_invocation_pair_since(&stopped, OplogIndex::INITIAL) == (2, 1));
            ensure!(!self.invocation.is_finished());
        } else {
            ensure!(raw.suspends() == 0);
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
        Ok(StoppedMultiPoll { stopped, raw })
    }

    /// The closed window is charged at its revision and stops accruing.
    async fn check_settled_accounting(
        &self,
        poll_start: OplogIndex,
        initial: MonthlyCapacity,
        stop_started: tokio::time::Instant,
    ) -> anyhow::Result<()> {
        let quota = &self.quota;
        let resource = quota.resource;
        flush_stopped_usage(&quota.limits, &quota.registry, resource).await?;
        let settled = quota.registry.applied_updates();
        check_accounting(
            &settled,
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
        // Idle policy refreshes may still emit updates, but cannot charge a closed window.
        ensure_closed_window_stops_accruing(&quota.registry.applied_updates()[settled_count..])?;
        info!(
            ?resource, mode = ?self.target.mode, %poll_start, effects = ?self.effects, elapsed = ?stop_started.elapsed(),
            "Monthly stop closed both sockets with no poll terminal"
        );
        Ok(())
    }

    /// After the resume, the repaired poll finds both lost inputs ready, the read reports the
    /// loss, and the fixture reconnects both. A same-key lookup returns the cached result
    /// without connecting, and a fresh invocation completes separately.
    async fn recover_durable(
        &mut self,
        stopped: &StoppedMultiPoll,
        poll_start: OplogIndex,
    ) -> anyhow::Result<()> {
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let (first_port, second_port) = self.ports;
        let mut resumed_peers = accept_pair(&self.listeners, &mut self.effects).await?;
        // The multi-poll of the new connections follows their connects.
        let reconnected = spin_until(
            GATE_TIMEOUT,
            "multi-poll of the reconnected inputs",
            move || async move {
                let entries = executor.committed_oplog(owned).await?;
                let polls = poll_starts(&entries).len();
                Ok(if polls == 6 {
                    Ok(entries)
                } else {
                    Err(format!("{polls} poll Starts"))
                })
            },
        )
        .await?;
        ensure!(
            input_poll(&reconnected, &self.stored_key, 2, Some(&[0, 1]))? == poll_start,
            "the repaired poll of the lost inputs is ready at once"
        );
        release_second(&mut resumed_peers, &mut self.effects).await?;
        let resumed = within(
            GATE_TIMEOUT,
            "retained multi-poll continuation",
            &mut self.invocation,
        )
        .await???
        .into_typed::<Result<(u32, Vec<u32>), String>>()?;
        ensure!(
            resumed == Ok((1, vec![1])),
            "only peer B was made ready after the reconnect: {resumed:?}"
        );
        closed_pair(&mut resumed_peers, &mut self.effects).await?;
        ensure!(
            self.effects.accepts == [2, 2]
                && self.effects.closed == [2, 2]
                && self.effects.sent == [0, 1]
        );
        let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(input_poll(&recovered, &self.stored_key, 2, Some(&[0, 1]))? == poll_start);
        let polls = poll_starts(&recovered);
        ensure!(polls.len() == 6 && polls[..3] == poll_starts(&stopped.stopped)[..]);
        assert_invocation(&recovered, &self.stored_key, 1)?;
        settled_history(&recovered)?;
        ensure!(count_agent_invocation_pair_since(&recovered, OplogIndex::INITIAL) == (2, 2));
        let cached = executor
            .invoke_and_await_agent_with_key(
                &self.component,
                &self.name,
                &self.key,
                METHOD,
                data_value!(first_port, second_port),
            )
            .await?
            .into_typed::<Result<(u32, Vec<u32>), String>>()?;
        ensure!(cached == Ok((1, vec![1])));
        no_connections(&self.listeners).await?;
        ensure!(
            poll_starts(&executor.get_oplog(owned, OplogIndex::INITIAL).await?)
                == poll_starts(&recovered)
        );
        assert_invocation(
            &executor.get_oplog(owned, OplogIndex::INITIAL).await?,
            &self.stored_key,
            1,
        )?;

        let fresh_key = IdempotencyKey::fresh();
        let stored_fresh_key = executor
            .external_invocation_key(&self.target.id, &fresh_key, METHOD)
            .await?;
        let fresh = executor.invoke_and_await_agent_with_key(
            &self.component,
            &self.name,
            &fresh_key,
            METHOD,
            data_value!(first_port, second_port),
        );
        let listeners = &self.listeners;
        let effects = &mut self.effects;
        let fresh_peers = async {
            let mut peers = accept_pair(listeners, effects).await?;
            release_second(&mut peers, effects).await?;
            closed_pair(&mut peers, effects).await?;
            Ok::<_, anyhow::Error>(())
        };
        let (fresh, ()) = within(GATE_TIMEOUT, "fresh invocation", async {
            tokio::try_join!(fresh, fresh_peers)
        })
        .await??;
        ensure!(fresh.into_typed::<Result<(u32, Vec<u32>), String>>()? == Ok((0, vec![1])));
        ensure!(
            self.effects.accepts == [3, 3]
                && self.effects.closed == [3, 3]
                && self.effects.sent == [0, 2]
        );
        let history = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(input_poll(&history, &self.stored_key, 2, Some(&[0, 1]))? == poll_start);
        input_poll(&history, &stored_fresh_key, 2, Some(&[1]))?;
        assert_invocation(&history, &self.stored_key, 1)?;
        assert_invocation(&history, &stored_fresh_key, 1)?;
        ensure!(count_agent_invocation_pair_since(&history, OplogIndex::INITIAL) == (3, 3));
        settled_history(&history)?;
        Ok(())
    }

    /// A same-key retry fails without replaying or appending history, and a fresh ephemeral
    /// identity completes without executing the failed history.
    async fn retry_ephemeral(
        &mut self,
        stopped: &StoppedMultiPoll,
        poll_start: OplogIndex,
    ) -> anyhow::Result<()> {
        let quota = &self.quota;
        let executor = &quota.executor;
        let (first_port, second_port) = self.ports;
        ensure!(
            executor
                .invoke_and_await_agent_with_key(
                    &self.component,
                    &self.name,
                    &self.key,
                    METHOD,
                    data_value!(first_port, second_port),
                )
                .await
                .is_err()
        );
        ensure!(!self.target.worker.is_loaded().await);
        let unchanged = executor
            .get_oplog(&self.target.owned, OplogIndex::INITIAL)
            .await?;
        ensure!(input_poll(&unchanged, &self.stored_key, 2, None)? == poll_start);
        assert_invocation(&unchanged, &self.stored_key, 0)?;
        // Public tracing attributes are rendered from maps in arbitrary order.
        ensure!(
            self.target.raw_history().await?.entries == stopped.raw.entries,
            "ephemeral retry must not replay or append history"
        );
        ensure!(
            self.effects.accepts == [1, 1]
                && self.effects.closed == [1, 1]
                && self.effects.sent == [0, 0]
        );
        no_connections(&self.listeners).await?;
        let fresh_key = IdempotencyKey::fresh();
        let fresh_id = invocation_agent_id(
            executor,
            self.component.environment_id,
            &self.name,
            false,
            &fresh_key,
            METHOD,
        );
        ensure!(fresh_id != self.target.id);
        let fresh = quota
            .suspended_target(
                &self.seed,
                &self.component,
                &self.name,
                false,
                &fresh_key,
                METHOD,
            )
            .await?;
        let fresh_owned = fresh.owned.clone();
        self.fresh_targets.push(fresh);
        let stored_fresh_key = executor
            .external_invocation_key(&fresh_owned.agent_id, &fresh_key, METHOD)
            .await?;
        let fresh = executor.invoke_and_await_agent_with_key(
            &self.component,
            &self.name,
            &fresh_key,
            METHOD,
            data_value!(first_port, second_port),
        );
        let listeners = &self.listeners;
        let effects = &mut self.effects;
        let fresh_peers = async {
            let mut peers = accept_pair(listeners, effects).await?;
            release_second(&mut peers, effects).await?;
            closed_pair(&mut peers, effects).await?;
            Ok::<_, anyhow::Error>(())
        };
        let (fresh, ()) = within(GATE_TIMEOUT, "fresh invocation", async {
            tokio::try_join!(fresh, fresh_peers)
        })
        .await??;
        ensure!(fresh.into_typed::<Result<(u32, Vec<u32>), String>>()? == Ok((0, vec![1])));
        let history = executor
            .get_oplog(&fresh_owned, OplogIndex::INITIAL)
            .await?;
        input_poll(&history, &stored_fresh_key, 2, Some(&[1]))?;
        assert_invocation(&history, &stored_fresh_key, 1)?;
        settled_history(&history)?;
        ensure!(
            self.effects.accepts == [2, 2]
                && self.effects.closed == [2, 2]
                && self.effects.sent == [0, 1]
        );
        ensure!(
            self.target.raw_history().await?.entries == stopped.raw.entries,
            "fresh ephemeral identity cannot execute failed history"
        );
        Ok(())
    }
}

mod completion;
mod cross_socket;
mod periodic_refresh;
#[cfg(target_os = "linux")]
mod repeated_stop;
mod request_tasks;

use super::*;
use anyhow::ensure;
use golem_common::model::InterruptKind;
use golem_common::model::agent::AgentMode;
use golem_common::model::oplog::{OplogEntry, PublicOplogEntryWithIndex};
use golem_test_framework::dsl::{AgentResult, GATE_TIMEOUT, SETTLE_TIMEOUT, spin_until, within};
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::resource_limits::{AtomicResourceEntry, MonthlyCapacity};
use request_tasks::{
    RequestTask, finish_input_test, join_request, request_is_finished, start_refresh,
};
use std::collections::BTreeMap;
use test_r::test;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio_util::task::AbortOnDropHandle;

use crate::api::interruption::support::{
    ACCRUAL_SETTLE, QUIET_WINDOW, QuotaHarness, QuotaSetup, QuotaTarget, Resource,
    check_accounting, ensure_closed_window_stops_accruing, ensure_ephemeral_stop_error,
    ensure_stored_prefix,
};

/// How long a pending splice is watched for output it must not send.
const SILENT_PEER_WINDOW: Duration = Duration::from_millis(25);

macro_rules! pending_case {
    ($name:ident, $operation:ident, Storage, $mode:ident) => {
        pending_case!(#[ignore = "requires the privileged managed XFS test runner"] $name, $operation, Storage, $mode);
    };
    ($(#[$attr:meta])* $name:ident, $operation:ident, $resource:ident, $mode:ident) => {
        $(#[$attr])*
        #[test]
        #[timeout("2m")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            pending_input(
                last_unique_id,
                deps,
                host_api_tests,
                Resource::$resource,
                AgentMode::$mode,
                Operation::$operation,
            )
            .await
        }
    };
}

pending_case!(durable_p2_blocking_read_memory_quota, Read, Memory, Durable);
pending_case!(
    ephemeral_p2_blocking_read_memory_quota,
    Read,
    Memory,
    Ephemeral
);
pending_case!(
    durable_p2_blocking_read_compute_quota_prepaid,
    Read,
    Compute,
    Durable
);
pending_case!(
    ephemeral_p2_blocking_read_compute_quota_prepaid,
    Read,
    Compute,
    Ephemeral
);
#[cfg(target_os = "linux")]
mod storage {
    use super::*;
    use test_r::test;

    pending_case!(
        durable_p2_blocking_read_managed_xfs_storage_quota,
        Read,
        Storage,
        Durable
    );
    pending_case!(
        ephemeral_p2_blocking_read_managed_xfs_storage_quota,
        Read,
        Storage,
        Ephemeral
    );
    pending_case!(
        durable_p2_blocking_skip_managed_xfs_storage_quota,
        Skip,
        Storage,
        Durable
    );
    pending_case!(
        ephemeral_p2_blocking_skip_managed_xfs_storage_quota,
        Skip,
        Storage,
        Ephemeral
    );
    pending_case!(
        durable_p2_blocking_splice_managed_xfs_storage_quota,
        Splice,
        Storage,
        Durable
    );
    pending_case!(
        ephemeral_p2_blocking_splice_managed_xfs_storage_quota,
        Splice,
        Storage,
        Ephemeral
    );
}

pending_case!(durable_p2_blocking_skip_memory_quota, Skip, Memory, Durable);
pending_case!(
    ephemeral_p2_blocking_skip_memory_quota,
    Skip,
    Memory,
    Ephemeral
);
pending_case!(
    durable_p2_blocking_skip_compute_quota_prepaid,
    Skip,
    Compute,
    Durable
);
pending_case!(
    ephemeral_p2_blocking_skip_compute_quota_prepaid,
    Skip,
    Compute,
    Ephemeral
);

pending_case!(
    durable_p2_blocking_splice_memory_quota,
    Splice,
    Memory,
    Durable
);
pending_case!(
    ephemeral_p2_blocking_splice_memory_quota,
    Splice,
    Memory,
    Ephemeral
);
pending_case!(
    durable_p2_blocking_splice_compute_quota_prepaid,
    Splice,
    Compute,
    Durable
);
pending_case!(
    ephemeral_p2_blocking_splice_compute_quota_prepaid,
    Splice,
    Compute,
    Ephemeral
);

pending_case!(
    durable_p2_tcp_to_file_splice_memory_quota,
    FileSplice,
    Memory,
    Durable
);
pending_case!(
    ephemeral_p2_tcp_to_file_splice_memory_quota,
    FileSplice,
    Memory,
    Ephemeral
);

#[derive(Clone, Copy, Debug)]
enum Operation {
    Read,
    Skip,
    Splice,
    FileSplice,
}

impl Operation {
    fn method(self) -> &'static str {
        match self {
            Self::Read => "tcp_blocking_read_p2",
            Self::Skip => "tcp_blocking_skip_p2",
            Self::Splice => "tcp_blocking_splice_p2",
            Self::FileSplice => "tcp_file_blocking_splice_p2",
        }
    }
    /// The durable call of the TCP input part of the operation.
    fn input_function(self) -> &'static str {
        match self {
            Self::Skip => "sockets::tcp::input_stream::blocking_skip",
            Self::Read | Self::Splice | Self::FileSplice => {
                "sockets::tcp::input_stream::blocking_read"
            }
        }
    }

    /// Checks the result of the method, with the number of lost connections the fixture saw
    /// before it reconnected.
    fn assert_result(
        self,
        result: golem_test_framework::dsl::AgentResult,
        losses: u32,
    ) -> anyhow::Result<()> {
        match self {
            Self::Read => {
                let result = result.into_typed::<Result<(u32, Vec<u8>), String>>()?;
                ensure!(result == Ok((losses, vec![b'x'])), "{result:?}")
            }
            Self::Skip | Self::Splice => {
                let result = result.into_typed::<Result<(u32, u64), String>>()?;
                ensure!(result == Ok((losses, 1)), "{result:?}")
            }
            Self::FileSplice => {
                let result = result.into_typed::<Result<(u32, (u64, Vec<u8>)), String>>()?;
                ensure!(
                    result == Ok((losses, (1, vec![b'x']))),
                    "the actual file must contain exactly the one spliced byte: {result:?}"
                );
            }
        }
        Ok(())
    }
}

/// The connect poll and the TCP input Start of an invocation that made one connection and then
/// started the input of `operation`. Every other Start has its terminal; the input Start may be
/// pending.
fn input_setup(
    entries: &[PublicOplogEntryWithIndex],
    operation: Operation,
) -> anyhow::Result<(OplogIndex, OplogIndex)> {
    let polls = poll_starts(entries);
    ensure!(
        polls.len() == 1,
        "exactly one connect poll, no input poll: {entries:#?}"
    );
    let inputs = starts_of(entries, operation.input_function());
    ensure!(
        inputs.len() == 1,
        "exactly one TCP input Start: {entries:#?}"
    );
    for entry in entries {
        ensure!(
            !matches!(entry.entry, PublicOplogEntry::Cancelled(_)),
            "setup must finish with End"
        );
        if let PublicOplogEntry::Start(start) = &entry.entry {
            ensure!(start.parent_start_index.is_none() && start.observational_owner.is_none());
            ensure!(
                entry.oplog_index == inputs[0]
                    || entries.call(entry.oplog_index).terminal_count() == 1,
                "setup Start must be completed: {entry:?}"
            );
        }
    }
    Ok((polls[0], inputs[0]))
}

fn starts_of(entries: &[PublicOplogEntryWithIndex], function_name: &str) -> Vec<OplogIndex> {
    entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) if start.function_name == function_name => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect()
}

/// Whether the End of `start` records the `connection-reset` of a lost connection.
fn ends_with_connection_loss(entries: &[PublicOplogEntryWithIndex], start: OplogIndex) -> bool {
    entries.iter().any(|entry| match &entry.entry {
        PublicOplogEntry::End(end) => {
            end.start_index == start && format!("{end:?}").contains("connection reset")
        }
        _ => false,
    })
}

/// A P2 TCP input operation whose input Start is pending while a monthly quota stop arrives.
struct PendingInput {
    quota: QuotaHarness,
    component: ComponentDto,
    name: ParsedAgentKey,
    key: IdempotencyKey,
    operation: Operation,
    target: QuotaTarget,
    listener: TcpListener,
    port: u16,
    invocation: RequestTask<anyhow::Result<AgentResult>>,
    refresh: RequestTask<()>,
    baseline_updates: usize,
    connections: u32,
}

/// The window when the connect poll finished and the TCP input Start is pending.
struct OpenInput {
    peer: TcpStream,
    connect_start: OplogIndex,
    input_start: OplogIndex,
    prefix: Option<BTreeMap<OplogIndex, OplogEntry>>,
    initial: MonthlyCapacity,
    raw: broadcast::Receiver<InterruptKind>,
    account: Arc<AtomicResourceEntry>,
}

async fn pending_input(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    host_api_tests: &PrecompiledComponent,
    resource: Resource,
    mode: AgentMode,
    operation: Operation,
) -> anyhow::Result<()> {
    let quota = QuotaSetup::managed(resource)
        .configure(|config| config.agent_sockets.enabled = true)
        .start(deps, last_unique_id)
        .await?;
    let mut refresh = None;
    let component = quota.store(host_api_tests).await?;
    let seed = quota
        .idle_seed(&component, agent_key!("Networking", "p2-native-input-seed"))
        .await?;
    if resource == Resource::Memory
        && matches!(operation, Operation::Splice | Operation::FileSplice)
    {
        // Flush the seed's fractional memory charge under an earlier revision.
        quota.limits.run_batch_for_test().await;
        quota.registry.set_policy(quota.policy.clone());
        start_refresh(
            &quota.limits,
            &quota.registry,
            quota.context.account_id,
            &mut refresh,
        )
        .await?;
        join_request(&mut refresh, "policy refresh").await?;
        quota.limits.run_batch_for_test().await;
    }
    let baseline_updates = quota.registry.applied_updates().len();
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("Networking", "monthly-p2-native-input")
    } else {
        agent_key!("EphemeralNetworking", "monthly-p2-native-input")
    };
    let key = IdempotencyKey::fresh();
    let target = quota
        .suspended_target(&seed, &component, &name, durable, &key, operation.method())
        .await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let invocation = Some(AbortOnDropHandle::new(tokio::spawn({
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
                    operation.method(),
                    data_value!(port),
                )
                .await
        }
    })));
    let mut scenario = PendingInput {
        quota,
        component,
        name,
        key,
        operation,
        target,
        listener,
        port,
        invocation,
        refresh,
        baseline_updates,
        connections: 0,
    };

    let result = scenario.run().await;
    let PendingInput {
        quota,
        target,
        listener,
        mut invocation,
        mut refresh,
        ..
    } = scenario;
    // On a failed parked-wait assertion the peer is dropped before stopping the Worker.
    // The deadline is a fixture bound, never evidence that interruption succeeded.
    drop(listener);
    let result = finish_input_test(
        result,
        &quota.executor,
        &target.id,
        &target.worker,
        &mut invocation,
        &mut refresh,
    )
    .await;
    drop((invocation, refresh));
    drop((target, seed));
    drop(quota);
    result
}

impl PendingInput {
    async fn run(&mut self) -> anyhow::Result<()> {
        let OpenInput {
            mut peer,
            connect_start,
            input_start,
            prefix,
            initial,
            raw,
            account,
        } = self.reach_pending_input().await?;
        self.stop_on_quota(
            &mut peer,
            connect_start,
            input_start,
            prefix.as_ref(),
            initial,
            raw,
            &account,
        )
        .await?;
        self.check_settled_accounting(initial).await?;
        if self.target.durable() {
            self.recover_with_lost_connection(connect_start, input_start, prefix.as_ref())
                .await?;
        } else if matches!(self.operation, Operation::Splice | Operation::FileSplice) {
            self.probe_after_terminal_ephemeral_splice().await?;
        }
        drop(peer);
        Ok(())
    }

    /// Runs the guest until its connect finished and its TCP input Start is recorded, with no
    /// data from the peer.
    async fn reach_pending_input(&mut self) -> anyhow::Result<OpenInput> {
        let resource = self.quota.resource;
        let operation = self.operation;
        let mode = self.target.mode;
        let (mut peer, _) = within(
            SETTLE_TIMEOUT,
            "first TCP connection",
            self.listener.accept(),
        )
        .await??;
        self.connections = 1;
        // The input Start is recorded before its native wait begins.
        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let invocation = &self.invocation;
        let (entries, (connect_start, input_start)) =
            spin_until(GATE_TIMEOUT, "the TCP input Start", move || async move {
                let entries = executor.committed_oplog(owned).await?;
                if let Ok(setup) = input_setup(&entries, operation) {
                    return Ok(Ok((entries, setup)));
                }
                ensure!(!request_is_finished(invocation));
                Ok(Err(format!("{} entries", entries.len())))
            })
            .await?;
        let prefix = if matches!(operation, Operation::FileSplice) {
            let prefix = self.target.stored_oplog().await?;
            ensure!(
                !prefix.is_empty(),
                "the actual-mode committed splice prefix must exist"
            );
            Some(prefix)
        } else {
            None
        };
        ensure!(count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL) == (2, 1));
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
        ensure!(worker.is_loaded().await);
        ensure!(!request_is_finished(&self.invocation));
        if matches!(operation, Operation::Splice) {
            let mut unsent = [0];
            ensure!(
                tokio::time::timeout(SILENT_PEER_WINDOW, peer.read(&mut unsent))
                    .await
                    .is_err(),
                "pending splice must not send or close before input arrives"
            );
        }
        ensure!(
            entries.call(input_start).terminal_count() == 0,
            "the input is pending"
        );
        info!(
            ?resource, ?mode, ?operation, key = %self.key, id = ?self.target.id, %connect_start,
            %input_start, ?initial, connections = self.connections,
            "P2 connect completed; TCP input Start recorded; peer has sent no data"
        );
        Ok(OpenInput {
            peer,
            connect_start,
            input_start,
            prefix,
            initial,
            raw,
            account,
        })
    }

    /// Exhausts the quota and checks that the stop closed the connection and left the input
    /// Start incomplete, with the setup and the committed prefix intact.
    async fn stop_on_quota(
        &mut self,
        peer: &mut TcpStream,
        connect_start: OplogIndex,
        input_start: OplogIndex,
        prefix: Option<&BTreeMap<OplogIndex, OplogEntry>>,
        initial: MonthlyCapacity,
        mut raw: broadcast::Receiver<InterruptKind>,
        account: &AtomicResourceEntry,
    ) -> anyhow::Result<()> {
        let quota = &self.quota;
        let resource = quota.resource;
        let mode = self.target.mode;
        let durable = self.target.durable();
        let worker = &self.target.worker;
        if resource == Resource::Compute {
            ensure!(initial.fuel_generation.is_some());
            ensure!(!account.prepaid_fuel_is_exhausted(mode, initial.fuel_generation));
            ensure!(
                account.monthly_capacity_is_exhausted_for_test(mode),
                "Store must prepay the remaining fuel"
            );
            ensure!(!request_is_finished(&self.invocation));
        }
        if resource == Resource::Storage {
            allocate_storage_with_billing_refresh(
                &self.target.owned,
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
        quota.registry.set_policy(exhausted);
        start_refresh(
            &quota.limits,
            &quota.registry,
            quota.context.account_id,
            &mut self.refresh,
        )
        .await?;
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
        // The peer neither sends nor closes before the worker releases the socket.
        let mut byte = [0];
        let closed = tokio::time::timeout(GATE_TIMEOUT, peer.read(&mut byte)).await;
        ensure!(
            closed.is_ok(),
            "socket still open: signal={signal:?}, loaded={}, finished={}",
            worker.is_loaded().await,
            request_is_finished(&self.invocation)
        );
        ensure!(closed.unwrap()? == 0);
        self.target.wait_unloaded("physical window closure").await?;
        self.target.settle_stops().await?;
        if self.refresh.is_some() {
            join_request(&mut self.refresh, "stop refresh").await?;
        }

        let stopped = quota
            .executor
            .get_oplog(&self.target.owned, OplogIndex::INITIAL)
            .await?;
        if let Some(prefix) = prefix {
            ensure_stored_prefix(
                &self.target.stored_oplog().await?,
                prefix,
                "stop changed the complete committed prefix",
            )?;
        }
        ensure!(
            input_setup(&stopped, self.operation)? == (connect_start, input_start),
            "interruption must preserve the completed setup"
        );
        ensure!(
            stopped.call(input_start).terminal_count() == 0,
            "interruption cannot invent an input terminal"
        );
        let history = self.target.raw_history().await?;
        let errors = history.errors();
        if durable {
            ensure!(errors.is_empty(), "{errors:?}");
            ensure!(history.suspends() == 1);
            ensure!(count_agent_invocation_pair_since(&stopped, OplogIndex::INITIAL) == (2, 1));
            ensure!(!request_is_finished(&self.invocation));
        } else {
            ensure!(history.suspends() == 0);
            ensure_ephemeral_stop_error(resource, &errors)?;
            ensure!(
                join_request(&mut self.invocation, "invocation result")
                    .await?
                    .is_err()
            );
        }
        Ok(())
    }

    /// The closed window is charged at its revision and stops accruing.
    async fn check_settled_accounting(&self, initial: MonthlyCapacity) -> anyhow::Result<()> {
        let quota = &self.quota;
        let resource = quota.resource;
        flush_stopped_usage(&quota.limits, &quota.registry, resource).await?;
        let settled = quota.registry.applied_updates();
        check_accounting(
            &settled[self.baseline_updates..],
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
            ?resource, mode = ?self.target.mode, operation = ?self.operation,
            connections = self.connections,
            "Monthly stop closed TCP connection before peer release; input Start left incomplete"
        );
        Ok(())
    }

    /// Sets a grant and waits until the limits service applied it.
    async fn grant(&mut self, grant: MonthlyResourcePolicy) -> anyhow::Result<()> {
        let quota = &self.quota;
        quota.registry.set_policy(grant);
        start_refresh(
            &quota.limits,
            &quota.registry,
            quota.context.account_id,
            &mut self.refresh,
        )
        .await?;
        join_request(&mut self.refresh, "policy refresh").await?;
        Ok(())
    }

    /// Replay does not connect again: the pending input fails with the lost connection, and
    /// the fixture reconnects. A same-key lookup returns the result without connecting, and a
    /// fresh invocation succeeds.
    async fn recover_with_lost_connection(
        &mut self,
        connect_start: OplogIndex,
        input_start: OplogIndex,
        prefix: Option<&BTreeMap<OplogIndex, OplogEntry>>,
    ) -> anyhow::Result<()> {
        let operation = self.operation;
        let mut grant = self.quota.policy.clone();
        if self.quota.resource == Resource::Storage {
            grant.available_durable_storage_byte_seconds = u64::MAX;
        }
        self.grant(grant).await?;
        self.quota
            .executor
            .resume(&self.target.owned, false)
            .await?;
        let (mut resumed_peer, _) = within(
            GATE_TIMEOUT,
            "fixture reconnect after the visible loss",
            self.listener.accept(),
        )
        .await??;
        self.connections += 1;
        resumed_peer.write_all(b"x").await?;
        if matches!(operation, Operation::Splice) {
            let mut echoed = [0];
            resumed_peer.read_exact(&mut echoed).await?;
            ensure!(echoed == *b"x", "same-connection splice output");
        }
        let resumed = join_request(&mut self.invocation, "invocation result").await??;
        operation.assert_result(resumed, 1)?;

        let executor = &self.quota.executor;
        let owned = &self.target.owned;
        let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        if let Some(prefix) = prefix {
            ensure_stored_prefix(
                &self.target.stored_oplog().await?,
                prefix,
                "reconstruction changed the complete committed prefix",
            )?;
        }
        let polls = poll_starts(&recovered);
        ensure!(
            polls.len() == 2 && polls[0] == connect_start,
            "replay keeps the connect poll; the reconnect adds one: {polls:?}"
        );
        ensure!(
            recovered.call(input_start).terminal_count() == 1
                && ends_with_connection_loss(&recovered, input_start),
            "the pending input completes with the lost connection"
        );
        ensure!(starts_of(&recovered, operation.input_function()).len() == 2);
        assert_settled_history(&recovered)?;
        ensure!(count_agent_invocation_pair_since(&recovered, OplogIndex::INITIAL) == (2, 2));

        let port = self.port;
        let cached = executor
            .invoke_and_await_agent_with_key(
                &self.component,
                &self.name,
                &self.key,
                operation.method(),
                data_value!(port),
            )
            .await?;
        operation.assert_result(cached, 1)?;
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
        let fresh_key = IdempotencyKey::fresh();
        let fresh = executor.invoke_and_await_agent_with_key(
            &self.component,
            &self.name,
            &fresh_key,
            operation.method(),
            data_value!(port),
        );
        let listener = &self.listener;
        let fresh_peer = async {
            let (mut peer, _) = listener.accept().await?;
            peer.write_all(b"x").await?;
            let mut byte = [0];
            if matches!(operation, Operation::Splice) {
                peer.read_exact(&mut byte).await?;
                ensure!(
                    byte == *b"x",
                    "fresh splice must echo on the same connection"
                );
            }
            ensure!(peer.read(&mut byte).await? == 0);
            Ok::<_, anyhow::Error>(())
        };
        let (fresh, _) = within(GATE_TIMEOUT, "fresh invocation", async {
            tokio::try_join!(fresh, fresh_peer)
        })
        .await??;
        operation.assert_result(fresh, 0)?;
        ensure!(
            tokio::time::timeout(QUIET_WINDOW, self.listener.accept())
                .await
                .is_err(),
            "exactly three native connections expected"
        );
        let history = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(count_agent_invocation_pair_since(&history, OplogIndex::INITIAL) == (3, 3));
        assert_settled_history(&history)?;
        self.connections += 1;
        info!(
            resource = ?self.quota.resource, ?operation, %connect_start, connections = self.connections,
            "Pending input completed with the lost connection; fixture reconnected; cached lookup did not connect; fresh invocation succeeded"
        );
        Ok(())
    }

    /// A terminal ephemeral splice does not resume or reconnect after a grant; a fresh
    /// ephemeral agent splices.
    async fn probe_after_terminal_ephemeral_splice(&mut self) -> anyhow::Result<()> {
        let operation = self.operation;
        let mut grant = self.quota.policy.clone();
        if self.quota.resource == Resource::Storage {
            grant.available_ephemeral_storage_byte_seconds = u64::MAX;
        }
        self.grant(grant).await?;
        let executor = &self.quota.executor;
        let port = self.port;
        let retry = within(
            GATE_TIMEOUT,
            "same-key retry of the terminal splice",
            executor.invoke_and_await_agent_with_key(
                &self.component,
                &self.name,
                &self.key,
                operation.method(),
                data_value!(port),
            ),
        )
        .await?;
        ensure!(retry.is_err(), "terminal ephemeral splice cannot resume");
        ensure!(
            tokio::time::timeout(QUIET_WINDOW, self.listener.accept())
                .await
                .is_err(),
            "terminal ephemeral splice must not reconnect"
        );
        let probe_name = agent_key!("EphemeralNetworking", "monthly-p2-splice-probe");
        let probe_key = IdempotencyKey::fresh();
        let probe = executor.invoke_and_await_agent_with_key(
            &self.component,
            &probe_name,
            &probe_key,
            operation.method(),
            data_value!(port),
        );
        let listener = &self.listener;
        let probe_peer = async {
            let (mut peer, _) = listener.accept().await?;
            peer.write_all(b"x").await?;
            let mut echoed = [0];
            if matches!(operation, Operation::Splice) {
                peer.read_exact(&mut echoed).await?;
                ensure!(echoed == *b"x", "fresh ephemeral splice output");
            }
            ensure!(peer.read(&mut echoed).await? == 0);
            Ok::<_, anyhow::Error>(())
        };
        let (probe_result, ()) = within(GATE_TIMEOUT, "fresh ephemeral splice probe", async {
            tokio::try_join!(probe, probe_peer)
        })
        .await??;
        operation.assert_result(probe_result, 0)?;
        ensure!(
            tokio::time::timeout(QUIET_WINDOW, self.listener.accept())
                .await
                .is_err(),
            "terminal ephemeral key must not reconnect"
        );
        self.connections += 1;
        info!(
            resource = ?self.quota.resource, ?operation, connections = self.connections,
            "Fresh ephemeral splice probe succeeded after terminal failure"
        );
        Ok(())
    }
}

fn poll_starts(entries: &[PublicOplogEntryWithIndex]) -> Vec<OplogIndex> {
    entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) if start.function_name == "io::poll::poll" => {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .collect()
}

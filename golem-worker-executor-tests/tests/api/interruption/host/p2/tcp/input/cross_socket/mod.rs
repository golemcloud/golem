mod completion;

use super::*;
use golem_test_framework::oplog::{Calls, Count, OplogRules, OplogView, Terminals};
use test_r::test;

macro_rules! cross_case {
    ($name:ident, Storage, $mode:ident) => {
        cross_case!(#[ignore = "requires the privileged managed XFS test runner"] $name, Storage, $mode);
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
            cross_socket_pending(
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

cross_case!(durable_p2_cross_socket_splice_memory_quota, Memory, Durable);
cross_case!(
    ephemeral_p2_cross_socket_splice_memory_quota,
    Memory,
    Ephemeral
);
cross_case!(
    durable_p2_cross_socket_splice_compute_quota_prepaid,
    Compute,
    Durable
);
cross_case!(
    ephemeral_p2_cross_socket_splice_compute_quota_prepaid,
    Compute,
    Ephemeral
);
#[cfg(target_os = "linux")]
mod storage {
    use super::*;
    use test_r::test;

    cross_case!(
        durable_p2_cross_socket_splice_managed_xfs_storage_quota,
        Storage,
        Durable
    );
    cross_case!(
        ephemeral_p2_cross_socket_splice_managed_xfs_storage_quota,
        Storage,
        Ephemeral
    );
}

const METHOD: &str = "tcp_cross_socket_blocking_splice_p2";

/// The source A and the destination B of one cross-socket splice.
struct SplicePeers {
    input: TcpStream,
    output: TcpStream,
}

async fn peers(source: &TcpListener, destination: &TcpListener) -> anyhow::Result<SplicePeers> {
    let (input, _) = within(GATE_TIMEOUT, "source connection", source.accept()).await??;
    let (output, _) =
        within(GATE_TIMEOUT, "destination connection", destination.accept()).await??;
    Ok(SplicePeers { input, output })
}

impl SplicePeers {
    /// A sends one byte, B receives it, and both connections close.
    async fn echo(&mut self) -> anyhow::Result<()> {
        self.input.write_all(b"x").await?;
        let mut byte = [0];
        within(
            GATE_TIMEOUT,
            "the byte at B",
            self.output.read_exact(&mut byte),
        )
        .await??;
        ensure!(byte == *b"x", "source A's byte must reach destination B");
        ensure!(
            within(GATE_TIMEOUT, "A closure", self.input.read(&mut byte)).await?? == 0,
            "A must not receive B's output"
        );
        ensure!(
            within(GATE_TIMEOUT, "B closure", self.output.read(&mut byte)).await?? == 0,
            "B must close after completion"
        );
        Ok(())
    }
}

/// Fails when either listener accepts a connection within `QUIET_WINDOW`.
async fn ensure_no_connection(
    source: &TcpListener,
    destination: &TcpListener,
) -> anyhow::Result<()> {
    ensure!(
        tokio::time::timeout(QUIET_WINDOW, source.accept())
            .await
            .is_err()
    );
    ensure!(
        tokio::time::timeout(QUIET_WINDOW, destination.accept())
            .await
            .is_err()
    );
    Ok(())
}

async fn cross_socket_pending(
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
    let QuotaHarness {
        context,
        registry,
        limits,
        executor,
        policy,
        ..
    } = &quota;
    let mut refresh = None;
    let component = quota.store(host_api_tests).await?;
    let seed = quota
        .seed_agent(&component, agent_key!("Networking", "p2-cross-splice-seed"))
        .await?;
    stop_when_idle(&seed, "seed permit release").await?;
    if resource == Resource::Compute {
        limits.run_batch_for_test().await;
    }
    if resource == Resource::Memory {
        // Separate the seed's sub-unit remainder from the target's policy revision.
        limits.run_batch_for_test().await;
        registry.set_policy(policy.clone());
        start_refresh(limits, registry, context.account_id, &mut refresh).await?;
        join_request(&mut refresh, "policy refresh").await?;
        limits.run_batch_for_test().await;
    }
    let baseline_updates = registry.applied_updates().len();
    let durable = mode == AgentMode::Durable;
    let name = if durable {
        agent_key!("Networking", "p2-cross-socket-splice")
    } else {
        agent_key!("EphemeralNetworking", "p2-cross-socket-splice")
    };
    let key = IdempotencyKey::fresh();
    let target = quota
        .suspended_target(&seed, &component, &name, durable, &key, METHOD)
        .await?;
    let owned = &target.owned;
    let worker = &target.worker;
    let source = TcpListener::bind("127.0.0.1:0").await?;
    let destination = TcpListener::bind("127.0.0.1:0").await?;
    let source_port = source.local_addr()?.port();
    let destination_port = destination.local_addr()?.port();
    ensure!(source_port != destination_port);
    let mut invocation = Some(AbortOnDropHandle::new(tokio::spawn({
        let executor = executor.clone();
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
                    data_value!(source_port, destination_port),
                )
                .await
        }
    })));
    let result = async {
        let SplicePeers {
            mut input,
            mut output,
        } = peers(&source, &destination).await?;
        let mut byte = [0];
        ensure!(
            tokio::time::timeout(SILENT_PEER_WINDOW, output.read(&mut byte))
                .await
                .is_err(),
            "destination must not receive data before A supplies input"
        );
        let invocation_ref = &invocation;
        let (entries, starts) =
            spin_until(GATE_TIMEOUT, "the pending read of A", move || async move {
                let entries = executor.committed_oplog(owned).await?;
                if let Ok(starts) = cross_setup(&entries, 2)
                    && starts_of(&entries, INPUT).len() == 1
                {
                    return Ok(Ok((entries, starts)));
                }
                ensure!(!request_is_finished(invocation_ref));
                Ok(Err(format!("{} entries", entries.len())))
            })
            .await?;
        ensure!(count_agent_invocation_pair_since(&entries, OplogIndex::INITIAL) == (2, 1));
        let input_start = starts_of(&entries, INPUT)[0];
        ensure!(
            entries.call(input_start).terminal_count() == 0,
            "the read of A is pending"
        );
        let initial = worker
            .owner_runtime_resources()
            .with_monthly_capacity(mode, |capacity| capacity);
        let mut raw = worker.raw_interrupt_for_test();
        let account = limits.initialize_account(context.account_id).await?;
        ensure!(initial.exhaustion.is_none());
        ensure!(worker.is_loaded().await && !request_is_finished(&invocation));
        if resource == Resource::Compute {
            ensure!(
                initial.fuel_generation.is_some()
                    && !account.prepaid_fuel_is_exhausted(mode, initial.fuel_generation)
            );
            ensure!(account.monthly_capacity_is_exhausted_for_test(mode));
        }
        if resource == Resource::Storage {
            allocate_storage_with_billing_refresh(owned, limits, registry, policy, durable).await?;
        }
        let mut exhausted = policy.clone();
        match resource {
            Resource::Memory => exhausted.available_memory_gb_seconds = 0,
            Resource::Compute => exhausted.available_fuel = 0,
            Resource::Storage if durable => exhausted.available_durable_storage_byte_seconds = 0,
            Resource::Storage => exhausted.available_ephemeral_storage_byte_seconds = 0,
        }
        registry.set_policy(exhausted);
        start_refresh(limits, registry, context.account_id, &mut refresh).await?;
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
        // Both TCP connections must close while A has still sent nothing.
        let closed = tokio::time::timeout(GATE_TIMEOUT, input.read(&mut byte)).await;
        ensure!(
            closed.is_ok(),
            "A still open: loaded={}, finished={}",
            worker.is_loaded().await,
            request_is_finished(&invocation)
        );
        ensure!(closed.unwrap()? == 0);
        ensure!(within(GATE_TIMEOUT, "B closure", output.read(&mut byte)).await?? == 0);
        target.wait_unloaded("physical window closure").await?;
        target.settle_stops().await?;
        if refresh.is_some() {
            join_request(&mut refresh, "stop refresh").await?;
        }
        let stopped = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
        ensure!(cross_setup(&stopped, 2)? == starts);
        ensure!(
            stopped.call(input_start).terminal_count() == 0,
            "interruption cannot invent an input terminal"
        );
        let history = target.raw_history().await?;
        let errors = history.errors();
        let suspends = history.suspends();
        if durable {
            ensure!(errors.is_empty() && suspends == 1 && !request_is_finished(&invocation));
            ensure!(count_agent_invocation_pair_since(&stopped, OplogIndex::INITIAL) == (2, 1));
        } else {
            ensure!(suspends == 0);
            ensure_ephemeral_stop_error(resource, &errors)?;
            ensure!(
                join_request(&mut invocation, "invocation result")
                    .await?
                    .is_err()
            );
        }
        flush_stopped_usage(limits, registry, resource).await?;
        let updates = registry.applied_updates();
        check_accounting(
            &updates[baseline_updates..],
            resource,
            durable,
            initial.policy_revision + u64::from(resource == Resource::Storage),
            initial.period,
        )?;
        let settled_count = updates.len();
        limits.run_batch_for_test().await;
        if resource == Resource::Storage {
            assert_storage_deleted(owned)?;
        }
        ensure_closed_window_stops_accruing(&registry.applied_updates()[settled_count..])?;
        if durable {
            let mut grant = policy.clone();
            if resource == Resource::Storage {
                grant.available_durable_storage_byte_seconds = u64::MAX;
            }
            registry.set_policy(grant);
            start_refresh(limits, registry, context.account_id, &mut refresh).await?;
            join_request(&mut refresh, "policy refresh").await?;
            executor.resume(owned, false).await?;
            // The pending read fails with the lost connection, and the fixture reconnects both.
            let mut reconnected = peers(&source, &destination).await?;
            reconnected.echo().await?;
            ensure!(
                join_request(&mut invocation, "invocation result")
                    .await??
                    .into_typed::<Result<(u32, u64), String>>()?
                    == Ok((1, 1))
            );
            let recovered = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
            ensure!(cross_setup(&recovered, 4)?[..2] == starts[..]);
            ensure!(
                recovered.call(input_start).terminal_count() == 1
                    && ends_with_connection_loss(&recovered, input_start),
                "the pending read completes with the lost connection"
            );
            assert_settled_history(&recovered)?;
            ensure!(count_agent_invocation_pair_since(&recovered, OplogIndex::INITIAL) == (2, 2));
            ensure!(
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &name,
                        &key,
                        METHOD,
                        data_value!(source_port, destination_port)
                    )
                    .await?
                    .into_typed::<Result<(u32, u64), String>>()?
                    == Ok((1, 1))
            );
            ensure_no_connection(&source, &destination).await?;
            let fresh_key = IdempotencyKey::fresh();
            let fresh = executor.invoke_and_await_agent_with_key(
                &component,
                &name,
                &fresh_key,
                METHOD,
                data_value!(source_port, destination_port),
            );
            let fresh_peers = async { peers(&source, &destination).await?.echo().await };
            let (fresh, ()) = within(GATE_TIMEOUT, "fresh invocation", async {
                tokio::try_join!(fresh, fresh_peers)
            })
            .await??;
            ensure!(fresh.into_typed::<Result<(u32, u64), String>>()? == Ok((0, 1)));
            ensure_no_connection(&source, &destination).await?;
            let history = executor.get_oplog(owned, OplogIndex::INITIAL).await?;
            ensure!(count_agent_invocation_pair_since(&history, OplogIndex::INITIAL) == (3, 3));
            ensure!(cross_setup(&history, 6)?.len() == 6);
            assert_settled_history(&history)?;
        } else {
            let mut grant = policy.clone();
            if resource == Resource::Storage {
                grant.available_ephemeral_storage_byte_seconds = u64::MAX;
            }
            registry.set_policy(grant);
            start_refresh(limits, registry, context.account_id, &mut refresh).await?;
            join_request(&mut refresh, "policy refresh").await?;
            ensure!(
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &name,
                        &key,
                        METHOD,
                        data_value!(source_port, destination_port)
                    )
                    .await
                    .is_err()
            );
            ensure_no_connection(&source, &destination).await?;
            let probe_name = agent_key!("EphemeralNetworking", "p2-cross-socket-splice-probe");
            let probe_key = IdempotencyKey::fresh();
            let probe = executor.invoke_and_await_agent_with_key(
                &component,
                &probe_name,
                &probe_key,
                METHOD,
                data_value!(source_port, destination_port),
            );
            let probe_peers = async { peers(&source, &destination).await?.echo().await };
            let (probe, ()) = within(GATE_TIMEOUT, "fresh ephemeral probe", async {
                tokio::try_join!(probe, probe_peers)
            })
            .await??;
            ensure!(probe.into_typed::<Result<(u32, u64), String>>()? == Ok((0, 1)));
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    drop(source);
    drop(destination);
    finish_input_test(
        result,
        executor,
        &target.id,
        worker,
        &mut invocation,
        &mut refresh,
    )
    .await
}

const INPUT: &str = "sockets::tcp::input_stream::blocking_read";

/// The connect polls of the history. Every Start has its terminal, except that a read of A may
/// be pending.
fn cross_setup(
    entries: &[PublicOplogEntryWithIndex],
    expected: usize,
) -> anyhow::Result<Vec<OplogIndex>> {
    let polls = poll_starts(entries);
    ensure!(
        polls.len() == expected,
        "expected {expected} completed connect polls, got {polls:?}"
    );
    for entry in entries {
        if let PublicOplogEntry::Start(start) = &entry.entry {
            ensure!(start.parent_start_index.is_none() && start.observational_owner.is_none());
        }
    }
    OplogRules::of(entries)
        .calls(Calls::matching("non-input Start", |_, start| {
            start.function_name != INPUT
        }))
        .each_has(Terminals::exactly(1))
        .calls(Calls::named(INPUT))
        .each_has(Terminals::at_most(1))
        .count("Cancelled", Count::exactly(0), |entry| {
            matches!(entry, PublicOplogEntry::Cancelled(_))
        })
        .ensure()?;
    Ok(polls)
}

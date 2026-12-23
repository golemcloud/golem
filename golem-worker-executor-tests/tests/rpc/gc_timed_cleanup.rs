//! Replays of agents that release RPC handles and futures at points that differ between the
//! original run and a run restored from an application snapshot (see `gc_timing.rs` in the
//! `agent-rpc-rust` test component). Releasing a client records no durable call, so a replay
//! that releases at other points still claims the same history.

use super::*;
use golem_common::schema::IntoSchema;
use golem_test_framework::oplog::{Calls, Count, OplogRules, Terminals};
use pretty_assertions::assert_eq;
use std::collections::HashSet;
use test_r::test;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_rpc")]
    PrecompiledComponent
);

const WASM_RPC_DROP: &str = "golem::rpc::wasm-rpc::drop";
const WASM_RPC_NEW: &str = "golem::rpc::wasm-rpc::upsert";

#[derive(Debug, Clone, Copy, IntoSchema)]
struct ReleaseSchedule {
    every: u32,
    reverse: bool,
    release_in_save: bool,
}

const RETAIN: ReleaseSchedule = ReleaseSchedule {
    every: 0,
    reverse: false,
    release_in_save: false,
};
const IMMEDIATE: ReleaseSchedule = ReleaseSchedule {
    every: 1,
    reverse: false,
    release_in_save: false,
};

const fn every(n: u32) -> ReleaseSchedule {
    ReleaseSchedule {
        every: n,
        reverse: false,
        release_in_save: false,
    }
}

#[derive(Debug, Clone, Copy, IntoSchema)]
struct AbandonSchedule {
    drop_at: u32,
}

const BEFORE_NEXT_CALL: AbandonSchedule = AbandonSchedule { drop_at: 0 };
const AFTER_NEXT_CALL: AbandonSchedule = AbandonSchedule { drop_at: 1 };
const NEVER: AbandonSchedule = AbandonSchedule { drop_at: 2 };

#[derive(Debug, Clone, PartialEq, FromSchema)]
struct GcTimingReport {
    completed: u64,
    checksum: u64,
    restored: bool,
    retained: u32,
    retained_futures: u32,
}

/// Overrides that take an automatic snapshot after every invocation, so the snapshot taken
/// after the last finished invocation is the cut a restart restores from.
fn snapshot_every_invocation() -> TestExecutorOverrides {
    snapshot_every_nth_invocation(1)
}

fn triangular(n: u64) -> u64 {
    n * (n + 1) / 2
}

struct Caller {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    id: ParsedAgentKey,
    agent: OwnedAgentId,
    target: ParsedAgentKey,
}

impl Caller {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        fixture: &PrecompiledComponent,
        overrides: TestExecutorOverrides,
        name: &str,
    ) -> anyhow::Result<Self> {
        let ExecutorTest {
            executor,
            component,
            ..
        } = ExecutorTest::start_with_overrides(deps, last_unique_id, fixture, overrides).await?;
        let id = agent_key!("GcTimingCaller", name);
        let agent = executor.start_agent(&component.id, id.clone()).await?;
        Ok(Self {
            executor,
            component,
            id,
            agent,
            target: agent_key!("GcTimingTarget", name),
        })
    }

    /// Drops the executor and starts a new one with `overrides` over the same storage.
    async fn restart(self, overrides: TestExecutorOverrides) -> anyhow::Result<Self> {
        let executor = self
            .executor
            .restart_with(Teardown::Drop, overrides)
            .await?;
        Ok(Self { executor, ..self })
    }

    async fn invoke(&self, method: &str, params: TypedSchemaValue) -> anyhow::Result<AgentResult> {
        within(
            SETTLE_TIMEOUT,
            method,
            self.executor
                .invoke_and_await_agent(&self.component, &self.id, method, params),
        )
        .await?
    }

    async fn configure(
        &self,
        live: ReleaseSchedule,
        after_restore: ReleaseSchedule,
    ) -> anyhow::Result<()> {
        self.invoke("configure", data_value!(live, after_restore))
            .await?;
        Ok(())
    }

    async fn create_promise(&self) -> anyhow::Result<PromiseId> {
        self.invoke("create_promise", data_value!())
            .await?
            .into_typed()
    }

    /// Starts `method` without awaiting it, and returns once the caller is suspended on the
    /// promise the method awaits.
    async fn start_and_suspend(
        &self,
        key: &IdempotencyKey,
        method: &str,
        params: TypedSchemaValue,
    ) -> anyhow::Result<()> {
        self.executor
            .invoke_agent_with_key(&self.component, &self.id, key, method, params)
            .await?;
        self.executor
            .wait_for_status(&self.agent, AgentStatus::Suspended, SETTLE_TIMEOUT)
            .await?;
        Ok(())
    }

    async fn run(&self, count: u32) -> anyhow::Result<u64> {
        self.invoke("run", data_value!(count)).await?.into_typed()
    }

    async fn inspect(&self) -> anyhow::Result<GcTimingReport> {
        self.invoke("inspect", data_value!()).await?.into_typed()
    }

    async fn target_count(&self, target: &ParsedAgentKey) -> anyhow::Result<u64> {
        self.executor
            .invoke_and_await_agent(&self.component, target, "get", data_value!())
            .await?
            .into_typed()
    }

    async fn released_spans(&self) -> anyhow::Result<usize> {
        Ok(self
            .oplog()
            .await?
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::SpanClosed(_)))
            .count())
    }

    async fn oplog(&self) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        // An unloaded (suspended) agent has committed its whole oplog.
        if self.executor.worker_is_loaded(&self.agent).await {
            self.executor.commit_oplog(&self.agent.agent_id).await?;
        }
        self.executor
            .get_oplog(&self.agent, OplogIndex::INITIAL)
            .await
    }
}

fn is_snapshot(entry: &PublicOplogEntry) -> bool {
    matches!(entry, PublicOplogEntry::Snapshot(_))
}

fn starts_named<'a>(
    oplog: &'a [PublicOplogEntryWithIndex],
    name: &'a str,
) -> impl Iterator<Item = OplogIndex> + 'a {
    oplog.iter().filter_map(move |entry| match &entry.entry {
        PublicOplogEntry::Start(start) if start.function_name == name => Some(entry.oplog_index),
        _ => None,
    })
}

/// The settled-history rules every test in this file checks: no `wasm-rpc::drop` call, a
/// finished invocation, the shared settled-history invariants, and every `SpanClosed` refers to
/// a `wasm-rpc::upsert` span. `settled_later` names the retained calls whose terminal a later
/// invocation records.
fn assert_settled_history(oplog: &[PublicOplogEntryWithIndex], settled_later: &[OplogIndex]) {
    OplogRules::of(oplog)
        .settled_history(|shape| {
            settled_later.iter().fold(shape, |shape, start| {
                shape.settled_by_later_invocation(*start)
            })
        })
        .count("wasm-rpc::drop Start", Count::exactly(0), |entry| {
            matches!(entry, PublicOplogEntry::Start(start) if start.function_name == WASM_RPC_DROP)
        })
        .finished(Count::at_least(1))
        .check();
    let clients = starts_named(oplog, WASM_RPC_NEW).collect::<HashSet<_>>();
    for entry in oplog {
        if let PublicOplogEntry::SpanClosed(params) = &entry.entry {
            let start = params
                .resource_start_index
                .expect("a recorded SpanClosed names the Start that opened the span");
            assert!(
                clients.contains(&start),
                "the SpanClosed at {} names {start}, which is not a wasm-rpc::upsert Start",
                entry.oplog_index
            );
        }
    }
}

/// A suspended invocation that a restart replays with the heap restored from the last snapshot.
struct Scenario {
    name: &'static str,
    live: ReleaseSchedule,
    after_restore: ReleaseSchedule,
    /// Iterations of `run` before the suspended invocation.
    setup_runs: u32,
    release_first: bool,
    count: u32,
    two_targets: bool,
    /// Clients the live run releases inside the suspended invocation before the restart.
    releases_before_crash: usize,
    /// Clients the resumed invocation releases live after the promise completes.
    releases_after_resume: usize,
    /// Increments of the first target when the invocation finishes.
    completed: u64,
}

/// Runs `scenario` up to a suspended `run_then_await`, restarts the executor, completes the
/// promise and checks that the restored agent replays the suspended invocation and continues.
async fn crash_while_awaiting(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    fixture: &PrecompiledComponent,
    scenario: Scenario,
) -> anyhow::Result<Caller> {
    let caller = Caller::start(
        deps,
        last_unique_id,
        fixture,
        snapshot_every_invocation(),
        scenario.name,
    )
    .await?;
    caller
        .configure(scenario.live, scenario.after_restore)
        .await?;
    if scenario.setup_runs > 0 {
        caller.run(scenario.setup_runs).await?;
    }
    let promise = caller.create_promise().await?;
    let released_before = caller.released_spans().await?;
    caller
        .start_and_suspend(
            &IdempotencyKey::fresh(),
            "run_then_await",
            data_value!(
                scenario.release_first,
                scenario.count,
                scenario.two_targets,
                promise.clone()
            ),
        )
        .await?;
    let oplog = caller.oplog().await?;
    let mut closed = HashSet::new();
    for entry in &oplog {
        if let PublicOplogEntry::SpanClosed(params) = &entry.entry {
            assert!(
                closed.insert(params.resource_start_index),
                "before reconstruction each resource is released at most once"
            );
        }
    }
    let snapshots = oplog
        .iter()
        .filter(|entry| is_snapshot(&entry.entry))
        .count();
    assert!(
        snapshots >= 2,
        "a snapshot follows every finished invocation"
    );
    let released_after_restart = caller.released_spans().await?;
    assert_eq!(
        released_after_restart - released_before,
        scenario.releases_before_crash,
        "the live run records one SpanClosed per released client"
    );

    let caller = caller.restart(snapshot_every_invocation()).await?;
    caller
        .executor
        .complete_promise(
            &caller.executor.context.default_environment_id,
            &promise,
            vec![],
        )
        .await?;
    let report = caller.inspect().await?;
    assert_eq!(report.completed, scenario.completed);
    assert_eq!(
        report.checksum,
        expected_checksum(scenario.completed, scenario.two_targets, scenario.count)
    );
    assert!(report.restored, "the agent was restored from a snapshot");
    assert_eq!(
        caller.target_count(&caller.target).await?,
        scenario.completed
    );
    let oplog = caller.oplog().await?;
    assert_settled_history(&oplog, &[]);
    assert_eq!(
        caller.released_spans().await?,
        released_after_restart + scenario.releases_after_resume,
        "replay appends no SpanClosed; only the releases of the resumed live run are recorded"
    );
    Ok(caller)
}

/// The checksum of `completed` increments of the first target, plus the increments of the
/// second target in a two-target run of `count` iterations.
fn expected_checksum(completed: u64, two_targets: bool, count: u32) -> u64 {
    triangular(completed)
        + if two_targets {
            triangular(count as u64)
        } else {
            0
        }
}

/// Handles created before the snapshot cut and released after it: the restored heap does not
/// hold them, so the restored run never releases them. This is the failure reported in
/// GOL-1040.
#[test]
#[timeout("3 minutes")]
async fn snapshot_restore_with_pre_cut_handles_released_after_cut(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let caller = crash_while_awaiting(
        deps,
        last_unique_id,
        fixture,
        Scenario {
            name: "pre-cut",
            live: RETAIN,
            after_restore: RETAIN,
            setup_runs: 6,
            release_first: true,
            count: 2,
            two_targets: false,
            releases_before_crash: 6,
            releases_after_resume: 0,
            completed: 9,
        },
    )
    .await?;
    assert_eq!(caller.run(1).await?, 10);
    assert_eq!(caller.target_count(&caller.target).await?, 10);
    Ok(())
}

/// The restored heap releases each client as soon as its call returns; the live run retained
/// them all.
#[test]
#[timeout("3 minutes")]
async fn restored_heap_releases_earlier_than_original(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let caller = crash_while_awaiting(
        deps,
        last_unique_id,
        fixture,
        Scenario {
            name: "earlier",
            live: RETAIN,
            after_restore: IMMEDIATE,
            setup_runs: 0,
            release_first: false,
            count: 4,
            two_targets: false,
            releases_before_crash: 0,
            releases_after_resume: 1,
            completed: 5,
        },
    )
    .await?;
    assert_eq!(caller.inspect().await?.retained, 0);
    Ok(())
}

/// The live run released every second client; the restored heap retains all of them.
#[test]
#[timeout("3 minutes")]
async fn restored_heap_releases_later_than_original(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let caller = crash_while_awaiting(
        deps,
        last_unique_id,
        fixture,
        Scenario {
            name: "later",
            live: every(2),
            after_restore: RETAIN,
            setup_runs: 0,
            release_first: false,
            count: 4,
            two_targets: false,
            releases_before_crash: 2,
            releases_after_resume: 0,
            completed: 5,
        },
    )
    .await?;
    let report = caller.inspect().await?;
    assert_eq!(
        report.retained, 5,
        "the restored heap retained every client"
    );
    Ok(())
}

/// The live run released every client as soon as its call returned; the restored heap never
/// releases any.
#[test]
#[timeout("3 minutes")]
async fn restored_heap_never_releases(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let caller = crash_while_awaiting(
        deps,
        last_unique_id,
        fixture,
        Scenario {
            name: "never",
            live: IMMEDIATE,
            after_restore: RETAIN,
            setup_runs: 0,
            release_first: false,
            count: 4,
            two_targets: false,
            releases_before_crash: 4,
            releases_after_resume: 0,
            completed: 5,
        },
    )
    .await?;
    let report = caller.inspect().await?;
    assert_eq!(report.retained, 5, "the restored heap released nothing");
    Ok(())
}

/// Two targets, two clients per iteration. The live run retains every client and releases them
/// newest first; the restored heap releases each one as soon as its call returns, in creation
/// order.
#[test]
#[timeout("3 minutes")]
async fn multiple_owners_release_in_different_order(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let reverse = ReleaseSchedule {
        every: 0,
        reverse: true,
        release_in_save: false,
    };
    let caller = crash_while_awaiting(
        deps,
        last_unique_id,
        fixture,
        Scenario {
            name: "owners",
            live: reverse,
            after_restore: IMMEDIATE,
            setup_runs: 2,
            release_first: true,
            count: 3,
            two_targets: true,
            releases_before_crash: 2,
            releases_after_resume: 1,
            completed: 6,
        },
    )
    .await?;
    let second = agent_key!("GcTimingTarget", "owners-b");
    assert_eq!(caller.target_count(&second).await?, 3);
    Ok(())
}

/// A crash right after the invocation that released the clients: recovery restores the agent
/// and every released client has exactly one `SpanClosed`.
#[test]
#[timeout("3 minutes")]
async fn crash_after_release_keeps_one_span_closed_per_client(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let caller = Caller::start(
        deps,
        last_unique_id,
        fixture,
        snapshot_every_invocation(),
        "crash",
    )
    .await?;
    caller.configure(RETAIN, RETAIN).await?;
    assert_eq!(caller.run(3).await?, 3);
    let released: u32 = caller
        .invoke("release_retained", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(released, 3);
    caller.executor.simulated_crash(&caller.agent).await?;

    let report = caller.inspect().await?;
    assert_eq!(report.completed, 3);
    assert_eq!(report.retained, 0);
    assert_eq!(caller.target_count(&caller.target).await?, 3);
    assert_eq!(caller.run(1).await?, 4);
    assert_eq!(caller.target_count(&caller.target).await?, 4);
    let oplog = caller.oplog().await?;
    assert_settled_history(&oplog, &[]);
    assert_eq!(caller.released_spans().await?, 3);
    Ok(())
}

/// Releasing clients is permitted in a read-only invocation and records only hints.
#[test]
#[timeout("3 minutes")]
async fn release_in_read_only_invocation_records_only_hints(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let caller = Caller::start(
        deps,
        last_unique_id,
        fixture,
        snapshot_every_invocation(),
        "read-only",
    )
    .await?;
    caller.configure(RETAIN, RETAIN).await?;
    assert_eq!(caller.run(3).await?, 3);
    let before = caller.oplog().await?.last().unwrap().oplog_index;
    let released: u32 = caller
        .invoke("release_retained_read_only", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(released, 3);
    let oplog = caller.oplog().await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| entry.oplog_index > before)
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start) => Some(start.function_name.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        Vec::<&str>::new(),
        "client release does not record a durable call"
    );
    assert_eq!(caller.released_spans().await?, 3);
    assert_settled_history(&oplog, &[]);
    Ok(())
}

/// `save_snapshot` releases the retained clients before it serializes the state. The releases
/// record nothing inside the snapshot, and a restart restores from that snapshot.
#[test]
#[timeout("3 minutes")]
async fn release_during_snapshot_save_records_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let caller = Caller::start(
        deps,
        last_unique_id,
        fixture,
        snapshot_every_invocation(),
        "in-save",
    )
    .await?;
    let release_in_save = ReleaseSchedule {
        every: 0,
        reverse: false,
        release_in_save: true,
    };
    caller.configure(release_in_save, RETAIN).await?;
    assert_eq!(caller.run(3).await?, 3);
    let oplog = caller.oplog().await?;
    assert_eq!(
        caller.released_spans().await?,
        0,
        "a release during snapshot save appends no hint"
    );
    assert_settled_history(&oplog, &[]);

    let caller = caller.restart(snapshot_every_invocation()).await?;
    let report = caller.inspect().await?;
    assert_eq!(report.completed, 3);
    assert!(report.restored);
    assert_eq!(caller.run(1).await?, 4);
    assert_eq!(caller.target_count(&caller.target).await?, 4);
    Ok(())
}

/// Extra calls and changed function or owner identities must still diverge after restoration.
/// Releasing a client is no longer a durable call, but every real call still is.
#[test]
#[timeout("3 minutes")]
async fn negative_control_wrong_ordinal_still_diverges(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_divergent_snapshot_rejected(last_unique_id, deps, fixture, "extra").await
}

#[test]
#[timeout("3 minutes")]
async fn negative_control_wrong_function_still_diverges(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_divergent_snapshot_rejected(last_unique_id, deps, fixture, "function").await
}

#[test]
#[timeout("3 minutes")]
async fn negative_control_wrong_owner_still_diverges(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_divergent_snapshot_rejected(last_unique_id, deps, fixture, "owner").await
}

/// The snapshot does not keep the state that let a recorded invocation make no host call, so
/// the restored agent makes an RPC that the recorded invocation did not make. A later invocation
/// of the replayed history has a `CompletionDelivered` marker. The replay must report the
/// divergence instead of waiting for that marker, reject the snapshot and recover with a full
/// replay.
#[test]
#[timeout("3 minutes")]
async fn extra_call_before_a_later_invocations_delivery_rejects_the_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The constructor, `create_promise` and `run` are the three invocations before the snapshot.
    let overrides = || snapshot_every_nth_invocation(3);
    let caller = Caller::start(
        deps,
        last_unique_id,
        fixture,
        overrides(),
        "extra-before-delivery",
    )
    .await?;
    let promise = caller.create_promise().await?;
    caller
        .executor
        .complete_promise(
            &caller.executor.context.default_environment_id,
            &promise,
            vec![],
        )
        .await?;
    assert_eq!(caller.run(1).await?, 1);
    let snapshot_index = within(SETTLE_TIMEOUT, "the snapshot after `run`", async {
        loop {
            if let Some(snapshot) = caller.oplog().await?.last_index_of(is_snapshot) {
                return Ok::<_, anyhow::Error>(snapshot);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    let warmed: u64 = caller
        .invoke("warm_after_restore", data_value!())
        .await?
        .into_typed()?;
    assert_eq!(warmed, 1);
    caller
        .invoke("fill_cache_then_await", data_value!(promise))
        .await?;

    let history = caller.oplog().await?;
    let tail = history
        .iter()
        .filter(|entry| entry.oplog_index > snapshot_index)
        .collect::<Vec<_>>();
    assert!(
        !tail.iter().any(|entry| is_snapshot(&entry.entry)),
        "the snapshot after `run` must be the last one"
    );
    let warm_finished = tail
        .iter()
        .find(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .expect("`warm_after_restore` finished after the snapshot")
        .oplog_index;
    assert!(
        !tail.iter().any(|entry| entry.oplog_index < warm_finished
            && matches!(&entry.entry, PublicOplogEntry::Start(_))),
        "the live `warm_after_restore` makes no host call"
    );
    assert!(
        tail.iter().any(|entry| entry.oplog_index > warm_finished
            && matches!(&entry.entry, PublicOplogEntry::CompletionDelivered(_))),
        "the invocation after `warm_after_restore` records a delivered completion"
    );

    let caller = caller.restart(overrides()).await?;
    let mut events = caller.executor.capture_output(&caller.agent).await?;
    let report = caller.inspect().await?;
    assert_eq!(report.completed, 1);
    assert!(!report.restored, "fallback must replay without a snapshot");
    within(
        SETTLE_TIMEOUT,
        format!("the divergence rejection of snapshot {snapshot_index}"),
        expect_snapshot_rejected(&mut events, Some(snapshot_index)),
    )
    .await?;
    assert_eq!(
        caller.target_count(&caller.target).await?,
        1,
        "the rejected replay must not dispatch the extra increment"
    );
    assert_eq!(caller.run(1).await?, 2);
    assert_settled_history(&caller.oplog().await?, &[]);
    Ok(())
}

async fn assert_divergent_snapshot_rejected(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    kind: &str,
) -> anyhow::Result<()> {
    let name = format!("diverge-{kind}");
    let caller = Caller::start(
        deps,
        last_unique_id,
        fixture,
        snapshot_every_invocation(),
        &name,
    )
    .await?;
    let promise = caller.create_promise().await?;
    let key = IdempotencyKey::fresh();
    caller
        .start_and_suspend(
            &key,
            "misbehave_then_await",
            data_value!(kind, promise.clone()),
        )
        .await?;
    assert_eq!(caller.target_count(&caller.target).await?, 1);
    let history = caller.oplog().await?;
    let snapshot_index = history
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::Snapshot(_)))
        .expect("the suspended invocation has a periodic snapshot baseline");
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let overrides = TestExecutorOverrides {
        wrap_rpc: Some(Arc::new(RecordingRpc::new("increment", attempts.clone())).wrap_rpc()),
        ..snapshot_every_invocation()
    };
    let caller = caller.restart(overrides).await?;
    let mut events = caller.executor.capture_output(&caller.agent).await?;
    caller
        .executor
        .complete_promise(
            &caller.executor.context.default_environment_id,
            &promise,
            vec![],
        )
        .await?;
    let result = within(
        SETTLE_TIMEOUT,
        "the resumed misbehave_then_await",
        caller.executor.invoke_and_await_agent_with_key(
            &caller.component,
            &caller.id,
            &key,
            "misbehave_then_await",
            data_value!(kind, promise.clone()),
        ),
    )
    .await??;
    assert_eq!(result.into_typed::<u64>()?, 1);
    within(
        SETTLE_TIMEOUT,
        format!("the {kind} divergence rejection of snapshot {snapshot_index}"),
        expect_snapshot_rejected(&mut events, Some(snapshot_index)),
    )
    .await?;
    let report = caller.inspect().await?;
    assert_eq!(report.completed, 1);
    assert!(!report.restored, "fallback must replay without a snapshot");
    assert_eq!(caller.target_count(&caller.target).await?, 1);
    assert!(
        attempts.lock().unwrap().is_empty(),
        "snapshot rejection and full replay must not dispatch another awaited increment"
    );
    if kind == "owner" {
        let other = agent_key!("GcTimingTarget", format!("{name}-other"));
        assert_eq!(caller.target_count(&other).await?, 0);
    }
    let history = caller.oplog().await?;
    assert_eq!(
        starts_named(&history, "golem::rpc::wasm-rpc::invoke_and_await").count(),
        1,
        "only the original increment may have a durable Start"
    );
    assert_eq!(
        starts_named(&history, "golem::rpc::wasm-rpc::trigger").count(),
        0,
        "the changed triggered call must be rejected before dispatch"
    );
    assert_settled_history(&history, &[]);
    Ok(())
}

/// Runs `abandon_then_await` (the handle of a triggered invocation dropped `live` before or after
/// the next call) up to its promise, restarts, and replays it with the handle dropped
/// `after_restore`. Dropping a handle releases only local resources: it records no durable call,
/// so a changed drop schedule cannot diverge.
async fn abandon_while_awaiting(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    fixture: &PrecompiledComponent,
    name: &str,
    live: AbandonSchedule,
    after_restore: AbandonSchedule,
) -> anyhow::Result<Caller> {
    let caller = Caller::start(
        deps,
        last_unique_id,
        fixture,
        snapshot_every_invocation(),
        name,
    )
    .await?;
    caller
        .invoke("configure_abandon", data_value!(live, after_restore))
        .await?;
    let gate = caller.create_promise().await?;
    let promise = caller.create_promise().await?;
    let blocking = format!("{name}-blocking");
    caller
        .start_and_suspend(
            &IdempotencyKey::fresh(),
            "abandon_then_await",
            data_value!(blocking, gate, false, promise.clone()),
        )
        .await?;
    let live = caller.oplog().await?;
    assert_eq!(
        cancelled_count(&live),
        0,
        "dropping the handle must not cancel the invocation"
    );
    assert_eq!(
        starts_named(&live, "golem::rpc::wasm-rpc::trigger").count(),
        1
    );

    let caller = caller.restart(snapshot_every_invocation()).await?;
    caller
        .executor
        .complete_promise(
            &caller.executor.context.default_environment_id,
            &promise,
            vec![],
        )
        .await?;
    let report = caller.inspect().await?;
    assert_eq!(report.completed, 1);
    assert_eq!(report.checksum, 1);
    assert!(report.restored, "the agent was restored from a snapshot");
    assert_eq!(caller.target_count(&caller.target).await?, 1);
    let oplog = caller.oplog().await?;
    assert_settled_history(&oplog, &[]);
    assert_eq!(
        cancelled_count(&oplog),
        0,
        "replay must not record a cancellation for a dropped handle"
    );
    assert_eq!(
        starts_named(&oplog, "golem::rpc::wasm-rpc::trigger").count(),
        1,
        "replay must claim the recorded trigger and append none"
    );
    Ok(caller)
}

fn cancelled_count(oplog: &[PublicOplogEntryWithIndex]) -> usize {
    oplog
        .iter()
        .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Cancelled(_)))
        .count()
}

/// The restored heap drops the invocation handle before the next call; the live run dropped it
/// after.
#[test]
#[timeout("3 minutes")]
async fn replay_drops_handle_earlier_than_recorded(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    abandon_while_awaiting(
        deps,
        last_unique_id,
        fixture,
        "future-earlier",
        AFTER_NEXT_CALL,
        BEFORE_NEXT_CALL,
    )
    .await?;
    Ok(())
}

/// The restored heap drops the invocation handle after the next call; the live run dropped it
/// before.
#[test]
#[timeout("3 minutes")]
async fn replay_drops_handle_later_than_recorded(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    abandon_while_awaiting(
        deps,
        last_unique_id,
        fixture,
        "future-later",
        BEFORE_NEXT_CALL,
        AFTER_NEXT_CALL,
    )
    .await?;
    Ok(())
}

/// The restored heap never drops the invocation handle; the agent keeps it in its state and
/// continues live.
#[test]
#[timeout("3 minutes")]
async fn replay_never_drops_handle(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let caller = abandon_while_awaiting(
        deps,
        last_unique_id,
        fixture,
        "future-never",
        BEFORE_NEXT_CALL,
        NEVER,
    )
    .await?;
    assert_eq!(caller.inspect().await?.retained_futures, 1);
    assert_eq!(caller.run(1).await?, 2);
    assert_eq!(caller.target_count(&caller.target).await?, 2);
    Ok(())
}

/// The restored heap drops an invocation handle the live run kept: replay finishes without
/// recording anything for the drop.
#[test]
#[timeout("3 minutes")]
async fn replay_drops_handle_the_original_never_dropped(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let caller = abandon_while_awaiting(
        deps,
        last_unique_id,
        fixture,
        "future-unrecorded",
        NEVER,
        BEFORE_NEXT_CALL,
    )
    .await?;
    assert_eq!(caller.inspect().await?.retained_futures, 0);
    assert_eq!(caller.run(1).await?, 2);
    Ok(())
}

/// The restored heap drops an invocation handle one invocation earlier than the live run. The
/// drop records nothing, so the earlier invocation finishes without waiting for the later one.
#[test]
#[timeout("3 minutes")]
async fn replay_drops_handle_an_invocation_earlier_than_recorded(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    // The agent initialization counts as an invocation and a retained invocation handle does not
    // hold back a snapshot, so the snapshot after the fourth invocation, which creates
    // `completed`, is the last one before the abandoning invocation.
    let overrides = || snapshot_every_nth_invocation(4);
    let caller = Caller::start(
        deps,
        last_unique_id,
        fixture,
        overrides(),
        "future-next-invocation",
    )
    .await?;
    caller
        .invoke("configure_abandon", data_value!(NEVER, BEFORE_NEXT_CALL))
        .await?;
    let gate = caller.create_promise().await?;
    let completed = caller.create_promise().await?;
    caller
        .executor
        .complete_promise(
            &caller.executor.context.default_environment_id,
            &completed,
            vec![],
        )
        .await?;
    caller
        .invoke(
            "abandon_then_await",
            data_value!("future-next-invocation-blocking", gate, false, completed),
        )
        .await?;
    let promise = caller.create_promise().await?;
    caller
        .start_and_suspend(
            &IdempotencyKey::fresh(),
            "drop_retained_futures_then_await",
            data_value!(promise.clone()),
        )
        .await?;
    let oplog = caller.oplog().await?;
    assert_eq!(cancelled_count(&oplog), 0);
    let invocations = oplog
        .invocation_starts()
        .iter()
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    let [.., abandon_started, _drop_started] = invocations[..] else {
        panic!("the history has the abandoning and the dropping invocations");
    };
    let last_snapshot = oplog
        .last_index_of(is_snapshot)
        .expect("a snapshot precedes the abandoning invocation");
    assert!(
        last_snapshot < abandon_started,
        "the restart restores from a snapshot taken before the abandoning invocation"
    );

    let caller = caller.restart(overrides()).await?;
    caller
        .executor
        .complete_promise(
            &caller.executor.context.default_environment_id,
            &promise,
            vec![],
        )
        .await?;
    let report = caller.inspect().await?;
    assert_eq!(report.completed, 1);
    assert!(report.restored, "the agent was restored from a snapshot");
    assert_eq!(report.retained_futures, 0);
    let oplog = caller.oplog().await?;
    assert_settled_history(&oplog, &[]);
    assert_eq!(
        cancelled_count(&oplog),
        0,
        "replay must not record a cancellation for a dropped handle"
    );
    Ok(())
}

#[test]
#[timeout("5 minutes")]
async fn cache_futures_replay_with_changed_drop_schedule(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (name, live, replay) in [
        ("cache-earlier", AFTER_NEXT_CALL, BEFORE_NEXT_CALL),
        ("cache-later", BEFORE_NEXT_CALL, AFTER_NEXT_CALL),
        ("cache-never", BEFORE_NEXT_CALL, NEVER),
        ("cache-unrecorded", NEVER, BEFORE_NEXT_CALL),
    ] {
        let caller = Caller::start(
            deps,
            last_unique_id,
            fixture,
            snapshot_every_invocation(),
            name,
        )
        .await?;
        caller
            .invoke("configure_abandon", data_value!(live, replay))
            .await?;
        let promise = caller.create_promise().await?;
        caller
            .start_and_suspend(
                &IdempotencyKey::fresh(),
                "abandon_cache_then_await",
                data_value!(promise.clone()),
            )
            .await?;
        assert_eq!(
            cancelled_count(&caller.oplog().await?),
            if live.drop_at == 2 { 0 } else { 5 }
        );
        let caller = caller.restart(snapshot_every_invocation()).await?;
        caller
            .executor
            .complete_promise(
                &caller.executor.context.default_environment_id,
                &promise,
                vec![],
            )
            .await?;
        assert!(
            caller
                .invoke("inspect_cache", data_value!())
                .await?
                .into_typed::<bool>()?,
            "{name}: abandoned set/delete must not change the cache"
        );
        assert!(caller.inspect().await?.restored);
        let history = caller.oplog().await?;
        assert_eq!(cancelled_count(&history), 5, "{name}");
        assert_settled_history(&history, &[]);
    }
    Ok(())
}

#[test]
#[timeout("3 minutes")]
async fn cache_futures_replay_drop_in_an_earlier_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let caller = Caller::start(
        deps,
        last_unique_id,
        fixture,
        snapshot_every_nth_invocation(2),
        "cache-cross-invocation",
    )
    .await?;
    caller
        .invoke("configure_abandon", data_value!(NEVER, BEFORE_NEXT_CALL))
        .await?;
    let completed = caller.create_promise().await?;
    caller
        .executor
        .complete_promise(
            &caller.executor.context.default_environment_id,
            &completed,
            vec![],
        )
        .await?;
    let promise = caller.create_promise().await?;
    caller
        .invoke("abandon_cache_then_await", data_value!(completed))
        .await?;
    caller
        .start_and_suspend(
            &IdempotencyKey::fresh(),
            "drop_retained_cache_then_await",
            data_value!(promise.clone()),
        )
        .await?;
    let history = caller.oplog().await?;
    assert_eq!(cancelled_count(&history), 5);
    let starts = history
        .invocation_starts()
        .iter()
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    let [.., abandon, dropping] = starts[..] else {
        panic!("two invocations required")
    };
    assert!(history.last_index_of(is_snapshot).unwrap() < abandon);
    OplogRules::of(&history)
        .count_indexed(
            "Cancelled at or before dropping",
            Count::exactly(0),
            move |entry| {
                entry.oplog_index <= dropping
                    && matches!(entry.entry, PublicOplogEntry::Cancelled(_))
            },
        )
        .check();
    let abandoned_calls = history
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Cancelled(cancelled) => Some(cancelled.start_index),
            _ => None,
        })
        .collect::<Vec<_>>();
    let caller = caller.restart(snapshot_every_nth_invocation(2)).await?;
    caller
        .executor
        .complete_promise(
            &caller.executor.context.default_environment_id,
            &promise,
            vec![],
        )
        .await?;
    assert!(
        caller
            .invoke("inspect_cache", data_value!())
            .await?
            .into_typed::<bool>()?
    );
    assert!(caller.inspect().await?.restored);
    let history = caller.oplog().await?;
    assert_eq!(cancelled_count(&history), 5);
    assert_settled_history(&history, &abandoned_calls);
    Ok(())
}

#[test]
#[timeout("8 minutes")]
async fn cache_fill_replay_with_changed_drop_schedule(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (name, live, replay, cross_invocation) in [
        ("fill-earlier", AFTER_NEXT_CALL, BEFORE_NEXT_CALL, false),
        ("fill-later", BEFORE_NEXT_CALL, AFTER_NEXT_CALL, false),
        ("fill-never", BEFORE_NEXT_CALL, NEVER, false),
        ("fill-unrecorded", NEVER, BEFORE_NEXT_CALL, false),
        ("fill-cross-invocation", NEVER, BEFORE_NEXT_CALL, true),
    ] {
        let frequency = if cross_invocation { 2 } else { 1 };
        let caller = Caller::start(
            deps,
            last_unique_id,
            fixture,
            snapshot_every_nth_invocation(frequency),
            name,
        )
        .await?;
        caller
            .invoke("configure_abandon", data_value!(live, replay))
            .await?;
        let promise = caller.create_promise().await?;
        if cross_invocation {
            let completed = caller.create_promise().await?;
            caller
                .executor
                .complete_promise(
                    &caller.executor.context.default_environment_id,
                    &completed,
                    vec![],
                )
                .await?;
            caller
                .invoke("fill_cache_then_await", data_value!(completed))
                .await?;
            caller
                .start_and_suspend(
                    &IdempotencyKey::fresh(),
                    "drop_retained_fills_then_await",
                    data_value!(promise.clone()),
                )
                .await?;
        } else {
            caller
                .start_and_suspend(
                    &IdempotencyKey::fresh(),
                    "fill_cache_then_await",
                    data_value!(promise.clone()),
                )
                .await?;
        }
        let history = caller.oplog().await?;
        let fill_starts =
            starts_named(&history, "keyvalue::cache::vacancy::vacancy-fill").collect::<Vec<_>>();
        assert_eq!(
            fill_starts.len(),
            1,
            "{name}: the fill has one durable Start"
        );
        let fill_start = fill_starts[0];
        let recorded = live.drop_at != 2 || cross_invocation;
        assert_eq!(history.iter().filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == fill_start)).count(), usize::from(recorded));
        if cross_invocation {
            let last_started = history
                .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_)))
                .unwrap();
            assert!(history.iter().any(|entry| entry.oplog_index > last_started && matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == fill_start)));
            assert!(history.last_index_of(is_snapshot).unwrap() < fill_start);
        }
        let key = format!("{name}-fill");
        let observed = caller
            .executor
            .invoke_and_await_agent(
                &caller.component,
                &caller.target,
                "cache_value",
                data_value!(key.clone(), Option::<String>::None),
            )
            .await?
            .into_typed::<Option<String>>()?;
        assert_eq!(observed, recorded.then(|| "filled".to_string()));
        if recorded {
            caller
                .executor
                .invoke_and_await_agent(
                    &caller.component,
                    &caller.target,
                    "cache_value",
                    data_value!(key.clone(), Some("sentinel".to_string())),
                )
                .await?;
        }
        let caller = caller
            .restart(snapshot_every_nth_invocation(frequency))
            .await?;
        caller
            .executor
            .complete_promise(
                &caller.executor.context.default_environment_id,
                &promise,
                vec![],
            )
            .await?;
        assert!(caller.inspect().await?.restored);
        let observed = caller
            .executor
            .invoke_and_await_agent(
                &caller.component,
                &caller.target,
                "cache_value",
                data_value!(key, Option::<String>::None),
            )
            .await?
            .into_typed::<Option<String>>()?;
        assert_eq!(
            observed.as_deref(),
            Some(if recorded { "sentinel" } else { "filled" }),
            "{name}: completed replay must not set again; an incomplete fill must set at the tail"
        );
        let history = caller.oplog().await?;
        assert_eq!(history.iter().filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == fill_start)).count(), 1);
        assert!(
            !history.iter().any(|entry| match &entry.entry {
                PublicOplogEntry::CompletionDelivered(marker) => marker.start_index == fill_start,
                PublicOplogEntry::CompletionDiscarded(marker) => marker.start_index == fill_start,
                _ => false,
            }),
            "{name}: destructor completion is internal, not a guest delivery"
        );
        assert_eq!(cancelled_count(&history), 0);
        let fill_settled_later = if cross_invocation {
            vec![fill_start]
        } else {
            Vec::new()
        };
        assert_settled_history(&history, &fill_settled_later);
    }
    Ok(())
}

#[test]
#[timeout("5 minutes")]
async fn completed_invocation_cache_drops_repair_inside_next_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for case in [
        CompletedDropCase {
            name: "completed-fill",
            method: "fill_cache_then_await",
            suffix: "fill",
            expected_value: "filled",
            expected_pending: 1,
        },
        CompletedDropCase {
            name: "completed-futures",
            method: "abandon_cache_then_await",
            suffix: "cache",
            expected_value: "original",
            expected_pending: 5,
        },
    ] {
        let caller = Caller::start(
            deps,
            last_unique_id,
            fixture,
            snapshot_every_invocation(),
            case.name,
        )
        .await?;
        let original = completed_drop_original_run(&caller, &case).await?;
        // Keep the original snapshot as the baseline so the second restart also replays A.
        let caller = caller.restart(snapshot_every_nth_invocation(1_000)).await?;
        completed_drop_first_repair(&caller, &case, &original).await?;
        let caller = caller.restart(snapshot_every_nth_invocation(1_000)).await?;
        completed_drop_second_replay(&caller, &case, &original).await?;
    }
    Ok(())
}

/// A completed invocation, A, parks cache drops whose cleanup a later invocation drives.
struct CompletedDropCase {
    name: &'static str,
    method: &'static str,
    suffix: &'static str,
    /// The cache value after the repair: a fill executes, an abandoned set or delete does not.
    expected_value: &'static str,
    /// The `Start`s of A that have no terminal when A settles.
    expected_pending: usize,
}

/// The positions of A in the original history.
struct CompletedDropOriginal {
    a_finished: OplogIndex,
    a_invocation: InvocationId,
    a_settled: OplogIndex,
    baseline: OplogIndex,
    pending: Vec<OplogIndex>,
}

impl CompletedDropCase {
    fn cache_key(&self) -> String {
        format!("{}-{}", self.name, self.suffix)
    }
}

/// The original run: A completes and settles with its drain's `Start`s still pending.
async fn completed_drop_original_run(
    caller: &Caller,
    case: &CompletedDropCase,
) -> anyhow::Result<CompletedDropOriginal> {
    let name = case.name;
    caller
        .invoke("configure_abandon", data_value!(NEVER, BEFORE_NEXT_CALL))
        .await?;
    let completed = caller.create_promise().await?;
    caller
        .executor
        .complete_promise(
            &caller.executor.context.default_environment_id,
            &completed,
            vec![],
        )
        .await?;
    caller.invoke(case.method, data_value!(completed)).await?;

    let original = caller.oplog().await?;
    let a_started = original
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .unwrap();
    let a_finished = original
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .unwrap();
    let a_invocation = original
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationFinished(finished)
                if entry.oplog_index == a_finished =>
            {
                Some(finished.invocation_id)
            }
            _ => None,
        })
        .unwrap();
    let a_settlements = settlements_of(&original, &a_invocation);
    assert_eq!(a_settlements.len(), 1, "{name}: A settles once");
    let a_settled = a_settlements[0];
    let baseline = original.last_index_of(is_snapshot).unwrap();
    assert!(baseline < a_started && a_started < a_finished && a_finished < a_settled);
    let pending = original
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(_))
                && original.call(entry.oplog_index).terminal_count() == 0
        })
        .map(|entry| entry.oplog_index)
        .collect::<HashSet<_>>();
    // A's drain records its pending Starts before A settles.
    let listed = pending.iter().copied().collect::<Vec<_>>();
    OplogRules::of(&original)
        .calls(Calls::at(&listed))
        .count(Count::exactly(case.expected_pending))
        .calls(Calls::at(&listed))
        .each_after(a_started)
        .calls(Calls::at(&listed))
        .each_before(a_settled)
        .check();

    let before = caller
        .executor
        .invoke_and_await_typed::<Option<String>>(
            &caller.component,
            &caller.target,
            "cache_value",
            data_value!(case.cache_key(), Option::<String>::None),
        )
        .await?;
    assert_eq!(
        before.as_deref(),
        if case.suffix == "fill" {
            None
        } else {
            Some("original")
        }
    );
    Ok(CompletedDropOriginal {
        a_finished,
        a_invocation,
        a_settled,
        baseline,
        pending: pending.into_iter().collect(),
    })
}

/// The first restart restores the baseline before A. The parked cleanup is A's work. It repairs
/// live only once B, an invocation that the recorded history did not close, runs; B's settlement
/// does not wait for it. The serial gate waits for it before the caller's next invocation, C,
/// starts, so the history before C's start holds the repair and B's `AgentInvocationSettled`.
async fn completed_drop_first_repair(
    caller: &Caller,
    case: &CompletedDropCase,
    original: &CompletedDropOriginal,
) -> anyhow::Result<()> {
    let name = case.name;
    let CompletedDropOriginal {
        a_finished,
        a_invocation,
        a_settled,
        baseline,
        ref pending,
        ..
    } = *original;
    assert!(caller.inspect().await?.restored);
    caller.inspect().await?;

    let oplog = caller.oplog().await?;
    let c_started = oplog
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .unwrap();
    assert!(a_settled < c_started);
    let repaired = oplog
        .into_iter()
        .filter(|entry| entry.oplog_index < c_started)
        .collect::<Vec<_>>();
    let b_started = repaired
        .invocation_starts()
        .iter()
        .filter(|entry| entry.oplog_index > a_finished)
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    let b_finished = repaired
        .iter()
        .filter(|entry| {
            entry.oplog_index > a_finished
                && matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
        })
        .map(|entry| entry.oplog_index)
        .collect::<Vec<_>>();
    assert_eq!(b_started.len(), 1);
    assert_eq!(b_finished.len(), 1);
    let b_invocation = repaired
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationFinished(finished)
                if entry.oplog_index == b_finished[0] =>
            {
                Some(finished.invocation_id)
            }
            _ => None,
        })
        .unwrap();
    let b_settlements = settlements_of(&repaired, &b_invocation);
    assert_eq!(b_settlements.len(), 1, "{name}: B settles once");
    assert_eq!(
        settlements_of(&repaired, &a_invocation),
        vec![a_settled],
        "{name}: A keeps its one settlement"
    );

    // Fresh B gives each pending Start of A exactly one terminal, an End for a fill and a
    // Cancelled otherwise, after B starts and before C starts.
    let repair_kind = if case.suffix == "fill" {
        Terminals::exactly(1).ends_only()
    } else {
        Terminals::exactly(1).cancelled_only()
    };
    let b_start = b_started[0];
    let terminal_of_pending = {
        let pending = pending.clone();
        move |entry: &PublicOplogEntryWithIndex| match &entry.entry {
            PublicOplogEntry::End(end) => pending.contains(&end.start_index),
            PublicOplogEntry::Cancelled(cancelled) => pending.contains(&cancelled.start_index),
            _ => false,
        }
    };
    OplogRules::of(&repaired)
        .calls(Calls::at(pending))
        .each_has(Terminals::exactly(1))
        .calls(Calls::at(pending))
        .each_has(repair_kind)
        .calls(Calls::at(pending))
        .terminals_before(c_started)
        .count_indexed(
            "terminal of a pending Start at or before B's start",
            Count::exactly(0),
            move |entry| entry.oplog_index <= b_start && terminal_of_pending(entry),
        )
        .check();
    assert_eq!(
        repaired
            .iter()
            .filter(|entry| entry.oplog_index > a_settled)
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start) => Some(start.function_name.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        Vec::<&str>::new(),
        "repair retains the original Starts without opening another call"
    );
    assert_settled_history(&repaired, pending);

    // The repair ran the fill once and not the abandoned writes; the sentinel detects a later
    // repeated write.
    let after = caller
        .executor
        .invoke_and_await_typed::<Option<String>>(
            &caller.component,
            &caller.target,
            "cache_value",
            data_value!(case.cache_key(), Option::<String>::None),
        )
        .await?;
    assert_eq!(
        after.as_deref(),
        Some(case.expected_value),
        "fill must execute; abandoned set/delete must not execute"
    );
    caller
        .executor
        .invoke_and_await_agent(
            &caller.component,
            &caller.target,
            "cache_value",
            data_value!(case.cache_key(), Some("sentinel".to_string())),
        )
        .await?;
    assert_eq!(repaired.last_index_of(is_snapshot).unwrap(), baseline);
    Ok(())
}

/// The second restart replays A and B again, and appends no terminal and no cache write.
async fn completed_drop_second_replay(
    caller: &Caller,
    case: &CompletedDropCase,
    original: &CompletedDropOriginal,
) -> anyhow::Result<()> {
    let name = case.name;
    assert!(caller.inspect().await?.restored);
    let second = caller.oplog().await?;
    // The second replay appends no other terminal.
    OplogRules::of(&second)
        .calls(Calls::at(&original.pending))
        .each_has(Terminals::exactly(1))
        .check();
    let after_second = caller
        .executor
        .invoke_and_await_typed::<Option<String>>(
            &caller.component,
            &caller.target,
            "cache_value",
            data_value!(case.cache_key(), Option::<String>::None),
        )
        .await?;
    assert_eq!(
        after_second.as_deref(),
        Some("sentinel"),
        "{name}: the second replay must not repeat any cache write"
    );
    assert_settled_history(&second, &original.pending);
    Ok(())
}

/// The indexes of the `AgentInvocationSettled` entries of `invocation_id`.
fn settlements_of(
    oplog: &[PublicOplogEntryWithIndex],
    invocation_id: &InvocationId,
) -> Vec<OplogIndex> {
    oplog
        .invocation(invocation_id)
        .settled
        .iter()
        .map(|entry| entry.oplog_index)
        .collect()
}

#[derive(Debug, Clone, PartialEq, FromSchema)]
struct TsGcSnapshotReport {
    completed: f64,
    checksum: f64,
    restored: bool,
}

/// A TypeScript agent whose RPC clients are owned by reference cycles, so the QuickJS garbage
/// collector releases them. The agent snapshots every second invocation. Clients created before
/// a snapshot are collected by the next invocation's collection; the restored heap has none of
/// them, so its replay of that invocation releases fewer clients than the original run did.
#[test]
#[timeout("3 minutes")]
async fn ts_snapshot_restore_replays_gc_released_clients(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        fixture,
        TestExecutorOverrides::default(),
    )
    .await?;
    let id = agent_key!("TsGcSnapshotDriver", "ts-gc-snapshot");
    let target = agent_key!("TsCounter", "ts-gc-snapshot-target");
    let agent = executor.start_agent(&component.id, id.clone()).await?;

    // Run invocations that leave uncollected clients until a snapshot follows the last one.
    let completed = loop {
        let completed = executor
            .invoke_and_await_agent(&component, &id, "run", data_value!(5_f64, -1_f64))
            .await?
            .into_typed::<f64>()?;
        let history = executor.committed_oplog(&agent).await?;
        let snapshot =
            history.last_index_of(|entry| matches!(entry, PublicOplogEntry::Snapshot(_)));
        let finished = history
            .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)));
        if snapshot > finished {
            break completed;
        }
        assert!(
            completed < 20.0,
            "the agent snapshots every second invocation"
        );
    };

    // The next invocation collects the clients created before the snapshot.
    let expected = completed + 5.0;
    let observed = executor
        .invoke_and_await_agent(&component, &id, "run", data_value!(5_f64, 2_f64))
        .await?
        .into_typed::<f64>()?;
    assert_eq!(observed, expected);
    let history = executor.committed_oplog(&agent).await?;
    let snapshot = history
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::Snapshot(_)))
        .expect("the agent took a snapshot");
    let collecting = history
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .expect("the collecting invocation started");
    assert!(
        snapshot < collecting,
        "a restart restores the snapshot taken before the collecting invocation"
    );
    assert!(
        history.iter().any(|entry| matches!(
            &entry.entry,
            PublicOplogEntry::SpanClosed(params)
                if entry.oplog_index > collecting
                    && params.resource_start_index.is_some_and(|start| start < snapshot)
        )),
        "the collecting invocation releases clients created before the snapshot"
    );
    let closes = |history: &[PublicOplogEntryWithIndex]| {
        history
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::SpanClosed(_)))
            .count()
    };
    let closes_before_restart = closes(&history);

    let executor = executor.restart(Teardown::Drop).await?;
    let report = within(
        SETTLE_TIMEOUT,
        "inspect after the restart",
        executor.invoke_and_await_typed::<TsGcSnapshotReport>(
            &component,
            &id,
            "inspect",
            data_value!(),
        ),
    )
    .await??;
    assert_eq!(
        report,
        TsGcSnapshotReport {
            completed: expected,
            checksum: expected * (expected + 1.0) / 2.0,
            restored: true,
        }
    );
    let target_count = executor
        .invoke_and_await_agent(&component, &target, "getValue", data_value!())
        .await?
        .into_typed::<f64>()?;
    assert_eq!(target_count, expected);
    let history = executor.committed_oplog(&agent).await?;
    assert_eq!(
        closes(&history),
        closes_before_restart,
        "replaying GC releases must not append SpanClosed hints"
    );
    assert_settled_history(&history, &[]);
    let next = executor
        .invoke_and_await_agent(&component, &id, "run", data_value!(1_f64, -1_f64))
        .await?
        .into_typed::<f64>()?;
    assert_eq!(next, expected + 1.0);
    Ok(())
}

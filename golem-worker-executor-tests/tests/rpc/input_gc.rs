//! A real executor restart selects a different disposal schedule through snapshot load.
use super::*;
use golem_worker_executor_test_utils::OplogShape;
use pretty_assertions::assert_eq;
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

struct Scenario {
    live: u32,
    replay: u32,
    reads: u32,
    unwrap: bool,
    omit_read: bool,
}

/// A `run` invocation suspended on its gate after the requested reads, with the automatic
/// snapshot before it.
struct SuspendedRun {
    executor: TestWorkerExecutor,
    component: ComponentDto,
    id: ParsedAgentKey,
    agent: OwnedAgentId,
    target: OwnedAgentId,
    gate: PromiseId,
    key: IdempotencyKey,
    snapshot: OplogIndex,
    /// The invocations the target started before the restart.
    target_invocations: usize,
}

async fn scenario(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    fixture: &PrecompiledComponent,
    scenario: Scenario,
) -> anyhow::Result<()> {
    let run = run_to_snapshot(deps, last_unique_id, fixture, &scenario).await?;
    let Scenario {
        reads,
        unwrap,
        omit_read,
        ..
    } = scenario;

    // After a restart the gate completes and the same `run` invocation resumes.
    let executor = run.executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&run.agent).await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &run.gate, vec![])
        .await?;
    within(
        SETTLE_TIMEOUT,
        "the resumed run",
        executor.invoke_and_await_agent_with_key(
            &run.component,
            &run.id,
            &run.key,
            "run",
            data_value!(reads, unwrap, omit_read, run.gate.clone()),
        ),
    )
    .await??;
    let run = SuspendedRun { executor, ..run };
    if omit_read {
        check_divergence_replays_history(run, &mut events, &scenario).await
    } else {
        check_snapshot_resumes_with_new_disposal(run, &mut events, &scenario).await
    }
}

/// Configures the agent, then runs `run` until it suspends on its gate after the requested reads.
async fn run_to_snapshot(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    fixture: &PrecompiledComponent,
    &Scenario {
        live,
        replay,
        reads,
        unwrap,
        omit_read,
    }: &Scenario,
) -> anyhow::Result<SuspendedRun> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        fixture,
        snapshot_every_nth_invocation(1),
    )
    .await?;
    let name = format!("input-{live}-{replay}-{reads}-{omit_read}");
    let target = executor
        .start_agent(
            &component.id,
            agent_key!("StreamingRpcTarget", name.clone()),
        )
        .await?;
    let id = agent_key!("InputGc", name);
    let agent = executor.start_agent(&component.id, id.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &id, "configure", data_value!(live, replay))
        .await?;
    let gate: PromiseId = executor
        .invoke_and_await_typed(&component, &id, "promise", data_value!())
        .await?;
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &id,
            &key,
            "run",
            data_value!(reads, unwrap, omit_read, gate.clone()),
        )
        .await?;
    executor
        .wait_for_status(&agent, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;

    // The suspended run read exactly `reads` items after the snapshot, and the live schedule
    // cancels the input unless it disposes of it later.
    let history = executor.get_oplog(&agent, OplogIndex::INITIAL).await?;
    let records = stream_session_records(&history);
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record, StreamSessionRecord::ConsumerCancelIntent(_)))
            .count(),
        usize::from(live != 2)
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record, StreamSessionRecord::ConsumerItemValue(_)))
            .count(),
        reads as usize,
        "the crash follows exactly the requested completed reads"
    );
    let snapshot = history
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::Snapshot(_)))
        .expect("snapshot before stream invocation");
    let run = history
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .unwrap();
    assert!(snapshot < run);
    let target_invocations = executor
        .committed_oplog(&target)
        .await?
        .invocation_starts()
        .len();
    assert_eq!(
        target_invocations, 2,
        "constructor and one original production"
    );
    Ok(SuspendedRun {
        executor,
        component,
        id,
        agent,
        target,
        gate,
        key,
        snapshot,
        target_invocations,
    })
}

/// Omitting a completed read diverges from the snapshot. Automatic snapshots are disposable
/// baselines: strict divergence rejects the changed snapshot and retries authoritative history,
/// not the changed read sequence.
async fn check_divergence_replays_history(
    run: SuspendedRun,
    events: &mut UnboundedReceiver<LogEvent>,
    &Scenario { live, reads, .. }: &Scenario,
) -> anyhow::Result<()> {
    within(
        GATE_TIMEOUT,
        "the snapshot rejection",
        expect_snapshot_rejected(events, None),
    )
    .await?;
    let report: (bool, u32, u32) = run
        .executor
        .invoke_and_await_typed(&run.component, &run.id, "inspect", data_value!())
        .await?;
    assert_eq!(
        report,
        (false, reads, u32::from(live == 2)),
        "fallback must replay the original reads without the restored heap"
    );
    assert_eq!(
        run.executor
            .committed_oplog(&run.target)
            .await?
            .invocation_starts()
            .len(),
        run.target_invocations,
        "rejecting the snapshot and replaying history must not repeat production"
    );
    Ok(())
}

/// A disposal-only change keeps the snapshot: the run resumes from it with the new disposal
/// schedule, and the continuation reads fresh items.
async fn check_snapshot_resumes_with_new_disposal(
    run: SuspendedRun,
    events: &mut UnboundedReceiver<LogEvent>,
    &Scenario { replay, reads, .. }: &Scenario,
) -> anyhow::Result<()> {
    within(
        GATE_TIMEOUT,
        "the snapshot recovery",
        expect_snapshot_loaded(events, Some(run.snapshot), "run"),
    )
    .await?;
    let report: (bool, u32, u32) = run
        .executor
        .invoke_and_await_typed(&run.component, &run.id, "inspect", data_value!())
        .await?;
    assert_eq!(report, (true, reads, u32::from(replay == 2)));
    let values: Vec<u32> = run
        .executor
        .invoke_and_await_typed(&run.component, &run.id, "continuation", data_value!())
        .await?;
    assert_eq!(values, vec![30, 31, 32]);
    assert_eq!(
        run.executor
            .committed_oplog(&run.target)
            .await?
            .invocation_starts()
            .len(),
        3,
        "constructor, one original production and one fresh continuation, with no repeated target invocation"
    );
    let history = run.executor.committed_oplog(&run.agent).await?;
    OplogShape::of(&history)
        .no_background_work()
        .assert_settled();
    let finished = history
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::AgentInvocationFinished(_)))
        .unwrap();
    assert!(
        !history.iter().any(|entry| entry.oplog_index > finished
            && matches!(
                entry.entry,
                PublicOplogEntry::Start(_)
                    | PublicOplogEntry::End(_)
                    | PublicOplogEntry::Cancelled(_)
            )),
        "no durable call may follow the last finished invocation"
    );
    Ok(())
}

#[test]
#[timeout("5 minutes")]
async fn unread_stream_disposal_schedule_switch(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (live, replay) in [(2, 0), (1, 0), (0, 1), (0, 2)] {
        scenario(
            deps,
            last_unique_id,
            fixture,
            Scenario {
                live,
                replay,
                reads: 0,
                unwrap: false,
                omit_read: false,
            },
        )
        .await?;
    }
    Ok(())
}

#[test]
#[timeout("5 minutes")]
async fn partial_read_preserved_with_different_disposal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (live, replay) in [(2, 0), (1, 0), (0, 1), (0, 2)] {
        scenario(
            deps,
            last_unique_id,
            fixture,
            Scenario {
                live,
                replay,
                reads: 1,
                unwrap: false,
                omit_read: false,
            },
        )
        .await?;
    }
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn disposal_before_a_recorded_read_remains_divergence(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    scenario(
        deps,
        last_unique_id,
        fixture,
        Scenario {
            live: 2,
            replay: 0,
            reads: 1,
            unwrap: false,
            omit_read: true,
        },
    )
    .await
}

#[test]
#[timeout("5 minutes")]
async fn unwrapped_unread_stream_disposal_schedule_switch(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (live, replay) in [(2, 0), (1, 0), (0, 1), (0, 2)] {
        scenario(
            deps,
            last_unique_id,
            fixture,
            Scenario {
                live,
                replay,
                reads: 0,
                unwrap: true,
                omit_read: false,
            },
        )
        .await?;
    }
    Ok(())
}

#[derive(Debug, FromSchema)]
struct TsInputGcReport {
    restored: bool,
    reads: f64,
    retained: f64,
}

#[test]
#[timeout("2 minutes")]
async fn completed_invocation_drop_has_no_following_guest_host_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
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
        snapshot_every_nth_invocation(2),
    )
    .await?;
    let id = agent_key!("InputGc", "completed-drop");
    let agent = executor.start_agent(&component.id, id.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &id, "configure", data_value!(2_u32, 0_u32))
        .await?;
    executor
        .invoke_and_await_agent(&component, &id, "run_to_end", data_value!())
        .await?;

    // The completed stream invocation comes after the snapshot, and never cancelled its input.
    let history = executor.committed_oplog(&agent).await?;
    let snapshot = history
        .last_index_of(|entry| matches!(entry, PublicOplogEntry::Snapshot(_)))
        .unwrap();
    let starts = history.invocation_starts();
    assert!(
        snapshot < starts.last().unwrap().oplog_index,
        "the completed stream invocation must replay"
    );
    assert!(
        !stream_session_records(&history)
            .iter()
            .any(|record| matches!(record, StreamSessionRecord::ConsumerCancelIntent(_)))
    );

    // After a restart the agent loads the snapshot and replays the completed invocation.
    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&agent).await?;
    let report: (bool, u32, u32) = within(
        SETTLE_TIMEOUT,
        "inspect after the restart",
        executor.invoke_and_await_typed(&component, &id, "inspect", data_value!()),
    )
    .await??;
    assert_eq!(report, (true, 0, 0));
    within(
        GATE_TIMEOUT,
        "the snapshot recovery",
        expect_snapshot_loaded(&mut events, Some(snapshot), "inspect"),
    )
    .await?;
    let values: Vec<u32> = executor
        .invoke_and_await_typed(&component, &id, "continuation", data_value!())
        .await?;
    assert_eq!(values, vec![30, 31, 32]);
    Ok(())
}

#[test]
#[timeout("5 minutes")]
async fn typescript_gc_collects_previously_retained_input_with_identical_reads(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for reads in [0_f64, 1_f64] {
        typescript_gc_case(last_unique_id, deps, fixture, reads).await?;
    }
    Ok(())
}

async fn typescript_gc_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    reads: f64,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        fixture,
        snapshot_every_nth_invocation(1),
    )
    .await?;
    let id = agent_key!("TsInputGc", format!("ts-input-{reads}"));
    let agent = executor.start_agent(&component.id, id.clone()).await?;
    let gate: TsPromiseId = executor
        .invoke_and_await_typed(&component, &id, "promise", data_value!())
        .await?;
    let key = IdempotencyKey::fresh();
    executor
        .invoke_agent_with_key(
            &component,
            &id,
            &key,
            "run",
            data_value!(reads, gate.clone()),
        )
        .await?;
    executor
        .wait_for_status(&agent, AgentStatus::Suspended, SETTLE_TIMEOUT)
        .await?;

    // The suspended run has a snapshot, its completed reads, and no cancelled input.
    let history = executor.get_oplog(&agent, OplogIndex::INITIAL).await?;
    let records = stream_session_records(&history);
    assert!(
        history
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record, StreamSessionRecord::ConsumerItemValue(_)))
            .count(),
        reads as usize,
        "GC and reconstruction must preserve the completed read sequence"
    );
    assert!(
        !records
            .iter()
            .any(|record| matches!(record, StreamSessionRecord::ConsumerCancelIntent(_)))
    );

    // After a restart the gate completes, and the run resumes from the snapshot.
    let executor = executor.restart(Teardown::Drop).await?;
    let mut events = executor.capture_output(&agent).await?;
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &gate.promise_id(agent.agent_id),
            vec![],
        )
        .await?;
    within(
        SETTLE_TIMEOUT,
        format!("the GC replay invocation after {reads} reads"),
        executor.invoke_and_await_agent_with_key(
            &component,
            &id,
            &key,
            "run",
            data_value!(reads, gate),
        ),
    )
    .await??;
    within(
        GATE_TIMEOUT,
        format!("the GC replay completion events after {reads} reads"),
        expect_snapshot_loaded(&mut events, None, "run"),
    )
    .await?;

    // GC released the input itself, and the continuation reads fresh items.
    let report: TsInputGcReport = executor
        .invoke_and_await_typed(&component, &id, "inspect", data_value!())
        .await?;
    assert!(report.restored);
    assert_eq!(report.reads, reads);
    assert_eq!(report.retained, 0.0);
    let history = executor.committed_oplog(&agent).await?;
    assert!(
        stream_session_records(&history)
            .iter()
            .any(|record| matches!(record, StreamSessionRecord::ConsumerCancelIntent(_))),
        "GC must actually release the input, not merely stop retaining its wrapper"
    );
    let values: Vec<u32> = executor
        .invoke_and_await_typed(&component, &id, "continuation", data_value!())
        .await?;
    assert_eq!(values, vec![30, 31, 32]);
    Ok(())
}

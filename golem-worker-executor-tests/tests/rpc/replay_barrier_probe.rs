use super::*;
use pretty_assertions::assert_eq;
use test_r::test;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(Tracing);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);

const INVOKE_AND_AWAIT: &str = "golem::rpc::wasm-rpc::invoke_and_await";

/// Two blocking RPCs, to A and then to B, overlap with eight synchronous RPCs to a counter. A is
/// delivered while B is still pending, and the caller releases A's client before B completes.
/// After a restart, the completed history replays without dispatching an RPC again.
#[test]
#[timeout("3 minutes")]
async fn real_rpc_retained_start_reconstruction_probe(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        fixture,
        TestExecutorOverrides {
            wrap_rpc: Some(
                Arc::new(RecordingRpc::new("inc_after_promise", attempts.clone())).wrap_rpc(),
            ),
            ..TestExecutorOverrides::configured(|config| {
                config.suspend.rpc_suspend_after = Duration::from_secs(120);
            })
        },
    )
    .await?;
    let a = agent_key!("RpcBlockingCounter", "barrier-a");
    let b = agent_key!("RpcBlockingCounter", "barrier-b");
    let counter = agent_key!("RpcCounter", "barrier-counter");
    let caller_id = agent_key!("CancelTester", "barrier-caller");
    let target_a = executor.start_agent(&component.id, a.clone()).await?;
    let target_b = executor.start_agent(&component.id, b.clone()).await?;
    executor.start_agent(&component.id, counter.clone()).await?;
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let gate_a = executor
        .invoke_and_await_typed::<PromiseId>(&component, &a, "create_promise", data_value!())
        .await?;
    let gate_b = executor
        .invoke_and_await_typed::<PromiseId>(&component, &b, "create_promise", data_value!())
        .await?;

    // Live run: both blocking RPCs are dispatched, A is released and delivered while B is
    // pending, then B is released.
    let invocation = executor.spawn_invoke_and_await(
        &component,
        &caller_id,
        "replay_barrier_probe",
        data_value!(
            "barrier-a",
            gate_a.clone(),
            "barrier-b",
            gate_b.clone(),
            "barrier-counter",
            8u32
        ),
    );
    within(SETTLE_TIMEOUT, "both blocking RPC dispatches", async {
        while attempts.lock().unwrap().len() < 2 {
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
    .await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &gate_a, vec![])
        .await?;
    // B remains pending until A's guest delivery and the release of its client are recorded.
    executor
        .wait_for_committed_oplog(
            &caller,
            SETTLE_TIMEOUT,
            "A's delivery and a closed span after it",
            |oplog| {
                let delivered_a = oplog.starts_of(INVOKE_AND_AWAIT).first().and_then(|start| {
                    oplog
                        .call(start.oplog_index)
                        .deliveries
                        .first()
                        .map(|delivered| delivered.oplog_index)
                });
                delivered_a.is_some_and(|delivered_a| {
                    oplog.iter().any(|entry| {
                        entry.oplog_index > delivered_a
                            && matches!(&entry.entry, PublicOplogEntry::SpanClosed(_))
                    })
                })
            },
        )
        .await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &gate_b, vec![])
        .await?;
    let result = within(SETTLE_TIMEOUT, "the probe result", invocation).await???;
    assert_eq!(result.into_typed::<u64>()?, 14);

    check_recorded_overlap(&executor.get_oplog(&caller, OplogIndex::INITIAL).await?);
    let attempts_before = attempts.lock().unwrap().clone();
    assert_eq!(attempts_before.len(), 2);
    assert!(attempts_before.iter().all(Option::is_some));
    assert_ne!(attempts_before[0], attempts_before[1]);

    // After a restart, reconstructing the caller dispatches no RPC again, and each target ran
    // its recorded invocation once.
    let executor = executor.restart(Teardown::Drop).await?;
    let name = within(
        SETTLE_TIMEOUT,
        "the caller's name after the restart",
        executor.invoke_and_await_typed::<String>(&component, &caller_id, "name", data_value!()),
    )
    .await??;
    assert_eq!(name, "barrier-caller");
    assert_eq!(
        *attempts.lock().unwrap(),
        attempts_before,
        "completed replay must not redispatch RPCs"
    );
    for (id, expected) in [(a, 7u64), (b, 7), (counter, 64)] {
        let value = executor
            .invoke_and_await_typed::<u64>(&component, &id, "get_value", data_value!())
            .await?;
        assert_eq!(value, expected);
    }
    for (target, key) in [
        (&target_a, &attempts_before[0]),
        (&target_b, &attempts_before[1]),
    ] {
        let key = executor
            .finalized_invocation_key(
                &target.agent_id,
                &InvocationRequestKey::Internal(key.clone().unwrap()),
                "inc_after_promise",
            )
            .await?;
        let history = executor.get_oplog(target, OplogIndex::INITIAL).await?;
        let started = history
            .method_starts("inc_after_promise")
            .into_iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(started)
                    if matches!(&started.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.invocation_id == key))
            })
            .count();
        assert_eq!(
            started, 1,
            "one target invocation must execute for each recorded RPC key"
        );
        assert_eq!(finished_count(&history, "inc_after_promise"), 1);
    }
    Ok(())
}

/// Checks the recorded order of the caller's RPCs: A's `Start`, then eight synchronous RPCs, then
/// B's `Start` before A's `End`; A's delivery before B's `End`; the release of A's client (a
/// `SpanClosed` of A's connection) between the two deliveries; and no delivery for the
/// synchronous RPCs.
fn check_recorded_overlap(oplog: &[PublicOplogEntryWithIndex]) {
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(&entry.entry, PublicOplogEntry::Snapshot(_))),
        "no snapshot: {}",
        oplog.describe()
    );
    let starts: Vec<_> = oplog
        .starts_of(INVOKE_AND_AWAIT)
        .into_iter()
        .map(|entry| entry.oplog_index)
        .collect();
    assert_eq!(starts.len(), 18, "{}", oplog.describe());
    let end = |start| oplog.call(start).ends.first().unwrap().oplog_index;
    let delivered = |start| oplog.call(start).deliveries.first().unwrap().oplog_index;

    let delivered_a = delivered(starts[0]);
    assert!(starts[0] < starts[1]);
    assert!(end(starts[8]) < starts[9]);
    assert!(starts[9] < end(starts[0]));
    assert!(end(starts[0]) < delivered_a);
    assert!(delivered_a < end(starts[9]));
    let delivered_b = delivered(starts[9]);

    // A's client is released after its delivery and before B completes. The release is a
    // hint, not a durable call: it closes the connection span opened by A's `wasm-rpc::upsert`.
    let upserts: Vec<_> = oplog
        .starts_of("golem::rpc::wasm-rpc::upsert")
        .into_iter()
        .map(|entry| entry.oplog_index)
        .collect();
    let span_closed = oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::SpanClosed(closed)
                if entry.oplog_index > delivered_a && entry.oplog_index < delivered_b =>
            {
                Some((entry.oplog_index, closed.resource_start_index))
            }
            _ => None,
        })
        .expect("the release of A's client must be recorded between A and B deliveries");
    assert!(
        span_closed
            .1
            .is_some_and(|start| upserts.contains(&start) && start < starts[0]),
        "the closed span belongs to the connection of A"
    );
    assert!(span_closed.0 < end(starts[9]));
    assert!(end(starts[9]) < delivered_b);
    assert!(
        oplog.starts_of("golem::rpc::wasm-rpc::drop").is_empty(),
        "releasing a client records no durable call"
    );
    for start in &starts[1..9] {
        assert!(oplog.call(*start).deliveries.is_empty());
    }
}
